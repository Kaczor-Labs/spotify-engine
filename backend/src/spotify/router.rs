// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Answers Web API requests from the internal API, in the Web API's JSON shape,
//! so the handlers above the request funnel do not change.

use super::api::{PageUrl, Query, SpotifyApiError, api_error};
use super::search::SearchHashes;
use super::session::SpotifySession;
use super::{SpotifyClient, catalog, json, library, player, playlists, search};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

#[derive(Debug, PartialEq)]
enum Route {
    Me,
    Track(String),
    Tracks,
    Album(String),
    AlbumTracks(String),
    Artist(String),
    Artists,
    ArtistTopTracks(String),
    RelatedArtists(String),
    ArtistAlbums(String),
    Show(String),
    ShowEpisodes(String),
    Recommendations,
    TopTracks,
    TopArtists,
    RecentlyPlayed,
    SavedTracks,
    SavedAlbums,
    SavedShows,
    SavedEpisodes,
    Episode(String),
    FollowedArtists,
    LibraryContains,
    LibrarySave,
    LibraryRemove,
    UserPlaylists,
    CreatePlaylist,
    Playlist(String),
    PlaylistItems(String),
    AddPlaylistItems(String),
    RemovePlaylistItems(String),
    ReorderPlaylistItems(String),
    Search,
    PlaybackState,
    Devices,
    Queue,
    Play,
    Pause,
    Next,
    Previous,
    Seek,
    Shuffle,
    Repeat,
    Volume,
    Transfer,
    AddToQueue,
}

impl Route {
    fn parse(method: &Method, path: &str) -> Option<Self> {
        let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
        // An empty segment would be an empty id, as in `albums//tracks`.
        if segments.iter().any(|segment| segment.is_empty()) {
            return None;
        }
        let id = |id: &str| id.to_string();
        let route = match (method.as_str(), segments.as_slice()) {
            ("GET", ["me"]) => Self::Me,
            ("GET", ["search"]) => Self::Search,
            ("GET", ["me", "player"]) => Self::PlaybackState,
            ("GET", ["me", "player", "devices"]) => Self::Devices,
            ("GET", ["me", "player", "queue"]) => Self::Queue,
            ("PUT", ["me", "player", "play"]) => Self::Play,
            ("PUT", ["me", "player", "pause"]) => Self::Pause,
            ("POST", ["me", "player", "next"]) => Self::Next,
            ("POST", ["me", "player", "previous"]) => Self::Previous,
            ("PUT", ["me", "player", "seek"]) => Self::Seek,
            ("PUT", ["me", "player", "shuffle"]) => Self::Shuffle,
            ("PUT", ["me", "player", "repeat"]) => Self::Repeat,
            ("PUT", ["me", "player", "volume"]) => Self::Volume,
            ("PUT", ["me", "player"]) => Self::Transfer,
            ("POST", ["me", "player", "queue"]) => Self::AddToQueue,
            ("GET", ["tracks", track]) => Self::Track(id(track)),
            ("GET", ["tracks"]) => Self::Tracks,
            ("GET", ["albums", album]) => Self::Album(id(album)),
            ("GET", ["albums", album, "tracks"]) => Self::AlbumTracks(id(album)),
            ("GET", ["artists", artist]) => Self::Artist(id(artist)),
            ("GET", ["artists"]) => Self::Artists,
            ("GET", ["artists", artist, "top-tracks"]) => Self::ArtistTopTracks(id(artist)),
            ("GET", ["artists", artist, "related-artists"]) => Self::RelatedArtists(id(artist)),
            ("GET", ["artists", artist, "albums"]) => Self::ArtistAlbums(id(artist)),
            ("GET", ["shows", show]) => Self::Show(id(show)),
            ("GET", ["episodes", episode]) => Self::Episode(id(episode)),
            ("GET", ["shows", show, "episodes"]) => Self::ShowEpisodes(id(show)),
            ("GET", ["recommendations"]) => Self::Recommendations,
            ("GET", ["me", "top", "tracks"]) => Self::TopTracks,
            ("GET", ["me", "top", "artists"]) => Self::TopArtists,
            ("GET", ["me", "player", "recently-played"]) => Self::RecentlyPlayed,
            ("GET", ["me", "tracks"]) => Self::SavedTracks,
            ("GET", ["me", "albums"]) => Self::SavedAlbums,
            ("GET", ["me", "shows"]) => Self::SavedShows,
            ("GET", ["me", "episodes"]) => Self::SavedEpisodes,
            ("GET", ["me", "following"]) => Self::FollowedArtists,
            ("GET", ["me", "library", "contains"]) => Self::LibraryContains,
            ("PUT", ["me", "library"]) => Self::LibrarySave,
            ("DELETE", ["me", "library"]) => Self::LibraryRemove,
            ("GET", ["me", "playlists"]) => Self::UserPlaylists,
            ("POST", ["me", "playlists"]) => Self::CreatePlaylist,
            ("GET", ["playlists", playlist]) => Self::Playlist(id(playlist)),
            ("GET", ["playlists", playlist, "items" | "tracks"]) => {
                Self::PlaylistItems(id(playlist))
            }
            ("POST", ["playlists", playlist, "items" | "tracks"]) => {
                Self::AddPlaylistItems(id(playlist))
            }
            ("DELETE", ["playlists", playlist, "items" | "tracks"]) => {
                Self::RemovePlaylistItems(id(playlist))
            }
            ("PUT", ["playlists", playlist, "items" | "tracks"]) => {
                Self::ReorderPlaylistItems(id(playlist))
            }
            _ => return None,
        };
        Some(route)
    }
}

