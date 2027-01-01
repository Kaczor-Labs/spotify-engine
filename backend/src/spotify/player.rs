// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained in this repository.
//! Playback state and remote control through connect-state. A hidden observer
//! device keeps the account's device cluster, pushed by the dealer, in memory.

use super::api::{Query, SpotifyApiError, api_error};
use super::json::Uri;
use super::metadata;
use super::session::{SpotifySession, retire};
use super::transport::NativeApi;
use crate::platform::PlaybackClock;
use anyhow::anyhow;
use futures::{Stream, StreamExt};
use librespot_core::dealer::protocol::{Message, TransferOptions};
use librespot_core::session::Session;
use librespot_core::spclient::TransferRequest;
use librespot_protocol::connect::{
    Capabilities, Cluster, ClusterUpdate, Device, DeviceInfo, MemberType, PutStateReason,
    PutStateRequest,
};
use librespot_protocol::devices::DeviceType;
use protobuf::{EnumOrUnknown, MessageField};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime};

const CONNECTION_ID_TIMEOUT: Duration = Duration::from_secs(10);
/// librespot's own HTTP client waits forever on a dead connection.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(15);
/// An older cluster is read again before it is used. librespot's dealer can
/// stop without ending its streams, and nothing is pushed during sleep.
const CLUSTER_MAX_AGE: Duration = Duration::from_secs(60);
const QUEUE_LENGTH: usize = 20;

/// Monotonic generation of observed clusters, independent of wall-clock
/// resolution or clock jumps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ClusterGen(u64);

/// Monotonic generation of local pause commands, independent of clock
/// resolution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct PauseGen(u64);

/// Whether a local pause may still be unreflected in the observed cluster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OptimisticPause {
    #[default]
    None,
    Pending(PauseGen),
}

/// A cluster and when Spotify sent it, by the wall clock: `Instant` stands
/// still while the machine sleeps.
struct Seen {
    cluster: Cluster,
    at: SystemTime,
    cluster_gen: ClusterGen,
    next_pause: PauseGen,
    pause: OptimisticPause,
}

impl Seen {
    fn new(cluster: Cluster) -> Self {
        Self {
            cluster,
            at: SystemTime::now(),
            cluster_gen: ClusterGen(0),
            next_pause: PauseGen(0),
            pause: OptimisticPause::None,
        }
    }

    /// Replaces the cluster with a fresh push from Spotify, superseding any
    /// earlier optimistic pause.
    fn receive_cluster(&mut self, cluster: Cluster) {
        self.cluster = cluster;
        self.at = SystemTime::now();
        self.cluster_gen = ClusterGen(self.cluster_gen.0.wrapping_add(1));
        self.pause = OptimisticPause::None;
    }

    /// Records a local pause, advancing the monotonic generation so concurrent
    /// reads or starts cannot clear it.
    fn mark_pause_sent(&mut self) {
        self.next_pause = PauseGen(self.next_pause.0.wrapping_add(1));
        self.pause = OptimisticPause::Pending(self.next_pause);
    }

    /// Clears a pending pause unless a newer one was sent after `known`.
    fn clear_pause_up_to(&mut self, known: PauseGen) {
        match self.pause {
            OptimisticPause::Pending(sent) if sent <= known => {
                self.pause = OptimisticPause::None;
            }
            OptimisticPause::None | OptimisticPause::Pending(_) => {}
        }
    }

    /// Installs a refreshed cluster unless a push arrived since `before`,
    /// preserving any pause sent after `known`.
    fn install_refresh(&mut self, before: ClusterGen, known: PauseGen, cluster: Cluster) {
        if self.cluster_gen == before {
            self.cluster = cluster;
            self.at = SystemTime::now();
            self.cluster_gen = ClusterGen(self.cluster_gen.0.wrapping_add(1));
            self.clear_pause_up_to(known);
        }
    }

    /// A time in the future means the clock was moved, so the age is unknown.
    fn is_recent(&self) -> bool {
        self.at.elapsed().is_ok_and(|age| age < CLUSTER_MAX_AGE)
    }
}

pub struct Observer {
    seen: Mutex<Seen>,
    /// Held while the cluster is read again, so one read serves all waiting.
    refresh: tokio::sync::Mutex<()>,
}

impl Observer {
    pub async fn start(
        session: &Session,
        api: NativeApi,
        device_name: String,
    ) -> anyhow::Result<Arc<Self>> {
        let mut connection_ids = session
            .dealer()
            .listen_for("hm://pusher/v1/connections/", connection_id)?;
        let updates = session.dealer().listen_for(
            "hm://connect-state/v1/cluster",
            Message::from_raw::<ClusterUpdate>,
        )?;
        session.dealer().start().await?;
        let connection_id = tokio::time::timeout(CONNECTION_ID_TIMEOUT, connection_ids.next())
            .await
            .map_err(|_| anyhow!("no dealer connection id"))?
            .ok_or_else(|| anyhow!("dealer closed"))??;
        session.set_connection_id(&connection_id);
        let observer = Arc::new(Self::new(register(&api, session, &device_name).await?));

        let api = Arc::new(api);
        let register_again = {
            let session = session.clone();
            move |id: String| {
                let (api, session, device_name) =
                    (api.clone(), session.clone(), device_name.clone());
                async move {
                    session.set_connection_id(&id);
                    register(&api, &session, &device_name).await
                }
            }
        };
        let weak = Arc::downgrade(&observer);
        let session = session.clone();
        tokio::spawn(async move {
            follow(connection_ids, updates, register_again, weak).await;
            log::info!("connect-state observer stopped; retiring the session");
            retire(&session).await;
        });
        Ok(observer)
    }

