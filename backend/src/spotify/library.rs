// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! The user's library from collection v2: liked songs, saved albums and shows,
//! followed artists.

use super::api::{PageUrl, Paging, Query, SpotifyApiError, api_error};
use super::collection::{CollectionItem, PageResponse};
use super::json::{self, Uri};
use super::metadata::{get_many, hydrate};
use super::playlists;
use super::session::SpotifySession;
use chrono::{DateTime, Utc};
use librespot_metadata::{Album, Artist, Show, Track};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const CACHE_TTL: Duration = Duration::from_secs(30);
const PAGE_SIZE: i32 = 300;
/// A runaway pagination token must not loop forever.
const MAX_PAGES: usize = 200;

/// The collection set that holds a uri, or `None` for a playlist or unknown kind.
fn set_for(uri: &str) -> Option<&'static str> {
    match Uri::parse(uri)?.kind {
        "track" | "album" => Some("collection"),
        "artist" => Some("artist"),
        "show" => Some("show"),
        "episode" => Some("listenlater"),
        _ => None,
    }
}

/// Whether a uri names a playlist. The user's playlist list holds those, not
/// a collection set.
fn is_playlist(uri: &str) -> bool {
    matches!(
        Uri::parse(uri),
        Some(Uri {
            kind: "playlist",
            ..
        })
    )
}

#[derive(Clone)]
struct Entry {
    uri: String,
    added_at: i64,
}

struct CachedSet {
    entries: Vec<Entry>,
    fetched: Instant,
}

type Slot = Mutex<Option<CachedSet>>;

/// The collection sets read in this session. Each set has its own lock, so a
/// long read of the liked songs does not hold up the other sets.
#[derive(Default)]
pub struct Cache {
    collection: Slot,
    artist: Slot,
    show: Slot,
    listenlater: Slot,
}

impl Cache {
    fn slot(&self, set: &str) -> Option<&Slot> {
        match set {
            "collection" => Some(&self.collection),
            "artist" => Some(&self.artist),
            "show" => Some(&self.show),
            "listenlater" => Some(&self.listenlater),
            _ => None,
        }
    }
}

/// Reads a set page by page. The flag says whether the last page was reached;
/// a set still going after [`MAX_PAGES`] is cut off there.
async fn read_pages<F, Fut>(mut page: F) -> anyhow::Result<(Vec<Entry>, bool)>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<PageResponse, SpotifyApiError>>,
{
    let mut entries = Vec::new();
    let mut token = String::new();
    for _ in 0..MAX_PAGES {
        let page = page(token).await?;
        entries.extend(
            page.items
                .iter()
                .filter(|item| !item.is_removed)
                .map(|item| Entry {
                    uri: item.uri.clone(),
                    added_at: i64::from(item.added_at),
                }),
        );
        if page.next_page_token.is_empty() {
            return Ok((entries, true));
        }
        token = page.next_page_token;
    }
    Ok((entries, false))
}

/// The set's items, newest first. A set cut off at [`MAX_PAGES`] is not
/// cached, so it never stands in for the whole set.
async fn entries(session: &SpotifySession, set: &'static str) -> anyhow::Result<Vec<Entry>> {
    let slot = session.caches().library.slot(set);
    let mut cache = match slot {
        Some(slot) => Some(slot.lock().await),
        None => None,
    };
    if let Some(cached) = cache.as_deref().and_then(Option::as_ref) {
        if cached.fetched.elapsed() < CACHE_TTL {
            return Ok(cached.entries.clone());
        }
    }
    let api = &session.api();
    let (mut entries, complete) =
        read_pages(|token| async move { api.collection_page(set, &token, PAGE_SIZE).await })
            .await?;
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.added_at));
    if let Some(cache) = cache.as_deref_mut() {
        *cache = complete.then(|| CachedSet {
            entries: entries.clone(),
            fetched: Instant::now(),
        });
    }
    if !complete {
        log::warn!("the {set} set is longer than {MAX_PAGES} pages; it is not cached");
    }
    Ok(entries)
}