/// Answers a Web API path from the internal API. An unknown path is a 501.
pub async fn route(
    client: &SpotifyClient,
    method: &Method,
    path: &str,
    query: Query<'_>,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    let Some(route) = Route::parse(method, path) else {
        return Err(api_error(
            StatusCode::NOT_IMPLEMENTED,
            format!("No Spotify route for {method} {path}"),
        ));
    };
    let session = client
        .sessions
        .current()
        .await
        .map_err(SpotifyApiError::from)?;
    log::debug!("Spotify internal route: {method} {path}");
    let url = PageUrl::new(path, query);
    Box::pin(run(
        &session,
        &client.search_hashes,
        route,
        query,
        body,
        &url,
    ))
    .await
    .map_err(|error| token_refusal(&session, error))
}

/// A 401 from Spotify is about the session's token, but to the host it means
/// that there is no login. The session ends, and the host may try again.
fn token_refusal(session: &SpotifySession, error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<SpotifyApiError>() {
        Some(refusal) if refusal.status == StatusCode::UNAUTHORIZED => {
            session.token_refused();
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Spotify refused the session. Try again.",
            )
        }
        _ => error,
    }
}

async fn run(
    session: &SpotifySession,
    hashes: &SearchHashes,
    route: Route,
    query: Query<'_>,
    body: Option<&Value>,
    url: &PageUrl,
) -> anyhow::Result<Value> {
    let paging = |default_limit| query.paging(default_limit);
    let ids = || query.get("ids").unwrap_or_default();
    match route {
        Route::Me => me(session).await,
        Route::Track(id) => catalog::track(session, &id).await,
        Route::Tracks => catalog::tracks_by_ids(session, ids()).await,
        Route::Album(id) => catalog::album(session, &id, url).await,
        Route::AlbumTracks(id) => catalog::album_tracks(session, &id, paging(20), url).await,
        Route::Artist(id) => catalog::artist(session, &id).await,
        Route::Artists => catalog::artists_by_ids(session, ids()).await,
        Route::ArtistTopTracks(id) => {
            catalog::artist_top_tracks(session, &id, query.get("market")).await
        }
        Route::RelatedArtists(id) => catalog::related_artists(session, &id).await,
        Route::ArtistAlbums(id) => catalog::artist_albums(session, &id, paging(20), url).await,
        Route::Show(id) => catalog::show(session, &id, url).await,
        Route::Episode(id) => catalog::episode(session, &id).await,
        Route::ShowEpisodes(id) => catalog::show_episodes(session, &id, paging(20), url).await,
        Route::Recommendations => catalog::recommendations(session, query).await,
        Route::TopTracks | Route::TopArtists | Route::RecentlyPlayed => Err(api_error(
            StatusCode::NOT_IMPLEMENTED,
            "Spotify account listening history is unavailable through native sign-in",
        )),
        Route::SavedTracks => library::saved_tracks(session, paging(20), url).await,
        Route::SavedAlbums => library::saved_albums(session, paging(20), url).await,
        Route::SavedShows => library::saved_shows(session, paging(20), url).await,
        Route::SavedEpisodes => library::saved_episodes(session, paging(20), url).await,
        Route::FollowedArtists => library::followed_artists(session, query, url).await,
        Route::LibraryContains => library::contains(session, query).await,
        Route::LibrarySave => library::write(session, query, body, false).await,
        Route::LibraryRemove => library::write(session, query, body, true).await,
        Route::UserPlaylists => playlists::user_playlists(session, paging(20), url).await,
        Route::CreatePlaylist => playlists::create(session, body).await,
        Route::Playlist(id) => playlists::playlist(session, &id).await,
        Route::PlaylistItems(id) => playlists::playlist_items(session, &id, query, url).await,
        Route::AddPlaylistItems(id) => playlists::add_items(session, &id, body).await,
        Route::RemovePlaylistItems(id) => playlists::remove_items(session, &id, body).await,
        Route::ReorderPlaylistItems(id) => playlists::reorder_items(session, &id, body).await,
        Route::Search => search::search(session, hashes, query, url).await,
        Route::PlaybackState => player::playback_state(session).await,
        Route::Devices => player::devices(session).await,
        Route::Queue => player::queue(session).await,
        Route::Play => player::play(session, query, body).await,
        Route::Pause => player::pause(session, query).await,
        Route::Next => player::simple(session, query, "skip_next").await,
        Route::Previous => player::simple(session, query, "skip_prev").await,
        Route::Seek => player::seek(session, query).await,
        Route::Shuffle => player::shuffle(session, query).await,
        Route::Repeat => player::repeat(session, query).await,
        Route::Volume => player::volume(session, query).await,
        Route::Transfer => player::transfer(session, body).await,
        Route::AddToQueue => player::add_to_queue(session, query).await,
    }
}