    fn new(cluster: Cluster) -> Self {
        Self {
            seen: Mutex::new(Seen::new(cluster)),
            refresh: tokio::sync::Mutex::default(),
        }
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn receive_cluster(&self, cluster: Cluster) {
        self.seen().receive_cluster(cluster);
    }

    fn mark_pause_sent(&self) {
        self.seen().mark_pause_sent();
    }

    /// The cluster while it is recent enough to act on.
    fn recent(&self) -> Option<Cluster> {
        let seen = self.seen();
        seen.is_recent().then(|| seen.cluster.clone())
    }

    /// The recent cluster, or else the one `read` gets from Spotify.
    async fn cluster_or<F>(&self, read: impl FnOnce() -> F) -> anyhow::Result<Cluster>
    where
        F: Future<Output = anyhow::Result<Cluster>>,
    {
        let _one = self.refresh.lock().await;
        if let Some(cluster) = self.recent() {
            return Ok(cluster);
        }
        let (before, known) = {
            let seen = self.seen();
            (seen.cluster_gen, seen.next_pause)
        };
        let cluster = read().await?;
        let mut seen = self.seen();
        // A push that came during the read is newer than its answer, and a
        // pause sent during the read may be newer than the answer.
        seen.install_refresh(before, known, cluster);
        Ok(seen.cluster.clone())
    }

    /// Whether a play on the device has nothing to do. Only a recent cluster
    /// with no pause sent since can say so.
    fn plays_already(&self, device_id: &str) -> bool {
        let seen = self.seen();
        seen.is_recent()
            && matches!(seen.pause, OptimisticPause::None)
            && is_playing_on(&seen.cluster, device_id)
    }

    /// Runs `start`, a command that starts playback. Once Spotify takes it, a
    /// pause sent before it no longer counts; one sent meanwhile still does.
    async fn starting<T, E>(&self, start: impl Future<Output = Result<T, E>>) -> Result<T, E> {
        let known = self.seen().next_pause;
        let started = start.await;
        if started.is_ok() {
            self.seen().clear_pause_up_to(known);
        }
        started
    }

    /// A device that just got a transfer or a targeted command is active, before
    /// the dealer pushes the cluster that says so.
    fn assume_active(&self, device_id: &str, playing: Option<bool>) {
        let cluster = &mut self.seen().cluster;
        cluster.active_device_id = device_id.to_string();
        if let Some(playing) = playing {
            let state = cluster.player_state.mut_or_insert_default();
            state.is_playing = true;
            state.is_paused = !playing;
        }
    }
}

/// The dealer connection a pusher message names. A message without one is
/// refused: an empty id would register a device no command can reach.
fn connection_id(message: Message) -> Result<String, librespot_core::Error> {
    message
        .headers
        .get("Spotify-Connection-Id")
        .filter(|id| !id.is_empty())
        .cloned()
        .ok_or_else(|| librespot_core::Error::unavailable("no Spotify-Connection-Id"))
}

/// The observer and a cluster no older than [`CLUSTER_MAX_AGE`]. A failed read
/// ends the session, so the next request connects a fresh one.
async fn observed(session: &SpotifySession) -> anyhow::Result<(Arc<Observer>, Cluster)> {
    let observer = session.observer().await?;
    let core = session.session();
    let read = || async {
        if core.is_invalid() {
            return Err(anyhow!("the Spotify session ended"));
        }
        let answer = register(&session.api(), core, session.device_name()).await;
        if answer.is_err() {
            core.shutdown();
        }
        answer
    };
    let cluster = observer.cluster_or(read).await?;
    Ok((observer, cluster))
}

/// Keeps the observer's cluster current. Returns when the dealer closes its
/// streams, the observer is dropped or a register after a reconnect fails, as
/// each leaves the cluster stale for good.
async fn follow<R, F>(
    mut connection_ids: impl Stream<Item = Result<String, librespot_core::Error>> + Unpin,
    mut updates: impl Stream<Item = Result<ClusterUpdate, librespot_core::Error>> + Unpin,
    mut register_again: R,
    observer: Weak<Observer>,
) where
    R: FnMut(String) -> F,
    F: Future<Output = anyhow::Result<Cluster>>,
{
    loop {
        let cluster = tokio::select! {
          biased;
          id = connection_ids.next() => match id {
            Some(Ok(id)) => match register_again(id).await {
              Ok(cluster) => Some(cluster),
              Err(e) => {
                log::warn!("connect-state observer failed to register again: {e:#}");
                return;
              }
            },
            Some(Err(error)) => {
              log::warn!("connect-state observer got a bad connection id: {error}");
              None
            }
            None => return,
          },
          update = updates.next() => match update {
            Some(Ok(mut update)) => update.cluster.take(),
            Some(Err(error)) => {
              log::warn!("connect-state observer got a bad cluster update: {error}");
              None
            }
            None => return,
          },
        };
        let Some(observer) = observer.upgrade() else {
            return;
        };
        if let Some(cluster) = cluster {
            observer.receive_cluster(cluster);
        }
    }
}

/// Registers this session as a hidden observer and returns the cluster.
async fn register(
    api: &NativeApi,
    session: &Session,
    device_name: &str,
) -> anyhow::Result<Cluster> {
    let request = PutStateRequest {
        member_type: EnumOrUnknown::new(MemberType::CONNECT_STATE),
        put_state_reason: EnumOrUnknown::new(PutStateReason::NEW_DEVICE),
        client_side_timestamp: chrono::Utc::now().timestamp_millis() as u64,
        device: MessageField::some(Device {
            device_info: MessageField::some(DeviceInfo {
                device_id: session.device_id().to_string(),
                name: device_name.into(),
                client_id: session.client_id(),
                device_type: EnumOrUnknown::new(DeviceType::OBSERVER),
                capabilities: MessageField::some(Capabilities {
                    can_be_player: false,
                    hidden: true,
                    is_observable: true,
                    supports_command_request: true,
                    supports_transfer_command: true,
                    supports_gzip_pushes: true,
                    command_acks: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    tokio::time::timeout(REGISTER_TIMEOUT, api.put_connect_state(&request))
        .await
        .map_err(|_| anyhow!("Spotify did not answer the device registration"))?
        .map_err(Into::into)
}

fn device_type(device_type: DeviceType) -> &'static str {
    match device_type {
        DeviceType::COMPUTER | DeviceType::CHROMEBOOK => "Computer",
        DeviceType::TABLET => "Tablet",
        DeviceType::SMARTPHONE => "Smartphone",
        DeviceType::SPEAKER | DeviceType::HOME_THING => "Speaker",
        DeviceType::TV => "TV",
        DeviceType::AVR => "AVR",
        DeviceType::STB => "STB",
        DeviceType::AUDIO_DONGLE => "AudioDongle",
        DeviceType::GAME_CONSOLE => "GameConsole",
        DeviceType::CAST_VIDEO => "CastVideo",
        DeviceType::CAST_AUDIO => "CastAudio",
        DeviceType::AUTOMOBILE | DeviceType::CAR_THING => "Automobile",
        DeviceType::SMARTWATCH => "Smartwatch",
        _ => "Unknown",
    }
}

fn volume_percent(volume: u32) -> u32 {
    (volume.min(65535) * 100 + 32767) / 65535
}

/// The connect-state volume for a Web API percentage.
fn remote_volume(percent: u32) -> u16 {
    (percent.min(100) * 65535 / 100) as u16
}

fn device_json(id: &str, info: &DeviceInfo, active: bool) -> Value {
    json!({
      "id": id,
      "name": info.name,
      "type": device_type(info.device_type.enum_value_or(DeviceType::UNKNOWN)),
      "is_active": active,
      "is_private_session": info.is_private_session,
      "is_restricted": false,
      "supports_volume": info.capabilities.as_ref().is_some_and(|caps| !caps.disable_volume),
      "volume_percent": volume_percent(info.volume),
    })
}

/// Devices a user can pick: not hidden, and not this session's observer.
fn visible_devices<'a>(
    cluster: &'a Cluster,
    own_id: &'a str,
) -> impl Iterator<Item = (&'a String, &'a DeviceInfo)> {
    cluster.device.iter().filter(move |(id, info)| {
        id.as_str() != own_id && !info.capabilities.as_ref().is_some_and(|c| c.hidden)
    })
}

fn context_kind(uri: &str) -> &str {
    Uri::parse(uri).map_or("unknown", |uri| uri.kind)
}

fn repeat_state(cluster: &Cluster) -> &'static str {
    let options = &cluster.player_state.options;
    if options.repeating_track {
        "track"
    } else if options.repeating_context {
        "context"
    } else {
        "off"
    }
}

/// The position now, from the position the device reported and when.
fn progress_ms(cluster: &Cluster, now_ms: i64) -> i64 {
    let state = &cluster.player_state;
    let speed = match state.is_playing && !state.is_paused {
        false => 0.0,
        true if state.playback_speed > 0.0 => state.playback_speed,
        true => 1.0,
    };
    PlaybackClock {
        position_ms: state.position_as_of_timestamp,
        timestamp_ms: state.timestamp,
        speed,
    }
    .within(now_ms, state.duration)
}

/// `GET me/player`: no body when no device is active, as the Web API answers 204.
pub async fn playback_state(session: &SpotifySession) -> anyhow::Result<Value> {
    let (_, cluster) = observed(session).await?;
    let Some(device) = cluster.device.get(&cluster.active_device_id) else {
        return Ok(Value::Null);
    };
    let state = &cluster.player_state;
    let track_uri = state.track.uri.as_str();
    let item = metadata::playables(session, &[track_uri.to_string()])
        .await?
        .remove(track_uri);
    let kind = match Uri::parse(track_uri) {
        Some(Uri {
            kind: "episode", ..
        }) => "episode",
        _ => "track",
    };
    let context = (!state.context_uri.is_empty()).then(|| {
        json!({
          "uri": state.context_uri,
          "href": "",
          "external_urls": {},
          "type": context_kind(&state.context_uri),
        })
    });
    Ok(json!({
      "device": device_json(&cluster.active_device_id, device, true),
      "repeat_state": repeat_state(&cluster),
      "shuffle_state": state.options.shuffling_context,
      "context": context,
      "timestamp": state.timestamp,
      "progress_ms": progress_ms(&cluster, chrono::Utc::now().timestamp_millis()),
      "is_playing": state.is_playing && !state.is_paused,
      "item": item,
      "currently_playing_type": kind,
      "actions": { "disallows": {} },
    }))
}

pub async fn devices(session: &SpotifySession) -> anyhow::Result<Value> {
    let (_, cluster) = observed(session).await?;
    let own_id = session.session().device_id().to_string();
    let devices: Vec<Value> = visible_devices(&cluster, &own_id)
        .map(|(id, info)| device_json(id, info, *id == cluster.active_device_id))
        .collect();
    Ok(json!({ "devices": devices }))
}

pub async fn queue(session: &SpotifySession) -> anyhow::Result<Value> {
    let (_, cluster) = observed(session).await?;
    let state = &cluster.player_state;
    let next: Vec<String> = state
        .next_tracks
        .iter()
        .map(|track| track.uri.clone())
        .filter(|uri| metadata::is_playable(uri))
        .take(QUEUE_LENGTH)
        .collect();
    let current = &state.track.uri;
    let found = metadata::playables(
        session,
        &[next.as_slice(), std::slice::from_ref(current)].concat(),
    )
    .await?;
    Ok(json!({
      "currently_playing": found.get(current),
      "queue": next.iter().filter_map(|uri| found.get(uri)).collect::<Vec<_>>(),
    }))
}

/// A device that refuses a command answers 403, which the Web API words as a
/// restriction.
fn command_error(error: SpotifyApiError) -> anyhow::Error {
    if error.status == StatusCode::FORBIDDEN {
        return api_error(
            StatusCode::FORBIDDEN,
            "Player command failed: Restriction violated",
        );
    }
    error.into()
}

fn no_active_device() -> anyhow::Error {
    api_error(
        StatusCode::NOT_FOUND,
        "Player command failed: No active device found",
    )
}

/// The device a command goes to, and the observer when one is running.
struct Target {
    id: String,
    /// The caller named the device; it may not be the active one yet.
    named: bool,
    observer: Option<Arc<Observer>>,
}

/// `device_id` from the query, else the active device. A named device needs
/// no cluster, so the dealer observer is not started for it.
async fn resolve_target(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Target> {
    if let Some(id) = explicit_device(query)? {
        return Ok(Target {
            id: id.to_string(),
            named: true,
            observer: session.started_observer(),
        });
    }
    let (observer, cluster) = observed(session).await?;
    Ok(Target {
        id: active_device(&cluster)?,
        named: false,
        observer: Some(observer),
    })
}

fn active_device(cluster: &Cluster) -> anyhow::Result<String> {
    if cluster.active_device_id.is_empty() {
        return Err(no_active_device());
    }
    Ok(cluster.active_device_id.clone())
}

/// The device the caller named. A command to it needs no cluster, so the
/// dealer observer is not started for it.
fn explicit_device(query: Query<'_>) -> anyhow::Result<Option<&str>> {
    query
        .get("device_id")
        .filter(|id| !id.is_empty())
        .map(valid_device_id)
        .transpose()
}

/// A device id goes into an spclient URL path, so only plain ids pass.
fn valid_device_id(id: &str) -> anyhow::Result<&str> {
    let plain = id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if id.is_empty() || id.len() > 128 || !plain {
        return Err(api_error(StatusCode::BAD_REQUEST, "Invalid device_id"));
    }
    Ok(id)
}

async fn send_command(
    session: &SpotifySession,
    target: &Target,
    command: Value,
) -> anyhow::Result<Value> {
    session
        .api()
        .send_player_command(&target.id, command)
        .await
        .map_err(command_error)?;
    if let (true, Some(observer)) = (target.named, &target.observer) {
        observer.assume_active(&target.id, None);
    }
    Ok(Value::Null)
}

async fn command(
    session: &SpotifySession,
    query: Query<'_>,
    command: Value,
) -> anyhow::Result<Value> {
    send_command(session, &resolve_target(session, query).await?, command).await
}

fn is_playing_on(cluster: &Cluster, device_id: &str) -> bool {
    let state = &cluster.player_state;
    cluster.active_device_id == device_id && state.is_playing && !state.is_paused
}

/// A uri a play body names; it must be a Spotify uri, as for the queue and
/// playlist edits.
fn play_uri(uri: &str) -> anyhow::Result<&str> {
    if Uri::parse(uri).is_none() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("Unsupported uri {uri}"),
        ));
    }
    Ok(uri)
}

/// Refuses a play body whose `position_ms` would be lost: no device is known
/// to honour it. Only a context starts at 0 by itself; a resume does not.
fn check_position(body: &Value) -> anyhow::Result<()> {
    let position = &body["position_ms"];
    let starts_anew = body["context_uri"].is_string() || body["uris"].is_array();
    match position.as_u64() {
        Some(0) if starts_anew => Ok(()),
        None if position.is_null() => Ok(()),
        None => Err(api_error(StatusCode::BAD_REQUEST, "Invalid position_ms")),
        Some(_) => Err(api_error(
            StatusCode::NOT_IMPLEMENTED,
            "Playing from position_ms is not supported; start playback, then seek",
        )),
    }
}

/// The `play` command for a Web API play body; `None` for a bare resume.
fn play_command(body: Option<&Value>) -> anyhow::Result<Option<Value>> {
    let Some(body) = body.filter(|body| body.is_object()) else {
        return Ok(None);
    };
    check_position(body)?;
    let offset = &body["offset"];
    // The index always goes along: a relinked track has another URI in the
    // context, and the URI alone would then start at the wrong place.
    let mut skip_to = serde_json::Map::new();
    if let Some(uri) = offset["uri"].as_str() {
        skip_to.insert("track_uri".into(), play_uri(uri)?.into());
    }
    if let Some(position) = offset["position"].as_u64() {
        skip_to.insert("track_index".into(), position.into());
    }
    let context = if let Some(uri) = body["context_uri"].as_str() {
        let uri = play_uri(uri)?;
        json!({ "uri": uri, "url": format!("context://{uri}"), "metadata": {} })
    } else {
        let Some(uris) = body["uris"].as_array() else {
            return Ok(None);
        };
        let mut tracks = Vec::with_capacity(uris.len());
        for uri in uris {
            let uri = uri.as_str().unwrap_or_default();
            tracks.push(json!({ "uri": play_uri(uri)? }));
        }
        json!({ "uri": "", "url": "", "metadata": {}, "pages": [{ "tracks": tracks }] })
    };
    Ok(Some(json!({
      "endpoint": "play",
      "context": context,
      "play_origin": { "feature_identifier": "spotify-engine", "feature_version": env!("CARGO_PKG_VERSION") },
      "options": {
        "license": "premium",
        "skip_to": skip_to,
        "player_options_override": {},
      },
    })))
}

pub async fn play(
    session: &SpotifySession,
    query: Query<'_>,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    // A bad body is refused before any device lookup.
    let play = play_command(body)?;
    let target = resolve_target(session, query).await?;
    let command = match play {
        Some(play) => play,
        None => {
            let observer = target.observer.as_ref();
            if observer.is_some_and(|observer| observer.plays_already(&target.id)) {
                return Ok(Value::Null);
            }
            json!({ "endpoint": "resume" })
        }
    };
    let start = send_command(session, &target, command);
    match &target.observer {
        Some(observer) => observer.starting(start).await,
        None => start.await,
    }
}

pub async fn pause(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let target = resolve_target(session, query).await?;
    let pause_sent = || {
        if let Some(observer) = &target.observer {
            observer.mark_pause_sent();
        }
    };
    // Before, for a play that comes while the pause is on its way, and after,
    // for a cluster that arrived meanwhile. A failed pause may have landed.
    pause_sent();
    let answer = send_command(session, &target, json!({ "endpoint": "pause" })).await;
    pause_sent();
    answer
}

pub async fn simple(
    session: &SpotifySession,
    query: Query<'_>,
    endpoint: &str,
) -> anyhow::Result<Value> {
    command(session, query, json!({ "endpoint": endpoint })).await
}

pub async fn seek(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let position: u64 = query
        .get("position_ms")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Missing position_ms"))?;
    command(
        session,
        query,
        json!({ "endpoint": "seek_to", "value": position, "position": position }),
    )
    .await
}

pub async fn shuffle(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let state = query.get("state") == Some("true");
    command(
        session,
        query,
        json!({ "endpoint": "set_shuffling_context", "value": state }),
    )
    .await
}

/// The repeat-context and repeat-track flags for a Web API repeat state.
fn repeat_flags(state: Option<&str>) -> (bool, bool) {
    match state {
        Some("track") => (true, true),
        Some("context") => (true, false),
        _ => (false, false),
    }
}

pub async fn repeat(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let (context, track) = repeat_flags(query.get("state"));
    let target = resolve_target(session, query).await?;
    send_command(
        session,
        &target,
        json!({ "endpoint": "set_repeating_context", "value": context }),
    )
    .await?;
    send_command(
        session,
        &target,
        json!({ "endpoint": "set_repeating_track", "value": track }),
    )
    .await
}

pub async fn volume(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let percent: u32 = query
        .get("volume_percent")
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Missing volume_percent"))?;
    let target = resolve_target(session, query).await?;
    session
        .api()
        .set_remote_volume(&target.id, remote_volume(percent))
        .await
        .map_err(command_error)?;
    Ok(Value::Null)
}

/// The uri a queue request names; it must be a Spotify uri.
fn queue_uri<'a>(query: Query<'a>) -> anyhow::Result<&'a str> {
    let uri = query
        .get("uri")
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Missing uri"))?;
    if Uri::parse(uri).is_none() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("Unsupported uri {uri}"),
        ));
    }
    Ok(uri)
}

