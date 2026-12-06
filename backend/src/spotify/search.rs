// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Search through Pathfinder's persisted `searchDesktop` query. Pathfinder
//! ranks; the catalogue objects come from extended-metadata.

use super::catalog::{full_artists, full_tracks};
use super::json;
use super::metadata::get_many;
use super::router::{Paging, api_error, query_value};
use super::session::SpotifySession;
use librespot_metadata::{Album, Episode, Show};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Persisted query hashes, newest first. Spotify rotates them every few
/// months and answers a retired one with HTTP 412; the next one is tried then.
const SEARCH_DESKTOP_HASHES: &[&str] = &[
    "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
    "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c",
    "3c9d3f60dac5dea3876b6db3f534192b1c1d90032c4233c1bbaba526db41eb31",
    "4801118d4a100f756e833d33984436a3899cff359c532f8fd3aaf174b60b3b49",
];
/// The five parallel calls of one search share one Pathfinder answer.
const RESULT_TTL: Duration = Duration::from_secs(15);
const MAX_LIMIT: usize = 50;

static WORKING_HASH: AtomicUsize = AtomicUsize::new(0);
static HASHES: OnceLock<Vec<String>> = OnceLock::new();
const MAX_OVERRIDE_HASHES: usize = 16;
const MAX_HASHES_FILE_BYTES: u64 = 64 * 1024;

/// Hashes of a `--hashes-file`: `{"searchDesktop": ["<sha256 hex>", ...]}`.
fn parse_hashes(text: &str) -> anyhow::Result<Vec<String>> {
    let file: Value = serde_json::from_str(text)?;
    let listed = file["searchDesktop"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected {{\"searchDesktop\": [\"<hash>\", ...]}}"))?;
    if listed.is_empty() || listed.len() > MAX_OVERRIDE_HASHES {
        anyhow::bail!("expected 1 to {MAX_OVERRIDE_HASHES} searchDesktop hashes");
    }
    listed
        .iter()
        .map(|hash| {
            hash.as_str()
                .filter(|hash| {
                    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| anyhow::anyhow!("a hash must be 64 hex digits"))
        })
        .collect()
}

/// The hashes to try in order: the override file first, then the built-in ones.
fn candidates(overrides: &[String]) -> Vec<String> {
    let mut hashes: Vec<String> = Vec::new();
    for hash in overrides
        .iter()
        .map(String::as_str)
        .chain(SEARCH_DESKTOP_HASHES.iter().copied())
    {
        if !hashes.iter().any(|known| known == hash) {
            hashes.push(hash.to_string());
        }
    }
    hashes
}

/// Loads `--hashes-file` once at startup, so a rotated hash needs no new build.
pub fn read_hashes_file(path: &std::path::Path) -> anyhow::Result<()> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(MAX_HASHES_FILE_BYTES + 1)
                .read_to_string(&mut text)
        })
        .map_err(|error| anyhow::anyhow!("could not read {}: {error}", path.display()))?;
    if text.len() as u64 > MAX_HASHES_FILE_BYTES {
        anyhow::bail!("{} is larger than 64 KiB", path.display());
    }
    let overrides = parse_hashes(&text)
        .map_err(|error| anyhow::anyhow!("{} is not a hashes file: {error}", path.display()))?;
    let _ = HASHES.set(candidates(&overrides));
    Ok(())
}

fn hashes() -> &'static [String] {
    HASHES.get_or_init(|| candidates(&[]))
}

/// Asks `query` with each hash from `start` on. Spotify answers a retired hash
/// with HTTP 412; only then the next hash is tried.
async fn rotate<F, Fut>(
    hashes: &[String],
    start: usize,
    mut query: F,
) -> anyhow::Result<(usize, Value)>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, librespot_core::Error>>,
{
    for step in 0..hashes.len() {
        let index = (start + step) % hashes.len();
        match query(hashes[index].clone()).await {
            Ok(answer) if answer["data"]["searchV2"].is_object() => {
                return Ok((index, answer["data"]["searchV2"].clone()));
            }
            Ok(answer) => log::warn!("searchDesktop gave no result: {}", answer["errors"]),
            Err(error) if error.kind == librespot_core::error::ErrorKind::FailedPrecondition => {
                log::warn!("searchDesktop hash {} is retired", &hashes[index][..8]);
            }
            Err(error) => return Err(super::router::upstream_error(error)),
        }
    }
    Err(api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Search is unavailable: every known searchDesktop hash is retired",
    ))
}

type Cache = HashMap<(String, usize, usize), (Value, Instant)>;

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Web API field filters (`track:"x" artist:"y"`, `isrc:CODE`) as plain search
/// terms: Pathfinder takes free text.
fn search_term(query: &str) -> String {
    let mut term = String::new();
    for word in query.replace('"', " ").split_whitespace() {
        let word = ["track:", "artist:", "album:", "isrc:"]
            .iter()
            .find_map(|filter| word.strip_prefix(filter))
            .unwrap_or(word);
        if !word.is_empty() {
            if !term.is_empty() {
                term.push(' ');
            }
            term.push_str(word);
        }
    }
    term
}

