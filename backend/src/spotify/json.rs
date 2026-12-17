// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Web API JSON shapes built from internal metadata, kept to what rspotify's
//! models require and what the app reads.

use super::api::PageUrl;
use librespot_core::SpotifyUri;
use librespot_metadata::album::AlbumType;
use librespot_metadata::artist::Artists;
use librespot_metadata::image::Images;
use librespot_metadata::{Album, Artist, Episode, Show, Track};
use serde_json::{Map, Value, json};

/// A `spotify:<kind>:<id>` uri; the id is everything after the kind. Neither
/// part is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uri<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

impl<'a> Uri<'a> {
    pub fn parse(uri: &'a str) -> Option<Self> {
        let (kind, id) = uri.strip_prefix("spotify:")?.split_once(':')?;
        (!kind.is_empty() && !id.is_empty()).then_some(Self { kind, id })
    }
}

impl std::fmt::Display for Uri<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "spotify:{}:{}", self.kind, self.id)
    }
}

pub fn uri(kind: &str, id: &str) -> String {
    Uri { kind, id }.to_string()
}

/// The Spotify CDN address of an image file.
pub fn image_url(file_id: &[u8]) -> String {
    format!("https://i.scdn.co/image/{}", hex::encode(file_id))
}

/// The edge length in pixels a named cover size stands for.
pub fn cover_size(name: &str) -> Option<u32> {
    match name {
        "xlarge" => Some(1280),
        "large" => Some(640),
        "default" => Some(300),
        "small" => Some(64),
        _ => None,
    }
}

/// Largest first, as the Web API lists them.
pub fn images(images: &Images) -> Value {
    let mut sorted: Vec<_> = images.iter().collect();
    sorted.sort_by_key(|image| std::cmp::Reverse(image.width));
    Value::Array(
        sorted
            .into_iter()
            .map(|image| {
                json!({
                  "url": image_url(&image.id.0),
                  "width": (image.width > 0).then_some(image.width),
                  "height": (image.height > 0).then_some(image.height),
                })
            })
            .collect(),
    )
}

/// The `id`, `uri`, `type`, `href` and `external_urls` every object carries.
fn identity(kind: &str, id: &str) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("id".into(), json!(id));
    object.insert("uri".into(), json!(uri(kind, id)));
    object.insert("type".into(), json!(kind));
    object.insert(
        "href".into(),
        json!(format!("https://api.spotify.com/v1/{kind}s/{id}")),
    );
    object.insert(
        "external_urls".into(),
        json!({ "spotify": format!("https://open.spotify.com/{kind}/{id}") }),
    );
    object
}

fn item_identity(uri: &SpotifyUri) -> Map<String, Value> {
    identity(uri.item_type(), &uri.to_id())
}

fn with(mut object: Map<String, Value>, fields: Value) -> Value {
    if let Value::Object(fields) = fields {
        object.extend(fields);
    }
    Value::Object(object)
}

pub fn artist_ref(uri: &SpotifyUri, name: &str) -> Value {
    with(item_identity(uri), json!({ "name": name }))
}

pub fn artist_refs(artists: &Artists) -> Value {
    Value::Array(
        artists
            .iter()
            .map(|artist| artist_ref(&artist.id, &artist.name))
            .collect(),
    )
}

pub fn album_type(album_type: AlbumType) -> &'static str {
    match album_type {
        AlbumType::SINGLE | AlbumType::EP => "single",
        AlbumType::COMPILATION => "compilation",
        _ => "album",
    }
}

/// Only the year is reliable: a missing month or day reads as January or the 1st.
fn release_year(date: &librespot_core::date::Date) -> String {
    format!("{:04}", date.year().max(0))
}

pub fn album_simplified(album: &Album) -> Value {
    with(
        item_identity(&album.id),
        json!({
          "name": album.name,
          "album_type": album_type(album.album_type),
          "artists": artist_refs(&album.artists),
          "images": images(&album.covers),
          "release_date": release_year(&album.date),
          "release_date_precision": "year",
          "total_tracks": album.tracks().count(),
        }),
    )
}

