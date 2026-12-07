// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Catalogue reads: tracks, albums, artists, shows and recommendations.

use super::api::{PageUrl, Paging, Query, api_error, upstream_error};
use super::json::{self, uri};
use super::metadata::{get_many, get_one, hydrate};
use super::session::SpotifySession;
use librespot_metadata::{Album, Artist, Episode, Show, Track};
use reqwest::StatusCode;
use serde_json::{Value, json};

const RECOMMENDATION_COUNT: usize = 50;

fn uris(kind: &str, ids: &str) -> Vec<String> {
    ids.split(',')
        .filter(|id| !id.is_empty())
        .map(|id| uri(kind, id))
        .collect()
}

pub async fn track(session: &SpotifySession, id: &str) -> anyhow::Result<Value> {
    let track = get_one::<Track>(session, &uri("track", id)).await?;
    Ok(json::track_full(&track))
}

pub async fn tracks_by_ids(session: &SpotifySession, ids: &str) -> anyhow::Result<Value> {
    let tracks = hydrate(session, &uris("track", ids), json::track_full).await?;
    Ok(json!({ "tracks": tracks }))
}

pub async fn album(session: &SpotifySession, id: &str, url: &PageUrl) -> anyhow::Result<Value> {
    let album = get_one::<Album>(session, &uri("album", id)).await?;
    let uris: Vec<String> = album.tracks().map(|track| track.to_uri()).collect();
    let tracks = hydrate(session, &uris, json::track_simplified).await?;
    let total = tracks.len();
    let tracks_url = url.for_path(&format!("/albums/{id}/tracks"));
    Ok(json::album_full(
        &album,
        json::page(tracks, 0, total.max(1), total, &tracks_url),
    ))
}

pub async fn album_tracks(
    session: &SpotifySession,
    id: &str,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let album = get_one::<Album>(session, &uri("album", id)).await?;
    let uris: Vec<String> = album.tracks().map(|track| track.to_uri()).collect();
    let items = hydrate(session, paging.window(&uris), json::track_simplified).await?;
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        uris.len(),
        url,
    ))
}

pub async fn artist(session: &SpotifySession, id: &str) -> anyhow::Result<Value> {
    let artist = get_one::<Artist>(session, &uri("artist", id)).await?;
    Ok(json::artist_full(&artist))
}

pub async fn artists_by_ids(session: &SpotifySession, ids: &str) -> anyhow::Result<Value> {
    let artists = hydrate(session, &uris("artist", ids), json::artist_full).await?;
    Ok(json!({ "artists": artists }))
}

pub async fn artist_top_tracks(
    session: &SpotifySession,
    id: &str,
    market: Option<&str>,
) -> anyhow::Result<Value> {
    let artist = get_one::<Artist>(session, &uri("artist", id)).await?;
    let country = market
        .map(str::to_string)
        .unwrap_or_else(|| session.country());
    let uris: Vec<String> = artist
        .top_tracks
        .for_country(&country)
        .iter()
        .map(|track| track.to_uri())
        .collect();
    Ok(json!({ "tracks": hydrate(session, &uris, json::track_full).await? }))
}

pub async fn related_artists(session: &SpotifySession, id: &str) -> anyhow::Result<Value> {
    let artist = get_one::<Artist>(session, &uri("artist", id)).await?;
    let uris: Vec<String> = artist.related.iter().map(|a| a.id.to_uri()).collect();
    Ok(json!({ "artists": hydrate(session, &uris, json::artist_full).await? }))
}

/// Albums, then singles, then compilations, then appearances, each in its
/// current release.
pub async fn artist_albums(
    session: &SpotifySession,
    id: &str,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let artist = get_one::<Artist>(session, &uri("artist", id)).await?;
    let groups = [
        ("album", &artist.albums),
        ("single", &artist.singles),
        ("compilation", &artist.compilations),
        ("appears_on", &artist.appears_on_albums),
    ];
    let entries: Vec<(&str, String)> = groups
        .iter()
        .flat_map(|(group, albums)| {
            albums
                .iter()
                .filter_map(|variants| variants.first())
                .map(move |album| (*group, album.to_uri()))
        })
        .collect();
    let window = paging.window(&entries);
    let uris: Vec<String> = window.iter().map(|(_, uri)| uri.clone()).collect();
    let albums = get_many::<Album>(session, &uris).await?;
    let items = window
        .iter()
        .zip(albums)
        .filter_map(|((group, _), album)| {
            let mut value = json::album_simplified(album.as_deref()?);
            value["album_group"] = json!(group);
            Some(value)
        })
        .collect();
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        entries.len(),
        url,
    ))
}

