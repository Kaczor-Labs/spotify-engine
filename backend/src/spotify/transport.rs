//! Native protocol operations, implemented here on the existing librespot session.
//! Writes are sent once. Retrying a timed-out playlist edit can duplicate tracks.
use super::api::SpotifyApiError;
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

/// A failed native call as the host sees it. A status Spotify answered stays
/// as it is, so a 412 reaches the host as a 412; any other failure gets the
/// status its kind stands for.
impl From<Error> for SpotifyApiError {
    fn from(error: Error) -> Self {
        use librespot_core::error::ErrorKind;
        let status = answered_status(&error)
            .and_then(|code| StatusCode::from_u16(code).ok())
            .unwrap_or(match error.kind {
                ErrorKind::NotFound => StatusCode::NOT_FOUND,
                ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                ErrorKind::Unauthenticated => StatusCode::UNAUTHORIZED,
                ErrorKind::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
                ErrorKind::InvalidArgument => StatusCode::BAD_REQUEST,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            });
        Self {
            status,
            body: error.to_string(),
        }
    }
}

/// What a native call gives: the answer, or the refusal with its status.
type Answer<T> = Result<T, SpotifyApiError>;

/// An answer that does not parse is a failed upstream call, not a bad request.
fn unreadable<E>(_: E) -> SpotifyApiError {
    Error::unavailable("Spotify sent an unreadable answer").into()
}

