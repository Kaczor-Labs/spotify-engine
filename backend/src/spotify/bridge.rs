//! Private stdio bridge. The shell owns its lifetime; no network listener or
//! authentication tokens are exposed to other local applications.
use super::api::{Query, SpotifyApiError, api_error};
use super::session::{SessionConfig, Unavailable};
use super::{SpotifyClient, device_login::PendingLogin, exit_hook, router};
use anyhow::{Result, anyhow};
use futures::future::{BoxFuture, FutureExt};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    task::{AbortHandle, JoinSet},
};

const MAX_LINE_BYTES: usize = 1_048_576;
const MAX_JOBS: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
/// How long a stop signal waits for a clean end.
const STOP_WAIT: Duration = Duration::from_secs(2);
const WEB_API: &str = "https://api.spotify.com/v1";

/// One request line, by its `command` field.
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    Status,
    Token,
    Request(WebRequest),
    Login,
    Logout,
    CancelRequest { request_id: Option<u64> },
}

#[derive(Deserialize)]
struct WebRequest {
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: Value,
    #[serde(default)]
    body: Value,
}

/// The id and command of a line. A line that is no request answers as id 0;
/// a request with a command this bridge does not know keeps its id.
fn parse(line: Option<&[u8]>) -> Result<(u64, Command), (u64, &'static str)> {
    let request: Value = line
        .and_then(|line| serde_json::from_slice(line).ok())
        .ok_or((0, "Invalid native request"))?;
    let id = request["id"]
        .as_u64()
        .ok_or((0, "Invalid native request"))?;
    let command =
        Command::deserialize(request).map_err(|_| (id, "Unknown native session command"))?;
    Ok((id, command))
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

/// The route path and query of a request: a path under the Web API, or a
/// full Web API address such as a page's `next`. Any other path is the
/// host's mistake, so it answers 400.
fn route_input(path: &str, query: &Value) -> Result<(String, Vec<(String, String)>)> {
    let invalid = || api_error(StatusCode::BAD_REQUEST, "Invalid Spotify request path");
    let url = if path.starts_with('/') {
        url::Url::parse(&format!("{WEB_API}{path}"))
    } else {
        url::Url::parse(path)
    }
    .map_err(|_| invalid())?;
    let route = url
        .path()
        .strip_prefix("/v1")
        .filter(|route| route.starts_with('/'));
    let Some(route) = route.filter(|_| {
        url.scheme() == "https"
            && url.host_str() == Some("api.spotify.com")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
    }) else {
        return Err(invalid());
    };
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
    Ok((route.to_string(), args))
}

async fn status(client: Arc<SpotifyClient>) -> Result<Value> {
    match client.sessions.current().await {
        Ok(_) => Ok(json!({"logged_in":true})),
        Err(Unavailable::NoLogin) => Ok(json!({"logged_in":false})),
        Err(reason) => Err(SpotifyApiError::from(reason).into()),
    }
}

async fn token(client: Arc<SpotifyClient>) -> Result<Value> {
    let session = client
        .sessions
        .current()
        .await
        .map_err(SpotifyApiError::from)?;
    let token = session.session().login5().auth_token().await?;
    Ok(json!({"token":token.access_token}))
}

async fn web_request(client: Arc<SpotifyClient>, request: WebRequest) -> Result<Value> {
    let method = http::Method::from_bytes(request.method.as_bytes())
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "Invalid request method"))?;
    let (path, query) = route_input(&request.path, &request.query)?;
    let body = (!request.body.is_null()).then_some(&request.body);
    router::route(&client, &method, &path, Query::new(&query), body).await
}

async fn log_in(client: Arc<SpotifyClient>, tx: mpsc::Sender<Value>, id: u64) -> Result<Value> {
    let pending = PendingLogin::start().await?;
    tx.send(json!({"type":"pairing","id":id,"url":pending.url(),"code":pending.code()}))
        .await?;
    let credentials = pending.finish().await?;
    client
        .sessions
        .log_in(credentials)
        .await
        .map_err(SpotifyApiError::from)?;
    Ok(json!({"logged_in":true}))
}

fn timed(
    job: impl Future<Output = Result<Value>> + Send + 'static,
) -> BoxFuture<'static, Result<Value>> {
    Box::pin(async move {
        tokio::time::timeout(REQUEST_TIMEOUT, job)
            .await
            .unwrap_or_else(|_| Err(anyhow!("Spotify request timed out")))
    })
}

