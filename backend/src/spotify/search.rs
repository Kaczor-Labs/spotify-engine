// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Search through Pathfinder's persisted `searchDesktop` query. Pathfinder
//! ranks; the catalogue objects come from extended-metadata.

use super::api::{PageUrl, Query, SpotifyApiError, api_error};
use super::json::{self, Uri};
use super::metadata::hydrate;
use super::session::SpotifySession;
use librespot_metadata::{Album, Artist, Episode, Show, Track};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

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

/// The hashes of `--hashes-file`, read once at startup, so a rotated hash
/// needs no new build.
pub fn read_hashes_file(path: &std::path::Path) -> anyhow::Result<Vec<String>> {
    let text = crate::platform::read_bounded_utf8(path, MAX_HASHES_FILE_BYTES)
        .map_err(|error| anyhow::anyhow!("could not read {}: {error}", path.display()))?;
    parse_hashes(&text)
        .map_err(|error| anyhow::anyhow!("{} is not a hashes file: {error}", path.display()))
}

/// The `searchDesktop` hashes to try, and the one that answered last.
pub struct SearchHashes {
    hashes: Vec<String>,
    working: AtomicUsize,
}

impl SearchHashes {
    pub fn new(overrides: &[String]) -> Self {
        Self {
            hashes: candidates(overrides),
            working: AtomicUsize::new(0),
        }
    }
}

/// Whether Pathfinder no longer knows the persisted query: the hash is
/// retired, though the answer came back with HTTP 200.
fn query_not_found(answer: &Value) -> bool {
    answer["errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|error| {
            error["message"] == "PersistedQueryNotFound"
                || error["extensions"]["code"] == "PERSISTED_QUERY_NOT_FOUND"
        })
    })
}

/// Asks `query` with each hash from `start` on. Only a retired hash, answered
/// with HTTP 412 or `PersistedQueryNotFound`, moves on to the next one; any
/// other failure is the answer.
async fn rotate<F, Fut>(
    hashes: &[String],
    start: usize,
    mut query: F,
) -> anyhow::Result<(usize, Value)>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, SpotifyApiError>>,
{
    for step in 0..hashes.len() {
        let index = (start + step) % hashes.len();
        match query(hashes[index].clone()).await {
            Ok(answer) if answer["data"]["searchV2"].is_object() => {
                return Ok((index, answer["data"]["searchV2"].clone()));
            }
            Ok(answer) if query_not_found(&answer) => {}
            Ok(answer) => {
                return Err(api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("Search failed: {}", answer["errors"]),
                ));
            }
            Err(error) if error.status == StatusCode::PRECONDITION_FAILED => {}
            Err(error) => return Err(error.into()),
        }
        log::warn!("searchDesktop hash {} is retired", &hashes[index][..8]);
    }
    Err(api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Search is unavailable: every known searchDesktop hash is retired",
    ))
}

/// A search: its term, offset and limit.
type Key = (String, usize, usize);
/// The outcome and when it came; empty while the search still runs.
type Slot = Arc<OnceCell<(anyhow::Result<Value>, Instant)>>;

/// The error of a shared search for one of its callers.
fn copy(error: &anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<SpotifyApiError>() {
        Some(refusal) => refusal.clone().into(),
        None => anyhow::anyhow!("{error:#}"),
    }
}

/// Pathfinder answers of this session. Each search waits in its own slot, so
/// calls for one search share an outcome and a stuck one holds up no other.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<Key, Slot>>);