async fn search_v2(
    session: &SpotifySession,
    term: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Value> {
    let mut cache = cache().lock().await;
    cache.retain(|_, (_, at)| at.elapsed() < RESULT_TTL);
    let key = (term.to_string(), offset, limit);
    if let Some((value, _)) = cache.get(&key) {
        return Ok(value.clone());
    }
    let variables = json!({
      "searchTerm": term,
      "offset": offset,
      "limit": limit,
      "numberOfTopResults": 5,
      "includeAudiobooks": false,
      "includeArtistHasConcertsField": false,
      "includePreReleases": false,
      "includeLocalConcertsField": false,
      "includeAuthors": false,
    });
    let api = session.api();
    let (index, result) = rotate(hashes(), WORKING_HASH.load(Ordering::Relaxed), |hash| {
        let variables = variables.clone();
        let api = &api;
        async move {
            api.pathfinder_query("searchDesktop", &hash, variables)
                .await
        }
    })
    .await?;
    WORKING_HASH.store(index, Ordering::Relaxed);
    cache.insert(key, (result.clone(), Instant::now()));
    Ok(result)
}

fn uris(section: &Value, pointer: &str) -> Vec<String> {
    section["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.pointer(pointer)?.as_str().map(str::to_string))
        .collect()
}

fn total(section: &Value) -> usize {
    section["totalCount"].as_u64().unwrap_or(0) as usize
}

fn playlist(data: &Value) -> Option<Value> {
    let uri = data["uri"].as_str()?;
    let id = uri.strip_prefix("spotify:playlist:")?;
    let owner = &data["ownerV2"]["data"];
    let username = owner["username"].as_str().unwrap_or_default();
    let images: Vec<Value> = data["images"]["items"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|image| image["sources"].get(0))
    .map(|source| json!({ "url": source["url"], "width": source["width"], "height": source["height"] }))
    .collect();
    Some(json!({
      "id": id,
      "uri": uri,
      "type": "playlist",
      "href": format!("https://api.spotify.com/v1/playlists/{id}"),
      "external_urls": { "spotify": format!("https://open.spotify.com/playlist/{id}") },
      "name": data["name"].as_str().unwrap_or_default(),
      "description": data["description"].as_str().unwrap_or_default(),
      "collaborative": false,
      "images": images,
      "owner": {
        "id": username,
        "display_name": owner["name"].as_str().unwrap_or(username),
        "type": "user",
        "uri": format!("spotify:user:{username}"),
        "href": format!("https://api.spotify.com/v1/users/{username}"),
        "external_urls": { "spotify": format!("https://open.spotify.com/user/{username}") },
      },
      "snapshot_id": "",
      "items": { "href": "", "total": 0 },
    }))
}

/// `GET search`: one Web API page per requested type.
pub async fn search(session: &SpotifySession, query: &[(&str, String)]) -> anyhow::Result<Value> {
    let term = search_term(query_value(query, "q").unwrap_or_default());
    if term.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "No search query"));
    }
    let paging = Paging::from_query(query, 20);
    let limit = paging.limit.min(MAX_LIMIT);
    let result = search_v2(session, &term, paging.offset, limit).await?;
    let page = |items: Vec<Value>, section: &Value| {
        json::page(items, paging.offset, limit, total(section))
    };

    let mut answer = serde_json::Map::new();
    for kind in query_value(query, "type").unwrap_or("track").split(',') {
        match kind {
            "track" => {
                let section = &result["tracksV2"];
                let items = full_tracks(session, &uris(section, "/item/data/uri")).await?;
                answer.insert("tracks".into(), page(items, section));
            }
            "album" => {
                let section = &result["albumsV2"];
                let items = get_many::<Album>(session, &uris(section, "/data/uri"))
                    .await?
                    .into_iter()
                    .flatten()
                    .map(|album| json::album_simplified(&album))
                    .collect();
                answer.insert("albums".into(), page(items, section));
            }
            "artist" => {
                let section = &result["artists"];
                let items = full_artists(session, &uris(section, "/data/uri")).await?;
                answer.insert("artists".into(), page(items, section));
            }
            "show" => {
                let section = &result["podcasts"];
                let items = get_many::<Show>(session, &uris(section, "/data/uri"))
                    .await?
                    .into_iter()
                    .flatten()
                    .map(|show| json::show_simplified(&show))
                    .collect();
                answer.insert("shows".into(), page(items, section));
            }
            "episode" => {
                let section = result.get("episodes").ok_or_else(|| {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Spotify episode search is unavailable",
                    )
                })?;
                let items = get_many::<Episode>(session, &uris(section, "/data/uri"))
                    .await?
                    .into_iter()
                    .flatten()
                    .map(|episode| json::episode_full(&episode))
                    .collect();
                answer.insert("episodes".into(), page(items, section));
            }
            "playlist" => {
                let section = &result["playlists"];
                let items = section["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| playlist(&item["data"]))
                    .collect();
                answer.insert("playlists".into(), page(items, section));
            }
            _ => {
                return Err(api_error(
                    StatusCode::NOT_IMPLEMENTED,
                    "Searching this media type is not supported yet",
                ));
            }
        }
    }
    Ok(Value::Object(answer))
}