/// The requests in flight, by id.
#[derive(Default)]
struct InFlight {
    jobs: JoinSet<()>,
    handles: HashMap<u64, AbortHandle>,
}

impl InFlight {
    /// Starts `job` as request `id`, unless that id still runs or too many do.
    fn start(
        &mut self,
        id: u64,
        job: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), (u16, &'static str)> {
        while self.jobs.try_join_next().is_some() {}
        self.handles.retain(|_, handle| !handle.is_finished());
        if self.handles.contains_key(&id) {
            return Err((409, "A request with this id is still running"));
        }
        if self.handles.len() >= MAX_JOBS {
            return Err((503, "Spotify is busy. Try again."));
        }
        self.handles.insert(id, self.jobs.spawn(job));
        Ok(())
    }

    fn cancel(&mut self, id: u64) {
        if let Some(handle) = self.handles.remove(&id) {
            handle.abort();
        }
    }

    /// Stops every request and returns the ids of those that did not answer.
    async fn abort_all(&mut self) -> Vec<u64> {
        self.jobs.abort_all();
        let mut aborted = Vec::new();
        while let Some(ended) = self.jobs.join_next().await {
            aborted.extend(ended.err().map(|error| error.id()));
        }
        let mut unanswered: Vec<u64> = self
            .handles
            .drain()
            .filter(|(_, handle)| aborted.contains(&handle.id()))
            .map(|(id, _)| id)
            .collect();
        unanswered.sort_unstable();
        unanswered
    }
}

/// How the bridge runs for one host.
pub struct Options {
    pub session: SessionConfig,
    /// `searchDesktop` hashes tried before the built-in ones.
    pub search_hashes: Vec<String>,
    /// Exit after this long with no request in flight; zero never exits.
    pub idle_timeout: Duration,
}

pub async fn serve(options: Options) -> Result<()> {
    let client = SpotifyClient::new(options.session, &options.search_hashes)?;
    let stop = stop_signal()?.shared();
    let served = serve_io(
        Arc::new(client),
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        options.idle_timeout,
        stop.clone(),
    );
    let ended = tokio::select! {
        served = served => served,
        // A host that does not read its pipe must not keep the process alive.
        () = async { stop.await; tokio::time::sleep(STOP_WAIT).await } => Ok(()),
    };
    // The process exits next, by its own will, maybe with a connect cut short.
    exit_hook::disarm();
    ended
}

/// Resolves on SIGTERM, SIGINT or SIGHUP, so requests and the session end
/// cleanly.
fn stop_signal() -> Result<impl Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = hangup.recv() => {}
        }
    })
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

/// Stops every request for a login or logout and answers each one, so the
/// host does not wait for it.
async fn stop_requests(in_flight: &mut InFlight, tx: &mpsc::Sender<Value>) -> Result<()> {
    for id in in_flight.abort_all().await {
        let error = "Stopped by a login or logout";
        tx.send(response(id, 503, Value::Null, error)).await?;
    }
    Ok(())
}