async fn apply_to_cache(
    session: &SpotifySession,
    set: &'static str,
    uris: &[String],
    removed: bool,
    now: i64,
) {
    let Some(slot) = session.caches().library.slot(set) else {
        return;
    };
    let mut cache = slot.lock().await;
    let Some(cached) = cache.as_mut() else {
        return;
    };
    cached.entries.retain(|entry| !uris.contains(&entry.uri));
    if !removed {
        // A uri named twice in one write is saved once.
        let mut added: Vec<&String> = Vec::new();
        for uri in uris {
            if !added.contains(&uri) {
                added.push(uri);
            }
        }
        cached.entries.splice(
            0..0,
            added.into_iter().map(|uri| Entry {
                uri: uri.clone(),
                added_at: now,
            }),
        );
    }
}

fn with_prefix(entries: Vec<Entry>, prefix: &str) -> Vec<Entry> {
    entries
        .into_iter()
        .filter(|entry| entry.uri.starts_with(prefix))
        .collect()
}

fn added_at(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .to_rfc3339()
}

pub async fn saved_tracks(
    session: &SpotifySession,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let tracks = with_prefix(entries(session, "collection").await?, "spotify:track:");
    let window = paging.window(&tracks);
    let uris: Vec<String> = window.iter().map(|entry| entry.uri.clone()).collect();
    let items = window
    .iter()
    .zip(get_many::<Track>(session, &uris).await?)
    .filter_map(|(entry, track)| {
      Some(json!({ "added_at": added_at(entry.added_at), "track": json::track_full(track.as_deref()?) }))
    })
    .collect();
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        tracks.len(),
        url,
    ))
}

pub async fn saved_albums(
    session: &SpotifySession,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let albums = with_prefix(entries(session, "collection").await?, "spotify:album:");
    let window = paging.window(&albums);
    let uris: Vec<String> = window.iter().map(|entry| entry.uri.clone()).collect();
    let metadata = get_many::<Album>(session, &uris).await?;
    let track_uris: Vec<String> = metadata
        .iter()
        .flatten()
        .flat_map(|album| album.tracks().map(|track| track.to_uri()))
        .collect();
    let tracks: HashMap<String, Value> = track_uris
        .iter()
        .cloned()
        .zip(get_many::<Track>(session, &track_uris).await?)
        .filter_map(|(uri, track)| Some((uri, json::track_simplified(track.as_deref()?))))
        .collect();
    let items = window
    .iter()
    .zip(metadata)
    .filter_map(|(entry, album)| {
      let album = album?;
      let album_tracks: Vec<Value> = album
        .tracks()
        .filter_map(|track| tracks.get(&track.to_uri()).cloned())
        .collect();
      let total = album_tracks.len();
      let tracks_url = url.for_path(&format!("/albums/{}/tracks", album.id.to_id()));
      let page = json::page(album_tracks, 0, total.max(1), total, &tracks_url);
      Some(json!({ "added_at": added_at(entry.added_at), "album": json::album_full(&album, page) }))
    })
    .collect();
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        albums.len(),
        url,
    ))
}

pub async fn saved_shows(
    session: &SpotifySession,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let shows = entries(session, "show").await?;
    let window = paging.window(&shows);
    let uris: Vec<String> = window.iter().map(|entry| entry.uri.clone()).collect();
    let items = window
    .iter()
    .zip(get_many::<Show>(session, &uris).await?)
    .filter_map(|(entry, show)| {
      Some(json!({ "added_at": added_at(entry.added_at), "show": json::show_simplified(show.as_deref()?) }))
    })
    .collect();
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        shows.len(),
        url,
    ))
}

pub async fn saved_episodes(
    session: &SpotifySession,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let episodes = with_prefix(entries(session, "listenlater").await?, "spotify:episode:");
    let window = paging.window(&episodes);
    let uris: Vec<String> = window.iter().map(|entry| entry.uri.clone()).collect();
    let items = window.iter().zip(get_many::<librespot_metadata::Episode>(session, &uris).await?)
    .filter_map(|(entry, episode)| Some(json!({"added_at":added_at(entry.added_at),"episode":json::episode_full(episode.as_deref()?)}))).collect();
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        episodes.len(),
        url,
    ))
}

