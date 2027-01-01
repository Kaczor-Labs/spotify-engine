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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildRecord {
    /// Has not yet outlived `EARLY_EXIT_SECS`.
    Unproven { early_crashes: u32 },
    /// Outlived `EARLY_EXIT_SECS` at least once; gets `BAD_AFTER_PROVEN` tries.
    Proven { early_crashes: u32 },
    /// Hit its early-crash limit and is avoided on future installs.
    Bad {
        /// When the build was marked bad, in Unix seconds.
        bad_at: u64,
        /// The server's ETag of a bad build, so it is not downloaded again.
        etag: Option<String>,
    },
}

impl Default for BuildRecord {
    fn default() -> Self {
        Self::Unproven { early_crashes: 0 }
    }
}

impl BuildRecord {
    fn bad_at(&self) -> Option<u64> {
        match self {
            Self::Bad { bad_at, .. } => Some(*bad_at),
            Self::Unproven { .. } | Self::Proven { .. } => None,
        }
    }

    fn bad_etag(&self) -> Option<&str> {
        match self {
            Self::Bad { etag, .. } => etag.as_deref(),
            Self::Unproven { .. } | Self::Proven { .. } => None,
        }
    }
}

impl Serialize for BuildRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            early_crashes: u32,
            proven: bool,
            bad_at: Option<u64>,
            etag: Option<&'a str>,
        }
        let wire = match self {
            Self::Unproven { early_crashes } => Wire {
                early_crashes: *early_crashes,
                proven: false,
                bad_at: None,
                etag: None,
            },
            Self::Proven { early_crashes } => Wire {
                early_crashes: *early_crashes,
                proven: true,
                bad_at: None,
                etag: None,
            },
            Self::Bad { bad_at, etag } => Wire {
                early_crashes: 0,
                proven: false,
                bad_at: Some(*bad_at),
                etag: etag.as_deref(),
            },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BuildRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default)]
            early_crashes: u32,
            #[serde(default)]
            proven: bool,
            #[serde(default)]
            bad_at: Option<u64>,
            #[serde(default)]
            etag: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(if let Some(bad_at) = wire.bad_at {
            Self::Bad {
                bad_at,
                etag: wire.etag,
            }
        } else if wire.proven {
            Self::Proven {
                early_crashes: wire.early_crashes,
            }
        } else {
            Self::Unproven {
                early_crashes: wire.early_crashes,
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub build: String,
    pub at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trial {
    pub launched: Option<Launch>,
    pub builds: BTreeMap<String, BuildRecord>,
}

impl Serialize for Trial {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            launched_build: Option<&'a str>,
            launched_at: Option<u64>,
            builds: &'a BTreeMap<String, BuildRecord>,
        }
        let (launched_build, launched_at) = match &self.launched {
            Some(launch) => (Some(launch.build.as_str()), Some(launch.at)),
            None => (None, None),
        };
        Wire {
            launched_build,
            launched_at,
            builds: &self.builds,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Trial {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default)]
            launched_build: Option<String>,
            #[serde(default)]
            launched_at: Option<u64>,
            #[serde(default)]
            builds: BTreeMap<String, BuildRecord>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            launched: wire
                .launched_build
                .zip(wire.launched_at)
                .map(|(build, at)| Launch { build, at }),
            builds: wire.builds,
        })
    }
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
        self.launched = Some(Launch {
            build: build.to_string(),
            at: now,
        });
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
        let Some(Launch {
            build,
            at: launched_at,
        }) = self.launched.take()
        else {
            return (Verdict::Ignored, None);
        };
        if now.saturating_sub(launched_at) >= EARLY_EXIT_SECS {
            let record = self.builds.entry(build.clone()).or_default();
            match record {
                BuildRecord::Bad { .. } => {}
                BuildRecord::Unproven { .. } | BuildRecord::Proven { .. } => {
                    *record = BuildRecord::Proven { early_crashes: 0 };
                }
            }
            return (Verdict::Proven, Some(build));
        }
        if !crashed {
            return (Verdict::Clean, Some(build));
        }
        let record = self.builds.entry(build.clone()).or_default();
        match record {
            BuildRecord::Bad { .. } => (Verdict::Bad, Some(build)),
            BuildRecord::Unproven { early_crashes } => {
                *early_crashes = early_crashes.saturating_add(1);
                if *early_crashes < BAD_AFTER {
                    return (Verdict::EarlyCrash, Some(build));
                }
                *record = BuildRecord::Bad {
                    bad_at: now,
                    etag: etag(&build),
                };
                (Verdict::Bad, Some(build))
            }
            BuildRecord::Proven { early_crashes } => {
                *early_crashes = early_crashes.saturating_add(1);
                if *early_crashes < BAD_AFTER_PROVEN {
                    return (Verdict::EarlyCrash, Some(build));
                }
                *record = BuildRecord::Bad {
                    bad_at: now,
                    etag: etag(&build),
                };
                (Verdict::Bad, Some(build))
            }
        }
    }

    pub fn is_bad(&self, build: &str) -> bool {
        self.builds
            .get(build)
            .is_some_and(|record| matches!(record, BuildRecord::Bad { .. }))
    }

    pub fn bad_etags(&self) -> Vec<&str> {
        self.builds
            .values()
            .filter_map(BuildRecord::bad_etag)
            .collect()
    }

    /// Forgets builds that are gone, keeping the newest bad marks.
    pub fn retain(&mut self, installed: &[String]) {
        let mut bad: Vec<(u64, String)> = self
            .builds
            .iter()
            .filter_map(|(id, record)| Some((record.bad_at()?, id.clone())))
            .collect();
        bad.sort();
        let dropped = bad.len().saturating_sub(MAX_BAD_RECORDS);
        let forgotten: Vec<String> = bad.into_iter().take(dropped).map(|(_, id)| id).collect();
        self.builds.retain(|id, record| {
            (record.bad_at().is_some() && !forgotten.contains(id)) || installed.contains(id)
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
        assert_eq!(
            trial.builds["new"],
            BuildRecord::Bad {
                bad_at: 259,
                etag: None,
            }
        );
    }

    #[test]
    fn a_crash_count_at_its_ceiling_still_marks_the_build_bad() {
        let mut trial = Trial::default();
        trial.builds.insert(
            "worn".into(),
            BuildRecord::Unproven {
                early_crashes: u32::MAX,
            },
        );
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
        assert_eq!(
            trial.builds["new"],
            BuildRecord::Proven { early_crashes: 0 }
        );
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
        assert_eq!(trial.launched, None);
    }

    #[test]
    fn bad_state_is_absorbing_and_keeps_its_timestamp_and_etag() {
        let mut trial = Trial::default();
        run(&mut trial, "bad", 0, 1, true);
        trial.launch("bad", 10);
        assert_eq!(
            trial.exited(true, 11, |_| Some("\"v1\"".into())),
            (Verdict::Bad, Some("bad".into()))
        );
        let original = BuildRecord::Bad {
            bad_at: 11,
            etag: Some("\"v1\"".into()),
        };
        assert_eq!(trial.builds["bad"], original);

        // Neither a later long run nor another crash overwrites bad_at/etag.
        assert_eq!(run(&mut trial, "bad", 100, 3600, false), Verdict::Proven);
        assert_eq!(trial.builds["bad"], original);
        trial.launch("bad", 5000);
        assert_eq!(
            trial.exited(true, 5001, |_| None),
            (Verdict::Bad, Some("bad".into()))
        );
        assert_eq!(trial.builds["bad"], original);
    }

    #[test]
    fn trial_json_preserves_legacy_disk_format_and_normalizes_impossible_states() {
        let legacy = r#"{
            "launched_build": "active",
            "launched_at": 1700000000,
            "builds": {
                "unproven": { "early_crashes": 1, "proven": false, "bad_at": null, "etag": null },
                "proven": { "early_crashes": 2, "proven": true, "bad_at": null, "etag": null },
                "bad": { "early_crashes": 2, "proven": false, "bad_at": 259, "etag": "\"tag\"" },
                "contradictory": { "early_crashes": 0, "proven": true, "bad_at": 300, "etag": "\"v2\"" },
                "minimal": {}
            }
        }"#;
        let parsed: Trial = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            parsed.launched,
            Some(Launch {
                build: "active".into(),
                at: 1_700_000_000,
            })
        );
        assert_eq!(
            parsed.builds["unproven"],
            BuildRecord::Unproven { early_crashes: 1 }
        );
        assert_eq!(
            parsed.builds["proven"],
            BuildRecord::Proven { early_crashes: 2 }
        );
        assert_eq!(
            parsed.builds["bad"],
            BuildRecord::Bad {
                bad_at: 259,
                etag: Some("\"tag\"".into()),
            }
        );
        assert_eq!(
            parsed.builds["contradictory"],
            BuildRecord::Bad {
                bad_at: 300,
                etag: Some("\"v2\"".into()),
            }
        );
        assert_eq!(
            parsed.builds["minimal"],
            BuildRecord::Unproven { early_crashes: 0 }
        );

        let value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(value["launched_build"], "active");
        assert_eq!(value["launched_at"], 1_700_000_000);
        assert_eq!(value["builds"]["unproven"]["early_crashes"], 1);
        assert_eq!(value["builds"]["unproven"]["proven"], false);
        assert!(value["builds"]["unproven"]["bad_at"].is_null());
        assert_eq!(value["builds"]["proven"]["early_crashes"], 2);
        assert_eq!(value["builds"]["proven"]["proven"], true);
        assert_eq!(value["builds"]["bad"]["bad_at"], 259);
        assert_eq!(value["builds"]["bad"]["etag"], "\"tag\"");
        assert_eq!(serde_json::from_value::<Trial>(value).unwrap(), parsed);

        // Half-launched legacy records normalize to no launch.
        for half in [
            r#"{"launched_build": "only_build", "launched_at": null}"#,
            r#"{"launched_build": null, "launched_at": 42}"#,
            r#"{}"#,
        ] {
            let trial: Trial = serde_json::from_str(half).unwrap();
            assert_eq!(trial.launched, None, "{half}");
        }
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
                let seeded = if rng.random_bool(0.5) {
                    BuildRecord::Proven {
                        early_crashes: u32::MAX,
                    }
                } else {
                    BuildRecord::Unproven {
                        early_crashes: u32::MAX,
                    }
                };
                trial.builds.insert("edge".into(), seeded);
            }
            let builds = ["a", "b", "edge"];
            for step in 0..16 {
                if rng.random_bool(0.2) {
                    // Exited without launch must be ignored and leave builds intact.
                    if trial.launched.is_none() {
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
                let prev = trial.builds.get(build).cloned();
                let start = prop::edge_u64(rng);
                let delta = prop::edge_u64(rng);
                let end = if rng.random_bool(0.15) {
                    // Clock moved backwards.
                    start.saturating_sub(delta)
                } else {
                    start.saturating_add(delta)
                };
                let crashed = rng.random_bool(0.6);
                trial.launch(build, start);
                let (verdict, reported) = trial.exited(crashed, end, |_| Some("\"e\"".into()));
                assert_eq!(reported.as_deref(), Some(build), "case {case} step {step}");
                assert_eq!(trial.launched, None, "case {case} step {step}");

                if end.saturating_sub(start) >= EARLY_EXIT_SECS {
                    assert_eq!(verdict, Verdict::Proven, "case {case} step {step}");
                    match prev {
                        Some(ref bad @ BuildRecord::Bad { .. }) => {
                            assert_eq!(
                                &trial.builds[build], bad,
                                "case {case} step {step}: Bad record must remain intact"
                            );
                        }
                        _ => {
                            assert_eq!(
                                trial.builds[build],
                                BuildRecord::Proven { early_crashes: 0 },
                                "case {case} step {step}"
                            );
                        }
                    }
                } else if !crashed {
                    assert_eq!(verdict, Verdict::Clean, "case {case} step {step}");
                    assert_eq!(
                        trial.builds.get(build),
                        prev.as_ref(),
                        "case {case} step {step}"
                    );
                } else {
                    match prev.unwrap_or_default() {
                        bad @ BuildRecord::Bad { .. } => {
                            assert_eq!(verdict, Verdict::Bad, "case {case} step {step}");
                            assert_eq!(
                                trial.builds[build], bad,
                                "case {case} step {step}: Bad record must not change"
                            );
                        }
                        BuildRecord::Unproven { early_crashes } => {
                            let expected = early_crashes.saturating_add(1);
                            if expected < BAD_AFTER {
                                assert_eq!(verdict, Verdict::EarlyCrash, "case {case} step {step}");
                                assert_eq!(
                                    trial.builds[build],
                                    BuildRecord::Unproven {
                                        early_crashes: expected
                                    },
                                    "case {case} step {step}"
                                );
                            } else {
                                assert_eq!(verdict, Verdict::Bad, "case {case} step {step}");
                                assert_eq!(
                                    trial.builds[build],
                                    BuildRecord::Bad {
                                        bad_at: end,
                                        etag: Some("\"e\"".into()),
                                    },
                                    "case {case} step {step}"
                                );
                            }
                        }
                        BuildRecord::Proven { early_crashes } => {
                            let expected = early_crashes.saturating_add(1);
                            if expected < BAD_AFTER_PROVEN {
                                assert_eq!(verdict, Verdict::EarlyCrash, "case {case} step {step}");
                                assert_eq!(
                                    trial.builds[build],
                                    BuildRecord::Proven {
                                        early_crashes: expected
                                    },
                                    "case {case} step {step}"
                                );
                            } else {
                                assert_eq!(verdict, Verdict::Bad, "case {case} step {step}");
                                assert_eq!(
                                    trial.builds[build],
                                    BuildRecord::Bad {
                                        bad_at: end,
                                        etag: Some("\"e\"".into()),
                                    },
                                    "case {case} step {step}"
                                );
                            }
                        }
                    }
                }
            }
            let encoded = serde_json::to_string(&trial).unwrap();
            assert_eq!(
                serde_json::from_str::<Trial>(&encoded).unwrap(),
                trial,
                "case {case}: JSON round-trip failed"
            );
        });
    }
}