async fn serve_io<R, W>(
    client: Arc<SpotifyClient>,
    input: R,
    mut output: W,
    idle_timeout: Duration,
    stop: impl Future<Output = ()>,
) -> Result<()>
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
    let mut in_flight = InFlight::default();
    let idle = |from: tokio::time::Instant| from + idle_timeout;
    let mut idle_at = idle(tokio::time::Instant::now());
    tokio::pin!(stop);
    loop {
        let line = tokio::select! {
            () = &mut stop => break,
            line = reader.next(&mut input) => line?,
            _ = in_flight.jobs.join_next(), if !in_flight.jobs.is_empty() => {
                idle_at = idle(tokio::time::Instant::now());
                continue;
            }
            // A host that forgot to close stdin must not keep the session alive.
            _ = tokio::time::sleep_until(idle_at), if !idle_timeout.is_zero() && in_flight.jobs.is_empty() => {
                log::info!("no request for {}s; exiting", idle_timeout.as_secs());
                break;
            }
        };
        idle_at = idle(tokio::time::Instant::now());
        let Some(line) = line else {
            break;
        };
        let (id, command) = match parse(line.as_deref()) {
            Ok(request) => request,
            Err((id, error)) => {
                tx.send(response(id, 400, Value::Null, error)).await?;
                continue;
            }
        };
        let job = match command {
            Command::CancelRequest { request_id } => {
                if let Some(request_id) = request_id {
                    in_flight.cancel(request_id);
                }
                tx.send(response(id, 200, Value::Null, "")).await?;
                continue;
            }
            Command::Logout => {
                stop_requests(&mut in_flight, &tx).await?;
                client.sessions.forget().await;
                tx.send(response(id, 200, json!({"logged_in":false}), ""))
                    .await?;
                break;
            }
            Command::Login => {
                stop_requests(&mut in_flight, &tx).await?;
                Box::pin(log_in(client.clone(), tx.clone(), id))
            }
            Command::Status => timed(status(client.clone())),
            Command::Token => timed(token(client.clone())),
            Command::Request(request) => timed(web_request(client.clone(), request)),
        };
        let reply = tx.clone();
        let started = in_flight.start(id, async move {
            let message = match job.await {
                Ok(data) => response(id, 200, data, ""),
                Err(error) => failure(id, &error),
            };
            let _ = reply.send(message).await;
        });
        if let Err((status, error)) = started {
            tx.send(response(id, status, Value::Null, error)).await?;
        }
    }
    in_flight.abort_all().await;
    drop(tx);
    writer.await??;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn bridge(idle_timeout: u64) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<Result<()>>) {
        stoppable_bridge(idle_timeout, std::future::pending())
    }

    fn stoppable_bridge(
        idle_timeout: u64,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<Result<()>>) {
        let (host, engine) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(engine);
        // No test here reaches a session, so this directory is never created.
        let config = SessionConfig {
            state_dir: std::env::temp_dir().join("spotify-engine-bridge-unused"),
            device_name: "Test".into(),
        };
        let client = Arc::new(SpotifyClient::for_tests(config));
        let served = tokio::spawn(serve_io(
            client,
            BufReader::new(read),
            write,
            Duration::from_secs(idle_timeout),
            stop,
        ));
        (host, served)
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_signal_ends_the_bridge_while_stdin_stays_open() {
        let (signal, stop) = tokio::sync::oneshot::channel::<()>();
        let (host, served) = stoppable_bridge(0, async move {
            let _ = stop.await;
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!served.is_finished());
        signal.send(()).unwrap();
        exits_within(1, served).await;
        drop(host);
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
    /// Sends each line and waits for its reply before the next one, because a
    /// closed stdin drops the requests still in flight.
    async fn replies_to(lines: &[&[u8]]) -> Vec<Value> {
        let (host, served) = bridge(0);
        let (read, mut write) = tokio::io::split(host);
        let mut replies = BufReader::new(read).lines();
        let mut answers = Vec::new();
        for line in lines {
            write.write_all(line).await.unwrap();
            write.write_all(b"\n").await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(10), replies.next_line())
                .await
                .expect("the bridge must answer every line")
                .unwrap()
                .expect("the bridge must stay open");
            answers.push(serde_json::from_str(&reply).unwrap());
        }
        write.shutdown().await.unwrap();
        exits_within(1, served).await;
        answers
    }

    #[tokio::test]
    async fn a_line_that_is_no_request_gets_a_400_and_the_bridge_goes_on() {
        let nested = format!(
            r#"{{"id":1,"command":"request","body":{}{}}}"#,
            "[".repeat(10_000),
            "]".repeat(10_000)
        );
        let no_request: [&[u8]; 12] = [
            b"",
            b"not json",
            b"[]",
            b"null",
            b"\xff\xfe",
            b"{\"id\":1,\"command\":\"status\"}\0",
            br#"{"command":"status"}"#,
            br#"{"id":-1,"command":"status"}"#,
            br#"{"id":"7","command":"status"}"#,
            br#"{"id":1.5,"command":"status"}"#,
            br#"{"id":18446744073709551616,"command":"status"}"#,
            nested.as_bytes(),
        ];
        let unknown: [&[u8]; 4] = [
            br#"{"id":5}"#,
            br#"{"id":6,"command":"reboot"}"#,
            br#"{"id":7,"command":"request","method":7}"#,
            br#"{"id":8,"command":"cancel_request","request_id":"x"}"#,
        ];
        let mut lines = no_request.to_vec();
        lines.extend(unknown);
        lines.push(br#"{"id":9,"command":"cancel_request","request_id":18446744073709551615}"#);
        let replies = replies_to(&lines).await;
        for reply in &replies[..no_request.len()] {
            assert_eq!(
                (&reply["id"], &reply["status"], &reply["error"]),
                (&json!(0), &json!(400), &json!("Invalid native request")),
                "{reply}"
            );
        }
        for (reply, id) in replies[no_request.len()..].iter().zip(5..=8) {
            assert_eq!(
                (&reply["id"], &reply["status"], &reply["error"]),
                (
                    &json!(id),
                    &json!(400),
                    &json!("Unknown native session command")
                ),
                "{reply}"
            );
        }
        assert_eq!(
            replies.last().unwrap(),
            &json!({"type":"response","id":9,"status":200,"data":null,"error":""})
        );
    }

    #[tokio::test]
    async fn a_request_the_bridge_cannot_route_gets_a_400() {
        let replies = replies_to(&[
            br#"{"id":1,"command":"request","method":"GET","path":"https://evil.test/v1/me"}"#,
            br#"{"id":2,"command":"request","method":"GET","path":"me"}"#,
            br#"{"id":3,"command":"request","method":"GE T","path":"/me"}"#,
            br#"{"id":4,"command":"request"}"#,
        ])
        .await;
        for (reply, id) in replies.iter().zip(1..) {
            assert_eq!(reply["id"], id, "{reply}");
            assert_eq!(reply["status"], 400, "{reply}");
            assert_eq!(reply["data"], Value::Null, "{reply}");
        }
    }

    #[test]
    fn a_request_path_only_reaches_the_web_api() {
        let route = |path: &str| route_input(path, &Value::Null).map(|(route, _)| route);
        assert_eq!(route("/me").unwrap(), "/me");
        assert_eq!(route("https://api.spotify.com/v1/me#top").unwrap(), "/me");
        assert_eq!(
            route("//evil.test/v1/me").unwrap(),
            "//evil.test/v1/me",
            "a path that looks like a host is still only a path"
        );
        for refused in [
            "",
            "me",
            "v1/me",
            "http://api.spotify.com/v1/me",
            "ftp://api.spotify.com/v1/me",
            "file:///v1/me",
            "https://api.spotify.com:8443/v1/me",
            "https://user@api.spotify.com/v1/me",
            "https://:secret@api.spotify.com/v1/me",
            "https://api.spotify.com.evil.test/v1/me",
            "https://evil.test/v1/me",
            "https://evil.test/https://api.spotify.com/v1/me",
            "https://api.spotify.com@evil.test/v1/me",
            "https://api.spotify.com./v1/me",
            "https://accounts.spotify.com/v1/me",
            "https://127.0.0.1/v1/me",
            "https://api.spotify.com/v2/me",
            "https://api.spotify.com/v1",
            "https://api.spotify.com/v1x/me",
            "https://api.spotify.com/v1/../v2/me",
            "https://api.spotify.com/v1/%2e%2e/v2/me",
            "/../v2/me",
            "/..\\..\\v2\\me",
            "/%2e%2e/%2e%2e/etc/passwd",
        ] {
            assert!(route(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_refused_login_keeps_its_status() {
        use Unavailable::{NoLogin, NotPremium, Offline};
        let reply = |reason| failure(7, &SpotifyApiError::from(reason).into());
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
    fn a_next_page_address_comes_back_as_the_same_request_further_on() {
        use super::super::api::{PageUrl, pairs};
        let query = pairs(&[("q", "a & b"), ("type", "track"), ("offset", "0")]);
        let next = PageUrl::new("/search", Query::new(&query)).with("offset", "30");
        let (path, args) = route_input(&next, &Value::Null).unwrap();
        assert_eq!(path, "/search");
        assert_eq!(
            args,
            pairs(&[("q", "a & b"), ("type", "track"), ("offset", "30")])
        );
        let query = pairs(&[("type", "artist"), ("after", "a1")]);
        let next = PageUrl::new("/me/following", Query::new(&query)).with("after", "abc");
        let (path, args) = route_input(&next, &Value::Null).unwrap();
        assert_eq!(path, "/me/following");
        assert_eq!(args, pairs(&[("type", "artist"), ("after", "abc")]));
    }

    #[tokio::test]
    async fn a_running_request_id_is_not_taken_twice() {
        let mut in_flight = InFlight::default();
        assert!(in_flight.start(1, std::future::pending()).is_ok());
        assert_eq!(in_flight.start(1, async {}).unwrap_err().0, 409);
        for id in 2..=MAX_JOBS as u64 {
            assert!(in_flight.start(id, std::future::pending()).is_ok());
        }
        assert_eq!(in_flight.start(99, async {}).unwrap_err().0, 503);
        in_flight.abort_all().await;
        assert!(
            in_flight.start(1, async {}).is_ok(),
            "an aborted id is free"
        );
        in_flight.abort_all().await;
    }

    #[tokio::test]
    async fn a_login_answers_the_requests_it_stops() {
        let mut in_flight = InFlight::default();
        assert!(in_flight.start(1, async {}).is_ok());
        for id in 2..=4 {
            assert!(in_flight.start(id, std::future::pending()).is_ok());
        }
        in_flight.cancel(3);
        while !in_flight.handles[&1].is_finished() {
            tokio::task::yield_now().await;
        }
        let (tx, mut replies) = mpsc::channel(8);
        stop_requests(&mut in_flight, &tx).await.unwrap();
        drop(tx);
        let mut answered = Vec::new();
        while let Some(reply) = replies.recv().await {
            assert_eq!(reply["status"], 503, "{reply}");
            answered.push(reply["id"].clone());
        }
        assert_eq!(answered, [2, 4], "1 answered itself and 3 was cancelled");
    }

    #[tokio::test]
    async fn finished_and_cancelled_requests_free_their_slots() {
        let mut in_flight = InFlight::default();
        for id in 1..=MAX_JOBS as u64 {
            assert!(in_flight.start(id, async {}).is_ok());
        }
        while !in_flight.handles.values().all(AbortHandle::is_finished) {
            tokio::task::yield_now().await;
        }
        for id in 1..=MAX_JOBS as u64 {
            assert!(
                in_flight.start(id, std::future::pending()).is_ok(),
                "a finished request still takes a slot"
            );
        }
        for id in 1..=MAX_JOBS as u64 {
            in_flight.cancel(id);
        }
        assert!(
            in_flight.start(99, async {}).is_ok(),
            "a cancelled request still takes a slot"
        );
        in_flight.abort_all().await;
    }

    #[test]
    fn prop_route_input_rejects_foreign_origins_with_400() {
        use crate::prop;

        const SCHEMES: &[&str] = &["http", "https", "ftp", "file", "ws"];
        const HOSTS: &[&str] = &[
            "api.spotify.com",
            "evil.example",
            "api.spotify.com.evil",
            "127.0.0.1",
            "accounts.spotify.com",
        ];
        const AUTH: &[&str] = &["", "user@", "user:pass@"];
        const PORTS: &[&str] = &["", ":443", ":8080"];
        const PATHS: &[&str] = &["/v1/me", "/v1/tracks/1", "/v2/me", "/me", "/v1"];

        prop::check("bridge_route_input", |rng, case| {
            let scheme = *prop::pick(rng, SCHEMES);
            let auth = *prop::pick(rng, AUTH);
            let host = *prop::pick(rng, HOSTS);
            let port = *prop::pick(rng, PORTS);
            let path = *prop::pick(rng, PATHS);
            let full = format!("{scheme}://{auth}{host}{port}{path}");
            let valid = scheme == "https"
                && auth.is_empty()
                && host == "api.spotify.com"
                && port != ":8080"
                && path.starts_with("/v1/");
            match route_input(&full, &Value::Null) {
                Ok((route, _)) => {
                    assert!(valid, "case {case}: unexpectedly accepted {full:?}");
                    assert!(route.starts_with('/'), "case {case}: {route:?}");
                }
                Err(error) => {
                    assert!(!valid, "case {case}: unexpectedly rejected {full:?}");
                    let status = error.downcast_ref::<SpotifyApiError>().map(|e| e.status);
                    assert_eq!(
                        status,
                        Some(StatusCode::BAD_REQUEST),
                        "case {case}: invalid path must be 400, not 503"
                    );
                }
            }
        });
    }

    #[test]
    fn prop_parse_preserves_id_for_unknown_command_and_uses_0_otherwise() {
        use crate::prop;
        use rand::Rng;

        prop::check("bridge_parse", |rng, case| {
            let id: u64 = rng.random();
            let unknown = format!("unknown_{}", prop::spotify_id(rng, 10));
            let line = serde_json::to_vec(&json!({"id": id, "command": unknown})).unwrap();
            assert_eq!(parse(Some(&line)).err().map(|(got, _)| got), Some(id));

            let malformed = prop::hostile_string(rng, 32);
            if serde_json::from_str::<Value>(&malformed).is_err() {
                assert_eq!(
                    parse(Some(malformed.as_bytes())).err().map(|(got, _)| got),
                    Some(0),
                    "case {case}"
                );
            }
        });
    }
}
