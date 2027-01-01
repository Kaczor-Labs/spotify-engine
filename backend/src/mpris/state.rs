//! Soloist WebSocket events as MPRIS2 state, and MPRIS2 calls as Soloist
//! commands. No I/O happens here, and the caller passes in the time.
use crate::platform::PlaybackClock;
use crate::uri::{Uri, cover_size};
use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Property, Time, TrackId};
use serde_json::{Value, json};
use std::cmp::Reverse;

/// A position jump larger than this is a seek, not clock drift.
const SEEK_TOLERANCE_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Status {
    #[default]
    Idle,
    Playing,
    Paused,
    Buffering,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Repeat {
    #[default]
    Off,
    Context,
    Track,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Item {
    uri: String,
    title: String,
    artists: Vec<String>,
    album: String,
    art_url: String,
    duration_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Player {
    logged_in: bool,
    status: Status,
    item: Option<Item>,
    clock: PlaybackClock,
    /// 0 to 100.
    volume: u8,
    shuffle: bool,
    repeat: Repeat,
}

/// What MPRIS clients must hear after one event.
#[derive(Default)]
pub struct Update {
    pub properties: Vec<Property>,
    pub seeked: Option<Time>,
    /// Soloist just logged in; ask it for the full playback state.
    pub refresh: bool,
}

fn name(entity: &Value) -> &str {
    entity["decorations"]["identity"]["name"]
        .as_str()
        .unwrap_or_default()
}

/// The largest cover Soloist lists.
fn cover(entity: &Value) -> String {
    let covers = entity["decorations"]["visual_identity"]["cover"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    covers
        .iter()
        .min_by_key(|cover| Reverse(cover["size"].as_str().and_then(cover_size)))
        .and_then(|cover| cover["url"].as_str())
        .filter(|url| url.starts_with("https://"))
        .unwrap_or_default()
        .to_string()
}

fn item(entity: &Value) -> Option<Item> {
    let uri = entity["uri"].as_str().filter(|uri| !uri.is_empty())?;
    let decorations = &entity["decorations"];
    Some(Item {
        uri: uri.to_string(),
        title: name(entity).to_string(),
        artists: decorations["creators"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|creator| name(&creator["entity"]).to_string())
            .filter(|artist| !artist.is_empty())
            .collect(),
        album: name(&decorations["parent"]["entity"]).to_string(),
        art_url: cover(entity),
        duration_ms: decorations["playback"]["duration_ms"]
            .as_i64()
            .unwrap_or(0)
            .max(0),
    })
}

fn status(value: &Value) -> Status {
    match value.as_str() {
        Some("playing") => Status::Playing,
        Some("paused") => Status::Paused,
        Some("buffering") => Status::Buffering,
        _ => Status::Idle,
    }
}

fn anchor(value: &Value) -> Option<PlaybackClock> {
    Some(PlaybackClock {
        position_ms: value["position_ms"].as_f64()? as i64,
        timestamp_ms: value["timestamp_ms"].as_f64()? as i64,
        speed: value["speed"].as_f64().unwrap_or(0.0).clamp(0.0, 8.0),
    })
}

fn volume(value: &Value) -> Option<u8> {
    Some(value.as_f64()?.clamp(0.0, 100.0).round() as u8)
}

impl Player {
    /// Applies one Soloist event that arrived at `now_ms`. Unknown events
    /// change nothing.
    pub fn apply_at(&mut self, event: &Value, now_ms: i64) -> Update {
        let before = self.clone();
        let mut update = Update::default();
        match event["type"].as_str().unwrap_or_default() {
            "auth_state" => {
                if event["logged_in"] == true {
                    update.refresh = !self.logged_in;
                    self.logged_in = true;
                } else {
                    *self = Self::default();
                }
            }
            "playback_state" => {
                self.logged_in = true;
                self.status = status(&event["status"]);
                self.item = item(&event["item"]);
                self.volume = volume(&event["volume"]).unwrap_or(self.volume);
                self.options(&event["options"]);
                update.seeked = self.move_to(anchor(&event["position"]));
            }
            "track_changed" => {
                let new = item(&event["item"]);
                // Another track starts at its beginning; the last track's
                // position must not carry over until Soloist syncs one.
                if new.as_ref().map(|item| &item.uri) != self.item.as_ref().map(|item| &item.uri) {
                    self.clock = PlaybackClock {
                        position_ms: 0,
                        timestamp_ms: now_ms,
                        speed: self.clock.speed,
                    };
                }
                self.item = new;
            }
            "playback_changed" => {
                self.status = status(&event["status"]);
                // Soloist may sync the position later; until then it must not run on
                // while paused, nor stand still once playing again.
                let speed = match self.status {
                    Status::Playing if self.clock.speed == 0.0 => Some(1.0),
                    Status::Playing => None,
                    _ => Some(0.0),
                };
                if let Some(speed) = speed {
                    self.clock = PlaybackClock {
                        position_ms: self.position_ms(now_ms),
                        timestamp_ms: now_ms,
                        speed,
                    };
                }
            }
            "volume_changed" => self.volume = volume(&event["volume"]).unwrap_or(self.volume),
            "options_changed" => self.options(&event["options"]),
            "position_sync" => update.seeked = self.move_to(anchor(&event["position"])),
            _ => {}
        }
        update.properties = self.changes(&before);
        update
    }

    /// The state with no Soloist behind it.
    pub fn reset(&mut self) -> Update {
        let before = std::mem::take(self);
        Update {
            properties: self.changes(&before),
            ..Update::default()
        }
    }

    fn options(&mut self, options: &Value) {
        if let Some(shuffle) = options["shuffle"].as_bool() {
            self.shuffle = shuffle;
        }
        self.repeat = match options["repeat"].as_str() {
            Some("off") => Repeat::Off,
            Some("context") => Repeat::Context,
            Some("track") => Repeat::Track,
            _ => self.repeat,
        };
    }

    /// Takes a new position anchor; a jump away from where the old one would
    /// be by now is reported as `Seeked`, at the position `Position` gives.
    /// A position before the start counts as the start, so playback runs on
    /// from there at once.
    fn move_to(&mut self, new: Option<PlaybackClock>) -> Option<Time> {
        let mut new = new?;
        new.position_ms = new.position_ms.max(0);
        let jumped = new.position_ms.abs_diff(self.clock.at(new.timestamp_ms)) > SEEK_TOLERANCE_MS;
        self.clock = new;
        jumped.then(|| time_from_millis(self.position_ms(new.timestamp_ms)))
    }

    fn changes(&self, before: &Self) -> Vec<Property> {
        let mut changed = Vec::new();
        if self.playback_status() != before.playback_status() {
            changed.push(Property::PlaybackStatus(self.playback_status()));
        }
        if self.item != before.item {
            changed.push(Property::Metadata(self.metadata()));
        }
        if self.can_seek() != before.can_seek() {
            changed.push(Property::CanSeek(self.can_seek()));
        }
        if self.volume != before.volume {
            changed.push(Property::Volume(self.mpris_volume()));
        }
        if self.shuffle != before.shuffle {
            changed.push(Property::Shuffle(self.shuffle));
        }
        if self.repeat != before.repeat {
            changed.push(Property::LoopStatus(self.loop_status()));
        }
        changed
    }

    pub fn playback_status(&self) -> PlaybackStatus {
        match self.status {
            Status::Playing | Status::Buffering => PlaybackStatus::Playing,
            Status::Paused => PlaybackStatus::Paused,
            Status::Idle => PlaybackStatus::Stopped,
        }
    }

    pub fn loop_status(&self) -> LoopStatus {
        match self.repeat {
            Repeat::Off => LoopStatus::None,
            Repeat::Context => LoopStatus::Playlist,
            Repeat::Track => LoopStatus::Track,
        }
    }

    pub fn mpris_volume(&self) -> f64 {
        f64::from(self.volume) / 100.0
    }

    pub fn metadata(&self) -> Metadata {
        let mut metadata = Metadata::new();
        let Some(item) = &self.item else {
            return metadata;
        };
        metadata.set_trackid(Some(track_id(&item.uri)));
        metadata.set_url(Some(item.uri.clone()));
        metadata.set_title(Some(item.title.clone()));
        if item.duration_ms > 0 {
            metadata.set_length(Some(time_from_millis(item.duration_ms)));
        }
        if !item.artists.is_empty() {
            metadata.set_artist(Some(item.artists.clone()));
        }
        if !item.album.is_empty() {
            metadata.set_album(Some(item.album.clone()));
        }
        if !item.art_url.is_empty() {
            metadata.set_art_url(Some(item.art_url.clone()));
        }
        metadata
    }

    /// The position now, inside the track.
    pub fn position_ms(&self, now_ms: i64) -> i64 {
        let duration_ms = self.item.as_ref().map_or(0, |item| item.duration_ms);
        self.clock.within(now_ms, duration_ms)
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn can_seek(&self) -> bool {
        self.item.is_some()
    }

    /// `pause` while playing, else `play`.
    pub fn toggle_play_command(&self) -> Value {
        let playing = self.playback_status() == PlaybackStatus::Playing;
        command(if playing { "pause" } else { "play" }, Value::Null)
    }

    /// The `seek` command for an MPRIS `Seek` by `offset_ms`, held inside the
    /// track.
    pub fn seek_by(&self, offset_ms: i64, now_ms: i64) -> Option<Value> {
        let end = self.item.as_ref()?.duration_ms;
        let target = self.position_ms(now_ms).saturating_add(offset_ms).max(0);
        self.seek_to(None, if end > 0 { target.min(end) } else { target })
    }

    /// The `seek` command for an MPRIS position, or `None` when the position
    /// is not inside the track `track` names.
    pub fn seek_to(&self, track: Option<&TrackId>, position_ms: i64) -> Option<Value> {
        let item = self.item.as_ref()?;
        if track.is_some_and(|track| *track != track_id(&item.uri)) {
            return None;
        }
        let inside = position_ms >= 0 && (item.duration_ms == 0 || position_ms <= item.duration_ms);
        inside.then(|| command("seek", json!({ "position_ms": position_ms })))
    }
}

/// A Soloist command frame.
pub fn command(name: &str, fields: Value) -> Value {
    let mut frame = json!({ "type": "command", "command": name });
    if let (Some(frame), Some(fields)) = (frame.as_object_mut(), fields.as_object()) {
        frame.extend(fields.clone());
    }
    frame
}

pub fn shuffle_command(enabled: bool) -> Value {
    command("set_shuffle", json!({ "enabled": enabled }))
}

/// MPRIS time from Soloist milliseconds, saturated instead of overflowing.
pub fn time_from_millis(ms: i64) -> Time {
    Time::from_micros(ms.saturating_mul(1000))
}

/// `None` for a volume that is not a number.
pub fn volume_command(volume: f64) -> Option<Value> {
    if volume.is_nan() {
        return None;
    }
    let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
    Some(command("set_volume", json!({ "volume": percent })))
}

/// Soloist sets repeat with two switches; the one that turns off goes first.
pub fn repeat_commands(status: LoopStatus) -> [Value; 2] {
    let switch = |name, enabled: bool| command(name, json!({ "enabled": enabled }));
    match status {
        LoopStatus::None => [
            switch("set_repeat_track", false),
            switch("set_repeat_context", false),
        ],
        LoopStatus::Playlist => [
            switch("set_repeat_track", false),
            switch("set_repeat_context", true),
        ],
        LoopStatus::Track => [
            switch("set_repeat_context", false),
            switch("set_repeat_track", true),
        ],
    }
}

/// The `play` command for an MPRIS `OpenUri`; only playable Spotify URIs pass.
pub fn open_command(uri: &str) -> Option<Value> {
    let Uri { kind, id } = Uri::parse(uri)?;
    let playable = matches!(
        kind,
        "track" | "album" | "playlist" | "episode" | "show" | "artist"
    ) && (1..=64).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric());
    playable.then(|| command("play", json!({ "uri": uri })))
}

pub fn track_id(uri: &str) -> TrackId {
    let id: String = uri
        .rsplit(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if id.is_empty() {
        return TrackId::NO_TRACK;
    }
    TrackId::try_from(format!("/com/spotify/soloist/track/{id}")).unwrap_or(TrackId::NO_TRACK)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn snapshot() -> Value {
        json!({
          "type": "playback_state",
          "status": "playing",
          "item": {
            "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo",
            "entity_type": "track",
            "decorations": {
              "identity": { "name": "My Song" },
              "visual_identity": { "cover": [
                { "url": "https://i.scdn.co/image/small", "size": "small" },
                { "url": "https://i.scdn.co/image/large", "size": "large" },
              ] },
              "parent": { "entity": { "decorations": { "identity": { "name": "Album Name" } } } },
              "creators": [
                { "entity": { "decorations": { "identity": { "name": "Artist One" } } } },
                { "entity": { "decorations": { "identity": { "name": "Artist Two" } } } },
              ],
              "playback": { "duration_ms": 210000, "content_ratings": [] },
            },
          },
          "position": { "position_ms": 45000, "timestamp_ms": 1_000_000, "speed": 1.0 },
          "volume": 65,
          "is_active": true,
          "options": { "shuffle": true, "repeat": "context", "playback_speed": 1.0, "modes": {} },
        })
    }

    fn playing() -> Player {
        let mut player = Player::default();
        player.apply_at(&json!({ "type": "auth_state", "logged_in": true }), NOW);
        player.apply_at(&snapshot(), NOW);
        player
    }

    #[test]
    fn a_playback_snapshot_becomes_mpris_state() {
        let mut player = Player::default();
        let login = player.apply_at(&json!({ "type": "auth_state", "logged_in": true }), NOW);
        assert!(login.refresh, "a login asks Soloist for its state");
        assert!(login.properties.is_empty());

        let update = player.apply_at(&snapshot(), NOW);
        assert_eq!(update.properties.len(), 6);
        assert!(matches!(
            update.properties[0],
            Property::PlaybackStatus(PlaybackStatus::Playing)
        ));
        assert!(
            update
                .properties
                .iter()
                .any(|p| matches!(p, Property::CanSeek(true)))
        );
        assert!(
            update
                .properties
                .iter()
                .any(|p| matches!(p, Property::Shuffle(true)))
        );
        assert!(
            update
                .properties
                .iter()
                .any(|p| matches!(p, Property::LoopStatus(LoopStatus::Playlist)))
        );

        let metadata = player.metadata();
        assert_eq!(metadata.title(), Some("My Song"));
        assert_eq!(
            metadata.artist(),
            Some(vec!["Artist One".to_string(), "Artist Two".to_string()])
        );
        assert_eq!(metadata.album(), Some("Album Name"));
        assert_eq!(metadata.length(), Some(Time::from_millis(210_000)));
        assert_eq!(
            metadata.art_url().as_deref(),
            Some("https://i.scdn.co/image/large")
        );
        assert_eq!(
            metadata.url().as_deref(),
            Some("spotify:track:2JRo0gjbX4GrCqBYdRohoo")
        );
        assert_eq!(
            metadata.trackid(),
            Some(TrackId::try_from("/com/spotify/soloist/track/2JRo0gjbX4GrCqBYdRohoo").unwrap())
        );
        assert_eq!(player.mpris_volume(), 0.65);
        assert_eq!(player.loop_status(), LoopStatus::Playlist);
    }

    #[test]
    fn granular_events_change_one_property_each() {
        let mut player = playing();
        let paused = player.apply_at(
            &json!({ "type": "playback_changed", "status": "paused" }),
            NOW,
        );
        assert_eq!(paused.properties.len(), 1);
        assert!(matches!(
            paused.properties[0],
            Property::PlaybackStatus(PlaybackStatus::Paused)
        ));
        let again = player.apply_at(
            &json!({ "type": "playback_changed", "status": "paused" }),
            NOW,
        );
        assert!(
            again.properties.is_empty(),
            "an unchanged state is not announced"
        );

        let buffering = player.apply_at(
            &json!({ "type": "playback_changed", "status": "buffering" }),
            NOW,
        );
        assert!(matches!(
            buffering.properties[0],
            Property::PlaybackStatus(PlaybackStatus::Playing)
        ));

        let volume = player.apply_at(&json!({ "type": "volume_changed", "volume": 42 }), NOW);
        assert!(matches!(&volume.properties[..], [Property::Volume(v)] if *v == 0.42));

        let options = player.apply_at(
            &json!({
              "type": "options_changed",
              "options": { "shuffle": false, "repeat": "track" },
            }),
            NOW,
        );
        assert_eq!(options.properties.len(), 2);
        assert_eq!(player.loop_status(), LoopStatus::Track);

        let track = player.apply_at(&json!({
          "type": "track_changed",
          "item": { "uri": "spotify:episode:abc", "decorations": { "identity": { "name": "Talk" } } },
        }), NOW);
        assert_eq!(
            track.properties.len(),
            1,
            "only metadata: a track follows a track, so CanSeek stays"
        );
        assert_eq!(player.metadata().title(), Some("Talk"));
        assert_eq!(player.metadata().length(), None);

        for ignored in [
            json!({ "type": "queue_changed", "upcoming": [] }),
            json!({ "type": "command_result", "command": "pause" }),
            json!({ "type": "error", "message": "x" }),
            json!({ "type": "context_changed", "context": {} }),
            json!("not an event"),
        ] {
            assert!(
                player.apply_at(&ignored, NOW).properties.is_empty(),
                "{ignored}"
            );
        }
    }

    #[test]
    fn a_new_track_starts_at_its_beginning() {
        let mut player = playing();
        assert_eq!(player.position_ms(NOW + 10_000), 55_000);
        let next = json!({
          "type": "track_changed",
          "item": {
            "uri": "spotify:track:next",
            "decorations": { "playback": { "duration_ms": 300000 } },
          },
        });
        player.apply_at(&next, NOW + 10_000);
        assert_eq!(player.position_ms(NOW + 10_000), 0);
        assert_eq!(player.position_ms(NOW + 12_000), 2_000, "and runs on");

        player.apply_at(&next, NOW + 20_000);
        assert_eq!(
            player.position_ms(NOW + 20_000),
            10_000,
            "the same track again keeps its position"
        );
    }

    #[test]
    fn a_pause_freezes_the_position_at_once() {
        let mut player = playing();
        player.apply_at(
            &json!({ "type": "playback_changed", "status": "paused" }),
            1_010_000,
        );
        assert_eq!(player.position_ms(1_010_000), 55_000);
        assert_eq!(
            player.position_ms(1_900_000),
            55_000,
            "paused, so it stands still"
        );
        player.apply_at(
            &json!({ "type": "playback_changed", "status": "playing" }),
            2_000_000,
        );
        assert_eq!(
            player.position_ms(2_005_000),
            60_000,
            "it runs again from where it stopped"
        );
    }

    #[test]
    fn the_position_runs_with_the_clock_and_a_jump_is_a_seek() {
        let mut player = playing();
        assert_eq!(player.position_ms(1_000_000), 45_000);
        assert_eq!(player.position_ms(1_010_000), 55_000);
        assert_eq!(player.position_ms(9_000_000), 210_000, "never past the end");

        let drift = player.apply_at(
            &json!({
              "type": "position_sync",
              "position": { "position_ms": 50_200, "timestamp_ms": 1_005_000, "speed": 1.0 },
            }),
            NOW,
        );
        assert_eq!(drift.seeked, None, "the clock explains this position");

        let pause = player.apply_at(
            &json!({
              "type": "position_sync",
              "position": { "position_ms": 60_200, "timestamp_ms": 1_015_000, "speed": 0.0 },
            }),
            NOW,
        );
        assert_eq!(pause.seeked, None);
        assert_eq!(
            player.position_ms(2_000_000),
            60_200,
            "a paused position stands still"
        );

        let seek = player.apply_at(
            &json!({
              "type": "position_sync",
              "position": { "position_ms": 120_000, "timestamp_ms": 2_000_000, "speed": 1.0 },
            }),
            NOW,
        );
        assert_eq!(seek.seeked, Some(Time::from_millis(120_000)));
    }

    #[test]
    fn a_hostile_position_never_leaves_the_track() {
        for position in [
            json!(-5_000),
            json!(-1),
            json!(210_001),
            json!(i64::MIN),
            json!(u64::MAX),
            json!(-1e300),
            json!(1e300),
        ] {
            for timestamp in [json!(NOW), json!(i64::MIN), json!(u64::MAX), json!(-1e300)] {
                for speed in [json!(1.0), json!(-1.0), json!(1e300), json!("fast")] {
                    let mut player = playing();
                    let update = player.apply_at(
                        &json!({
                          "type": "position_sync",
                          "position": {
                            "position_ms": position, "timestamp_ms": timestamp, "speed": speed,
                          },
                        }),
                        NOW,
                    );
                    let label = format!("{position} {timestamp} {speed}");
                    for now in [i64::MIN, NOW, NOW + 1_000, i64::MAX] {
                        let at = player.position_ms(now);
                        assert!((0..=210_000).contains(&at), "{label}: {at}");
                    }
                    if let Some(seeked) = update.seeked {
                        let at = seeked.as_millis();
                        assert!((0..=210_000).contains(&at), "{label}: seeked to {at}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_position_before_the_start_counts_as_the_start() {
        let sync = |position_ms: i64, timestamp_ms: i64, speed: f64| {
            json!({
              "type": "position_sync",
              "position": {
                "position_ms": position_ms, "timestamp_ms": timestamp_ms, "speed": speed,
              },
            })
        };
        let mut player = playing();
        assert_eq!(
            player.apply_at(&sync(0, NOW, 0.0), NOW).seeked,
            Some(Time::from_millis(0))
        );
        assert_eq!(
            player.apply_at(&sync(-5_000, NOW, 0.0), NOW).seeked,
            None,
            "already at the start"
        );
        player.apply_at(&sync(-5_000, NOW, 1.0), NOW);
        assert_eq!(
            player.position_ms(NOW + 2_000),
            2_000,
            "playback runs on from the start at once"
        );
        assert_eq!(
            player
                .apply_at(&sync(2_000, NOW + 2_000, 1.0), NOW + 2_000)
                .seeked,
            None,
            "the clock explains this position"
        );
    }

    #[test]
    fn a_position_that_is_no_number_is_ignored() {
        for position in [
            json!(null),
            json!("45000"),
            json!([1]),
            json!({ "position_ms": "1", "timestamp_ms": NOW }),
            json!({ "position_ms": 1 }),
            json!({ "timestamp_ms": NOW }),
        ] {
            let mut player = playing();
            let update = player.apply_at(
                &json!({ "type": "position_sync", "position": position }),
                NOW,
            );
            assert_eq!(update.seeked, None, "{position}");
            assert_eq!(player.position_ms(NOW), 45_000, "{position}");
        }
    }

    #[test]
    fn a_logout_or_a_lost_connection_stops_the_player() {
        let mut player = playing();
        let update = player.apply_at(&json!({ "type": "auth_state", "logged_in": false }), NOW);
        assert_eq!(player, Player::default());
        assert!(matches!(
            update.properties[0],
            Property::PlaybackStatus(PlaybackStatus::Stopped)
        ));
        assert!(
            update
                .properties
                .iter()
                .any(|p| matches!(p, Property::CanSeek(false)))
        );
        assert_eq!(player.metadata().title(), None);

        let mut player = playing();
        assert_eq!(player.reset().properties.len(), 6);
        assert!(player.reset().properties.is_empty());
    }

    #[test]
    fn mpris_calls_become_soloist_commands() {
        assert_eq!(
            command("skip_next", Value::Null),
            json!({ "type": "command", "command": "skip_next" })
        );
        assert_eq!(
            volume_command(0.5),
            Some(json!({ "type": "command", "command": "set_volume", "volume": 50 }))
        );
        assert_eq!(volume_command(7.0).unwrap()["volume"], 100);
        assert_eq!(volume_command(-1.0).unwrap()["volume"], 0);
        assert_eq!(volume_command(f64::NAN), None, "NaN must not mute");

        let [first, second] = repeat_commands(LoopStatus::Track);
        assert_eq!(
            first,
            json!({ "type": "command", "command": "set_repeat_context", "enabled": false })
        );
        assert_eq!(
            second,
            json!({ "type": "command", "command": "set_repeat_track", "enabled": true })
        );
        let [first, second] = repeat_commands(LoopStatus::Playlist);
        assert_eq!(
            (first["command"].as_str(), first["enabled"].as_bool()),
            (Some("set_repeat_track"), Some(false))
        );
        assert_eq!(
            (second["command"].as_str(), second["enabled"].as_bool()),
            (Some("set_repeat_context"), Some(true))
        );
        let [first, second] = repeat_commands(LoopStatus::None);
        assert_eq!(first["enabled"], false);
        assert_eq!(second["enabled"], false);
    }

    #[test]
    fn a_seek_must_name_the_current_track_and_stay_inside_it() {
        let player = playing();
        let current = track_id("spotify:track:2JRo0gjbX4GrCqBYdRohoo");
        assert_eq!(
            player.seek_to(Some(&current), 30_000),
            Some(json!({ "type": "command", "command": "seek", "position_ms": 30000 }))
        );
        assert_eq!(
            player.seek_to(Some(&track_id("spotify:track:other")), 30_000),
            None
        );
        assert_eq!(player.seek_to(Some(&current), 210_001), None);
        assert_eq!(player.seek_to(None, -1), None);
        assert_eq!(
            Player::default().seek_to(None, 0),
            None,
            "nothing to seek in"
        );
    }

    #[test]
    fn only_playable_spotify_uris_are_opened() {
        assert_eq!(
            open_command("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"),
            Some(json!({
              "type": "command", "command": "play", "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
            }))
        );
        for refused in [
            "https://open.spotify.com/track/x",
            "spotify:user:x",
            "spotify:track:",
            "spotify:track:a:b",
            "spotify:track:a\"}",
            "file:///etc/passwd",
        ] {
            assert_eq!(open_command(refused), None, "{refused}");
        }
        assert_eq!(track_id("spotify:track:"), TrackId::NO_TRACK);
    }

    #[test]
    fn an_out_of_range_time_saturates() {
        assert_eq!(time_from_millis(1_500), Time::from_micros(1_500_000));
        assert_eq!(time_from_millis(i64::MAX), Time::from_micros(i64::MAX));
        assert_eq!(time_from_millis(i64::MIN), Time::from_micros(i64::MIN));
    }

    #[test]
    fn prop_mpris_player_keeps_positions_seeked_volume_and_can_seek_valid() {
        use crate::prop;
        use rand::Rng;

        let make_item = |uri: &str, duration_ms: i64| {
            json!({
                "uri": uri,
                "decorations": {
                    "identity": { "name": "Song" },
                    "playback": { "duration_ms": duration_ms },
                }
            })
        };

        prop::check("mpris_player_invariants", |rng, case| {
            // Standalone volume & time edge properties.
            let v = prop::edge_f64(rng);
            match volume_command(v) {
                None => assert!(v.is_nan(), "case {case}: rejected finite {v}"),
                Some(cmd) => {
                    assert!(!v.is_nan(), "case {case}: accepted NaN");
                    let pct = cmd["volume"].as_u64().unwrap();
                    assert!(pct <= 100, "case {case}: pct={pct}");
                }
            }
            let _ = time_from_millis(prop::edge_i64(rng));

            // Event sequence invariants on Player.
            let mut player = Player::default();
            let mut now_ms = 1_000_000i64;
            let uris = [
                "spotify:track:1111111111111111111111",
                "spotify:track:2222222222222222222222",
            ];
            for step in 0..20 {
                now_ms = now_ms.saturating_add(rng.random_range(0..=5_000));
                let before_can_seek = player.can_seek();
                let before_uri = player.item.as_ref().map(|item| item.uri.clone());
                let event = match rng.random_range(0..7) {
                    0 => json!({ "type": "auth_state", "logged_in": rng.random_bool(0.7) }),
                    1 => {
                        let dur = *prop::pick(rng, &[-10, 0, 1_000, 180_000]);
                        let pos = prop::edge_i64(rng).clamp(-1_000_000, 1_000_000);
                        let st = *prop::pick(rng, &["playing", "paused", "buffering", "idle"]);
                        json!({
                            "type": "playback_state",
                            "status": st,
                            "item": make_item(prop::pick(rng, &uris), dur),
                            "volume": prop::edge_f64(rng),
                            "position": { "position_ms": pos, "timestamp_ms": now_ms, "speed": 1.0 },
                        })
                    }
                    2 => {
                        let dur = *prop::pick(rng, &[0, 60_000, 240_000]);
                        let next_uri = *prop::pick(rng, &uris);
                        json!({ "type": "track_changed", "item": make_item(next_uri, dur) })
                    }
                    3 => {
                        let st = *prop::pick(rng, &["playing", "paused", "buffering", "idle"]);
                        json!({ "type": "playback_changed", "status": st })
                    }
                    4 => json!({ "type": "volume_changed", "volume": prop::edge_f64(rng) }),
                    5 => {
                        let pos = prop::edge_i64(rng).clamp(-1_000_000, 1_000_000);
                        json!({
                            "type": "position_sync",
                            "position": { "position_ms": pos, "timestamp_ms": now_ms, "speed": 1.0 },
                        })
                    }
                    _ => json!({ "type": "reset_marker" }),
                };

                let update = if event["type"] == "reset_marker" {
                    player.reset()
                } else {
                    player.apply_at(&event, now_ms)
                };

                // CanSeek is announced iff can_seek() actually changed.
                let announced_can_seek = update
                    .properties
                    .iter()
                    .any(|prop| matches!(prop, Property::CanSeek(_)));
                assert_eq!(
                    announced_can_seek,
                    player.can_seek() != before_can_seek,
                    "case {case} step {step}"
                );

                // Position and Seeked always stay inside [0, duration_ms].
                let duration_ms = player.item.as_ref().map_or(0, |item| item.duration_ms);
                let pos = player.position_ms(now_ms);
                assert!(pos >= 0, "case {case} step {step}: pos={pos}");
                if duration_ms > 0 {
                    assert!(
                        pos <= duration_ms,
                        "case {case} step {step}: pos={pos} > duration={duration_ms}"
                    );
                }
                if let Some(seeked) = update.seeked {
                    let seeked_ms = seeked.as_millis();
                    assert!(
                        seeked_ms >= 0,
                        "case {case} step {step}: seeked={seeked_ms}"
                    );
                    if duration_ms > 0 {
                        assert!(
                            seeked_ms <= duration_ms,
                            "case {case} step {step}: seeked={seeked_ms} > duration={duration_ms}"
                        );
                    }
                }
                // Switching to a different track resets position to 0.
                if event["type"] == "track_changed" {
                    let after_uri = player.item.as_ref().map(|item| item.uri.clone());
                    if after_uri != before_uri {
                        assert_eq!(
                            player.position_ms(now_ms),
                            0,
                            "case {case} step {step}: new track must start at 0"
                        );
                    }
                }
            }
        });
    }
}
