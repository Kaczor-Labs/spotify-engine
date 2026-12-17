// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! The user's library from collection v2: liked songs, saved albums and shows,
//! followed artists.

use super::api::{PageUrl, Paging, Query, api_error, upstream_error};
use super::collection::CollectionItem;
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

/// The collection sets read in this session, by set name.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<&'static str, CachedSet>>);

/// The set's items, newest first.
async fn entries(session: &SpotifySession, set: &'static str) -> anyhow::Result<Vec<Entry>> {
    let mut cache = session.caches().library.0.lock().await;
    if let Some(cached) = cache.get(set) {
        if cached.fetched.elapsed() < CACHE_TTL {
            return Ok(cached.entries.clone());
        }
    }
    let mut entries = Vec::new();
    let mut token = String::new();
    for _ in 0..MAX_PAGES {
        let page = session
            .api()
            .collection_page(set, &token, PAGE_SIZE)
            .await
            .map_err(upstream_error)?;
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
            break;
        }
        token = page.next_page_token;
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.added_at));
    cache.insert(
        set,
        CachedSet {
            entries: entries.clone(),
            fetched: Instant::now(),
        },
    );
    Ok(entries)
}

async fn apply_to_cache(
    session: &SpotifySession,
    set: &'static str,
    uris: &[String],
    removed: bool,
    now: i64,
) {
    let mut cache = session.caches().library.0.lock().await;
    let Some(cached) = cache.get_mut(set) else {
        return;
    };
    cached.entries.retain(|entry| !uris.contains(&entry.uri));
    if !removed {
        for uri in uris.iter().rev() {
            cached.entries.insert(
                0,
                Entry {
                    uri: uri.clone(),
                    added_at: now,
                },
            );
        }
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
        let answers = session
            .api()
            .collection_contains(set, &set_uris)
            .await
            .map_err(upstream_error)?;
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
        session
            .api()
            .write_collection(set, items)
            .await
            .map_err(upstream_error)?;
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
}
