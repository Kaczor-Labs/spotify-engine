//! Spotify device authorization owned by this repository. No callback listener,
//! developer dashboard or user-supplied client ID is involved.
use anyhow::{Context, Result, bail};
use librespot_core::authentication::Credentials;
use serde::Deserialize;
use std::time::Duration;
use tokio::time::Instant;

// The existing librespot desktop identity, also used by its session token provider.
const PLAYER_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const SCOPES: &str = "streaming user-read-playback-state user-modify-playback-state user-read-currently-playing user-library-read user-read-private";
#[derive(Deserialize)]
struct Authorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}
fn default_interval() -> u64 {
    5
}
#[derive(Deserialize)]
struct TokenReply {
    access_token: Option<String>,
    error: Option<String>,
}

/// What Spotify says when asked whether the user has approved the code.
#[derive(Debug, PartialEq)]
enum Answer {
    Approved(String),
    NotYet,
    SlowDown,
}

pub struct PendingLogin {
    client: reqwest::Client,
    auth: Authorization,
    deadline: Instant,
}
impl PendingLogin {
    pub fn url(&self) -> &str {
        self.auth
            .verification_uri_complete
            .as_deref()
            .unwrap_or(&self.auth.verification_uri)
    }
    pub fn code(&self) -> &str {
        &self.auth.user_code
    }
    pub async fn start() -> Result<Self> {
        let client = crate::platform::http_client(Duration::from_secs(20), true)?;
        let response = client
            .post("https://accounts.spotify.com/oauth2/device/authorize")
            .form(&[("client_id", PLAYER_CLIENT_ID), ("scope", SCOPES)])
            .send()
            .await
            .context("Could not reach Spotify sign-in")?;
        if !response.status().is_success() {
            bail!(
                "Spotify sign-in returned HTTP {}",
                response.status().as_u16()
            );
        }
        let auth: Authorization =
            serde_json::from_slice(&super::response_bytes(response, 64 * 1024).await?)
                .context("Spotify returned an invalid sign-in prompt")?;
        validate_url(
            auth.verification_uri_complete
                .as_deref()
                .unwrap_or(&auth.verification_uri),
        )?;
        if auth.device_code.is_empty()
            || auth.user_code.is_empty()
            || auth.user_code.len() > 32
            || !auth
                .user_code
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || auth.expires_in == 0
            || auth.interval > 3600
        {
            bail!("Spotify returned an incomplete sign-in prompt");
        }
        let deadline = Instant::now() + Duration::from_secs(auth.expires_in.min(3600));
        Ok(Self {
            client,
            auth,
            deadline,
        })
    }
    pub async fn finish(self) -> Result<Credentials> {
        let ask = || ask(&self.client, TOKEN_URL, &self.auth.device_code);
        let token = approval(self.auth.interval.max(1), self.deadline, ask).await?;
        Ok(Credentials::with_access_token(token))
    }
}