pub async fn add_to_queue(session: &SpotifySession, query: Query<'_>) -> anyhow::Result<Value> {
    let uri = queue_uri(query)?;
    command(
        session,
        query,
        json!({
          "endpoint": "add_to_queue",
          "track": { "uri": uri, "metadata": { "is_queued": "true" }, "provider": "queue" },
        }),
    )
    .await
}

/// The target device and the play flag of a `PUT me/player` body.
fn transfer_target(body: Option<&Value>) -> anyhow::Result<(&str, bool)> {
    let to = body
        .and_then(|body| body["device_ids"].get(0))
        .and_then(Value::as_str)
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "Missing device_ids"))?;
    let to = valid_device_id(to)?;
    let play = body
        .and_then(|body| body["play"].as_bool())
        .unwrap_or(false);
    Ok((to, play))
}

/// The device a transfer leaves. With nothing active, a transfer from the
/// target to itself activates it.
fn transfer_source(cluster: &Cluster, to: &str) -> String {
    if cluster.active_device_id.is_empty() {
        to.to_string()
    } else {
        cluster.active_device_id.clone()
    }
}

/// `PUT me/player` with `{"device_ids": [id], "play": bool}`.
pub async fn transfer(session: &SpotifySession, body: Option<&Value>) -> anyhow::Result<Value> {
    let (to, play) = transfer_target(body)?;
    let (observer, cluster) = observed(session).await?;
    let from = transfer_source(&cluster, to);
    let request = TransferRequest {
        transfer_options: TransferOptions {
            restore_paused: Some(if play { "resume" } else { "pause" }.to_string()),
            ..Default::default()
        },
    };
    let api = session.api();
    let moved = api.transfer(&from, to, &request);
    let moved = if play {
        observer.starting(moved).await
    } else {
        moved.await
    };
    moved.map_err(command_error)?;
    observer.assume_active(to, Some(play));
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::super::api::{SpotifyApiError, pairs};
    use super::*;

    #[test]
    fn only_plain_device_ids_reach_a_url() {
        for good in ["abc", "0123456789abcdef0123456789abcdef01234567", "a-b_C"] {
            assert_eq!(valid_device_id(good).unwrap(), good);
        }
        let long = "a".repeat(129);
        for bad in [
            "",
            "../foo",
            "id?x=1",
            "a/b",
            "a#b",
            "a%2F",
            "a b",
            "a\n",
            "..",
            long.as_str(),
        ] {
            assert!(valid_device_id(bad).is_err(), "{bad:?}");
        }
        let query = pairs(&[("device_id", "../foo")]);
        assert!(explicit_device(Query::new(&query)).is_err());
        let empty = pairs(&[("device_id", "")]);
        assert_eq!(explicit_device(Query::new(&empty)).unwrap(), None);
        assert!(transfer_target(Some(&json!({"device_ids": ["id?x=1"]}))).is_err());
    }

    #[test]
    fn volume_maps_the_full_range_to_percent() {
        assert_eq!(volume_percent(0), 0);
        assert_eq!(volume_percent(65535), 100);
        assert_eq!(volume_percent(32768), 50);
    }

    #[test]
    fn a_play_body_names_only_spotify_uris() {
        for body in [
            json!({ "context_uri": "https://open.spotify.com/playlist/x" }),
            json!({ "context_uri": "spotify:playlist:x", "offset": { "uri": "y" } }),
            json!({ "uris": ["spotify:track:a", "not a uri"] }),
            json!({ "uris": ["spotify:track:a", 7] }),
        ] {
            let error = play_command(Some(&body)).unwrap_err();
            let status = error.downcast::<SpotifyApiError>().unwrap().status;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    async fn a_bad_play_body_is_refused_before_any_device_lookup() {
        let session = SpotifySession::unconnected();
        let body = json!({ "context_uri": "not-a-uri" });
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            play(&session, Query::default(), Some(&body)),
        )
        .await
        .expect("the body is checked first")
        .unwrap_err();
        let status = error.downcast::<SpotifyApiError>().unwrap().status;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_start_position_is_refused_not_ignored() {
        let status = |body: Value| {
            let refused = play_command(Some(&body)).err()?;
            Some(refused.downcast::<SpotifyApiError>().unwrap().status)
        };
        let context = "spotify:playlist:x";
        for (position, refused) in [
            (json!(30_000), Some(StatusCode::NOT_IMPLEMENTED)),
            (json!("30000"), Some(StatusCode::BAD_REQUEST)),
            (json!(-1), Some(StatusCode::BAD_REQUEST)),
            (json!(0), None),
            (Value::Null, None),
        ] {
            let body = json!({ "context_uri": context, "position_ms": position });
            assert_eq!(status(body), refused, "{position}");
        }
        let resume = |position| status(json!({ "position_ms": position }));
        assert_eq!(resume(json!(30_000)), Some(StatusCode::NOT_IMPLEMENTED));
        assert_eq!(
            resume(json!(0)),
            Some(StatusCode::NOT_IMPLEMENTED),
            "a resume goes on where it stopped, not at the start"
        );
        assert_eq!(resume(Value::Null), None);
    }

    #[test]
    fn a_pusher_message_without_a_connection_id_is_refused() {
        let message = |id: Option<&str>| Message {
            headers: id
                .map(|id| ("Spotify-Connection-Id".to_string(), id.to_string()))
                .into_iter()
                .collect(),
            payload: librespot_core::dealer::protocol::PayloadValue::Empty,
            uri: "hm://pusher/v1/connections/x".into(),
        };
        assert_eq!(connection_id(message(Some("abc"))).unwrap(), "abc");
        assert!(connection_id(message(Some(""))).is_err());
        assert!(connection_id(message(None)).is_err());
    }

    #[test]
    fn a_play_body_becomes_a_play_command() {
        let context = play_command(Some(&json!({
          "context_uri": "spotify:playlist:x",
          "offset": { "uri": "spotify:track:y" },
        })))
        .unwrap()
        .unwrap();
        assert_eq!(context["context"]["uri"], "spotify:playlist:x");
        assert_eq!(
            context["options"]["skip_to"]["track_uri"],
            "spotify:track:y"
        );

        let list = play_command(Some(&json!({
          "uris": ["spotify:track:a", "spotify:track:b"],
          "offset": { "position": 1 },
        })))
        .unwrap()
        .unwrap();
        assert_eq!(
            list["context"]["pages"][0]["tracks"][1]["uri"],
            "spotify:track:b"
        );
        assert_eq!(list["options"]["skip_to"]["track_index"], 1);

        assert!(play_command(None).unwrap().is_none(), "no body is a resume");
    }

    #[test]
    fn an_offset_position_is_always_sent_as_the_track_index() {
        let both = play_command(Some(&json!({
          "context_uri": "spotify:playlist:x",
          "offset": { "uri": "spotify:track:y", "position": 7 },
        })))
        .unwrap()
        .unwrap();
        let skip_to = &both["options"]["skip_to"];
        assert_eq!(skip_to["track_index"], 7, "the uri must not drop the index");
        assert_eq!(skip_to["track_uri"], "spotify:track:y");

        let index_only = play_command(Some(&json!({
          "context_uri": "spotify:playlist:x",
          "offset": { "position": 0 },
        })))
        .unwrap()
        .unwrap();
        assert_eq!(
            index_only["options"]["skip_to"],
            json!({ "track_index": 0 })
        );

        let none = play_command(Some(&json!({ "context_uri": "spotify:playlist:x" })))
            .unwrap()
            .unwrap();
        assert_eq!(none["options"]["skip_to"], json!({}));
    }

    #[test]
    fn a_paused_player_does_not_advance() {
        let mut cluster = Cluster::new();
        cluster
            .player_state
            .mut_or_insert_default()
            .position_as_of_timestamp = 1000;
        cluster.player_state.mut_or_insert_default().timestamp = 0;
        cluster.player_state.mut_or_insert_default().duration = 5000;
        cluster.player_state.mut_or_insert_default().is_playing = true;
        cluster.player_state.mut_or_insert_default().is_paused = true;
        assert_eq!(progress_ms(&cluster, 3000), 1000);
        cluster.player_state.mut_or_insert_default().is_paused = false;
        assert_eq!(progress_ms(&cluster, 3000), 4000);
        assert_eq!(progress_ms(&cluster, 9000), 5000, "capped at the duration");
    }

    #[test]
    fn a_hostile_player_state_never_reports_a_position_outside_the_track() {
        for position in [i64::MIN, -1, 5_001, i64::MAX] {
            for timestamp in [i64::MIN, 0, i64::MAX] {
                for speed in [f64::NAN, f64::NEG_INFINITY, -1.0, 0.0, 1e300, f64::INFINITY] {
                    let mut cluster = Cluster::new();
                    let state = cluster.player_state.mut_or_insert_default();
                    state.position_as_of_timestamp = position;
                    state.timestamp = timestamp;
                    state.playback_speed = speed;
                    state.is_playing = true;
                    let label = format!("{position} {timestamp} {speed}");
                    for now in [i64::MIN, 3_000, i64::MAX] {
                        state_duration(&mut cluster, 5_000);
                        let at = progress_ms(&cluster, now);
                        assert!((0..=5_000).contains(&at), "{label}: {at}");
                        for unknown in [0, -1, i64::MIN] {
                            state_duration(&mut cluster, unknown);
                            assert!(progress_ms(&cluster, now) >= 0, "{label} {unknown}");
                        }
                    }
                }
            }
        }
    }

    fn state_duration(cluster: &mut Cluster, duration: i64) {
        cluster.player_state.mut_or_insert_default().duration = duration;
    }

    fn device(name: &str, device_type: DeviceType, hidden: bool) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            device_type: EnumOrUnknown::new(device_type),
            volume: 65535,
            capabilities: MessageField::some(Capabilities {
                hidden,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn device_types_map_to_the_web_api_names() {
        assert_eq!(device_type(DeviceType::SMARTPHONE), "Smartphone");
        assert_eq!(device_type(DeviceType::HOME_THING), "Speaker");
        assert_eq!(device_type(DeviceType::CAR_THING), "Automobile");
        assert_eq!(device_type(DeviceType::CHROMEBOOK), "Computer");
        assert_eq!(device_type(DeviceType::OBSERVER), "Unknown");
    }

    #[test]
    fn a_device_deserializes_as_a_web_api_device() {
        let value = device_json("d1", &device("Phone", DeviceType::SMARTPHONE, false), true);
        assert_eq!(value["supports_volume"], true);
        let parsed: rspotify_model::Device = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.id.as_deref(), Some("d1"));
        assert_eq!(parsed.name, "Phone");
        assert!(parsed.is_active);
        assert_eq!(parsed.volume_percent, Some(100));
    }

    #[test]
    fn a_fixed_volume_device_does_not_offer_a_slider() {
        let mut info = device("Speaker", DeviceType::SPEAKER, false);
        info.capabilities.mut_or_insert_default().disable_volume = true;
        assert_eq!(device_json("d1", &info, true)["supports_volume"], false);
    }

    #[test]
    fn hidden_devices_and_the_own_observer_are_not_listed() {
        let mut cluster = Cluster::new();
        cluster.device.insert(
            "phone".into(),
            device("Phone", DeviceType::SMARTPHONE, false),
        );
        cluster
            .device
            .insert("ghost".into(), device("Ghost", DeviceType::SPEAKER, true));
        cluster.device.insert(
            "me".into(),
            device("Spotify Engine", DeviceType::OBSERVER, false),
        );
        let listed: Vec<&String> = visible_devices(&cluster, "me").map(|(id, _)| id).collect();
        assert_eq!(listed, vec!["phone"]);
    }

    #[test]
    fn repeat_reads_the_track_flag_before_the_context_flag() {
        let mut cluster = Cluster::new();
        assert_eq!(repeat_state(&cluster), "off");
        let options = cluster
            .player_state
            .mut_or_insert_default()
            .options
            .mut_or_insert_default();
        options.repeating_context = true;
        assert_eq!(repeat_state(&cluster), "context");
        cluster
            .player_state
            .mut_or_insert_default()
            .options
            .mut_or_insert_default()
            .repeating_track = true;
        assert_eq!(repeat_state(&cluster), "track");
    }

    #[test]
    fn a_web_api_repeat_state_sets_both_flags() {
        assert_eq!(repeat_flags(Some("track")), (true, true));
        assert_eq!(repeat_flags(Some("context")), (true, false));
        assert_eq!(repeat_flags(Some("off")), (false, false));
        assert_eq!(repeat_flags(None), (false, false));
    }

    #[test]
    fn the_context_type_is_the_uri_kind() {
        assert_eq!(context_kind("spotify:playlist:x"), "playlist");
        assert_eq!(context_kind("spotify:album:y"), "album");
        assert_eq!(context_kind("garbage"), "unknown");
    }

    #[test]
    fn a_command_goes_to_the_query_device_then_the_active_one() {
        let named = pairs(&[("device_id", "phone")]);
        assert_eq!(explicit_device(Query::new(&named)).unwrap(), Some("phone"));
        assert_eq!(explicit_device(Query::default()).unwrap(), None);
        let mut cluster = Cluster::new();
        let error = active_device(&cluster).unwrap_err();
        let refusal = error.downcast_ref::<SpotifyApiError>().unwrap();
        assert_eq!(refusal.status, StatusCode::NOT_FOUND);
        cluster.active_device_id = "speaker".into();
        assert_eq!(active_device(&cluster).unwrap(), "speaker");
    }

    #[test]
    fn only_an_unpaused_player_on_the_device_is_playing() {
        let mut cluster = Cluster::new();
        cluster.active_device_id = "phone".into();
        assert!(!is_playing_on(&cluster, "phone"));
        cluster.player_state.mut_or_insert_default().is_playing = true;
        assert!(is_playing_on(&cluster, "phone"));
        assert!(!is_playing_on(&cluster, "speaker"));
        cluster.player_state.mut_or_insert_default().is_paused = true;
        assert!(!is_playing_on(&cluster, "phone"));
    }

    #[test]
    fn a_refused_command_reads_as_a_web_api_restriction() {
        let status = |error: anyhow::Error| error.downcast::<SpotifyApiError>().unwrap().status;
        let refused = command_error(librespot_core::Error::permission_denied("no").into());
        assert!(
            refused.to_string().contains("Restriction violated"),
            "{refused}"
        );
        assert_eq!(status(refused), StatusCode::FORBIDDEN);
        let other = command_error(librespot_core::Error::unavailable("down").into());
        assert_eq!(status(other), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn only_a_spotify_uri_is_queued() {
        let queued = |uri: &str| {
            let query = pairs(&[("uri", uri)]);
            queue_uri(Query::new(&query)).map(str::to_string)
        };
        assert_eq!(
            queued("spotify:track:2JRo0gjbX4GrCqBYdRohoo").unwrap(),
            "spotify:track:2JRo0gjbX4GrCqBYdRohoo"
        );
        assert!(queued("spotify:episode:512ojhOuo1ktJprKbVcKyQ").is_ok());
        for refused in [
            "",
            "spotify:track:",
            "spotify:",
            "track:x",
            "https://evil.test/a",
        ] {
            let error = queued(refused).unwrap_err();
            let status = error.downcast::<SpotifyApiError>().unwrap().status;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused:?}");
        }
        assert!(queue_uri(Query::default()).is_err(), "no uri at all");
    }

    #[test]
    fn a_percentage_round_trips_through_the_remote_volume() {
        assert_eq!(remote_volume(0), 0);
        assert_eq!(remote_volume(100), 65535);
        assert_eq!(remote_volume(250), 65535);
        for percent in [1, 33, 50, 99] {
            assert_eq!(volume_percent(u32::from(remote_volume(percent))), percent);
        }
    }

    #[test]
    fn a_transfer_body_names_the_device_and_the_play_flag() {
        let body = json!({ "device_ids": ["phone"], "play": true });
        assert_eq!(transfer_target(Some(&body)).unwrap(), ("phone", true));
        let body = json!({ "device_ids": ["phone"] });
        assert_eq!(transfer_target(Some(&body)).unwrap(), ("phone", false));
        assert!(transfer_target(Some(&json!({ "device_ids": [] }))).is_err());
        assert!(transfer_target(None).is_err());
    }

    #[test]
    fn with_nothing_active_a_transfer_starts_from_its_target() {
        let mut cluster = Cluster::new();
        assert_eq!(transfer_source(&cluster, "phone"), "phone");
        cluster.active_device_id = "speaker".into();
        assert_eq!(transfer_source(&cluster, "phone"), "speaker");
    }

    #[test]
    fn an_assumed_device_is_active_before_the_dealer_says_so() {
        let observer = Observer::new(Cluster::new());
        observer.assume_active("phone", Some(false));
        let cluster = observer.recent().unwrap();
        assert_eq!(cluster.active_device_id, "phone");
        assert!(!is_playing_on(&cluster, "phone"), "a paused transfer");
        observer.assume_active("phone", Some(true));
        assert!(is_playing_on(&observer.recent().unwrap(), "phone"));
    }

    fn playing_on(device_id: &str) -> Cluster {
        let mut cluster = Cluster::new();
        cluster.active_device_id = device_id.into();
        cluster.player_state.mut_or_insert_default().is_playing = true;
        cluster
    }

    /// An observer whose last push came `age` ago.
    fn observer_seen(cluster: Cluster, age: Duration) -> Observer {
        let observer = Observer::new(cluster);
        observer.seen().at = SystemTime::now() - age;
        observer
    }

    #[tokio::test]
    async fn an_old_cluster_is_read_again_and_a_recent_one_is_not() {
        let observer = observer_seen(playing_on("phone"), CLUSTER_MAX_AGE / 2);
        let unread = || async { Err(anyhow!("must not be read")) };
        let cluster = observer.cluster_or(unread).await.unwrap();
        assert_eq!(cluster.active_device_id, "phone");

        let observer = observer_seen(playing_on("phone"), CLUSTER_MAX_AGE);
        let fresh = || async { Ok(playing_on("speaker")) };
        let cluster = observer.cluster_or(fresh).await.unwrap();
        assert_eq!(cluster.active_device_id, "speaker");
        assert!(
            observer.cluster_or(unread).await.is_ok(),
            "now it is recent"
        );

        let observer = observer_seen(playing_on("phone"), CLUSTER_MAX_AGE);
        let pushed = || async {
            observer.receive_cluster(playing_on("tv"));
            Ok(playing_on("speaker"))
        };
        let cluster = observer.cluster_or(pushed).await.unwrap();
        assert_eq!(
            cluster.active_device_id, "tv",
            "a push during the read wins"
        );

        // Even if the wall clock did not advance (or jumped back to `before`),
        // the monotonic cluster generation still lets the push win.
        let observer = observer_seen(playing_on("phone"), CLUSTER_MAX_AGE);
        let before_at = observer.seen().at;
        let same_tick_push = || async {
            observer.receive_cluster(playing_on("tv"));
            observer.seen().at = before_at;
            Ok(playing_on("speaker"))
        };
        let cluster = observer.cluster_or(same_tick_push).await.unwrap();
        assert_eq!(
            cluster.active_device_id, "tv",
            "generation distinguishes a push even with identical wall-clock timestamp"
        );

        observer.seen().at = SystemTime::now() + CLUSTER_MAX_AGE;
        assert!(observer.recent().is_none(), "the clock was moved back");
    }

    #[tokio::test]
    async fn an_old_cluster_ends_the_session_when_it_cannot_be_read_again() {
        let session = SpotifySession::unconnected();
        let old = observer_seen(playing_on("phone"), CLUSTER_MAX_AGE);
        session.observe_with(Arc::new(old));
        assert!(playback_state(&session).await.is_err());
        assert!(
            session.session().is_invalid(),
            "the next request reconnects"
        );
    }

    #[tokio::test]
    async fn an_old_cluster_never_stands_in_for_a_resume() {
        let query = pairs(&[("device_id", "phone")]);
        let resume = async |age| {
            let session = SpotifySession::unconnected();
            session.observe_with(Arc::new(observer_seen(playing_on("phone"), age)));
            play(&session, Query::new(&query), None).await
        };
        let playing = resume(Duration::ZERO).await;
        assert_eq!(playing.unwrap(), Value::Null, "it plays already");
        // The unconnected session cannot send, so an error says it was tried.
        assert!(resume(CLUSTER_MAX_AGE).await.is_err());
    }

    #[tokio::test]
    async fn a_play_after_a_pause_is_sent_until_spotify_reports_the_player_again() {
        let query = pairs(&[("device_id", "phone")]);
        let query = Query::new(&query);
        let session = SpotifySession::unconnected();
        let observer = Arc::new(Observer::new(playing_on("phone")));
        session.observe_with(observer.clone());
        assert!(play(&session, query, None).await.is_ok(), "it plays");

        // The unconnected session cannot send. A pause without an answer may
        // still have reached the player, and the error of the play after it
        // says that the play was tried.
        assert!(pause(&session, query).await.is_err());
        assert!(play(&session, query, None).await.is_err());

        observer.receive_cluster(playing_on("phone"));
        assert!(play(&session, query, None).await.is_ok(), "a newer report");
    }

    #[tokio::test]
    async fn a_pause_sent_while_the_cluster_is_read_again_is_not_forgotten() {
        let query = pairs(&[("device_id", "phone")]);
        let query = Query::new(&query);
        let session = SpotifySession::unconnected();
        let observer = Arc::new(observer_seen(playing_on("phone"), CLUSTER_MAX_AGE));
        session.observe_with(observer.clone());
        let read = || async {
            assert!(pause(&session, query).await.is_err());
            Ok(playing_on("phone"))
        };
        observer.cluster_or(read).await.unwrap();
        assert!(play(&session, query, None).await.is_err(), "it is sent");

        observer.seen().at = SystemTime::now() - CLUSTER_MAX_AGE;
        let later = || async { Ok(playing_on("phone")) };
        observer.cluster_or(later).await.unwrap();
        assert!(play(&session, query, None).await.is_ok(), "a later read");
    }

    #[tokio::test]
    async fn a_start_that_spotify_took_outdates_only_the_pauses_before_it() {
        let observer = Observer::new(playing_on("phone"));
        observer.mark_pause_sent();
        let failed = observer.starting(async { Err::<(), _>("offline") });
        assert!(failed.await.is_err());
        assert!(!observer.plays_already("phone"), "nothing was started");
        let paused_meanwhile = observer.starting(async {
            observer.mark_pause_sent();
            Ok::<_, ()>(())
        });
        paused_meanwhile.await.unwrap();
        assert!(!observer.plays_already("phone"), "the pause may be later");
        observer.starting(async { Ok::<_, ()>(()) }).await.unwrap();
        assert!(
            observer.plays_already("phone"),
            "a repeat has nothing to do"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_observer_stops_when_the_dealer_ends_or_a_register_fails() {
        use futures::channel::mpsc::unbounded;
        let observer = Arc::new(Observer::new(Cluster::new()));
        let cluster = |id: &str| Cluster {
            active_device_id: id.into(),
            ..Default::default()
        };

        let (ids, id_stream) = unbounded();
        let (updates, update_stream) = unbounded::<Result<ClusterUpdate, _>>();
        ids.unbounded_send(Ok("a".to_string())).unwrap();
        drop((ids, updates));
        let registered = |id: String| std::future::ready(Ok(cluster(&id)));
        follow(
            id_stream,
            update_stream,
            registered,
            Arc::downgrade(&observer),
        )
        .await;
        assert_eq!(observer.recent().unwrap().active_device_id, "a");

        let (ids, id_stream) = unbounded();
        let (_updates, update_stream) = unbounded::<Result<ClusterUpdate, _>>();
        ids.unbounded_send(Ok("b".to_string())).unwrap();
        let refused = |_| std::future::ready(Err(anyhow!("register failed")));
        let following = follow(id_stream, update_stream, refused, Arc::downgrade(&observer));
        assert!(
            tokio::time::timeout(Duration::from_secs(60), following)
                .await
                .is_ok(),
            "a failed register must retire the session"
        );
        drop(ids);
    }

    #[test]
    fn prop_play_command_enforces_position_ms_and_spotify_uris() {
        use crate::prop;
        use rand::Rng;

        prop::check("player_play_command", |rng, case| {
            let mut body = serde_json::Map::new();
            let valid_uri = format!("spotify:track:{}", prop::spotify_id(rng, 12));
            let invalid_uri = prop::pick(
                rng,
                &[
                    "",
                    "spotify:track:",
                    "spotify::abc",
                    "https://open.spotify.com/track/abc",
                    "track:abc",
                    "spotify:/\0:_ł",
                    "spotify:track:a/b",
                    "spotify:track:a\nb",
                ],
            );
            let mode = rng.random_range(0..5);
            let (starts_anew, has_bad_uri) = match mode {
                0 => (false, false),
                1 => {
                    body.insert("context_uri".into(), json!(valid_uri));
                    (true, false)
                }
                2 => {
                    body.insert("context_uri".into(), json!(invalid_uri));
                    (true, true)
                }
                3 => {
                    body.insert("uris".into(), json!([valid_uri]));
                    (true, false)
                }
                _ => {
                    body.insert("uris".into(), json!([valid_uri, invalid_uri]));
                    (true, true)
                }
            };
            let bad_offset_uri = rng.random_bool(0.25);
            if bad_offset_uri {
                body.insert("offset".into(), json!({ "uri": invalid_uri }));
            }

            let pos_kind = rng.random_range(0..5);
            match pos_kind {
                0 => {}
                1 => {
                    body.insert("position_ms".into(), json!(0));
                }
                2 => {
                    let pos = rng.random_range(1u64..=10_000_000);
                    body.insert("position_ms".into(), json!(pos));
                }
                3 => {
                    let neg = rng.random_range(-100_000i64..0);
                    body.insert("position_ms".into(), json!(neg));
                }
                _ => {
                    body.insert("position_ms".into(), json!("1000"));
                }
            }

            let result = play_command(Some(&Value::Object(body)));
            let status = result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<SpotifyApiError>())
                .map(|e| e.status);

            match pos_kind {
                3 | 4 => assert_eq!(
                    status,
                    Some(StatusCode::BAD_REQUEST),
                    "case {case}: non-u64 position_ms must be 400"
                ),
                2 => assert_eq!(
                    status,
                    Some(StatusCode::NOT_IMPLEMENTED),
                    "case {case}: positive position_ms must be 501"
                ),
                1 if !starts_anew => assert_eq!(
                    status,
                    Some(StatusCode::NOT_IMPLEMENTED),
                    "case {case}: position_ms 0 on bare resume must be 501"
                ),
                _ if has_bad_uri || bad_offset_uri => assert_eq!(
                    status,
                    Some(StatusCode::BAD_REQUEST),
                    "case {case}: invalid uri must be 400"
                ),
                _ => {
                    let cmd = result.expect("valid play body must succeed");
                    assert_eq!(cmd.is_some(), starts_anew, "case {case}");
                }
            }
        });
    }

    #[tokio::test]
    async fn prop_observer_pause_state_machine_never_skips_play_after_pause() {
        use crate::prop;
        use rand::Rng;

        prop::check_async("player_observer_pause_sm", 64, async |rng, case| {
            let observer = Observer::new(playing_on("phone"));
            let mut pause_active = false;
            for step in 1u64..=16 {
                match rng.random_range(0..6) {
                    // User pauses: local pause is now active.
                    0 => {
                        observer.mark_pause_sent();
                        pause_active = true;
                    }
                    // Dealer pushes a fresh cluster: supersedes any earlier pause.
                    1 => {
                        observer.receive_cluster(playing_on("phone"));
                        pause_active = false;
                    }
                    // A stale refresh reads the cluster, optionally racing with a pause.
                    2 => {
                        observer.seen().at = SystemTime::UNIX_EPOCH;
                        let pause_during = rng.random_bool(0.5);
                        let obs = &observer;
                        let _ = obs
                            .cluster_or(|| async {
                                if pause_during {
                                    obs.mark_pause_sent();
                                }
                                Ok(playing_on("phone"))
                            })
                            .await
                            .unwrap();
                        pause_active = pause_during;
                    }
                    // A stale refresh racing with a dealer push (and optional pause after push).
                    3 => {
                        observer.seen().at = SystemTime::UNIX_EPOCH;
                        let pause_after_push = rng.random_bool(0.5);
                        let obs = &observer;
                        let cluster = obs
                            .cluster_or(|| async {
                                obs.receive_cluster(playing_on("phone"));
                                if pause_after_push {
                                    obs.mark_pause_sent();
                                }
                                Ok(playing_on("stale-device"))
                            })
                            .await
                            .unwrap();
                        assert_eq!(
                            cluster.active_device_id, "phone",
                            "case {case} step {step}: push must win over refresh"
                        );
                        pause_active = pause_after_push;
                    }
                    // `starting` succeeds (optionally racing with a new pause during the call).
                    4 => {
                        let pause_during = rng.random_bool(0.5);
                        let obs = &observer;
                        obs.starting(async {
                            if pause_during {
                                obs.mark_pause_sent();
                            }
                            Ok::<_, ()>(())
                        })
                        .await
                        .unwrap();
                        pause_active = pause_during;
                    }
                    // `starting` fails: must NEVER clear an active pause.
                    _ => {
                        let _ = observer.starting(async { Err::<(), _>("offline") }).await;
                    }
                }
                assert_eq!(
                    observer.plays_already("phone"),
                    !pause_active,
                    "case {case} step {step}: pause_active={pause_active}"
                );
                assert_eq!(
                    matches!(observer.seen().pause, OptimisticPause::Pending(_)),
                    pause_active,
                    "case {case} step {step}"
                );
            }
        })
        .await;
    }

    #[test]
    fn prop_volume_conversion_is_bounded_monotonic_and_roundtrips() {
        use crate::prop;
        use rand::Rng;

        for p in 0..=100u32 {
            assert_eq!(volume_percent(u32::from(remote_volume(p))), p);
        }
        prop::check("player_volume_bounds", |rng, case| {
            let a: u32 = rng.random();
            let b: u32 = rng.random();
            assert!(volume_percent(a) <= 100, "case {case}: a={a}");
            if a <= b {
                assert!(
                    volume_percent(a) <= volume_percent(b),
                    "case {case}: not monotonic for {a} <= {b}"
                );
                assert!(
                    remote_volume(a) <= remote_volume(b),
                    "case {case}: remote_volume not monotonic for {a} <= {b}"
                );
            }
        });
    }
}
