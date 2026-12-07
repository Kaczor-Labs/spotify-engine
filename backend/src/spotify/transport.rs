//! Native protocol operations, implemented here on the existing librespot session.
//! Writes are sent once. Retrying a timed-out playlist edit can duplicate tracks.
use super::collection::{
    CollectionItem, ContainsRequest, ContainsResponse, PageRequest, PageResponse, WriteRequest,
};
use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use librespot_core::http_client::HttpClientError;
use librespot_core::spclient::{SpClient, TransferRequest};
use librespot_core::{Error, SpotifyId, session::Session};
use librespot_protocol::{
    connect::{Cluster, PutStateRequest, SetVolumeCommand},
    extended_metadata::{BatchedEntityRequest, BatchedExtensionResponse},
    playlist4_external::{ListChanges, SelectedListContent},
};
use prost::Message as ProstMessage;
use protobuf::Message;
use serde_json::{Value, json};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(25);

/// The client of the requests this module sends itself.
pub fn client() -> reqwest::Result<reqwest::Client> {
    crate::platform::http_client(TIMEOUT, true)
}

/// The status Spotify answered, kept so a retry can tell a passing server
/// error from a refusal.
#[derive(Debug)]
struct HttpStatus(StatusCode);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Spotify returned HTTP {}", self.0.as_u16())
    }
}

impl std::error::Error for HttpStatus {}

fn status_error(status: StatusCode) -> Error {
    let answered = HttpStatus(status);
    match status.as_u16() {
        400 => Error::invalid_argument(answered),
        401 => Error::unauthenticated(answered),
        403 => Error::permission_denied(answered),
        404 => Error::not_found(answered),
        412 => Error::failed_precondition(answered),
        429 => Error::resource_exhausted(answered),
        _ => Error::unavailable(answered),
    }
}

/// The HTTP status of a failed request, from this module or from librespot.
fn answered_status(error: &Error) -> Option<u16> {
    if let Some(HttpStatus(status)) = error.error.downcast_ref::<HttpStatus>() {
        return Some(status.as_u16());
    }
    if let Some(HttpClientError::StatusCode(status)) = error.error.downcast_ref::<HttpClientError>()
    {
        return Some(status.as_u16());
    }
    None
}

/// Runs an idempotent read again after a passing server error (HTTP 500, 502,
/// 503 or 504), twice at most.
async fn retry_read<T, F, Fut>(mut read: F) -> Result<T, Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    let mut attempt = 0;
    loop {
        match read().await {
            Err(error)
                if attempt < 2
                    && matches!(answered_status(&error), Some(500 | 502 | 503 | 504)) =>
            {
                attempt += 1;
                log::debug!("Spotify read failed ({error}); retry {attempt}");
                tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
            }
            result => return result,
        }
    }
}

/// An answer that does not parse is a failed upstream call, not a bad request.
fn unreadable<E>(_: E) -> Error {
    Error::unavailable("Spotify sent an unreadable answer")
}

pub struct NativeApi {
    session: Session,
    core: SpClient,
    http: reqwest::Client,
}

impl NativeApi {
    pub fn new(session: &Session, http: &reqwest::Client) -> Self {
        Self {
            session: session.clone(),
            core: session.spclient().clone(),
            http: http.clone(),
        }
    }