/// Cursor paging: `after` names the last artist id of the previous page.
pub async fn followed_artists(
    session: &SpotifySession,
    query: Query<'_>,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let artists = entries(session, "artist").await?;
    let limit = query.paging(20).limit;
    let start = cursor_start(&artists, query.get("after")).unwrap_or(artists.len());
    let window: Vec<String> = artists
        .iter()
        .skip(start)
        .take(limit)
        .map(|entry| entry.uri.clone())
        .collect();
    let items = hydrate::<Artist>(session, &window, json::artist_full).await?;
    let more = start + window.len() < artists.len();
    let after = window
        .last()
        .and_then(|uri| Uri::parse(uri))
        .map(|uri| uri.id);
    let next = after.filter(|_| more).map(|after| url.with("after", after));
    Ok(json!({
      "artists": {
        "href": "",
        "items": items,
        "limit": limit,
        "total": artists.len(),
        "next": next,
        "cursors": { "after": after },
      }
    }))
}

/// Where the page after the `after` artist starts; `None` when that artist
/// is no longer followed.
fn cursor_start(artists: &[Entry], after: Option<&str>) -> Option<usize> {
    let Some(after) = after else {
        return Some(0);
    };
    let uri = json::uri("artist", after);
    artists
        .iter()
        .position(|entry| entry.uri == uri)
        .map(|index| index + 1)
}