impl Cache {
    /// The recent answer for `key`, or else the one `ask` gets. A failure goes
    /// to every call that waits for it; a later call asks again.
    async fn answer<F>(&self, key: Key, ask: impl FnOnce() -> F) -> anyhow::Result<Value>
    where
        F: Future<Output = anyhow::Result<Value>>,
    {
        let slot = {
            let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
            slots.retain(|_, slot| match slot.get() {
                Some((outcome, at)) => outcome.is_ok() && at.elapsed() < RESULT_TTL,
                // A cancelled search leaves an empty slot.
                None => Arc::strong_count(slot) > 1,
            });
            slots.entry(key).or_default().clone()
        };
        let asked = || async { (ask().await, Instant::now()) };
        let (outcome, _) = slot.get_or_init(asked).await;
        match outcome {
            Ok(answer) => Ok(answer.clone()),
            Err(error) => Err(copy(error)),
        }
    }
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
    hashes: &SearchHashes,
    term: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Value> {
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
    let api = &session.api();
    let ask = async || {
        let start = hashes.working.load(Ordering::Relaxed);
        let (index, result) = rotate(&hashes.hashes, start, |hash| {
            let variables = variables.clone();
            async move {
                api.pathfinder_query("searchDesktop", &hash, variables)
                    .await
            }
        })
        .await?;
        hashes.working.store(index, Ordering::Relaxed);
        Ok(result)
    };
    let key = (term.to_string(), offset, limit);
    session.caches().search.answer(key, ask).await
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
    let Some(Uri {
        kind: "playlist",
        id,
    }) = Uri::parse(data["uri"].as_str()?)
    else {
        return None;
    };
    let owner = &data["ownerV2"]["data"];
    let username = owner["username"].as_str().unwrap_or_default();
    let images: Vec<Value> = data["images"]["items"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|image| image["sources"].get(0))
    .map(|source| json!({ "url": source["url"], "width": source["width"], "height": source["height"] }))
    .collect();
    Some(json::playlist(
        id,
        json::PlaylistInfo {
            name: data["name"].as_str().unwrap_or_default(),
            description: data["description"].as_str().unwrap_or_default(),
            collaborative: false,
            images: Value::Array(images),
            owner: json::user(username, owner["name"].as_str().unwrap_or(username)),
            snapshot_id: String::new(),
            total: 0,
        },
    ))
}

/// `GET search`: one Web API page per requested type.
pub async fn search(
    session: &SpotifySession,
    hashes: &SearchHashes,
    query: Query<'_>,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let term = search_term(query.get("q").unwrap_or_default());
    if term.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "No search query"));
    }
    let paging = query.paging(20);
    let limit = paging.limit.min(MAX_LIMIT);
    let result = search_v2(session, hashes, &term, paging.offset, limit).await?;
    let page = |items: Vec<Value>, section: &Value| {
        json::page(items, paging.offset, limit, total(section), url)
    };

    let mut answer = serde_json::Map::new();
    for kind in query.get("type").unwrap_or("track").split(',') {
        match kind {
            "track" => {
                let section = &result["tracksV2"];
                let uris = uris(section, "/item/data/uri");
                let items = hydrate::<Track>(session, &uris, json::track_full).await?;
                answer.insert("tracks".into(), page(items, section));
            }
            "album" => {
                let section = &result["albumsV2"];
                let uris = uris(section, "/data/uri");
                let items = hydrate::<Album>(session, &uris, json::album_simplified).await?;
                answer.insert("albums".into(), page(items, section));
            }
            "artist" => {
                let section = &result["artists"];
                let uris = uris(section, "/data/uri");
                let items = hydrate::<Artist>(session, &uris, json::artist_full).await?;
                answer.insert("artists".into(), page(items, section));
            }
            "show" => {
                let section = &result["podcasts"];
                let uris = uris(section, "/data/uri");
                let items = hydrate::<Show>(session, &uris, json::show_simplified).await?;
                answer.insert("shows".into(), page(items, section));
            }
            "episode" => {
                let section = result.get("episodes").ok_or_else(|| {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Spotify episode search is unavailable",
                    )
                })?;
                let uris = uris(section, "/data/uri");
                let items = hydrate::<Episode>(session, &uris, json::episode_full).await?;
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

    fn refusal(status: StatusCode) -> SpotifyApiError {
        SpotifyApiError {
            status,
            body: String::new(),
        }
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
                    Err(refusal(StatusCode::PRECONDITION_FAILED))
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
            Err(refusal(StatusCode::PRECONDITION_FAILED))
        })
        .await
        .unwrap_err();
        let refusal = error
            .downcast_ref::<crate::spotify::api::SpotifyApiError>()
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
            async { Err(refusal(StatusCode::UNAUTHORIZED)) }
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 1);
        let refusal = error
            .downcast_ref::<crate::spotify::api::SpotifyApiError>()
            .unwrap();
        assert_eq!(refusal.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn only_an_unknown_persisted_query_moves_to_the_next_hash() {
        let hashes = vec![hash('a'), hash('b')];
        let mut calls = 0;
        let found = rotate(&hashes, 0, |hash| {
            calls += 1;
            let retired = hash.starts_with('a');
            async move {
                Ok(if retired {
                    json!({ "errors": [{ "message": "PersistedQueryNotFound" }] })
                } else {
                    json!({ "data": { "searchV2": {} } })
                })
            }
        })
        .await
        .unwrap();
        assert_eq!((found.0, calls), (1, 2));

        let mut calls = 0;
        let error = rotate(&hashes, 0, |_| {
            calls += 1;
            async { Ok(json!({ "errors": [{ "message": "Variable searchTerm is invalid" }] })) }
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 1, "a plain GraphQL error is no retired hash");
        assert!(!error.to_string().contains("retired"), "{error}");
        assert!(error.to_string().contains("searchTerm"), "{error}");
    }

    #[tokio::test]
    async fn a_stuck_search_holds_up_only_its_own_repeats() {
        use futures::FutureExt;
        let cache = Cache::default();
        let key = |term: &str| (term.to_string(), 0, 20);
        let (send, answer) = tokio::sync::oneshot::channel::<Value>();
        let mut stuck = Box::pin(cache.answer(key("a"), || async { Ok(answer.await?) }));
        assert!(stuck.as_mut().now_or_never().is_none());

        let other = cache.answer(key("b"), || async { Ok(json!("b")) });
        let other = other.now_or_never().expect("b does not wait for a");
        assert_eq!(other.unwrap(), "b");

        let unasked = || async { Err(anyhow::anyhow!("asked twice")) };
        let mut repeat = Box::pin(cache.answer(key("a"), unasked));
        assert!(repeat.as_mut().now_or_never().is_none());
        send.send(json!("a")).unwrap();
        assert_eq!(stuck.await.unwrap(), "a");
        assert_eq!(repeat.await.unwrap(), "a", "one answer serves both");
        assert_eq!(cache.answer(key("a"), unasked).await.unwrap(), "a");
    }

    #[tokio::test]
    async fn waiting_calls_share_a_failure_and_survive_a_cancelled_one() {
        use futures::FutureExt;
        let cache = Cache::default();
        let key = || ("a".to_string(), 0, 20);
        let (send, answer) = tokio::sync::oneshot::channel::<()>();
        let never = || std::future::pending::<anyhow::Result<Value>>();
        let mut cancelled = Box::pin(cache.answer(key(), never));
        assert!(cancelled.as_mut().now_or_never().is_none());
        let mut asking = Box::pin(cache.answer(key(), || async {
            answer.await?;
            Err(refusal(StatusCode::TOO_MANY_REQUESTS).into())
        }));
        let unasked = || async { Err(anyhow::anyhow!("asked twice")) };
        let mut waiting = Box::pin(cache.answer(key(), unasked));
        assert!(asking.as_mut().now_or_never().is_none());
        assert!(waiting.as_mut().now_or_never().is_none());

        drop(cancelled);
        assert!(asking.as_mut().now_or_never().is_none(), "it asks now");
        send.send(()).unwrap();
        for call in [asking.await, waiting.await] {
            let error = call.unwrap_err();
            let refusal = error.downcast_ref::<SpotifyApiError>();
            let status = refusal.map(|refusal| refusal.status);
            assert_eq!(status, Some(StatusCode::TOO_MANY_REQUESTS), "{error}");
        }
        let again = cache.answer(key(), || async { Ok(json!("a")) }).await;
        assert_eq!(again.unwrap(), "a", "a later search asks again");
    }

    #[tokio::test]
    async fn a_failed_search_is_asked_again_and_leaves_nothing_behind() {
        let cache = Cache::default();
        let key = |term: &str| (term.to_string(), 0, 20);
        let failed = || async { Err(anyhow::anyhow!("offline")) };
        assert!(cache.answer(key("a"), failed).await.is_err());
        let again = cache.answer(key("a"), || async { Ok(json!("a")) }).await;
        assert_eq!(again.unwrap(), "a");
        assert!(cache.answer(key("b"), failed).await.is_err());
        assert!(cache.answer(key("c"), failed).await.is_err());
        let slots = cache.0.lock().unwrap();
        assert!(!slots.contains_key(&key("b")), "a failed slot is dropped");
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

    #[tokio::test]
    async fn prop_rotate_advances_only_on_retired_hash_errors() {
        use crate::prop;
        use rand::Rng;

        #[derive(Clone, Copy)]
        enum Reply {
            Ok,
            Retired412,
            RetiredGraphQl,
            OtherGraphQl,
            OtherStatus(u16),
        }

        prop::check_async("search_rotate", 64, async |rng, case| {
            let count = rng.random_range(1..=6);
            let hashes: Vec<String> = (0..count).map(|i| format!("{i:064x}")).collect();
            let start = rng.random_range(0..count);
            let replies: Vec<Reply> = (0..count)
                .map(|_| match rng.random_range(0..5) {
                    0 => Reply::Ok,
                    1 => Reply::Retired412,
                    2 => Reply::RetiredGraphQl,
                    3 => Reply::OtherGraphQl,
                    _ => Reply::OtherStatus(*prop::pick(rng, &[400, 403, 429, 500, 503])),
                })
                .collect();

            let mut visited = Vec::new();
            let result = rotate(&hashes, start, |hash| {
                let idx = hashes.iter().position(|h| h == &hash).unwrap();
                visited.push(idx);
                let reply = replies[idx];
                async move {
                    match reply {
                        Reply::Ok => Ok(json!({ "data": { "searchV2": { "ok": idx } } })),
                        Reply::Retired412 => Err(refusal(StatusCode::PRECONDITION_FAILED)),
                        Reply::RetiredGraphQl => {
                            Ok(json!({ "errors": [{ "message": "PersistedQueryNotFound" }] }))
                        }
                        Reply::OtherGraphQl => {
                            Ok(json!({ "errors": [{ "message": "InternalError" }] }))
                        }
                        Reply::OtherStatus(code) => {
                            Err(refusal(StatusCode::from_u16(code).unwrap()))
                        }
                    }
                }
            })
            .await;

            // Find the first non-retired outcome in cyclic order from `start`.
            let first_stop =
                (0..count).find_map(|step| {
                    let idx = (start + step) % count;
                    (!matches!(replies[idx], Reply::Retired412 | Reply::RetiredGraphQl))
                        .then_some((step, idx, replies[idx]))
                });
            match first_stop {
                Some((step, idx, Reply::Ok)) => {
                    let (got_idx, value) = result.expect("should succeed on first Ok");
                    assert_eq!(got_idx, idx, "case {case}");
                    assert_eq!(value["ok"], idx, "case {case}");
                    assert_eq!(visited.len(), step + 1, "case {case}");
                }
                Some((step, _, Reply::OtherGraphQl)) => {
                    let err = result.unwrap_err();
                    assert_eq!(
                        err.downcast_ref::<SpotifyApiError>().map(|e| e.status),
                        Some(StatusCode::SERVICE_UNAVAILABLE),
                        "case {case}"
                    );
                    assert_eq!(visited.len(), step + 1, "case {case}");
                }
                Some((step, _, Reply::OtherStatus(code))) => {
                    let err = result.unwrap_err();
                    assert_eq!(
                        err.downcast_ref::<SpotifyApiError>()
                            .map(|e| e.status.as_u16()),
                        Some(code),
                        "case {case}"
                    );
                    assert_eq!(visited.len(), step + 1, "case {case}");
                }
                None => {
                    let err = result.unwrap_err();
                    assert!(err.to_string().contains("retired"), "case {case}: {err}");
                    assert_eq!(visited.len(), count, "case {case}");
                }
                _ => unreachable!(),
            }
        })
        .await;
    }
}