pub async fn clear_cache() {
    cache().lock().await.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_api_field_filters_become_free_text() {
        assert_eq!(
            search_term(r#"track:"Get Lucky" artist:"Daft Punk""#),
            "Get Lucky Daft Punk"
        );
        assert_eq!(search_term("isrc:USRC17607839"), "USRC17607839");
        assert_eq!(search_term("  bonobo  "), "bonobo");
    }

    fn hash(digit: char) -> String {
        digit.to_string().repeat(64)
    }

    #[test]
    fn a_hashes_file_lists_searchdesktop_hashes() {
        let text = format!(r#"{{"searchDesktop":["{}","{}"]}}"#, hash('a'), hash('B'));
        assert_eq!(parse_hashes(&text).unwrap(), vec![hash('a'), hash('b')]);
        for bad in [
            "[]".to_string(),
            "{}".to_string(),
            r#"{"searchDesktop":[]}"#.to_string(),
            r#"{"searchDesktop":["abc"]}"#.to_string(),
            r#"{"searchDesktop":[7]}"#.to_string(),
            format!(r#"{{"searchDesktop":["{}"]}}"#, hash('g')),
            format!(
                r#"{{"searchDesktop":[{}]}}"#,
                vec![format!(r#""{}""#, hash('a')); MAX_OVERRIDE_HASHES + 1].join(",")
            ),
        ] {
            assert!(parse_hashes(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn override_hashes_come_first_and_the_built_in_ones_stay_as_fallback() {
        let merged = candidates(&[hash('a'), SEARCH_DESKTOP_HASHES[2].to_string()]);
        assert_eq!(merged.len(), 1 + SEARCH_DESKTOP_HASHES.len());
        assert_eq!(merged[0], hash('a'));
        assert_eq!(merged[1], SEARCH_DESKTOP_HASHES[2]);
        assert_eq!(merged[2], SEARCH_DESKTOP_HASHES[0]);
        assert_eq!(candidates(&[]).len(), SEARCH_DESKTOP_HASHES.len());
    }

    #[tokio::test]
    async fn a_retired_hash_answers_412_and_the_next_one_is_tried() {
        let hashes = vec![hash('a'), hash('b'), hash('c')];
        let asked = std::sync::Mutex::new(Vec::new());
        let found = rotate(&hashes, 0, |hash| {
            asked.lock().unwrap().push(hash.clone());
            let retired = hash.starts_with('a');
            async move {
                if retired {
                    Err(librespot_core::Error::failed_precondition("HTTP 412"))
                } else {
                    Ok(json!({ "data": { "searchV2": { "tracksV2": {} } } }))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(found.0, 1, "the working hash is remembered");
        assert!(found.1["tracksV2"].is_object());
        assert_eq!(*asked.lock().unwrap(), vec![hash('a'), hash('b')]);

        let from_second = rotate(&hashes, 4, |hash| async move {
            Ok(json!({ "data": { "searchV2": { "hash": hash } } }))
        })
        .await
        .unwrap();
        assert_eq!(from_second.0, 1, "the start index wraps around");
    }

    #[tokio::test]
    async fn search_reports_when_every_hash_is_retired() {
        let hashes = vec![hash('a'), hash('b')];
        let error = rotate(&hashes, 0, |_| async {
            Err(librespot_core::Error::failed_precondition("HTTP 412"))
        })
        .await
        .unwrap_err();
        let refusal = error
            .downcast_ref::<crate::spotify::SpotifyApiError>()
            .unwrap();
        assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(error.to_string().contains("retired"), "{error}");
    }

    #[tokio::test]
    async fn another_failure_is_not_taken_for_a_retired_hash() {
        let hashes = vec![hash('a'), hash('b')];
        let mut calls = 0;
        let error = rotate(&hashes, 0, |_| {
            calls += 1;
            async { Err(librespot_core::Error::unauthenticated("HTTP 401")) }
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 1);
        let refusal = error
            .downcast_ref::<crate::spotify::SpotifyApiError>()
            .unwrap();
        assert_eq!(refusal.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_pathfinder_playlist_deserializes_as_a_simplified_playlist() {
        let data = json!({
          "uri": "spotify:playlist:56njU2ALIY4Fan7rLZeSG5",
          "name": "Best Of Bonobo",
          "images": { "items": [{ "sources": [{ "url": "https://i", "width": null, "height": null }] }] },
          "ownerV2": { "data": { "name": "Bonobo", "username": "bonobo_music" } },
        });
        let playlist: rspotify_model::SimplifiedPlaylist =
            serde_json::from_value(playlist(&data).unwrap()).unwrap();
        assert_eq!(playlist.name, "Best Of Bonobo");
        assert_eq!(playlist.owner.display_name.as_deref(), Some("Bonobo"));
    }
}