pub fn track_simplified(track: &Track) -> Value {
    with(
        item_identity(&track.id),
        json!({
          "name": track.name,
          "artists": artist_refs(&track.artists),
          "disc_number": track.disc_number,
          "track_number": track.number,
          "duration_ms": i64::from(track.duration.max(0)),
          "explicit": track.is_explicit,
          "is_local": false,
        }),
    )
}

pub fn track_full(track: &Track) -> Value {
    let isrc = track
        .external_ids
        .iter()
        .find(|external| external.external_type == "isrc")
        .map(|external| external.id.clone());
    let mut value = track_simplified(track);
    if let Value::Object(object) = &mut value {
        object.insert("album".into(), album_simplified(&track.album));
        object.insert("popularity".into(), json!(track.popularity.max(0)));
        object.insert(
            "external_ids".into(),
            isrc.map_or_else(|| json!({}), |isrc| json!({ "isrc": isrc })),
        );
    }
    value
}

pub fn artist_full(artist: &Artist) -> Value {
    let portraits = if artist.portraits.is_empty() {
        &artist.portrait_group
    } else {
        &artist.portraits
    };
    with(
        item_identity(&artist.id),
        json!({
          "name": artist.name,
          "images": images(portraits),
          "genres": [],
          "popularity": artist.popularity.max(0),
          "followers": { "href": null, "total": 0 },
        }),
    )
}

pub fn album_full(album: &Album, tracks: Value) -> Value {
    let mut value = album_simplified(album);
    if let Value::Object(object) = &mut value {
        object.insert("tracks".into(), tracks);
        object.insert("genres".into(), json!([]));
        object.insert("copyrights".into(), json!([]));
        object.insert("label".into(), json!(album.label));
        object.insert("popularity".into(), json!(album.popularity.max(0)));
    }
    value
}

pub fn episode_simplified(episode: &Episode) -> Value {
    let published = &episode.publish_time;
    with(
        item_identity(&episode.id),
        json!({
          "name": episode.name,
          "description": episode.description,
          "duration_ms": i64::from(episode.duration.max(0)),
          "explicit": episode.is_explicit,
          "images": images(&episode.covers),
          "is_externally_hosted": false,
          "is_playable": true,
          "language": episode.language,
          "languages": [episode.language],
          "release_date": format!(
            "{:04}-{:02}-{:02}",
            published.year().max(0),
            published.month() as u8,
            published.day()
          ),
          "release_date_precision": "day",
        }),
    )
}

/// The episode metadata names its show but carries no show id or images.
pub fn episode_full(episode: &Episode) -> Value {
    let mut value = episode_simplified(episode);
    value["show"] = json!({
      "id": "",
      "href": "",
      "name": episode.show_name,
      "description": "",
      "publisher": "",
      "explicit": false,
      "external_urls": {},
      "images": [],
      "languages": [],
      "media_type": "audio",
      "copyrights": [],
    });
    value
}

pub fn show_simplified(show: &Show) -> Value {
    with(
        item_identity(&show.id),
        json!({
          "name": show.name,
          "description": show.description,
          "publisher": show.publisher,
          "explicit": show.is_explicit,
          "images": images(&show.covers),
          "languages": [show.language],
          "media_type": "audio",
          "copyrights": [],
          "is_externally_hosted": false,
          "total_episodes": show.episodes.len(),
        }),
    )
}

pub fn show_full(show: &Show, episodes: Value) -> Value {
    let mut value = show_simplified(show);
    if let Value::Object(object) = &mut value {
        object.insert("episodes".into(), episodes);
    }
    value
}

/// A Web API user.
pub fn user(username: &str, display_name: &str) -> Value {
    with(
        identity("user", username),
        json!({ "display_name": display_name }),
    )
}

/// What a simplified playlist object says about one playlist.
pub struct PlaylistInfo<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub collaborative: bool,
    pub images: Value,
    pub owner: Value,
    pub snapshot_id: String,
    pub total: i64,
}

