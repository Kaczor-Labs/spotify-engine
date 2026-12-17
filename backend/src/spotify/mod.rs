//! Repository-owned Spotify session, device login and native request bridge.
mod api;
mod bridge;
mod catalog;
mod collection;
mod device_login;
pub(crate) mod json;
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

    /// A client for tests that never reach Spotify. Building an HTTP client
    /// loads the system CA store, so the test binary builds one and shares it.
    #[cfg(test)]
    fn for_tests(config: SessionConfig) -> Self {
        static HTTP: std::sync::LazyLock<reqwest::Client> =
            std::sync::LazyLock::new(|| transport::client().expect("the HTTP client builds"));
        Self {
            sessions: session::Sessions::new(config, HTTP.clone()),
            search_hashes: search::SearchHashes::new(&[]),
        }
    }
}

/// Attribution retained in every distributed executable.
pub const LICENSE_NOTICE: &str = r#"# Third-party notices

The native Spotify JSON adapters in `backend/src/spotify/` contain code adapted
from spotatui commit `2987067afb54f79c79406f3d5fce0e4797d269ae`.
This code is maintained locally; spotatui is not a build or runtime dependency.
Protocol transport, device login and process integration are implemented here.

Source: https://github.com/LargeModGames/spotatui

MIT License

Copyright (c) 2021 Alexander Keliris
Copyright (c) 2025 LargeModGames

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"#;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_printed_notice_is_the_notice_file() {
        assert_eq!(
            LICENSE_NOTICE.trim_end(),
            include_str!("../../../THIRD_PARTY_NOTICES.md").trim_end()
        );
    }
}