    async fn send(
        &self,
        method: &Method,
        url: String,
        headers: HeaderMap,
        body: &[u8],
    ) -> Result<Bytes, Error> {
        let token = self.session.login5().auth_token().await?;
        let client_token = self.core.client_token().await?;
        let response = self
            .http
            .request(method.clone(), url)
            .headers(headers)
            .bearer_auth(token.access_token)
            .header("client-token", client_token)
            .body(body.to_vec())
            .send()
            .await
            .map_err(|_| Error::unavailable("Spotify request failed"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        super::response_bytes(response, 16 * 1024 * 1024)
            .await
            .map_err(|_| Error::unavailable("Spotify response was interrupted or too large"))
    }

    async fn request(
        &self,
        method: &Method,
        path: &str,
        headers: Option<HeaderMap>,
        body: Option<&[u8]>,
    ) -> Result<Bytes, Error> {
        if !path.starts_with('/') || path.starts_with("//") {
            return Err(Error::invalid_argument("Invalid native path"));
        }
        self.send(
            method,
            format!("{}{}", self.core.base_url().await?, path),
            headers.unwrap_or_default(),
            body.unwrap_or_default(),
        )
        .await
    }

    async fn proto<M: Message>(
        &self,
        path: &str,
        message: &M,
        content_type: &'static str,
    ) -> Result<Bytes, Error> {
        let headers = HeaderMap::from_iter([
            (
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static(content_type),
            ),
            (
                http::header::ACCEPT,
                http::HeaderValue::from_static(content_type),
            ),
        ]);
        self.request(
            &Method::POST,
            path,
            Some(headers),
            Some(&message.write_to_bytes()?),
        )
        .await
    }

    /// The user's playlist list, folders included.
    pub async fn rootlist(&self, length: usize) -> Result<SelectedListContent, Error> {
        let bytes = retry_read(|| self.core.get_rootlist(0, Some(length))).await?;
        SelectedListContent::parse_from_bytes(&bytes).map_err(unreadable)
    }

    /// `length` items of a playlist from position `from`, with its revision,
    /// attributes, full length and owner.
    pub async fn playlist(
        &self,
        id: &SpotifyId,
        from: usize,
        length: usize,
    ) -> Result<SelectedListContent, Error> {
        let path = format!(
            "/playlist/v2/playlist/{}?decorate=revision,attributes,length,owner&from={from}&length={length}",
            id.to_base62()
        );
        let bytes = retry_read(|| self.request(&Method::GET, &path, None, None)).await?;
        SelectedListContent::parse_from_bytes(&bytes).map_err(unreadable)
    }

    pub async fn extended_metadata(
        &self,
        request: BatchedEntityRequest,
    ) -> Result<BatchedExtensionResponse, Error> {
        retry_read(|| self.core.get_extended_metadata(request.clone())).await
    }

    /// The public profile of `username`, without its playlists and artists.
    pub async fn user_profile(&self, username: &str) -> Result<Value, Error> {
        let bytes = self
            .core
            .get_user_profile(username, Some(0), Some(0))
            .await?;
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    /// A radio station of `count` tracks around the `seed` uri.
    pub async fn station(&self, seed: &str, count: usize) -> Result<Value, Error> {
        let bytes = self
            .core
            .get_apollo_station("tracks", seed, Some(count), Vec::new(), false)
            .await?;
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    /// Registers this session's device and returns the account's cluster.
    pub async fn put_connect_state(&self, request: &PutStateRequest) -> Result<Cluster, Error> {
        let bytes = self.core.put_connect_state_request(request).await?;
        Cluster::parse_from_bytes(&bytes).map_err(unreadable)
    }

    pub async fn transfer(
        &self,
        from: &str,
        to: &str,
        request: &TransferRequest,
    ) -> Result<(), Error> {
        self.core.transfer(from, to, Some(request)).await?;
        Ok(())
    }

    pub async fn collection_page(
        &self,
        set: &str,
        token: &str,
        limit: i32,
    ) -> Result<PageResponse, Error> {
        let request = PageRequest {
            username: self.session.username(),
            set: set.into(),
            pagination_token: token.into(),
            limit,
        };
        let bytes = retry_read(|| self.collection("/collection/v2/paging", &request)).await?;
        PageResponse::decode(bytes)
            .map_err(|_| Error::failed_precondition("Invalid Spotify collection response"))
    }
    pub async fn write_collection(
        &self,
        set: &str,
        items: Vec<CollectionItem>,
    ) -> Result<(), Error> {
        let request = WriteRequest {
            username: self.session.username(),
            set: set.into(),
            items,
        };
        self.collection("/collection/v2/write", &request).await?;
        Ok(())
    }
    pub async fn collection_contains(&self, set: &str, uris: &[&str]) -> Result<Vec<bool>, Error> {
        let request = ContainsRequest {
            username: self.session.username(),
            set: set.into(),
            items: uris
                .iter()
                .map(|uri| CollectionItem {
                    uri: (*uri).into(),
                    ..Default::default()
                })
                .collect(),
        };
        let bytes = self.collection("/collection/v2/contains", &request).await?;
        let result = ContainsResponse::decode(bytes)
            .map_err(|_| Error::failed_precondition("Invalid Spotify collection response"))?;
        if result.found.len() != uris.len() {
            return Err(Error::failed_precondition(
                "Incomplete Spotify collection response",
            ));
        }
        Ok(result.found)
    }
    async fn collection<M: ProstMessage>(&self, path: &str, message: &M) -> Result<Bytes, Error> {
        let headers = HeaderMap::from_iter([
            (
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/vnd.collection-v2.spotify.proto"),
            ),
            (
                http::header::ACCEPT,
                http::HeaderValue::from_static("application/vnd.collection-v2.spotify.proto"),
            ),
        ]);
        self.request(
            &Method::POST,
            path,
            Some(headers),
            Some(&message.encode_to_vec()),
        )
        .await
    }
    async fn playlist_changes(
        &self,
        path: &str,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, Error> {
        let bytes = self
            .proto(path, changes, "application/x-www-form-urlencoded")
            .await?;
        Ok(SelectedListContent::parse_from_bytes(&bytes)?)
    }
    pub async fn post_playlist_changes(
        &self,
        id: &SpotifyId,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, Error> {
        self.playlist_changes(
            &format!("/playlist/v2/playlist/{}/changes", id.to_base62()),
            changes,
        )
        .await
    }
    pub async fn post_rootlist_changes(
        &self,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, Error> {
        self.playlist_changes(
            &format!(
                "/playlist/v2/user/{}/rootlist/changes",
                self.session.username()
            ),
            changes,
        )
        .await
    }
    pub async fn pathfinder_query(
        &self,
        operation: &str,
        hash: &str,
        variables: Value,
    ) -> Result<Value, Error> {
        let body = json!({"operationName":operation,"variables":variables,"extensions":{"persistedQuery":{"version":1,"sha256Hash":hash}}}).to_string();
        let headers = HeaderMap::from_iter([
            (
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            ),
            (
                http::HeaderName::from_static("app-platform"),
                http::HeaderValue::from_static("Win32_x86_64"),
            ),
            (
                http::HeaderName::from_static("spotify-app-version"),
                librespot_core::version::spotify_semantic_version().parse()?,
            ),
        ]);
        let bytes = self
            .send(
                &Method::POST,
                "https://api-partner.spotify.com/pathfinder/v2/query".into(),
                headers,
                body.as_bytes(),
            )
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    /// The dealer connection of the observer, when one is registered. A
    /// command to a device the caller named is sent without it.
    fn connection_header(&self, headers: &mut HeaderMap) -> Result<(), Error> {
        let id = self.session.connection_id();
        if !id.is_empty() {
            headers.insert("x-spotify-connection-id", id.parse()?);
        }
        Ok(())
    }
    pub async fn send_player_command(
        &self,
        target: &str,
        mut command: Value,
    ) -> Result<Bytes, Error> {
        let now = chrono::Utc::now().timestamp_millis();
        let id = format!("{:032x}", rand::random::<u128>());
        if let Some(object) = command.as_object_mut() {
            object.entry("options").or_insert(json!({"override_restrictions":false,"only_for_local_device":false,"system_initiated":false}));
            object.entry("logging_params").or_insert(json!({"command_initiated_time":now,"command_received_time":now,"page_instance_ids":[],"interaction_ids":[],"device_identifier":self.session.device_id(),"command_id":id}));
        }
        let body = json!({"command":command,"connection_type":"wlan","intent_id":id}).to_string();
        let mut headers = HeaderMap::new();
        headers.insert(http::header::CONTENT_TYPE, "application/json".parse()?);
        self.connection_header(&mut headers)?;
        self.request(
            &Method::POST,
            &format!(
                "/connect-state/v1/player/command/from/{}/to/{target}",
                self.session.device_id()
            ),
            Some(headers),
            Some(body.as_bytes()),
        )
        .await
    }
    pub async fn set_remote_volume(&self, target: &str, volume: u16) -> Result<Bytes, Error> {
        let body = SetVolumeCommand {
            volume: volume.into(),
            ..Default::default()
        }
        .write_to_bytes()?;
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/x-protobuf".parse()?,
        );
        self.connection_header(&mut headers)?;
        self.request(
            &Method::PUT,
            &format!(
                "/connect-state/v1/connect/volume/from/{}/to/{target}",
                self.session.device_id()
            ),
            Some(headers),
            Some(&body),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn calls_until_ok(error: fn() -> Error) -> usize {
        let mut calls = 0;
        let _ = retry_read(|| {
            calls += 1;
            let failure = (calls < 3).then(error);
            async move { failure.map_or(Ok(()), Err) }
        })
        .await;
        calls
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_passing_server_error_status_is_read_again() {
        let unavailable = || status_error(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(calls_until_ok(unavailable).await, 3);
        let bad_gateway = || HttpClientError::StatusCode(StatusCode::BAD_GATEWAY).into();
        assert_eq!(
            calls_until_ok(bad_gateway).await,
            3,
            "librespot's own client"
        );
        assert_eq!(
            calls_until_ok(|| status_error(StatusCode::NOT_FOUND)).await,
            1
        );
        let text_only = || Error::unavailable("timed out after 503 s");
        assert_eq!(calls_until_ok(text_only).await, 1, "text is not a status");
    }
}