/// The show with its first page of episodes, as the Web API embeds it.
pub async fn show(session: &SpotifySession, id: &str, url: &PageUrl) -> anyhow::Result<Value> {
    let show = get_one::<Show>(session, &uri("show", id)).await?;
    let paging = Paging {
        offset: 0,
        limit: 50,
    };
    let episodes_url = url.for_path(&format!("/shows/{id}/episodes"));
    let episodes = episode_page(session, &show, paging, &episodes_url).await?;
    Ok(json::show_full(&show, episodes))
}

pub async fn episode(session: &SpotifySession, id: &str) -> anyhow::Result<Value> {
    Ok(json::episode_full(
        get_one::<Episode>(session, &uri("episode", id))
            .await?
            .as_ref(),
    ))
}

pub async fn show_episodes(
    session: &SpotifySession,
    id: &str,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let show = get_one::<Show>(session, &uri("show", id)).await?;
    episode_page(session, &show, paging, url).await
}

async fn episode_page(
    session: &SpotifySession,
    show: &Show,
    paging: Paging,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let uris: Vec<String> = show
        .episodes
        .iter()
        .map(|episode| episode.to_uri())
        .collect();
    let items = hydrate(session, paging.window(&uris), json::episode_simplified).await?;
    Ok(json::page(
        items,
        paging.offset,
        paging.limit,
        uris.len(),
        url,
    ))
}

/// The station seed: the first seed track, or else the first seed artist.
fn recommendation_seed(query: Query) -> Option<String> {
    let first_seed = |key: &str| {
        query
            .get(key)
            .and_then(|ids| ids.split(',').find(|id| !id.is_empty()).map(str::to_string))
    };
    match (first_seed("seed_tracks"), first_seed("seed_artists")) {
        (Some(track), _) => Some(uri("track", &track)),
        (None, Some(artist)) => Some(uri("artist", &artist)),
        (None, None) => None,
    }
}

/// The track uris of a radio station answer, in order.
fn station_track_uris(station: &Value) -> Vec<String> {
    station["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|track| track["uri"].as_str())
        .filter(|uri| uri.starts_with("spotify:track:"))
        .map(str::to_string)
        .collect()
}

/// A radio station from the first seed track, or else the first seed artist.
pub async fn recommendations(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let seed =
        recommendation_seed(query).ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "No seed"))?;
    let station = session
        .api()
        .station(&seed, RECOMMENDATION_COUNT)
        .await
        .map_err(upstream_error)?;
    let uris = station_track_uris(&station);
    Ok(json!({ "tracks": hydrate(session, &uris, json::track_simplified).await? }))
}

#[cfg(test)]
mod tests {
    use super::super::api::pairs;
    use super::*;

    #[test]
    fn the_first_seed_track_wins_over_the_seed_artists() {
        let query = pairs(&[("seed_artists", "a1"), ("seed_tracks", ",t1,t2")]);
        let seed = recommendation_seed(Query::new(&query));
        assert_eq!(seed.as_deref(), Some("spotify:track:t1"));
    }

    #[test]
    fn a_seed_artist_is_used_without_a_seed_track() {
        let query = pairs(&[("seed_artists", "a1,a2"), ("seed_tracks", "")]);
        let seed = recommendation_seed(Query::new(&query));
        assert_eq!(seed.as_deref(), Some("spotify:artist:a1"));
        let query = pairs(&[("limit", "20")]);
        assert_eq!(recommendation_seed(Query::new(&query)), None);
    }

    #[test]
    fn a_station_answer_keeps_only_its_track_uris_in_order() {
        let station = json!({ "tracks": [
          { "uri": "spotify:track:b" },
          { "uri": "spotify:episode:e" },
          { "name": "no uri" },
          { "uri": "spotify:track:a" },
        ]});
        assert_eq!(
            station_track_uris(&station),
            vec!["spotify:track:b".to_string(), "spotify:track:a".to_string()]
        );
        assert!(station_track_uris(&json!({})).is_empty());
    }
}
