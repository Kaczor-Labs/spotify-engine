//! Bounded download of one Soloist archive.
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// How long the server may send nothing. A renewal runs before a playback
/// start, so a dead server must not hold up a build that still works. A slow
/// download that moves on is left alone.
const SILENCE_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct Fetched {
    pub sha256: String,
    pub etag: Option<String>,
    /// The server's `Last-Modified` in Unix seconds.
    pub last_modified: Option<u64>,
}

/// An ETag that is safe to store and to send back in `If-None-Match`.
fn clean_etag(value: Option<&http::HeaderValue>) -> Option<String> {
    let value = value?.to_str().ok()?;
    (value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b','))
    .then(|| value.to_string())
}

/// The next answer of the server, unless it stays silent for [`SILENCE_LIMIT`].
async fn unless_silent<T>(answer: impl Future<Output = reqwest::Result<T>>) -> Result<T> {
    match tokio::time::timeout(SILENCE_LIMIT, answer).await {
        Ok(answer) => Ok(answer?),
        Err(_) => bail!("it sent nothing for {}s", SILENCE_LIMIT.as_secs()),
    }
}

/// Downloads `url` into the new file `dest` and returns its SHA-256. `None`
/// means the server still has one of `known_etags`. A body larger than
/// `limit` is refused, announced or not. It all may take `time_limit`.
pub async fn download(
    url: &str,
    dest: &Path,
    limit: u64,
    known_etags: &[&str],
    time_limit: Duration,
    https_only: bool,
) -> Result<Option<Fetched>> {
    let client = crate::platform::http_client(time_limit, https_only)?;
    let mut request = client.get(url);
    if !known_etags.is_empty() {
        request = request.header(http::header::IF_NONE_MATCH, known_etags.join(", "));
    }
    let mut response = unless_silent(request.send())
        .await
        .context("could not reach the Soloist build server")?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if response.status() != reqwest::StatusCode::OK {
        bail!(
            "the Soloist build server answered HTTP {}",
            response.status().as_u16()
        );
    }
    let too_large = || anyhow::anyhow!("the Soloist archive is larger than {limit} bytes");
    let announced = response.content_length();
    if announced.is_some_and(|size| size > limit) {
        return Err(too_large());
    }
    let etag = clean_etag(response.headers().get(http::header::ETAG));
    let last_modified = response
        .headers()
        .get(http::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| age.as_secs());

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .with_context(|| format!("could not write {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = unless_silent(response.chunk())
        .await
        .context("the Soloist download was interrupted")?
    {
        size += chunk.len() as u64;
        if size > limit {
            return Err(too_large());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)?;
    }
    if announced.is_some_and(|expected| expected != size) {
        bail!("the Soloist download was cut short");
    }
    file.sync_all()?;
    Ok(Some(Fetched {
        sha256: hex::encode(hasher.finalize()),
        etag,
        last_modified,
    }))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::private::test_dir;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TIME_LIMIT: Duration = Duration::from_secs(60);

    /// One canned file behind a loopback HTTP server.
    #[derive(Clone)]
    pub struct Published {
        pub body: Vec<u8>,
        pub etag: &'static str,
        pub last_modified: &'static str,
        /// Send the body without `Content-Length`.
        pub unannounced: bool,
    }

    /// The address of a loopback server that takes connections, sends `head`
    /// on each and then stays silent.
    pub async fn silent_server(head: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.write_all(head.as_bytes()).await;
                open.push(socket);
            }
        });
        url
    }

    /// Runs `ask` against a loopback server that sends `head` and then one
    /// byte of the body every `gap`, on a paused clock. Gives the result and
    /// the time it took. An idle paused clock jumps, also while a byte is on
    /// its way, so this never idles and moves it once the byte is in `file`.
    pub async fn dripped<T>(
        head: &'static str,
        gap: Duration,
        file: &Path,
        ask: impl AsyncFnOnce(String) -> T,
    ) -> (T, Duration) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let started = tokio::time::Instant::now();
        let drip = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(head.as_bytes()).await.unwrap();
            for size in 1.. {
                let _ = socket.write_all(b"x").await;
                while std::fs::metadata(file).map_or(0, |file| file.len()) < size {
                    tokio::task::yield_now().await;
                }
                tokio::time::advance(gap).await;
            }
        };
        tokio::select! {
            biased;
            result = ask(url) => (result, started.elapsed()),
            () = drip => unreachable!("the server drips on"),
            () = async { loop { tokio::task::yield_now().await } } => {
                unreachable!("it never idles")
            }
        }
    }

    pub struct Server {
        pub url: String,
        pub published: Arc<Mutex<Published>>,
        pub requests: Arc<Mutex<Vec<String>>>,
    }

    pub async fn server(published: Published) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let published = Arc::new(Mutex::new(published));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (shared, seen) = (published.clone(), requests.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).to_lowercase();
                seen.lock().unwrap().push(request.clone());
                let file = shared.lock().unwrap().clone();
                let known = request
                    .lines()
                    .any(|line| line.starts_with("if-none-match:") && line.contains(file.etag));
                let head = if known {
                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    let length = if file.unannounced {
                        String::new()
                    } else {
                        format!("Content-Length: {}\r\n", file.body.len())
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nETag: {}\r\nLast-Modified: {}\r\n{length}Connection: close\r\n\r\n",
                        file.etag, file.last_modified
                    )
                };
                let _ = socket.write_all(head.as_bytes()).await;
                if !known {
                    let _ = socket.write_all(&file.body).await;
                }
                let _ = socket.shutdown().await;
            }
        });
        Server {
            url,
            published,
            requests,
        }
    }

    fn published(body: Vec<u8>) -> Published {
        Published {
            body,
            etag: "\"v1\"",
            last_modified: "Fri, 04 Dec 2026 18:29:28 GMT",
            unannounced: false,
        }
    }

    #[tokio::test]
    async fn a_download_is_hashed_and_keeps_the_server_dates() {
        let root = test_dir("fetch");
        let server = server(published(b"abc".to_vec())).await;
        let fetched = download(&server.url, &root.join("a"), 10, &[], TIME_LIMIT, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fetched.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(fetched.etag.as_deref(), Some("\"v1\""));
        assert_eq!(fetched.last_modified, Some(1_796_408_968));
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"abc");

        let unchanged = download(
            &server.url,
            &root.join("b"),
            10,
            &["\"v0\"", "\"v1\""],
            TIME_LIMIT,
            false,
        )
        .await
        .unwrap();
        assert!(unchanged.is_none(), "a known ETag answers 304");
        assert!(!root.join("b").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_download_that_moves_on_is_left_alone() {
        let root = test_dir("fetch-slow");
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n";
        let file = root.join("a");
        let ask = async |url: String| download(&url, &file, 10, &[], TIME_LIMIT, false).await;
        let (fetched, took) = dripped(head, Duration::from_secs(6), &file, ask).await;
        assert!(fetched.unwrap().is_some());
        assert!(took > SILENCE_LIMIT, "longer than one silence: {took:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_archive_over_the_limit_is_refused_announced_or_not() {
        let root = test_dir("fetch-limit");
        let mut file = published(vec![7u8; 2000]);
        let announced = server(file.clone()).await;
        assert!(
            download(
                &announced.url,
                &root.join("a"),
                1000,
                &[],
                TIME_LIMIT,
                false
            )
            .await
            .is_err()
        );
        assert!(!root.join("a").exists(), "refused before a byte is written");

        file.unannounced = true;
        let unannounced = server(file).await;
        let error = download(
            &unannounced.url,
            &root.join("b"),
            1000,
            &[],
            TIME_LIMIT,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("larger than 1000"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_release_over_plain_http_is_refused_before_any_request() {
        let root = test_dir("fetch-https");
        let server = server(published(b"abc".to_vec())).await;
        let refused = download(&server.url, &root.join("a"), 10, &[], TIME_LIMIT, true).await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(server.requests.lock().unwrap().is_empty());
        assert!(!root.join("a").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_etag_that_could_break_a_header_is_dropped() {
        let header = |value: &'static str| http::HeaderValue::from_static(value);
        assert_eq!(
            clean_etag(Some(&header("\"abc\""))).as_deref(),
            Some("\"abc\"")
        );
        assert_eq!(clean_etag(Some(&header("\"a\", \"b\""))), None);
        assert_eq!(clean_etag(None), None);
    }
}
