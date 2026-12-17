//! MPRIS2 for a running Spotify Soloist. This process only translates: it
//! reads Soloist's loopback WebSocket and owns one name on the session D-Bus.
mod state;

use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use mpris_server::{
    LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, RootInterface, Server,
    Signal, Time, TrackId, Volume,
    zbus::{Result as ZbusResult, fdo},
};
use serde_json::Value;
use state::{Player, Update, command};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

/// Each failed connect in a row doubles the wait before the next, up to
/// `RETRY_MAX`.
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Soloist's largest frame is a queue of 80 tracks; this is far above it.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Where Soloist's WebSocket is.
pub enum Endpoint {
    Fixed(SocketAddr),
    /// Read `ws.addr` and `ws.port` from Soloist's data directory on every
    /// connect; Soloist rewrites them when it restarts.
    Discover(PathBuf),
}

/// The WebSocket has no authentication, so only `127.0.0.1` is ever dialled.
fn loopback(address: IpAddr, port: u16) -> Result<SocketAddr> {
    if address != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        bail!("Soloist's WebSocket is at {address}; only 127.0.0.1 is accepted");
    }
    if port == 0 {
        bail!("Soloist's WebSocket port is 0");
    }
    Ok(SocketAddr::new(address, port))
}

/// `--ws-url`: `ws://127.0.0.1:<port>` and nothing else.
pub fn parse_ws_url(value: &str) -> Result<SocketAddr> {
    let url = url::Url::parse(value).context("the WebSocket URL is not a URL")?;
    let plain = url.scheme() == "ws"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none();
    let (true, Some(url::Host::Ipv4(address)), Some(port)) = (plain, url.host(), url.port()) else {
        bail!("the WebSocket URL must be ws://127.0.0.1:<port>");
    };
    loopback(IpAddr::V4(address), port)
}

/// The endpoint Soloist wrote to `ws.addr` and `ws.port`.
fn discovered(address: &str, port: &str) -> Result<SocketAddr> {
    loopback(
        address
            .trim()
            .parse()
            .context("ws.addr is not an IP address")?,
        port.trim().parse().context("ws.port is not a port")?,
    )
}

/// Soloist's default data directory on Linux.
pub fn default_soloist_data_dir() -> Result<PathBuf> {
    Ok(crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share")
        .context("HOME is not set; pass --soloist-data-dir")?
        .join("soloist"))
}

fn small_file(path: &Path) -> Result<String> {
    crate::platform::read_bounded_utf8(path, 64)
        .with_context(|| format!("could not read {}", path.display()))
}

impl Endpoint {
    fn resolve(&self) -> Result<SocketAddr> {
        match self {
            Self::Fixed(address) => Ok(*address),
            Self::Discover(dir) => discovered(
                &small_file(&dir.join("ws.addr"))?,
                &small_file(&dir.join("ws.port"))?,
            ),
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct Bridge {
    player: Arc<Mutex<Player>>,
    commands: mpsc::Sender<Value>,
    connected: Arc<AtomicBool>,
}

impl Bridge {
    fn player(&self) -> std::sync::MutexGuard<'_, Player> {
        self.player.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, command: Value) -> fdo::Result<()> {
        if !self.connected.load(Ordering::Relaxed) {
            return Err(fdo::Error::Failed("Spotify Soloist is not running".into()));
        }
        self.commands
            .try_send(command)
            .map_err(|_| fdo::Error::Failed("Spotify Soloist is busy".into()))
    }

    fn simple(&self, name: &str) -> fdo::Result<()> {
        self.send(command(name, Value::Null))
    }
}

impl RootInterface for Bridge {
    async fn raise(&self) -> fdo::Result<()> {
        Ok(())
    }
    /// The bridge is a service; a media key must not stop it.
    async fn quit(&self) -> fdo::Result<()> {
        Ok(())
    }
    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(false)
    }
    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }
    async fn set_fullscreen(&self, _fullscreen: bool) -> ZbusResult<()> {
        Ok(())
    }
    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }
    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(false)
    }
    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }
    async fn identity(&self) -> fdo::Result<String> {
        Ok("Spotify".into())
    }
    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok("spotify".into())
    }
    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(vec!["spotify".into()])
    }
    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

