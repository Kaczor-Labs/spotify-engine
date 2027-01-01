//! `trial.json`: which build the host started, and how its runs ended. A build
//! that keeps dying right after start is marked bad so `ensure` can fall back.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A run shorter than this that ends in a failure is an early crash.
pub const EARLY_EXIT_SECS: u64 = 60;
/// Early crashes in a row that mark a build bad.
const BAD_AFTER: u32 = 2;
/// The same for a build that already ran past the early window once.
const BAD_AFTER_PROVEN: u32 = 3;
const MAX_BAD_RECORDS: usize = 8;
/// Soloist's own exit code for an expired build; renewal handles that.
const EXPIRED_EXIT_CODE: &str = "10";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildRecord {
    #[serde(default)]
    pub early_crashes: u32,
    #[serde(default)]
    pub proven: bool,
    /// When the build was marked bad, in Unix seconds.
    #[serde(default)]
    pub bad_at: Option<u64>,
    /// The server's ETag of a bad build, so it is not downloaded again.
    #[serde(default)]
    pub etag: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    #[serde(default)]
    pub launched_build: Option<String>,
    #[serde(default)]
    pub launched_at: Option<u64>,
    #[serde(default)]
    pub builds: BTreeMap<String, BuildRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// No launch was recorded, so the exit says nothing.
    Ignored,
    Clean,
    /// The run outlived the early window.
    Proven,
    EarlyCrash,
    /// The early crash that marked the build bad.
    Bad,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::Clean => "clean",
            Self::Proven => "proven",
            Self::EarlyCrash => "early_crash",
            Self::Bad => "bad",
        }
    }
}

/// Whether an exit status is a failure of the build. `status` is an exit code,
/// or a signal name as systemd's `$EXIT_STATUS` gives it. A stop the host or
/// the system asked for is not a crash, and neither is an expired build.
pub fn is_crash(status: &str) -> bool {
    !matches!(
        status,
        "0" | EXPIRED_EXIT_CODE | "129" | "130" | "137" | "143" | "HUP" | "INT" | "KILL" | "TERM"
    )
}

impl Trial {
    /// Records that the host starts `build` now.
    pub fn launch(&mut self, build: &str, now: u64) {
        self.launched_build = Some(build.to_string());
        self.launched_at = Some(now);
    }

    /// Records how the launched build ended, and returns the verdict and the
    /// build it is about. A build marked bad keeps the server's ETag that
    /// `etag` gives for it, so it is not downloaded again.
    pub fn exited(
        &mut self,
        crashed: bool,
        now: u64,
        etag: impl FnOnce(&str) -> Option<String>,
    ) -> (Verdict, Option<String>) {
        let (Some(build), Some(launched_at)) =
            (self.launched_build.take(), self.launched_at.take())
        else {
            return (Verdict::Ignored, None);
        };
        if now.saturating_sub(launched_at) >= EARLY_EXIT_SECS {
            let record = self.builds.entry(build.clone()).or_default();
            record.proven = true;
            record.early_crashes = 0;
            return (Verdict::Proven, Some(build));
        }
        if !crashed {
            return (Verdict::Clean, Some(build));
        }
        let record = self.builds.entry(build.clone()).or_default();
        record.early_crashes = record.early_crashes.saturating_add(1);
        let limit = if record.proven {
            BAD_AFTER_PROVEN
        } else {
            BAD_AFTER
        };
        if record.early_crashes < limit {
            return (Verdict::EarlyCrash, Some(build));
        }
        record.bad_at = Some(now);
        record.etag = etag(&build);
        (Verdict::Bad, Some(build))
    }

    pub fn is_bad(&self, build: &str) -> bool {
        self.builds
            .get(build)
            .is_some_and(|record| record.bad_at.is_some())
    }

    pub fn bad_etags(&self) -> Vec<&str> {
        self.builds
            .values()
            .filter(|record| record.bad_at.is_some())
            .filter_map(|record| record.etag.as_deref())
            .collect()
    }