/// A simplified playlist. The item count goes out as `items` and as the
/// older `tracks`, as the Web API sends both.
pub fn playlist(id: &str, info: PlaylistInfo) -> Value {
    let items = json!({ "href": "", "total": info.total });
    with(
        identity("playlist", id),
        json!({
          "name": info.name,
          "description": info.description,
          "collaborative": info.collaborative,
          "public": null,
          "images": info.images,
          "owner": info.owner,
          "snapshot_id": info.snapshot_id,
          "items": items,
          "tracks": items,
        }),
    )
}

/// A Web API page. `next` is set while items remain, as callers loop on it.
/// It follows the window, not `items`, which may skip items Spotify lost.
pub fn page(items: Vec<Value>, offset: usize, limit: usize, total: usize, url: &PageUrl) -> Value {
    let end = offset.saturating_add(limit);
    let next = (end < total).then(|| url.with("offset", &end.to_string()));
    json!({
      "href": "",
      "items": items,
      "limit": limit,
      "offset": offset,
      "total": total,
      "next": next,
      "previous": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_has_a_next_link_only_while_items_remain() {
        let url = PageUrl::new("/me/tracks", Default::default());
        let first = page(vec![json!(1), json!(2)], 0, 2, 3, &url);
        assert_eq!(
            first["next"],
            "https://api.spotify.com/v1/me/tracks?offset=2"
        );
        let last = page(vec![json!(3)], 2, 2, 3, &url);
        assert!(last["next"].is_null());
        let missed = page(vec![json!(1)], 0, 2, 5, &url);
        assert_eq!(
            missed["next"], "https://api.spotify.com/v1/me/tracks?offset=2",
            "a lost item must not repeat on the next page"
        );
        let all_missed = page(vec![], 2, 2, 5, &url);
        assert_eq!(
            all_missed["next"], "https://api.spotify.com/v1/me/tracks?offset=4",
            "a window of lost items must not end the loop"
        );
        assert!(page(vec![], 4, 2, 5, &url)["next"].is_null());
        assert!(page(vec![], usize::MAX, 2, 5, &url)["next"].is_null());
    }

    #[test]
    fn a_page_far_past_the_end_has_no_next_link() {
        let url = PageUrl::new("/me/tracks", Default::default());
        let page = page(vec![], usize::MAX, usize::MAX, 3, &url);
        assert_eq!(page["next"], Value::Null);
        assert_eq!(page["total"], 3);
    }

    #[test]
    fn a_uri_needs_the_spotify_prefix_a_kind_and_an_id() {
        assert_eq!(
            Uri::parse("spotify:track:abc"),
            Some(Uri {
                kind: "track",
                id: "abc"
            })
        );
        assert_eq!(
            Uri::parse("spotify:user:a:playlist:b").map(|uri| uri.id),
            Some("a:playlist:b"),
            "the id is everything after the kind"
        );
        for refused in [
            "",
            "spotify",
            "spotify:",
            "spotify::",
            "spotify:track",
            "spotify:track:",
            "spotify::abc",
            "track:abc",
            "Spotify:track:abc",
            " spotify:track:abc",
            "https://open.spotify.com/track/abc",
        ] {
            assert_eq!(Uri::parse(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn an_owner_deserializes_as_a_public_user() {
        let user: rspotify_model::PublicUser = serde_json::from_value(user("jay", "jay")).unwrap();
        assert_eq!(rspotify_model::Id::id(&user.id), "jay");
        assert_eq!(user.display_name.as_deref(), Some("jay"));
    }

    #[test]
    fn an_ep_maps_to_a_single_and_unknown_types_to_an_album() {
        assert_eq!(album_type(AlbumType::EP), "single");
        assert_eq!(album_type(AlbumType::SINGLE), "single");
        assert_eq!(album_type(AlbumType::COMPILATION), "compilation");
        assert_eq!(album_type(AlbumType::PODCAST), "album");
    }

    #[test]
    fn an_artist_ref_deserializes_as_a_simplified_artist() {
        let uri = SpotifyUri::from_uri("spotify:artist:4tZwfgrHOc3mvqYlEYSvVi").unwrap();
        let artist: rspotify_model::SimplifiedArtist =
            serde_json::from_value(artist_ref(&uri, "Daft Punk")).unwrap();
        assert_eq!(artist.name, "Daft Punk");
        assert!(artist.id.is_some());
    }
}