impl PlayerInterface for Bridge {
    async fn next(&self) -> fdo::Result<()> {
        self.simple("skip_next")
    }
    async fn previous(&self) -> fdo::Result<()> {
        self.simple("skip_prev")
    }
    async fn pause(&self) -> fdo::Result<()> {
        self.simple("pause")
    }
    async fn play_pause(&self) -> fdo::Result<()> {
        let toggle = self.player().toggle_play_command();
        self.send(toggle)
    }
    /// Soloist has no stop; pausing is the closest it offers.
    async fn stop(&self) -> fdo::Result<()> {
        self.simple("pause")
    }
    async fn play(&self) -> fdo::Result<()> {
        self.simple("play")
    }
    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        let seek = self.player().seek_by(offset.as_millis(), now_ms());
        seek.map_or(Ok(()), |seek| self.send(seek))
    }
    async fn set_position(&self, track_id: TrackId, position: Time) -> fdo::Result<()> {
        let seek = self.player().seek_to(Some(&track_id), position.as_millis());
        seek.map_or(Ok(()), |seek| self.send(seek))
    }
    async fn open_uri(&self, uri: String) -> fdo::Result<()> {
        let play = state::open_command(&uri)
            .ok_or_else(|| fdo::Error::InvalidArgs("not a playable Spotify URI".into()))?;
        self.send(play)
    }
    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(self.player().playback_status())
    }
    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(self.player().loop_status())
    }
    async fn set_loop_status(&self, loop_status: LoopStatus) -> ZbusResult<()> {
        for switch in state::repeat_commands(loop_status) {
            self.send(switch)?;
        }
        Ok(())
    }
    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }
    async fn set_rate(&self, _rate: PlaybackRate) -> ZbusResult<()> {
        Ok(())
    }
    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(self.player().shuffle())
    }
    async fn set_shuffle(&self, shuffle: bool) -> ZbusResult<()> {
        self.send(state::shuffle_command(shuffle))
            .map_err(Into::into)
    }
    async fn metadata(&self) -> fdo::Result<Metadata> {
        Ok(self.player().metadata())
    }
    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(self.player().mpris_volume())
    }
    async fn set_volume(&self, volume: Volume) -> ZbusResult<()> {
        let command = state::volume_command(volume)
            .ok_or_else(|| fdo::Error::InvalidArgs("the volume must be a number".into()))?;
        self.send(command).map_err(Into::into)
    }
    async fn position(&self) -> fdo::Result<Time> {
        Ok(state::time_from_millis(self.player().position_ms(now_ms())))
    }
    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }
    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }
    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(true)
    }
    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(true)
    }
    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(true)
    }
    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(true)
    }
    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(self.player().can_seek())
    }
    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

async fn publish(server: &Server<Bridge>, update: Update) -> Result<()> {
    if !update.properties.is_empty() {
        server.properties_changed(update.properties).await?;
    }
    if let Some(position) = update.seeked {
        server.emit(Signal::Seeked { position }).await?;
    }
    Ok(())
}

fn frame(command: &Value) -> Message {
    Message::Text(command.to_string().into())
}

/// One WebSocket connection, from connect until either side closes it.
/// `publish` gets what each Soloist event changes; its failure is logged and
/// does not end the connection.
async fn connection<F, Fut>(
    endpoint: &Endpoint,
    bridge: &Bridge,
    commands: &mut mpsc::Receiver<Value>,
    mut publish: F,
) -> Result<()>
where
    F: FnMut(Update) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let address = endpoint.resolve()?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(address))
        .await
        .context("Soloist did not accept the connection in time")??;
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let (mut socket, _) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::client_async_with_config(
            format!("ws://{address}/"),
            stream,
            Some(limits),
        ),
    )
    .await
    .context("Soloist did not finish the WebSocket handshake in time")??;
    log::info!("connected to Soloist at {address}");
    // Commands meant for an earlier connection are stale by now.
    while commands.try_recv().is_ok() {}
    bridge.connected.store(true, Ordering::Relaxed);
    loop {
        tokio::select! {
            message = socket.next() => match message {
                None | Some(Ok(Message::Close(_))) => return Ok(()),
                Some(Err(error)) => return Err(error.into()),
                Some(Ok(Message::Text(text))) => {
                    let event = match serde_json::from_str::<Value>(text.as_str()) {
                        Ok(event) => event,
                        Err(error) => {
                            log::warn!("Soloist sent a frame that is not JSON: {error}");
                            continue;
                        }
                    };
                    if event["type"] == "error" {
                        log::warn!("Soloist refused a command: {}", event["message"]);
                    }
                    let update = bridge.player().apply_at(&event, now_ms());
                    let refresh = update.refresh;
                    // A D-Bus failure is no fault of the WebSocket, so the
                    // connection to Soloist stays.
                    if let Err(error) = publish(update).await {
                        log::warn!("could not publish the player state on D-Bus: {error:#}");
                    }
                    if refresh {
                        socket.send(frame(&command("get_state", Value::Null))).await?;
                    }
                }
                Some(Ok(_)) => {}
            },
            command = commands.recv() => match command {
                Some(command) => socket.send(frame(&command)).await?,
                None => return Ok(()),
            },
        }
    }
}

