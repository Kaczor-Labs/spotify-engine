//! Repository-owned Spotify session, device login and native request bridge.
mod api;
mod bridge;
mod catalog;
mod collection;
mod device_login;
mod exit_hook;
mod json;
mod library;
mod metadata;
mod player;
mod playlists;
mod router;
mod search;
mod session;
mod transport;

pub use bridge::{Options, serve};
pub use search::read_hashes_file;
pub use session::{DEFAULT_DEVICE_NAME, SessionConfig, valid_device_name};

/// The account side of the bridge: its sessions and the search hashes they
/// share.
pub struct SpotifyClient {
    sessions: session::Sessions,
    search_hashes: search::SearchHashes,
}

impl SpotifyClient {
    pub fn new(config: SessionConfig, override_hashes: &[String]) -> anyhow::Result<Self> {
        Ok(Self {
            sessions: session::Sessions::new(config, transport::client()?),
            search_hashes: search::SearchHashes::new(override_hashes),
        })
    }

    /// A client for tests that never reach Spotify.
    #[cfg(test)]
    fn for_tests(config: SessionConfig) -> Self {
        Self {
            sessions: session::Sessions::new(config, test_http()),
            search_hashes: search::SearchHashes::new(&[]),
        }
    }
}

/// The HTTP client of every test. Building one loads the system CA store, so
/// the test binary builds one and shares it.
#[cfg(test)]
fn test_http() -> reqwest::Client {
    static HTTP: std::sync::LazyLock<reqwest::Client> =
        std::sync::LazyLock::new(|| transport::client().expect("the HTTP client builds"));
    HTTP.clone()
}

/// Attribution retained in every distributed executable.
pub const LICENSE_NOTICE: &str = include_str!("../../../THIRD_PARTY_NOTICES.md");

/// Bound repository-owned HTTP responses even when Content-Length is absent.
async fn response_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> anyhow::Result<bytes::Bytes> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        anyhow::bail!("Spotify response exceeds the size limit");
    }
    let mut body = bytes::BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            anyhow::bail!("Spotify response exceeds the size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}