/// Asks every `interval` seconds until the user has approved or the code
/// expires at `deadline`, and returns the access token.
async fn approval<F>(
    mut interval: u64,
    deadline: Instant,
    mut ask: impl FnMut() -> F,
) -> Result<String>
where
    F: Future<Output = Result<Answer>>,
{
    loop {
        if Instant::now() + Duration::from_secs(interval) >= deadline {
            bail!("Sign-in expired. Log in again.");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        match ask().await? {
            Answer::Approved(token) => return Ok(token),
            Answer::NotYet => {}
            Answer::SlowDown => interval = interval.saturating_add(5),
        }
    }
}

/// Asks once. The code outlives a network fault and a failing server, so
/// neither ends the sign-in; a request that timed out also slows the next
/// ones down, as RFC 8628 section 3.5 wants.
async fn ask(client: &reqwest::Client, url: &str, device_code: &str) -> Result<Answer> {
    let unreachable = |error: reqwest::Error| {
        log::warn!("sign-in could not reach Spotify and goes on: {error}");
        if error.is_timeout() {
            Answer::SlowDown
        } else {
            Answer::NotYet
        }
    };
    let sent = client
        .post(url)
        .form(&[
            ("client_id", PLAYER_CLIENT_ID),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device_code),
        ])
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) => return Ok(unreachable(error)),
    };
    let status = response.status();
    if status.is_server_error() {
        log::warn!("sign-in got HTTP {} and goes on", status.as_u16());
        return Ok(Answer::NotYet);
    }
    let body = match super::response_bytes(response, 64 * 1024).await {
        Ok(body) => body,
        Err(error) => return error.downcast().map(unreachable),
    };
    let reply: TokenReply =
        serde_json::from_slice(&body).context("Spotify returned an invalid sign-in response")?;
    if status.is_success() {
        return match reply.access_token.filter(|token| !token.is_empty()) {
            Some(token) => Ok(Answer::Approved(token)),
            None => bail!("Spotify did not complete sign-in"),
        };
    }
    match reply.error.as_deref() {
        Some("authorization_pending") => Ok(Answer::NotYet),
        Some("slow_down") => Ok(Answer::SlowDown),
        Some("access_denied") => bail!("Spotify sign-in was declined"),
        Some("expired_token") => bail!("Sign-in expired. Log in again."),
        _ => bail!("Spotify could not complete sign-in. Try again."),
    }
}
fn validate_url(value: &str) -> Result<()> {
    let url = url::Url::parse(value)?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("accounts.spotify.com" | "spotify.com" | "www.spotify.com")
        )
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        bail!("Spotify returned an unexpected sign-in address");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A loopback sign-in server that sends one of `replies` per connection
    /// and hangs up.
    async fn sign_in_server(replies: Vec<String>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"device_code=code") {
                    socket.read_buf(&mut request).await.unwrap();
                }
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        url
    }

    fn reply(status: &str, length: usize, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
    }

    #[tokio::test]
    async fn a_network_fault_or_a_failing_server_does_not_end_the_sign_in() {
        let pending = r#"{"error":"authorization_pending"}"#;
        let declined = r#"{"error":"access_denied"}"#;
        let token = r#"{"access_token":"token"}"#;
        let url = sign_in_server(vec![
            String::new(),
            reply("200 OK", token.len(), &token[..9]),
            reply("502 Bad Gateway", 6, "<html>"),
            reply("400 Bad Request", pending.len(), pending),
            reply("400 Bad Request", declined.len(), declined),
            reply("200 OK", token.len(), token),
        ])
        .await;
        let client = crate::platform::http_client(Duration::from_secs(20), false).unwrap();
        let ask = || ask(&client, &url, "code");
        for fault in [
            "no answer",
            "a cut answer",
            "a failing server",
            "no approval",
        ] {
            assert_eq!(ask().await.ok(), Some(Answer::NotYet), "{fault}");
        }
        let declined = ask().await.unwrap_err().to_string();
        assert!(declined.contains("declined"), "{declined}");
        assert_eq!(ask().await.unwrap(), Answer::Approved("token".into()));
    }

    // The paused clock jumps to the next timer, so nothing really waits.
    #[tokio::test(start_paused = true)]
    async fn a_question_that_times_out_slows_the_next_ones_down() {
        // It takes the connection and never answers.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let client = crate::platform::http_client(Duration::from_secs(20), false).unwrap();
        let answer = ask(&client, &url, "code").await;
        assert_eq!(answer.unwrap(), Answer::SlowDown);
    }

    #[tokio::test(start_paused = true)]
    async fn the_sign_in_asks_until_the_approval_or_the_end_of_the_code() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let mut answers = vec![
            Answer::Approved("token".into()),
            Answer::NotYet,
            Answer::SlowDown,
        ];
        let next = || std::future::ready(Ok(answers.pop().unwrap()));
        assert_eq!(approval(5, deadline, next).await.unwrap(), "token");
        assert_eq!(start.elapsed().as_secs(), 5 + 10 + 10);

        let never = || std::future::ready(Ok(Answer::NotYet));
        let error = approval(5, deadline, never).await.unwrap_err();
        assert!(error.to_string().contains("expired"), "{error}");
        assert!(Instant::now() < deadline, "no question after the end");
    }

    #[test]
    fn sign_in_addresses_must_belong_to_spotify() {
        for url in [
            "https://accounts.spotify.com/pair?code=abc",
            "https://spotify.com/pair",
        ] {
            assert!(validate_url(url).is_ok());
        }
        for url in [
            "http://spotify.com/pair",
            "https://spotify.com.evil.test/pair",
            "https://user@spotify.com/pair",
            "https://spotify.com:123/pair",
        ] {
            assert!(validate_url(url).is_err());
        }
    }
}
