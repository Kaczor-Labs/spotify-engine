//! Private stdio bridge. The shell owns its lifetime; no network listener or
//! authentication tokens are exposed to other local applications.
use super::{SpotifyApiError, device_login::PendingLogin, router, session};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::JoinSet,
};

const MAX_LINE_BYTES: usize = 1_048_576;

#[derive(Deserialize)]
struct Request {
    id: u64,
    command: String,
    #[serde(default)]
    request_id: Option<u64>,
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: Value,
    #[serde(default)]
    body: Value,
}
fn response(id: u64, status: u16, data: Value, error: &str) -> Value {
    json!({"type":"response","id":id,"status":status,"data":data,"error":error})
}
/// A Spotify refusal keeps its own status; anything else is "try again later".
fn failure(id: u64, error: &anyhow::Error) -> Value {
    let status = error
        .downcast_ref::<SpotifyApiError>()
        .map_or(503, |refusal| refusal.status.as_u16());
    response(id, status, Value::Null, &error.to_string())
}
fn route_input(path: &str, query: &Value) -> Result<(String, Vec<(String, String)>)> {
    let url = url::Url::parse(&format!(
        "https://api.spotify.com/v1{}",
        if path.starts_with('/') { path } else { "" }
    ))?;
    let url = if path.starts_with("https://") {
        url::Url::parse(path)?
    } else {
        url
    };
    if url.scheme() != "https"
        || url.host_str() != Some("api.spotify.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !url.path().starts_with("/v1/")
    {
        bail!("Invalid Spotify request path");
    }
    let mut args: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if let Some(query) = query.as_object() {
        for (k, v) in query {
            args.retain(|(key, _)| key != k);
            let value = match v {
                Value::String(v) => v.clone(),
                Value::Array(v) => v
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                Value::Null => continue,
                _ => v.to_string(),
            };
            args.push((k.clone(), value));
        }
    }
    Ok((url.path().trim_start_matches("/v1").into(), args))
}
async fn handle(request: &Request) -> Result<Value> {
    match request.command.as_str() {
        "status" => match session::current().await {
            Ok(_) => Ok(json!({"logged_in":true})),
            Err(session::Unavailable::NoLogin) => Ok(json!({"logged_in":false})),
            Err(reason) => Err(router::unavailable_error(reason)),
        },
        "token" => {
            let session = session::current()
                .await
                .map_err(router::unavailable_error)?;
            let token = session.session().login5().auth_token().await?;
            Ok(json!({"token":token.access_token}))
        }
        "request" => {
            let method = http::Method::from_bytes(request.method.as_bytes())?;
            let (path, query) = route_input(&request.path, &request.query)?;
            let query: Vec<(&str, String)> =
                query.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
            let mut result = router::route(
                &method,
                &path,
                &query,
                (!request.body.is_null()).then_some(&request.body),
            )
            .await?;
            resolve_pages(&mut result, &path, &query);
            Ok(result)
        }
        _ => bail!("Unknown native session command"),
    }
}
// Adapters use internal page markers. Convert these to the same safe URL shape
// understood by the existing QML pagination layer, preserving filters and type.
fn resolve_pages(value: &mut Value, path: &str, query: &[(&str, String)]) {
    match value {
        Value::Object(object) => {
            if let Some(next) = object
                .get("next")
                .and_then(Value::as_str)
                .filter(|v| v.starts_with("internal://"))
            {
                let marker = url::Url::parse(next).expect("internal pagination marker");
                let mut next = url::Url::parse(&format!("https://api.spotify.com/v1{path}"))
                    .expect("validated path");
                let offsets: Vec<_> = marker
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                {
                    let mut params = next.query_pairs_mut();
                    for (key, val) in query {
                        if *key != "offset" && *key != "after" {
                            params.append_pair(key, val);
                        }
                    }
                    for (key, val) in offsets {
                        params.append_pair(&key, &val);
                    }
                    if marker.host_str() == Some("following") {
                        if let Some(after) = object.get("cursors").and_then(|v| v["after"].as_str())
                        {
                            params.append_pair("after", after);
                        }
                    }
                }
                object.insert("next".into(), Value::String(next.into()));
            }
            for (key, child) in object.iter_mut() {
                let child_path = if key == "tracks"
                    && path.starts_with("/albums/")
                    && !path.ends_with("/tracks")
                {
                    format!("{path}/tracks")
                } else if key == "episodes"
                    && path.starts_with("/shows/")
                    && !path.ends_with("/episodes")
                {
                    format!("{path}/episodes")
                } else {
                    path.into()
                };
                resolve_pages(child, &child_path, query);
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_pages(item, path, query);
            }
        }
        _ => {}
    }
}
/// How the bridge runs for one host.
pub struct Options {
    pub session: session::SessionConfig,
    /// Exit after this long with no request in flight; zero never exits.
    pub idle_timeout: Duration,
}

pub async fn serve(options: Options) -> Result<()> {
    session::configure(options.session);
    serve_io(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        options.idle_timeout,
    )
    .await
}

/// Reads newline-terminated requests holding at most [`MAX_LINE_BYTES`].
/// State lives here, not in the future, so a cancelled `next` loses nothing.
#[derive(Default)]
struct LineReader {
    line: Vec<u8>,
    oversized: bool,
}

impl LineReader {
    /// `Some(None)` is a line that was too long and was discarded.
    async fn next<R: tokio::io::AsyncBufRead + Unpin>(
        &mut self,
        input: &mut R,
    ) -> std::io::Result<Option<Option<Vec<u8>>>> {
        loop {
            let chunk = input.fill_buf().await?;
            if chunk.is_empty() {
                let oversized = std::mem::take(&mut self.oversized);
                return Ok(match std::mem::take(&mut self.line) {
                    _ if oversized => Some(None),
                    line if line.is_empty() => None,
                    line => Some(Some(line)),
                });
            }
            let end = chunk.iter().position(|&byte| byte == b'\n');
            let part = &chunk[..end.unwrap_or(chunk.len())];
            if !self.oversized && self.line.len() + part.len() <= MAX_LINE_BYTES {
                self.line.extend_from_slice(part);
            } else {
                self.oversized = true;
                self.line = Vec::new();
            }
            let used = end.map_or(chunk.len(), |end| end + 1);
            input.consume(used);
            if end.is_some() {
                let line = std::mem::take(&mut self.line);
                return Ok(Some((!std::mem::take(&mut self.oversized)).then_some(line)));
            }
        }
    }
}

async fn serve_io<R, W>(input: R, mut output: W, idle_timeout: Duration) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let mut bytes = serde_json::to_vec(&message)?;
            bytes.push(b'\n');
            output.write_all(&bytes).await?;
            output.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let mut input = input;
    let mut reader = LineReader::default();
    let mut jobs = JoinSet::new();
    let mut aborts = std::collections::HashMap::<u64, tokio::task::AbortHandle>::new();
    let idle = |from: tokio::time::Instant| from + idle_timeout;
    let mut idle_at = idle(tokio::time::Instant::now());
    loop {
        let line = tokio::select! {
            line = reader.next(&mut input) => line?,
            _ = jobs.join_next(), if !jobs.is_empty() => {
                idle_at = idle(tokio::time::Instant::now());
                continue;
            }
            // A host that forgot to close stdin must not keep the session alive.
            _ = tokio::time::sleep_until(idle_at), if !idle_timeout.is_zero() && jobs.is_empty() => {
                log::info!("no request for {}s; exiting", idle_timeout.as_secs());
                break;
            }
        };
        idle_at = idle(tokio::time::Instant::now());
        let Some(line) = line else {
            break;
        };
        let request: Request = match line.as_deref().map(serde_json::from_slice) {
            Some(Ok(request)) => request,
            _ => {
                tx.send(response(0, 400, Value::Null, "Invalid native request"))
                    .await?;
                continue;
            }
        };
        aborts.retain(|_, handle| !handle.is_finished());
        if request.command == "cancel_request" {
            if let Some(handle) = request.request_id.and_then(|id| aborts.remove(&id)) {
                handle.abort();
            }
            tx.send(response(request.id, 200, Value::Null, "")).await?;
            continue;
        }
        if request.command == "cancel" || request.command == "logout" {
            jobs.abort_all();
            while jobs.join_next().await.is_some() {}
            if request.command == "logout" {
                session::forget().await;
            }
            tx.send(response(request.id, 200, json!({"logged_in":false}), ""))
                .await?;
            break; // Also discards every account-specific cache.
        }
        if request.command == "login" {
            jobs.abort_all();
            while jobs.join_next().await.is_some() {}
            super::library::clear_cache().await;
            super::search::clear_cache().await;
            super::playlists::forget_rootlist().await;
            super::metadata::clear_cache();
        }
        if jobs.len() >= 8 {
            tx.send(response(
                request.id,
                503,
                Value::Null,
                "Spotify is busy. Try again.",
            ))
            .await?;
            continue;
        }
        let tx = tx.clone();
        let id = request.id;
        let abort = jobs.spawn(async move {
            let result = if request.command == "login" {
                async {
                    let pending = PendingLogin::start().await?;
                    tx.send(json!({"type":"pairing","id":request.id,"url":pending.url(),"code":pending.code()})).await?;
                    let credentials = pending.finish().await?;
                    session::log_in(credentials).await.map_err(router::unavailable_error)?;
                    Ok(json!({"logged_in":true}))
                }.await
            } else {
                tokio::time::timeout(Duration::from_secs(40), handle(&request)).await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Spotify request timed out")))
            };
            let message = match result {
                Ok(data) => response(request.id,200,data,""),
                Err(error) => failure(request.id, &error),
            };
            let _ = tx.send(message).await;
        });
        aborts.insert(id, abort);
    }
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    drop(tx);
    writer.await??;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn bridge(idle_timeout: u64) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<Result<()>>) {
        let (host, engine) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(engine);
        let served = tokio::spawn(serve_io(
            BufReader::new(read),
            write,
            Duration::from_secs(idle_timeout),
        ));
        (host, served)
    }

    async fn exits_within(seconds: u64, served: tokio::task::JoinHandle<Result<()>>) {
        tokio::time::timeout(Duration::from_secs(seconds), served)
            .await
            .expect("the bridge must exit")
            .unwrap()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_bridge_exits_cleanly_while_stdin_stays_open() {
        let (host, served) = bridge(300);
        tokio::time::sleep(Duration::from_secs(299)).await;
        assert!(!served.is_finished(), "still inside the idle window");
        exits_within(2, served).await;
        drop(host);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_restarts_the_idle_window() {
        let (mut host, served) = bridge(300);
        tokio::time::sleep(Duration::from_secs(200)).await;
        host.write_all(b"not json\n").await.unwrap();
        tokio::time::sleep(Duration::from_secs(299)).await;
        assert!(!served.is_finished(), "the request restarted the window");
        exits_within(2, served).await;
        let mut reply = String::new();
        BufReader::new(host).read_line(&mut reply).await.unwrap();
        assert!(reply.contains(r#""status":400"#), "{reply}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_idle_timeout_waits_for_stdin_to_close() {
        let (host, served) = bridge(0);
        tokio::time::sleep(Duration::from_secs(86_400)).await;
        assert!(!served.is_finished(), "zero disables the idle exit");
        drop(host);
        exits_within(1, served).await;
    }

    async fn oversized_then(tail: &'static [u8]) -> Vec<String> {
        let (host, served) = bridge(0);
        let (read, mut write) = tokio::io::split(host);
        let writer = tokio::spawn(async move {
            write
                .write_all(&vec![b'x'; MAX_LINE_BYTES + 10])
                .await
                .unwrap();
            write.write_all(tail).await.unwrap();
            write.shutdown().await.unwrap();
        });
        let mut replies = Vec::new();
        let mut lines = BufReader::new(read).lines();
        let read_all = async {
            while let Some(line) = lines.next_line().await.unwrap() {
                replies.push(line);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), read_all)
            .await
            .expect("the bridge must keep reading and then close");
        writer.await.unwrap();
        exits_within(1, served).await;
        replies
    }

    #[tokio::test]
    async fn an_oversized_line_gets_a_400_and_the_next_request_still_works() {
        let replies = oversized_then(b"\n{\"id\":7,\"command\":\"cancel_request\"}\n").await;
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert!(replies[0].contains(r#""status":400"#), "{}", replies[0]);
        assert!(
            replies[1].contains(r#""id":7"#) && replies[1].contains(r#""status":200"#),
            "{}",
            replies[1]
        );
    }

    #[tokio::test]
    async fn an_oversized_stream_without_a_newline_gets_a_400_and_ends() {
        let replies = oversized_then(b"").await;
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(replies[0].contains(r#""status":400"#), "{}", replies[0]);
    }
    #[test]
    fn a_refused_login_keeps_its_status() {
        use session::Unavailable::{NoLogin, NotPremium, Offline};
        let reply = |reason| failure(7, &router::unavailable_error(reason));
        assert_eq!(
            reply(NotPremium),
            json!({"type":"response","id":7,"status":403,"data":null,
                   "error":"403 Forbidden: Spotify Premium is required"})
        );
        assert_eq!(reply(NoLogin)["status"], 401);
        assert_eq!(reply(Offline)["status"], 503);
        assert_eq!(failure(7, &anyhow::anyhow!("timed out"))["status"], 503);
    }
    #[test]
    fn pagination_is_local_and_preserves_query() {
        let (path, query) = route_input(
            "https://api.spotify.com/v1/me/tracks?offset=30",
            &json!({"limit":30}),
        )
        .unwrap();
        assert_eq!(path, "/me/tracks");
        assert!(query.contains(&("offset".into(), "30".into())));
        assert!(query.contains(&("limit".into(), "30".into())));
        assert!(route_input("https://evil.test/v1/me", &Value::Null).is_err());
    }
    #[test]
    fn next_page_keeps_filters_and_following_cursor() {
        let mut page = json!({"next":"internal://page?offset=30"});
        resolve_pages(
            &mut page,
            "/search",
            &[
                ("q", "a & b".into()),
                ("type", "track".into()),
                ("offset", "0".into()),
            ],
        );
        let (path, args) = route_input(page["next"].as_str().unwrap(), &Value::Null).unwrap();
        assert_eq!(path, "/search");
        assert!(args.contains(&("offset".into(), "30".into())));
        assert!(args.contains(&("q".into(), "a & b".into())));
        let mut page = json!({"artists":{"next":"internal://following","cursors":{"after":"abc"}}});
        resolve_pages(&mut page, "/me/following", &[]);
        assert!(
            page["artists"]["next"]
                .as_str()
                .unwrap()
                .ends_with("?after=abc")
        );
    }
}