fn decode<M: ProstMessage + Default>(bytes: Bytes) -> Answer<M> {
    M::decode(bytes).map_err(unreadable)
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
    pub async fn rootlist(&self, length: usize) -> Answer<SelectedListContent> {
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
    ) -> Answer<SelectedListContent> {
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
    ) -> Answer<BatchedExtensionResponse> {
        Ok(retry_read(|| self.core.get_extended_metadata(request.clone())).await?)
    }

    /// The public profile of `username`, without its playlists and artists.
    pub async fn user_profile(&self, username: &str) -> Answer<Value> {
        let bytes = retry_read(|| self.core.get_user_profile(username, Some(0), Some(0))).await?;
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    /// A radio station of `count` tracks around the `seed` uri.
    pub async fn station(&self, seed: &str, count: usize) -> Answer<Value> {
        let bytes = retry_read(|| {
            self.core
                .get_apollo_station("tracks", seed, Some(count), Vec::new(), false)
        })
        .await?;
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    /// Registers this session's device and returns the account's cluster.
    pub async fn put_connect_state(&self, request: &PutStateRequest) -> Answer<Cluster> {
        let bytes = self.core.put_connect_state_request(request).await?;
        Cluster::parse_from_bytes(&bytes).map_err(unreadable)
    }

    pub async fn transfer(&self, from: &str, to: &str, request: &TransferRequest) -> Answer<()> {
        self.core.transfer(from, to, Some(request)).await?;
        Ok(())
    }

    pub async fn collection_page(
        &self,
        set: &str,
        token: &str,
        limit: i32,
    ) -> Answer<PageResponse> {
        let request = PageRequest {
            username: self.session.username(),
            set: set.into(),
            pagination_token: token.into(),
            limit,
        };
        let bytes = retry_read(|| self.collection("/collection/v2/paging", &request)).await?;
        decode(bytes)
    }
    pub async fn write_collection(&self, set: &str, items: Vec<CollectionItem>) -> Answer<()> {
        let request = WriteRequest {
            username: self.session.username(),
            set: set.into(),
            items,
        };
        self.collection("/collection/v2/write", &request).await?;
        Ok(())
    }
    pub async fn collection_contains(&self, set: &str, uris: &[&str]) -> Answer<Vec<bool>> {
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
        let bytes = retry_read(|| self.collection("/collection/v2/contains", &request)).await?;
        let result: ContainsResponse = decode(bytes)?;
        if result.found.len() != uris.len() {
            return Err(unreadable("incomplete collection answer"));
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
    ) -> Answer<SelectedListContent> {
        let bytes = self
            .proto(path, changes, "application/x-www-form-urlencoded")
            .await?;
        SelectedListContent::parse_from_bytes(&bytes).map_err(unreadable)
    }
    pub async fn post_playlist_changes(
        &self,
        id: &SpotifyId,
        changes: &ListChanges,
    ) -> Answer<SelectedListContent> {
        self.playlist_changes(
            &format!("/playlist/v2/playlist/{}/changes", id.to_base62()),
            changes,
        )
        .await
    }
    pub async fn post_rootlist_changes(
        &self,
        changes: &ListChanges,
    ) -> Answer<SelectedListContent> {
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
    ) -> Answer<Value> {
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
                librespot_core::version::spotify_semantic_version()
                    .parse()
                    .map_err(Error::from)?,
            ),
        ]);
        // A search changes nothing, so a passing server error is asked again.
        let bytes = retry_read(|| {
            self.send(
                &Method::POST,
                "https://api-partner.spotify.com/pathfinder/v2/query".into(),
                headers.clone(),
                body.as_bytes(),
            )
        })
        .await?;
        serde_json::from_slice(&bytes).map_err(unreadable)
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
    pub async fn send_player_command(&self, target: &str, mut command: Value) -> Answer<Bytes> {
        let now = chrono::Utc::now().timestamp_millis();
        let id = format!("{:032x}", rand::random::<u128>());
        if let Some(object) = command.as_object_mut() {
            object.entry("options").or_insert(json!({"override_restrictions":false,"only_for_local_device":false,"system_initiated":false}));
            object.entry("logging_params").or_insert(json!({"command_initiated_time":now,"command_received_time":now,"page_instance_ids":[],"interaction_ids":[],"device_identifier":self.session.device_id(),"command_id":id}));
        }
        let body = json!({"command":command,"connection_type":"wlan","intent_id":id}).to_string();
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        self.connection_header(&mut headers)?;
        Ok(self
            .request(
                &Method::POST,
                &format!(
                    "/connect-state/v1/player/command/from/{}/to/{target}",
                    self.session.device_id()
                ),
                Some(headers),
                Some(body.as_bytes()),
            )
            .await?)
    }
    pub async fn set_remote_volume(&self, target: &str, volume: u16) -> Answer<Bytes> {
        let body = SetVolumeCommand {
            volume: volume.into(),
            ..Default::default()
        }
        .write_to_bytes()
        .map_err(Error::from)?;
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/x-protobuf"),
        );
        self.connection_header(&mut headers)?;
        Ok(self
            .request(
                &Method::PUT,
                &format!(
                    "/connect-state/v1/connect/volume/from/{}/to/{target}",
                    self.session.device_id()
                ),
                Some(headers),
                Some(&body),
            )
            .await?)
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

    #[test]
    fn a_refusal_keeps_the_status_spotify_sent() {
        let status = |error: Error| SpotifyApiError::from(error).status;
        assert_eq!(
            status(status_error(StatusCode::PRECONDITION_FAILED)),
            StatusCode::PRECONDITION_FAILED
        );
        let librespot = HttpClientError::StatusCode(StatusCode::PRECONDITION_FAILED);
        assert_eq!(status(librespot.into()), StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            status(Error::invalid_argument("Invalid native path")),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_collection_answer_that_does_not_decode_is_unavailable_not_refused() {
        let garbage = Bytes::from_static(&[0xff, 0xff, 0xff]);
        let error = decode::<PageResponse>(garbage).unwrap_err();
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test(start_paused = true)]
    async fn prop_http_status_roundtrips_and_only_500_502_503_504_retry() {
        use crate::prop;
        use rand::Rng;

        prop::check_async("transport_status_and_retry", 64, async |rng, case| {
            let code = rng.random_range(400u16..=599);
            let Ok(status) = StatusCode::from_u16(code) else {
                return;
            };
            let err_native = status_error(status);
            assert_eq!(
                SpotifyApiError::from(err_native).status,
                status,
                "case {case}: native status lost"
            );
            let err_librespot: Error = HttpClientError::StatusCode(status).into();
            assert_eq!(
                SpotifyApiError::from(err_librespot).status,
                status,
                "case {case}: librespot status lost"
            );
            let mut calls = 0usize;
            let _ = retry_read(|| {
                calls += 1;
                async move { Err::<(), _>(status_error(status)) }
            })
            .await;
            let expected_calls = if matches!(code, 500 | 502 | 503 | 504) {
                3
            } else {
                1
            };
            assert_eq!(calls, expected_calls, "case {case}: code={code}");
        })
        .await;
    }
}
