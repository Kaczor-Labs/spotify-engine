// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Catalogue metadata from extended-metadata, many items per request, cached.

use super::api::{api_error, upstream_error};
use super::json::{self, Uri};
use super::session::SpotifySession;
use librespot_core::SpotifyUri;
use librespot_metadata::{Album, Artist, Episode, Metadata, Show, Track};
use librespot_protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery};
use librespot_protocol::extension_kind::ExtensionKind;
use protobuf::{EnumOrUnknown, Message};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Spotify answers larger batches, but a failed one then costs more.
const BATCH_SIZE: usize = 100;
const CACHE_CAPACITY: usize = 4000;

type Items<T> = Mutex<HashMap<String, Arc<T>>>;

/// Metadata already fetched in this session, by uri.
#[derive(Default)]
pub struct Cache {
    tracks: Items<Track>,
    albums: Items<Album>,
    artists: Items<Artist>,
    episodes: Items<Episode>,
    shows: Items<Show>,
}

pub trait Kind: Metadata + Send + Sync {
    const EXTENSION: ExtensionKind;
    fn cached(cache: &Cache) -> &Items<Self>;
}

macro_rules! kind {
    ($type:ty, $extension:ident, $field:ident) => {
        impl Kind for $type {
            const EXTENSION: ExtensionKind = ExtensionKind::$extension;
            fn cached(cache: &Cache) -> &Items<Self> {
                &cache.$field
            }
        }
    };
}

kind!(Track, TRACK_V4, tracks);
kind!(Album, ALBUM_V4, albums);
kind!(Artist, ARTIST_V4, artists);
kind!(Episode, EPISODE_V4, episodes);
kind!(Show, SHOW_V4, shows);

/// Metadata for each uri, in the order of `uris`. An item Spotify does not
/// know is `None`.
pub async fn get_many<T: Kind>(
    session: &SpotifySession,
    uris: &[String],
) -> anyhow::Result<Vec<Option<Arc<T>>>> {
    let cached = T::cached(&session.caches().metadata);
    let mut found: HashMap<String, Arc<T>> = HashMap::new();
    let mut missing = Vec::new();
    {
        let cache = cached.lock().unwrap_or_else(|e| e.into_inner());
        for uri in uris {
            match cache.get(uri) {
                Some(item) => {
                    found.insert(uri.clone(), item.clone());
                }
                None if !missing.contains(uri) => missing.push(uri.clone()),
                None => {}
            }
        }
    }

    for batch in missing.chunks(BATCH_SIZE) {
        let fetched = fetch_batch::<T>(session, batch).await?;
        let mut cache = cached.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() + fetched.len() > CACHE_CAPACITY {
            cache.clear();
        }
        for (uri, item) in fetched {
            cache.insert(uri.clone(), item.clone());
            found.insert(uri, item);
        }
    }

    Ok(uris.iter().map(|uri| found.get(uri).cloned()).collect())
}

pub async fn get_one<T: Kind>(session: &SpotifySession, uri: &str) -> anyhow::Result<Arc<T>> {
    get_many::<T>(session, &[uri.to_string()])
        .await?
        .pop()
        .flatten()
        .ok_or_else(|| api_error(reqwest::StatusCode::NOT_FOUND, "Not found"))
}

/// The Web API objects of the items Spotify knows among `uris`, in order.
pub async fn hydrate<T: Kind>(
    session: &SpotifySession,
    uris: &[String],
    to_json: fn(&T) -> Value,
) -> anyhow::Result<Vec<Value>> {
    Ok(get_many::<T>(session, uris)
        .await?
        .into_iter()
        .flatten()
        .map(|item| to_json(&item))
        .collect())
}

/// A uri that a player can play: a track or an episode.
pub fn is_playable(uri: &str) -> bool {
    Uri::parse(uri).is_some_and(|uri| matches!(uri.kind, "track" | "episode"))
}

/// Full track and episode objects by uri, one batched lookup per kind. Other
/// uris and items Spotify does not know are left out.
pub async fn playables(
    session: &SpotifySession,
    uris: &[String],
) -> anyhow::Result<HashMap<String, Value>> {
    let of_kind = |kind: &str| -> Vec<String> {
        uris.iter()
            .filter(|uri| Uri::parse(uri).is_some_and(|uri| uri.kind == kind))
            .cloned()
            .collect()
    };
    let (tracks, episodes) = (of_kind("track"), of_kind("episode"));
    let mut found = HashMap::new();
    for (uri, track) in tracks
        .iter()
        .zip(get_many::<Track>(session, &tracks).await?)
    {
        if let Some(track) = track {
            found.insert(uri.clone(), json::track_full(&track));
        }
    }
    for (uri, episode) in episodes
        .iter()
        .zip(get_many::<Episode>(session, &episodes).await?)
    {
        if let Some(episode) = episode {
            found.insert(uri.clone(), json::episode_full(&episode));
        }
    }
    Ok(found)
}

async fn fetch_batch<T: Kind>(
    session: &SpotifySession,
    uris: &[String],
) -> anyhow::Result<Vec<(String, Arc<T>)>> {
    let request = BatchedEntityRequest {
        entity_request: uris
            .iter()
            .map(|uri| EntityRequest {
                entity_uri: uri.clone(),
                query: vec![ExtensionQuery {
                    extension_kind: EnumOrUnknown::new(T::EXTENSION),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let response = session
        .api()
        .extended_metadata(request)
        .await
        .map_err(upstream_error)?;

    let mut items = Vec::new();
    for array in response.extended_metadata {
        for data in array.extension_data {
            let Some(any) = data.extension_data.as_ref() else {
                continue;
            };
            let Ok(uri) = SpotifyUri::from_uri(&data.entity_uri) else {
                continue;
            };
            let Ok(message) = T::Message::parse_from_bytes(&any.value) else {
                continue;
            };
            if let Ok(item) = T::parse(&message, &uri) {
                items.push((data.entity_uri.clone(), Arc::new(item)));
            }
        }
    }
    Ok(items)
}