async fn me(session: &SpotifySession) -> anyhow::Result<Value> {
    let username = session.username();
    let profile = session
        .api()
        .user_profile(&username)
        .await
        .unwrap_or(Value::Null);
    Ok(user_json(&username, &session.country(), &profile))
}

fn user_json(username: &str, country: &str, profile: &Value) -> Value {
    let mut user = json::user(username, profile["name"].as_str().unwrap_or(username));
    user["country"] = json!(country);
    user["product"] = json!("premium");
    user["followers"] =
        json!({ "href": null, "total": profile["followers_count"].as_u64().unwrap_or(0) });
    user["images"] = profile["image_url"].as_str().map_or_else(
        || json!([]),
        |url| json!([{ "url": url, "height": null, "width": null }]),
    );
    user
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspotify_model::Id;

    #[test]
    fn me_is_routed_only_for_get() {
        assert_eq!(Route::parse(&Method::GET, "me"), Some(Route::Me));
        assert_eq!(Route::parse(&Method::PUT, "me"), None);
        assert_eq!(Route::parse(&Method::GET, "me/unknown"), None);
    }

    #[test]
    fn a_path_with_an_empty_id_is_no_route() {
        assert!(Route::parse(&Method::GET, "/albums/4aawyAB9vmqN3uQ7FjRGTy/tracks/").is_some());
        for path in [
            "/albums//tracks",
            "/artists//top-tracks",
            "/artists//related-artists",
            "/artists//albums",
            "/shows//episodes",
            "/playlists//items",
            "/me//player",
            "/",
            "",
        ] {
            assert_eq!(Route::parse(&Method::GET, path), None, "{path:?}");
        }
    }

    fn client(label: &str) -> (SpotifyClient, std::path::PathBuf) {
        let state_dir = crate::private::test_dir(label);
        let config = super::super::SessionConfig {
            state_dir: state_dir.clone(),
            device_name: "Test".into(),
        };
        (SpotifyClient::for_tests(config), state_dir)
    }

    async fn status(label: &str, path: &str) -> StatusCode {
        let (client, state_dir) = client(label);
        let error = route(&client, &Method::GET, path, Query::default(), None)
            .await
            .unwrap_err()
            .downcast::<SpotifyApiError>()
            .unwrap();
        std::fs::remove_dir_all(state_dir).unwrap();
        error.status
    }

    #[tokio::test]
    async fn an_unknown_path_is_not_implemented() {
        assert_eq!(
            status("route-unknown", "/browse/new-releases").await,
            StatusCode::NOT_IMPLEMENTED
        );
    }

    #[tokio::test]
    async fn a_token_spotify_refuses_is_not_a_missing_login() {
        let session = SpotifySession::unconnected();
        let status = |status| {
            let error = token_refusal(&session, api_error(status, "refused"));
            error.downcast::<SpotifyApiError>().unwrap().status
        };
        assert_eq!(status(StatusCode::NOT_FOUND), StatusCode::NOT_FOUND);
        assert_eq!(
            status(StatusCode::UNAUTHORIZED),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_known_path_without_a_login_is_unauthorized() {
        assert_eq!(
            status("route-no-login", "/me").await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn catalogue_paths_carry_their_id() {
        assert_eq!(
            Route::parse(&Method::GET, "artists/abc/top-tracks"),
            Some(Route::ArtistTopTracks("abc".into()))
        );
        assert_eq!(
            Route::parse(&Method::GET, "albums/xyz/tracks"),
            Some(Route::AlbumTracks("xyz".into()))
        );
        assert_eq!(Route::parse(&Method::GET, "tracks"), Some(Route::Tracks));
        assert_eq!(
            Route::parse(&Method::GET, "artists/abc"),
            Some(Route::Artist("abc".into()))
        );
        assert_eq!(Route::parse(&Method::GET, "artists"), Some(Route::Artists));
    }

    #[test]
    #[allow(deprecated)]
    fn the_user_falls_back_to_the_username_without_a_profile() {
        let user: rspotify_model::PrivateUser =
            serde_json::from_value(user_json("jay", "NL", &Value::Null)).unwrap();
        assert_eq!(user.id.id(), "jay");
        assert_eq!(user.display_name.as_deref(), Some("jay"));
        assert_eq!(user.country, Some(rspotify_model::Country::Netherlands));
    }

    #[test]
    fn prop_route_never_matches_empty_segments_or_empty_ids() {
        use crate::prop;
        use rand::Rng;

        const METHODS: &[Method] = &[
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
        ];
        const PARTS: &[&str] = &[
            "",
            "me",
            "player",
            "tracks",
            "albums",
            "artists",
            "shows",
            "episodes",
            "playlists",
            "items",
            "top-tracks",
            "related-artists",
            "library",
            "abc",
        ];
        const ID_TEMPLATES: &[(Method, &str, &str)] = &[
            (Method::GET, "albums", "tracks"),
            (Method::GET, "artists", "top-tracks"),
            (Method::GET, "artists", "related-artists"),
            (Method::GET, "artists", "albums"),
            (Method::GET, "shows", "episodes"),
            (Method::GET, "playlists", "items"),
            (Method::POST, "playlists", "items"),
            (Method::DELETE, "playlists", "tracks"),
            (Method::PUT, "playlists", "items"),
        ];
        prop::check("route_empty_segments", |rng, case| {
            // Real route templates with an empty middle id segment must be rejected,
            // while the same templates with a non-empty id must parse.
            let (tpl_method, prefix, suffix) = prop::pick(rng, ID_TEMPLATES);
            let empty_id_path = format!("/{prefix}//{suffix}");
            assert_eq!(
                Route::parse(tpl_method, &empty_id_path),
                None,
                "case {case}: {tpl_method} {empty_id_path:?} must be rejected"
            );
            let valid_id = prop::spotify_id(rng, 12);
            let valid_path = format!("/{prefix}/{valid_id}/{suffix}");
            assert!(
                Route::parse(tpl_method, &valid_path).is_some(),
                "case {case}: {tpl_method} {valid_path:?} must parse"
            );

            let method = prop::pick(rng, METHODS);
            let count = rng.random_range(1..=5);
            let segments: Vec<&str> = (0..count).map(|_| *prop::pick(rng, PARTS)).collect();
            let path = format!("/{}", segments.join("/"));
            let trimmed = path.trim_matches('/');
            let has_empty = trimmed.is_empty() || trimmed.split('/').any(str::is_empty);
            let parsed = Route::parse(method, &path);
            if has_empty {
                assert_eq!(parsed, None, "case {case}: {method} {path:?}");
            }
            if let Some(
                Route::Track(id)
                | Route::Album(id)
                | Route::AlbumTracks(id)
                | Route::Artist(id)
                | Route::ArtistTopTracks(id)
                | Route::RelatedArtists(id)
                | Route::ArtistAlbums(id)
                | Route::Show(id)
                | Route::ShowEpisodes(id)
                | Route::Episode(id)
                | Route::Playlist(id)
                | Route::PlaylistItems(id)
                | Route::AddPlaylistItems(id)
                | Route::RemovePlaylistItems(id)
                | Route::ReorderPlaylistItems(id),
            ) = parsed
            {
                assert!(!id.is_empty() && !id.contains('/'), "case {case}: {id:?}");
            }
        });
    }

    #[tokio::test]
    async fn prop_token_refusal_remaps_only_401_to_503() {
        use crate::prop;
        use rand::Rng;

        let session = SpotifySession::unconnected();
        prop::check("token_refusal_status", |rng, case| {
            let code = rng.random_range(400u16..=599);
            let Ok(status) = StatusCode::from_u16(code) else {
                return;
            };
            let mapped = token_refusal(&session, api_error(status, "err"))
                .downcast::<SpotifyApiError>()
                .unwrap()
                .status;
            let expected = if status == StatusCode::UNAUTHORIZED {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                status
            };
            assert_eq!(mapped, expected, "case {case}: status={status}");
        });
    }
}