fn uris_from(query: Query, body: Option<&Value>) -> Vec<String> {
    let from_body = body.and_then(|body| body["uris"].as_array()).map(|uris| {
        uris.iter()
            .filter_map(|uri| uri.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    });
    from_body.unwrap_or_else(|| {
        query
            .get("uris")
            .unwrap_or_default()
            .split(',')
            .filter(|uri| !uri.is_empty())
            .map(str::to_string)
            .collect()
    })
}

pub async fn contains(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let uris = uris_from(query, None);
    let mut found = vec![false; uris.len()];
    let mut by_set: HashMap<&'static str, Vec<usize>> = HashMap::new();
    let mut playlist_indexes = Vec::new();
    for (index, uri) in uris.iter().enumerate() {
        match set_for(uri) {
            Some(set) => by_set.entry(set).or_default().push(index),
            None if is_playlist(uri) => playlist_indexes.push(index),
            None => {}
        }
    }
    for (set, indexes) in by_set {
        let set_uris: Vec<&str> = indexes.iter().map(|&index| uris[index].as_str()).collect();
        let answers = session.api().collection_contains(set, &set_uris).await?;
        for (index, answer) in indexes.into_iter().zip(answers) {
            found[index] = answer;
        }
    }
    if !playlist_indexes.is_empty() {
        let listed = playlists::listed_uris(session).await?;
        for index in playlist_indexes {
            found[index] = listed.contains(&uris[index]);
        }
    }
    Ok(json!(found))
}

/// `PUT me/library` (save) and `DELETE me/library` (remove).
pub async fn write(
    session: &SpotifySession,
    query: Query<'_>,
    body: Option<&Value>,
    removed: bool,
) -> anyhow::Result<Value> {
    let uris = uris_from(query, body);
    if uris.is_empty() {
        return Err(api_error(StatusCode::BAD_REQUEST, "No uris"));
    }
    let now = Utc::now().timestamp();
    let mut by_set: HashMap<&'static str, Vec<String>> = HashMap::new();
    let mut playlist_uris = Vec::new();
    for uri in uris {
        match set_for(&uri) {
            Some(set) => by_set.entry(set).or_default().push(uri),
            None if is_playlist(&uri) => playlist_uris.push(uri),
            None => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    format!("Unsupported uri {uri}"),
                ));
            }
        }
    }
    for (set, set_uris) in by_set {
        let items = set_uris
            .iter()
            .map(|uri| CollectionItem {
                uri: uri.clone(),
                added_at: if removed { 0 } else { now as i32 },
                is_removed: removed,
            })
            .collect();
        session.api().write_collection(set, items).await?;
        apply_to_cache(session, set, &set_uris, removed, now).await;
    }
    for uri in playlist_uris {
        if removed {
            playlists::unlist(session, &uri).await?;
        } else {
            playlists::list(session, &uri).await?;
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::super::api::pairs;
    use super::*;

    #[test]
    fn each_uri_kind_maps_to_its_collection_set() {
        assert_eq!(set_for("spotify:track:x"), Some("collection"));
        assert_eq!(set_for("spotify:album:x"), Some("collection"));
        assert_eq!(set_for("spotify:artist:x"), Some("artist"));
        assert_eq!(set_for("spotify:show:x"), Some("show"));
        assert_eq!(set_for("spotify:episode:x"), Some("listenlater"));
        assert_eq!(set_for("spotify:playlist:x"), None);
    }

    #[test]
    fn a_uri_without_a_kind_or_an_id_belongs_to_no_set() {
        for refused in [
            "spotify:track:",
            "spotify:artist:",
            "spotify::x",
            "track:x",
            "",
        ] {
            assert_eq!(set_for(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_playlist_uri_needs_an_id_too() {
        assert!(is_playlist("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"));
        for refused in [
            "spotify:playlist:",
            "spotify:playlist",
            "spotify:playlists:x",
            "spotify:track:x",
            "playlist:x",
            "",
        ] {
            assert!(!is_playlist(refused), "{refused:?}");
        }
    }

    #[test]
    fn uris_come_from_the_body_before_the_query() {
        let query = pairs(&[("uris", "spotify:track:a,spotify:track:b")]);
        assert_eq!(uris_from(Query::new(&query), None).len(), 2);
        let body = json!({ "uris": ["spotify:album:c"] });
        assert_eq!(
            uris_from(Query::new(&query), Some(&body)),
            vec!["spotify:album:c"]
        );
    }

    fn page(uris: &[&str], next: &str) -> PageResponse {
        PageResponse {
            items: uris
                .iter()
                .map(|uri| CollectionItem {
                    uri: uri.to_string(),
                    ..Default::default()
                })
                .collect(),
            next_page_token: next.into(),
        }
    }

    #[tokio::test]
    async fn a_set_cut_off_at_the_page_limit_is_not_complete() {
        let (entries, complete) = read_pages(|_| async { Ok(page(&["spotify:track:a"], "more")) })
            .await
            .unwrap();
        assert!(!complete);
        assert_eq!(entries.len(), MAX_PAGES);

        let (entries, complete) = read_pages(|token| async move {
            Ok(if token.is_empty() {
                page(&["spotify:track:a"], "next")
            } else {
                page(&["spotify:track:b"], "")
            })
        })
        .await
        .unwrap();
        assert!(complete);
        assert_eq!(entries.len(), 2);
    }

    #[tokio::test]
    async fn a_long_read_of_one_set_does_not_hold_up_another() {
        let session = SpotifySession::unconnected();
        let _reading = session
            .caches()
            .library
            .slot("collection")
            .unwrap()
            .lock()
            .await;
        let other =
            tokio::time::timeout(Duration::from_secs(10), entries(&session, "artist")).await;
        assert!(other.is_ok(), "the artist read waited on the liked songs");
    }

    #[tokio::test]
    async fn a_uri_saved_twice_in_one_write_is_cached_once() {
        let session = SpotifySession::unconnected();
        *session
            .caches()
            .library
            .slot("collection")
            .unwrap()
            .lock()
            .await = Some(CachedSet {
            entries: Vec::new(),
            fetched: Instant::now(),
        });
        let twice = ["spotify:track:a".to_string(), "spotify:track:a".to_string()];
        apply_to_cache(&session, "collection", &twice, false, 7).await;
        let cache = session
            .caches()
            .library
            .slot("collection")
            .unwrap()
            .lock()
            .await;
        let uris: Vec<&str> = cache
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry.uri.as_str())
            .collect();
        assert_eq!(uris, ["spotify:track:a"]);
    }

    #[test]
    fn a_vanished_cursor_ends_the_followed_artists() {
        let artists: Vec<Entry> = ["a", "b"]
            .map(|id| Entry {
                uri: json::uri("artist", id),
                added_at: 0,
            })
            .into();
        assert_eq!(cursor_start(&artists, None), Some(0));
        assert_eq!(cursor_start(&artists, Some("a")), Some(1));
        assert_eq!(cursor_start(&artists, Some("gone")), None);
    }

    #[test]
    fn prop_library_uri_classification_and_cursor_start_invariants() {
        use crate::prop;
        use rand::Rng;

        prop::check("library_uris_and_cursor", |rng, case| {
            let kind = *prop::pick(
                rng,
                &[
                    "", "track", "album", "artist", "show", "episode", "playlist", "user",
                ],
            );
            let id = if rng.random_bool(0.3) {
                String::new()
            } else {
                prop::spotify_id(rng, 10)
            };
            let uri = format!("spotify:{kind}:{id}");
            let set = set_for(&uri);
            let pl = is_playlist(&uri);
            // Mutually exclusive, and never accepts an invalid URI (empty kind or id).
            assert!(!(set.is_some() && pl), "case {case}: {uri:?}");
            if Uri::parse(&uri).is_none() {
                assert!(set.is_none() && !pl, "case {case}: accepted {uri:?}");
            }

            let count = rng.random_range(0..=15);
            let mut ids: Vec<String> = (0..count).map(|i| format!("art{i}")).collect();
            let artists: Vec<Entry> = ids
                .iter()
                .map(|id| Entry {
                    uri: json::uri("artist", id),
                    added_at: 0,
                })
                .collect();
            assert_eq!(cursor_start(&artists, None), Some(0), "case {case}");
            if !ids.is_empty() {
                let idx = rng.random_range(0..ids.len());
                assert_eq!(
                    cursor_start(&artists, Some(&ids[idx])),
                    Some(idx + 1),
                    "case {case}"
                );
            }
            let absent = format!("missing_{}", prop::spotify_id(rng, 6));
            ids.retain(|id| id == &absent);
            if ids.is_empty() {
                assert_eq!(
                    cursor_start(&artists, Some(&absent)),
                    None,
                    "case {case}: absent cursor must end paging"
                );
            }
        });
    }

    #[tokio::test]
    async fn prop_apply_to_cache_deduplicates_writes_and_removes_every_match() {
        use crate::prop;
        use rand::Rng;

        const URIS: &[&str] = &[
            "spotify:track:1",
            "spotify:track:2",
            "spotify:track:3",
            "spotify:track:4",
            "spotify:track:5",
        ];
        prop::check_async("library_apply_to_cache", 64, async |rng, case| {
            let session = SpotifySession::unconnected();
            let init_len = rng.random_range(0..=URIS.len());
            let mut initial = Vec::new();
            for &u in &URIS[..init_len] {
                initial.push(Entry {
                    uri: u.to_string(),
                    added_at: 1,
                });
            }
            *session
                .caches()
                .library
                .slot("collection")
                .unwrap()
                .lock()
                .await = Some(CachedSet {
                entries: initial,
                fetched: Instant::now(),
            });
            let batch_len = rng.random_range(1..=10);
            let batch: Vec<String> = (0..batch_len)
                .map(|_| (*prop::pick(rng, URIS)).to_string())
                .collect();
            let removed = rng.random_bool(0.5);
            apply_to_cache(&session, "collection", &batch, removed, 42).await;

            let cache = session
                .caches()
                .library
                .slot("collection")
                .unwrap()
                .lock()
                .await;
            let entries = &cache.as_ref().unwrap().entries;
            let mut seen = std::collections::HashSet::new();
            for entry in entries {
                assert!(
                    seen.insert(entry.uri.as_str()),
                    "case {case}: duplicate {} in cache",
                    entry.uri
                );
            }
            for uri in &batch {
                assert_eq!(
                    seen.contains(uri.as_str()),
                    !removed,
                    "case {case}: uri={uri} removed={removed}"
                );
            }
        })
        .await;
    }
}