/// A plain thread: a Tokio stdin read would hold the runtime open at shutdown.
fn watch_host(gone: watch::Sender<bool>) {
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = gone.send(true);
    });
}

/// Resolves on SIGTERM, SIGINT or, with `exit_with_host`, the end of stdin.
fn shutdown_signal(exit_with_host: bool) -> Result<impl std::future::Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (host_gone, mut host) = watch::channel(false);
    if exit_with_host {
        watch_host(host_gone);
    }
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = host.wait_for(|gone| *gone), if exit_with_host => {}
        }
    })
}

/// The wait before the next connect after `failures` failed ones in a row.
fn retry_delay(failures: u32) -> Duration {
    RETRY_MIN
        .saturating_mul(1u32.checked_shl(failures).unwrap_or(u32::MAX))
        .min(RETRY_MAX)
}

/// Runs until SIGTERM, SIGINT or, with `exit_with_host`, the end of stdin.
/// Soloist may start later, stop or restart at any time; the MPRIS name stays
/// and shows a stopped player while it is away.
pub async fn serve(endpoint: Endpoint, exit_with_host: bool) -> Result<()> {
    let (commands, mut pending) = mpsc::channel(32);
    let bridge = Bridge {
        player: Arc::default(),
        commands,
        connected: Arc::default(),
    };
    // mpris-server takes names with replacement allowed, so the process ID
    // keeps a second bridge from taking the name of the supervised one.
    let server = Server::new(
        &format!("SpotifyEngine.instance{}", std::process::id()),
        bridge,
    )
    .await
    .context("could not join the session D-Bus")?;
    let shutdown = shutdown_signal(exit_with_host)?;
    tokio::pin!(shutdown);
    let mut failures: u32 = 0;
    loop {
        let outcome = tokio::select! {
            () = &mut shutdown => break,
            outcome = connection(&endpoint, server.imp(), &mut pending, |update| publish(&server, update)) => outcome,
        };
        let bridge = server.imp();
        if bridge.connected.swap(false, Ordering::Relaxed) {
            failures = 0;
            match outcome {
                Ok(()) => log::info!("Soloist closed the WebSocket"),
                Err(error) => log::warn!("lost Soloist: {error:#}"),
            }
        } else {
            failures = failures.saturating_add(1);
            if let Err(error) = outcome {
                log::debug!("Soloist is not reachable: {error:#}");
            }
        }
        let stopped = bridge.player().reset();
        publish(&server, stopped).await?;
        tokio::select! {
            () = &mut shutdown => break,
            () = tokio::time::sleep(retry_delay(failures)) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in Soloist: greets like the real one, then records what it is sent.
    async fn soloist(listener: tokio::net::TcpListener, heard: mpsc::Sender<Value>) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let greeting = serde_json::json!({ "type": "auth_state", "logged_in": true });
        socket.send(frame(&greeting)).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let received: Value = serde_json::from_str(text.as_str()).unwrap();
            if received["command"] == "get_state" {
                let state = serde_json::json!({ "type": "playback_state", "status": "playing", "volume": 30 });
                socket.send(frame(&state)).await.unwrap();
            }
            let last = received["command"] == "pause";
            heard.send(received).await.unwrap();
            if last {
                break;
            }
        }
        let _ = socket.close(None).await;
    }

    #[tokio::test]
    async fn events_reach_the_player_and_commands_reach_soloist() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::Fixed(listener.local_addr().unwrap());
        let (heard, mut received) = mpsc::channel(8);
        let fake = tokio::spawn(soloist(listener, heard));
        let (commands, mut pending) = mpsc::channel(8);
        let bridge = Bridge {
            player: Arc::default(),
            commands,
            connected: Arc::default(),
        };
        assert!(bridge.simple("pause").is_err(), "no Soloist yet");

        let announced = Mutex::new(0);
        let run = connection(&endpoint, &bridge, &mut pending, |update| {
            *announced.lock().unwrap() += update.properties.len();
            // The first full state is in: now a media key can be pressed.
            let pressed = if update.properties.is_empty() {
                Ok(())
            } else {
                bridge.simple("pause")
            };
            async move { pressed.map_err(|error| anyhow::anyhow!("{error}")) }
        });
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("Soloist closes the connection")
            .unwrap();

        assert_eq!(received.recv().await.unwrap()["command"], "get_state");
        assert_eq!(
            received.recv().await.unwrap(),
            serde_json::json!({ "type": "command", "command": "pause" })
        );
        assert_eq!(bridge.player().playback_status(), PlaybackStatus::Playing);
        assert_eq!(bridge.player().mpris_volume(), 0.3);
        assert_eq!(*announced.lock().unwrap(), 2, "status and volume");
        fake.await.unwrap();
    }

    #[tokio::test]
    async fn a_d_bus_failure_keeps_the_websocket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::Fixed(listener.local_addr().unwrap());
        let (heard, mut received) = mpsc::channel(8);
        let fake = tokio::spawn(soloist(listener, heard));
        let (commands, mut pending) = mpsc::channel(8);
        let bridge = Bridge {
            player: Arc::default(),
            commands,
            connected: Arc::default(),
        };
        let run = connection(&endpoint, &bridge, &mut pending, |update| {
            if !update.properties.is_empty() {
                let _ = bridge.simple("pause");
            }
            async { Err(anyhow::anyhow!("the session bus is gone")) }
        });
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("Soloist closes the connection")
            .unwrap();
        assert_eq!(received.recv().await.unwrap()["command"], "get_state");
        assert_eq!(received.recv().await.unwrap()["command"], "pause");
        fake.await.unwrap();
    }

    #[test]
    fn reconnects_back_off_to_a_cap() {
        let delays: Vec<u64> = (0..6).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 8, 8]);
        assert_eq!(retry_delay(u32::MAX), RETRY_MAX);
    }

    #[test]
    fn only_the_ipv4_loopback_websocket_is_accepted() {
        assert_eq!(
            parse_ws_url("ws://127.0.0.1:9090").unwrap(),
            "127.0.0.1:9090".parse().unwrap()
        );
        assert!(parse_ws_url("ws://127.0.0.1:9090/").is_ok());
        for refused in [
            "ws://192.168.1.10:9090",
            "ws://0.0.0.0:9090",
            "ws://localhost:9090",
            "ws://[::1]:9090",
            "ws://127.0.0.2:9090",
            "wss://127.0.0.1:9090",
            "http://127.0.0.1:9090",
            "ws://127.0.0.1",
            "ws://127.0.0.1:0",
            "ws://user@127.0.0.1:9090",
            "ws://127.0.0.1:9090/path",
            "ws://127.0.0.1:9090/?a=b",
            "ws://127.0.0.1.evil.test:9090",
            "not a url",
        ] {
            assert!(parse_ws_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_discovery_files_must_name_the_loopback_too() {
        assert_eq!(
            discovered("127.0.0.1\n", "43211\n").unwrap(),
            "127.0.0.1:43211".parse().unwrap()
        );
        assert!(discovered("0.0.0.0", "43211").is_err());
        assert!(discovered("10.0.0.5", "43211").is_err());
        assert!(discovered("127.0.0.1", "0").is_err());
        assert!(discovered("127.0.0.1", "99999").is_err());
        assert!(discovered("", "").is_err());
    }

    #[test]
    fn discovery_reads_soloists_runtime_files() {
        let dir = crate::private::test_dir("mpris-discover");
        let endpoint = Endpoint::Discover(dir.clone());
        assert!(endpoint.resolve().is_err(), "Soloist is not running");
        std::fs::write(dir.join("ws.addr"), "127.0.0.1").unwrap();
        std::fs::write(dir.join("ws.port"), "5050").unwrap();
        assert_eq!(endpoint.resolve().unwrap().port(), 5050);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