    /// Forgets builds that are gone, keeping the newest bad marks.
    pub fn retain(&mut self, installed: &[String]) {
        let mut bad: Vec<(u64, String)> = self
            .builds
            .iter()
            .filter_map(|(id, record)| Some((record.bad_at?, id.clone())))
            .collect();
        bad.sort();
        let dropped = bad.len().saturating_sub(MAX_BAD_RECORDS);
        let forgotten: Vec<String> = bad.into_iter().take(dropped).map(|(_, id)| id).collect();
        self.builds.retain(|id, record| {
            (record.bad_at.is_some() && !forgotten.contains(id)) || installed.contains(id)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(trial: &mut Trial, build: &str, at: u64, seconds: u64, crashed: bool) -> Verdict {
        trial.launch(build, at);
        trial.exited(crashed, at + seconds, |_| None).0
    }

    #[test]
    fn a_new_build_is_bad_after_two_early_crashes() {
        let mut trial = Trial::default();
        assert_eq!(run(&mut trial, "new", 100, 3, true), Verdict::EarlyCrash);
        assert!(!trial.is_bad("new"));
        assert_eq!(run(&mut trial, "new", 200, 59, true), Verdict::Bad);
        assert!(trial.is_bad("new"));
        assert_eq!(trial.builds["new"].bad_at, Some(259));
    }

    #[test]
    fn a_crash_count_at_its_ceiling_still_marks_the_build_bad() {
        let mut trial = Trial::default();
        trial.builds.entry("worn".into()).or_default().early_crashes = u32::MAX;
        assert_eq!(run(&mut trial, "worn", 100, 1, true), Verdict::Bad);
        assert!(trial.is_bad("worn"));
    }

    #[test]
    fn a_clock_that_ran_backwards_counts_as_an_early_exit() {
        let mut trial = Trial::default();
        trial.launch("new", 1_000);
        assert_eq!(trial.exited(true, 10, |_| None).0, Verdict::EarlyCrash);
        trial.launch("new", u64::MAX);
        assert_eq!(trial.exited(true, 0, |_| None).0, Verdict::Bad);
    }

    #[test]
    fn a_proven_build_gets_a_third_chance() {
        let mut trial = Trial::default();
        assert_eq!(run(&mut trial, "old", 0, 60, true), Verdict::Proven);
        assert_eq!(run(&mut trial, "old", 100, 1, true), Verdict::EarlyCrash);
        assert_eq!(run(&mut trial, "old", 200, 1, true), Verdict::EarlyCrash);
        assert!(!trial.is_bad("old"));
        assert_eq!(run(&mut trial, "old", 300, 1, true), Verdict::Bad);
    }

    #[test]
    fn a_long_run_clears_earlier_crashes() {
        let mut trial = Trial::default();
        assert_eq!(run(&mut trial, "new", 0, 5, true), Verdict::EarlyCrash);
        assert_eq!(run(&mut trial, "new", 100, 3600, false), Verdict::Proven);
        assert_eq!(trial.builds["new"].early_crashes, 0);
        assert_eq!(run(&mut trial, "new", 5000, 5, true), Verdict::EarlyCrash);
        assert!(!trial.is_bad("new"));
    }

    #[test]
    fn a_clean_early_exit_or_an_unknown_run_counts_nothing() {
        let mut trial = Trial::default();
        assert_eq!(run(&mut trial, "new", 0, 5, false), Verdict::Clean);
        assert!(!trial.builds.contains_key("new"), "no empty record");
        assert_eq!(
            trial.exited(true, 50, |_| None),
            (Verdict::Ignored, None),
            "no launch"
        );
        assert_eq!(trial.launched_build, None);
    }

    #[test]
    fn only_a_failure_of_the_build_is_a_crash() {
        for status in ["1", "2", "134", "139", "SEGV", "ABRT", "BUS", "ILL", "junk"] {
            assert!(is_crash(status), "{status}");
        }
        for status in [
            "0", "10", "129", "130", "137", "143", "TERM", "INT", "HUP", "KILL",
        ] {
            assert!(!is_crash(status), "{status}");
        }
    }

    #[test]
    fn bad_marks_survive_pruning_and_keep_their_etag() {
        let mut trial = Trial::default();
        run(&mut trial, "bad", 0, 1, true);
        trial.launch("bad", 10);
        let etag = |build: &str| (build == "bad").then(|| "\"tag\"".to_string());
        assert_eq!(
            trial.exited(true, 11, etag),
            (Verdict::Bad, Some("bad".to_string()))
        );
        run(&mut trial, "gone", 20, 100, false);
        trial.retain(&["kept".to_string()]);
        assert!(trial.is_bad("bad"));
        assert!(!trial.builds.contains_key("gone"));
        assert_eq!(trial.bad_etags(), vec!["\"tag\""]);
        let text = serde_json::to_string(&trial).unwrap();
        assert_eq!(serde_json::from_str::<Trial>(&text).unwrap(), trial);
    }

    #[test]
    fn prop_trial_crash_counters_never_wrap_and_invariants_hold() {
        use crate::prop;
        use rand::Rng;

        prop::check("soloist_trial_sm", |rng, case| {
            let mut trial = Trial::default();
            // Seed one build at u32::MAX crashes to prove saturating arithmetic.
            if rng.random_bool(0.3) {
                trial.builds.insert(
                    "edge".into(),
                    BuildRecord {
                        early_crashes: u32::MAX,
                        proven: rng.random_bool(0.5),
                        bad_at: None,
                        etag: None,
                    },
                );
            }
            let builds = ["a", "b", "edge"];
            for step in 0..16 {
                if rng.random_bool(0.2) {
                    // Exited without launch must be ignored and leave builds intact.
                    if trial.launched_build.is_none() {
                        let before = trial.builds.clone();
                        let now = prop::edge_u64(rng);
                        assert_eq!(
                            trial.exited(rng.random_bool(0.5), now, |_| None),
                            (Verdict::Ignored, None),
                            "case {case} step {step}"
                        );
                        assert_eq!(trial.builds, before, "case {case} step {step}");
                    }
                    continue;
                }
                let build = *prop::pick(rng, &builds);
                let was_bad = trial.is_bad(build);
                let start = prop::edge_u64(rng);
                let delta = prop::edge_u64(rng);
                let end = if rng.random_bool(0.15) {
                    // Clock moved backwards.
                    start.saturating_sub(delta)
                } else {
                    start.saturating_add(delta)
                };
                let crashed = rng.random_bool(0.6);
                let prev_crashes = trial
                    .builds
                    .get(build)
                    .map_or(0, |record| record.early_crashes);
                let was_proven = trial.builds.get(build).is_some_and(|record| record.proven);
                trial.launch(build, start);
                let (verdict, reported) = trial.exited(crashed, end, |_| Some("\"e\"".into()));
                assert_eq!(reported.as_deref(), Some(build), "case {case} step {step}");
                assert_eq!(trial.launched_build, None, "case {case} step {step}");
                assert_eq!(trial.launched_at, None, "case {case} step {step}");

                if end.saturating_sub(start) >= EARLY_EXIT_SECS {
                    assert_eq!(verdict, Verdict::Proven, "case {case} step {step}");
                    let rec = &trial.builds[build];
                    assert!(rec.proven && rec.early_crashes == 0, "case {case}");
                } else if !crashed {
                    assert_eq!(verdict, Verdict::Clean, "case {case} step {step}");
                } else {
                    let rec = &trial.builds[build];
                    let expected_crashes = prev_crashes.saturating_add(1);
                    let limit = if was_proven {
                        BAD_AFTER_PROVEN
                    } else {
                        BAD_AFTER
                    };
                    let should_be_bad = expected_crashes >= limit;
                    assert_eq!(
                        rec.early_crashes, expected_crashes,
                        "case {case} step {step}: crash count mismatch from {prev_crashes}"
                    );
                    assert_eq!(
                        verdict,
                        if should_be_bad {
                            Verdict::Bad
                        } else {
                            Verdict::EarlyCrash
                        },
                        "case {case} step {step}: crashes={expected_crashes} limit={limit}"
                    );
                    assert_eq!(
                        trial.is_bad(build),
                        was_bad || should_be_bad,
                        "case {case} step {step}: bad flag mismatch"
                    );
                }
                if was_bad {
                    assert!(
                        trial.is_bad(build),
                        "case {case} step {step}: bad mark must stick"
                    );
                }
            }
        });
    }
}
