//! Helpers the commands share: user directories, small state files, the HTTP
//! client and playback position arithmetic.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `$<var>` when it holds an absolute path, else `fallback` under `$HOME`, as
/// the XDG base directory spec reads.
pub fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home().map(|home| home.join(fallback)))
}

/// The text of a small UTF-8 file. A file over `limit` bytes is an error,
/// never a shortened read.
pub fn read_bounded_utf8(path: &Path, limit: u64) -> std::io::Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the file is larger than {limit} bytes"),
        ));
    }
    Ok(text)
}

/// The HTTP client of every request this binary makes: bounded in time and
/// never redirected. Only tests turn `https_only` off, for a loopback server.
pub fn http_client(timeout: Duration, https_only: bool) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .build()
}

/// A playback position that was true at `timestamp_ms` and runs on at `speed`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlaybackClock {
    pub position_ms: i64,
    pub timestamp_ms: i64,
    pub speed: f64,
}

impl PlaybackClock {
    /// The position at `now_ms`. A clock behind the timestamp does not rewind it.
    pub fn at(&self, now_ms: i64) -> i64 {
        let elapsed = now_ms.saturating_sub(self.timestamp_ms).max(0);
        self.position_ms
            .saturating_add((elapsed as f64 * self.speed) as i64)
    }

    /// The position at `now_ms` inside a track of `duration_ms`; `0` is an
    /// unknown length.
    pub fn within(&self, now_ms: i64, duration_ms: i64) -> i64 {
        let end = if duration_ms > 0 {
            duration_ms
        } else {
            i64::MAX
        };
        self.at(now_ms).clamp(0, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_file_over_the_limit_is_refused_not_cut_short() {
        let root = crate::private::test_dir("bounded");
        let path = root.join("state");
        std::fs::write(&path, "12345").unwrap();
        assert_eq!(read_bounded_utf8(&path, 5).unwrap(), "12345");
        let error = read_bounded_utf8(&path, 4).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let missing = read_bounded_utf8(&root.join("missing"), 4).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_playback_clock_saturates_at_the_edges() {
        let clock = |position_ms, timestamp_ms, speed| PlaybackClock {
            position_ms,
            timestamp_ms,
            speed,
        };
        assert_eq!(clock(i64::MAX, 0, 8.0).at(i64::MAX), i64::MAX);
        assert_eq!(clock(i64::MIN, i64::MAX, 1.0).at(i64::MIN), i64::MIN);
        assert_eq!(clock(5, i64::MIN, 1.0).at(i64::MAX), i64::MAX);
        assert_eq!(clock(5, 100, 1.0).at(50), 5, "a clock behind the timestamp");
        assert_eq!(clock(5, 0, f64::NAN).at(1_000), 5);
        assert_eq!(clock(5, 0, f64::INFINITY).at(1_000), i64::MAX);

        assert_eq!(clock(-7, 0, 0.0).within(0, 100), 0);
        assert_eq!(clock(500, 0, 0.0).within(0, 100), 100);
        assert_eq!(clock(500, 0, 0.0).within(0, 0), 500, "an unknown length");
        assert_eq!(clock(500, 0, 0.0).within(0, -3), 500, "a negative length");
        assert_eq!(clock(i64::MAX, 0, 8.0).within(i64::MAX, i64::MAX), i64::MAX);
    }

    #[test]
    fn prop_playback_clock_never_panics_and_stays_inside_track_bounds() {
        use crate::prop;

        prop::check("playback_clock", |rng, case| {
            let clock = PlaybackClock {
                position_ms: prop::edge_i64(rng),
                timestamp_ms: prop::edge_i64(rng),
                speed: prop::edge_f64(rng),
            };
            let now = prop::edge_i64(rng);
            let duration = prop::edge_i64(rng);

            let raw = clock.at(now);
            if now <= clock.timestamp_ms {
                assert_eq!(raw, clock.position_ms, "case {case}: must not rewind");
            }
            let bounded = clock.within(now, duration);
            assert!(bounded >= 0, "case {case}: {clock:?} now={now}");
            if duration > 0 {
                assert!(
                    bounded <= duration,
                    "case {case}: bounded={bounded} > duration={duration}"
                );
            }
        });
    }
}
