//! Installs, verifies and renews the official Spotify Soloist player.
mod archive;
mod fetch;
mod store;
mod trial;
mod verify;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};
pub use store::Store;
use store::{BuildMeta, CURRENT, PREVIOUS};
use trial::Verdict;

pub const BASE_URL: &str = "https://soloist-builds.spotifycdn.com";
const DAY: u64 = 86_400;
/// Spotify lets a build run for 90 days from its build date.
const BUILD_LIFETIME_SECS: u64 = 90 * DAY;
/// A newer build is fetched once 30 days or less are left, so after 60 days.
const RENEW_WINDOW_SECS: u64 = 30 * DAY;

pub type Verify = fn(&Path) -> Result<()>;

/// The archive Spotify publishes for a system, by Rust's `OS` and `ARCH` names.
pub fn artifact(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("soloist_release_osx_arm64.tar.gz"),
        ("linux", "aarch64") => Some("soloist_release_arm64.tar.gz"),
        ("linux", "x86_64") => Some("soloist_release_x86_64.tar.gz"),
        ("linux", "arm") => Some("soloist_release_arm32.tar.gz"),
        _ => None,
    }
}

/// Where builds are kept unless `--data-dir` says otherwise.
pub fn default_data_dir() -> Result<PathBuf> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        home().map(|home| home.join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home().map(|home| home.join(".local/share")))
    };
    Ok(base
        .context("HOME is not set; pass --data-dir")?
        .join("spotify-engine"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    RenewalDue,
    Expired,
}

/// Seconds until the build expires; negative once it has.
fn remaining_secs(built_at: u64, now: u64) -> i64 {
    (built_at.saturating_add(BUILD_LIFETIME_SECS) as i64).saturating_sub(now as i64)
}

pub fn days_left(built_at: u64, now: u64) -> i64 {
    remaining_secs(built_at, now).div_euclid(DAY as i64)
}

pub fn freshness(built_at: u64, now: u64) -> Freshness {
    match remaining_secs(built_at, now) {
        left if left <= 0 => Freshness::Expired,
        left if left <= RENEW_WINDOW_SECS as i64 => Freshness::RenewalDue,
        _ => Freshness::Fresh,
    }
}

#[derive(Debug, Serialize)]
pub struct BuildReport {
    pub sha256: String,
    pub version: String,
    pub artifact: String,
    pub built_at: u64,
    pub expires_at: u64,
    pub days_left: i64,
    /// Marked bad after repeated early crashes, and kept only for lack of a better build.
    pub bad: bool,
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// `ok`, `renewal_due`, `expired`, `missing` or `invalid`.
    pub status: &'static str,
    /// Whether `binary` is a verified build that Spotify still lets run.
    pub usable: bool,
    /// `none`, `installed`, `renewed` or `rolled_back`.
    pub action: &'static str,
    pub data_dir: PathBuf,
    pub binary: Option<PathBuf>,
    pub build: Option<BuildReport>,
    pub previous: Option<String>,
    pub verified_by: &'static str,
    pub detail: Option<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        let mut text = match &self.build {
            Some(build) => format!(
                "Soloist {} ({}): {}, {} days left",
                build.version,
                &build.sha256[..12],
                self.status,
                build.days_left
            ),
            None => format!("Soloist: {}", self.status),
        };
        if self.action != "none" {
            text.push_str(&format!(" [{}]", self.action));
        }
        if let Some(detail) = &self.detail {
            text.push_str(&format!("\n{detail}"));
        }
        text
    }
}

pub struct Installer<'a> {
    pub store: &'a Store,
    pub base_url: &'a str,
    pub artifact: &'a str,
    pub verify: Verify,
    /// Unix seconds.
    pub now: u64,
}

struct Local {
    id: String,
    meta: BuildMeta,
}

/// The build `pointer` names, checked again: `Ok(None)` when there is none,
/// an error when it is there but must not run.
fn inspect(store: &Store, pointer: &str, verify: Verify) -> Result<Option<Local>> {
    let Some(id) = store.pointer(pointer) else {
        return Ok(None);
    };
    let meta = store
        .meta(&id)
        .with_context(|| format!("build {} has no readable build.json", &id[..12]))?;
    let binary = store.binary(&id);
    if !std::fs::symlink_metadata(&binary).is_ok_and(|found| found.is_file()) {
        bail!("build {} has no soloist executable", &id[..12]);
    }
    if verify::file_sha256(&binary)? != meta.binary_sha256 {
        bail!(
            "the soloist executable of build {} changed after it was installed",
            &id[..12]
        );
    }
    verify(&binary)?;
    Ok(Some(Local { id, meta }))
}

impl Installer<'_> {
    fn usable(&self, pointer: &str) -> Option<Local> {
        inspect(self.store, pointer, self.verify)
            .ok()
            .flatten()
            .filter(|local| freshness(local.meta.built_at, self.now) != Freshness::Expired)
    }

    fn report(&self, action: &'static str, detail: Option<String>) -> Report {
        let trial = self.store.trial();
        let (status, local, problem) = match inspect(self.store, CURRENT, self.verify) {
            Err(error) => ("invalid", None, Some(format!("{error:#}"))),
            Ok(None) => ("missing", None, None),
            Ok(Some(local)) => {
                let status = match freshness(local.meta.built_at, self.now) {
                    Freshness::Fresh => "ok",
                    Freshness::RenewalDue => "renewal_due",
                    Freshness::Expired => "expired",
                };
                (status, Some(local), None)
            }
        };
        let detail = match (problem, detail) {
            (Some(problem), Some(detail)) => Some(format!("{problem}; {detail}")),
            (problem, detail) => problem.or(detail),
        };
        Report {
            status,
            usable: matches!(status, "ok" | "renewal_due"),
            action,
            data_dir: self.store.root().to_path_buf(),
            binary: local.as_ref().map(|local| self.store.binary(&local.id)),
            build: local.map(|local| BuildReport {
                bad: trial.is_bad(&local.id),
                days_left: days_left(local.meta.built_at, self.now),
                expires_at: local.meta.built_at + BUILD_LIFETIME_SECS,
                built_at: local.meta.built_at,
                artifact: local.meta.artifact,
                version: local.meta.version,
                sha256: local.id,
            }),
            previous: self.store.pointer(PREVIOUS),
            verified_by: verify::VERIFIED_BY,
            detail,
        }
    }

    /// Downloads, checks and activates the published build. `false` means the
    /// server has nothing newer.
    async fn renew(&self, current: Option<&Local>, trial: &trial::Trial) -> Result<bool> {
        let staging = self.store.staging();
        let packed = staging.join("archive.tar.gz");
        let mut known = trial.bad_etags();
        known.extend(current.and_then(|local| local.meta.etag.as_deref()));
        let url = format!("{}/{}", self.base_url, self.artifact);
        let Some(fetched) =
            fetch::download(&url, &packed, archive::MAX_ARCHIVE_BYTES, &known).await?
        else {
            return Ok(false);
        };
        if trial.is_bad(&fetched.sha256) {
            bail!(
                "the published build {} was marked bad after repeated early crashes",
                &fetched.sha256[..12]
            );
        }
        if current.is_some_and(|local| local.id == fetched.sha256) {
            return Ok(false);
        }
        let tree = staging.join("tree");
        crate::private::private_dir(&tree)?;
        archive::extract(
            std::fs::File::open(&packed)?,
            &tree,
            archive::MAX_EXPANDED_BYTES,
        )?;
        std::fs::remove_file(&packed)?;
        let binary = tree.join(store::BINARY);
        if !std::fs::symlink_metadata(&binary).is_ok_and(|found| found.is_file()) {
            bail!("the archive holds no soloist executable");
        }
        (self.verify)(&binary)?;
        let info = verify::smoke(&binary).await?;
        let built_at = [info.built_at, fetched.last_modified]
            .into_iter()
            .flatten()
            .min()
            .context("the published build does not say when it was built")?;
        if freshness(built_at, self.now) == Freshness::Expired {
            bail!("the published build is already expired");
        }
        let meta = BuildMeta {
            binary_sha256: verify::file_sha256(&binary)?,
            sha256: fetched.sha256,
            artifact: self.artifact.to_string(),
            version: info.version,
            built_at,
            installed_at: self.now,
            etag: fetched.etag,
        };
        self.store.install(&tree, &meta)?;
        if let Some(local) = current.filter(|local| !trial.is_bad(&local.id)) {
            self.store.point(PREVIOUS, Some(&local.id))?;
        }
        self.store.point(CURRENT, Some(&meta.sha256))?;
        Ok(true)
    }

    /// Makes `previous` the current build when the current one cannot run.
    fn fall_back(&self, trial: &trial::Trial) -> Result<bool> {
        let Some(previous) = self
            .usable(PREVIOUS)
            .filter(|previous| !trial.is_bad(&previous.id))
        else {
            return Ok(false);
        };
        self.store.point(CURRENT, Some(&previous.id))?;
        self.store.point(PREVIOUS, None)?;
        Ok(true)
    }

    /// `soloist ensure`. With `check_only` nothing is downloaded or written.
    /// With `launch` the host says it starts the build now, which opens the
    /// crash watch that `exited` closes.
    pub async fn ensure(&self, check_only: bool, launch: bool) -> Result<Report> {
        if check_only {
            return Ok(self.report("none", None));
        }
        self.store.prepare()?;
        let _lock = self.store.lock()?;
        self.store.clear_staging()?;
        let mut trial = self.store.trial();
        let mut action = "none";
        let mut detail = None;
        let current = inspect(self.store, CURRENT, self.verify);
        let healthy = matches!(&current, Ok(Some(local))
            if freshness(local.meta.built_at, self.now) == Freshness::Fresh
                && !trial.is_bad(&local.id));
        if !healthy {
            let had_build = self.store.pointer(CURRENT).is_some();
            let valid = current.as_ref().ok().and_then(Option::as_ref);
            match self.renew(valid, &trial).await {
                Ok(true) => action = if had_build { "renewed" } else { "installed" },
                Ok(false) => {}
                Err(error) => detail = Some(format!("renewal failed: {error:#}")),
            }
            let unusable = self
                .usable(CURRENT)
                .is_none_or(|local| trial.is_bad(&local.id));
            if unusable && self.fall_back(&trial)? {
                action = "rolled_back";
            }
        }
        let _ = std::fs::remove_dir_all(self.store.staging());
        let installed = self.store.prune();
        if launch {
            if let Some(local) = self.usable(CURRENT) {
                trial.launch(&local.id, self.now);
            }
        }
        trial.retain(&installed);
        self.store.save_trial(&trial)?;
        Ok(self.report(action, detail))
    }

    /// `soloist exited`: closes the crash watch. The second early crash of a
    /// new build (the third of a proven one) marks it bad and moves `current`
    /// back to `previous`.
    pub fn exited(&self, status: &str) -> Result<ExitReport> {
        self.store.prepare()?;
        let _lock = self.store.lock()?;
        let mut trial = self.store.trial();
        let launched = trial.launched_build.clone();
        let verdict = trial.exited(trial::is_crash(status), self.now);
        let mut rolled_back = false;
        if let (Verdict::Bad, Some(bad)) = (verdict, &launched) {
            let etag = self.store.meta(bad).and_then(|meta| meta.etag);
            if let Some(record) = trial.builds.get_mut(bad) {
                record.etag = etag;
            }
            if self.store.pointer(CURRENT).as_ref() == Some(bad) {
                rolled_back = self.fall_back(&trial)?;
            }
        }
        self.store.save_trial(&trial)?;
        Ok(ExitReport {
            verdict: verdict.name(),
            rolled_back,
            current: self.store.pointer(CURRENT),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct ExitReport {
    /// `ignored`, `clean`, `proven`, `early_crash` or `bad`.
    pub verdict: &'static str,
    pub rolled_back: bool,
    pub current: Option<String>,
}

/// `soloist setup-key`: hands `stdin` to `soloist setup-api-key`. The key goes
/// from the caller's pipe straight into Soloist; it never enters an argument
/// list, the environment or this process.
pub fn setup_key(
    store: &Store,
    verify: Verify,
    soloist_data_dir: Option<&Path>,
    stdin: std::process::Stdio,
    now: u64,
) -> Result<std::process::ExitStatus> {
    let local = inspect(store, CURRENT, verify)?
        .context("no Soloist build is installed; run `soloist ensure` first")?;
    if freshness(local.meta.built_at, now) == Freshness::Expired {
        bail!("the installed Soloist build is expired; run `soloist ensure` first");
    }
    let mut command = std::process::Command::new(store.binary(&local.id));
    command.arg("setup-api-key").stdin(stdin);
    if let Some(dir) = soloist_data_dir {
        command.arg("--data-dir").arg(dir);
    }
    command
        .status()
        .context("could not run soloist setup-api-key")
}

pub fn platform_verify() -> Verify {
    verify::platform_signature
}

#[cfg(test)]
mod tests {
    use super::archive::tests::{Entry, tarball};
    use super::fetch::tests::{Published, Server, server};
    use super::*;
    use crate::private::test_dir;
    use std::os::unix::fs::PermissionsExt;

    const BUILT: u64 = 1_796_342_530;

    fn accept(_: &Path) -> Result<()> {
        Ok(())
    }
    fn reject(_: &Path) -> Result<()> {
        bail!("not signed by Spotify")
    }

    /// A stand-in Soloist: prints a version, and records how `setup-api-key`
    /// was called.
    fn release(version: &str) -> Vec<u8> {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo \"soloist {version} build {BUILT} (20261204) (gtest) (test/test)\"; exit 0; fi\nprintf '%s\\n' \"$@\" > \"$0.args\"\ncat > \"$0.stdin\"\n"
        );
        tarball(&[
            Entry::File("CHANGELOG.md", b"notes", 0o644),
            Entry::File("soloist", script.as_bytes(), 0o555),
        ])
    }

    fn publish(version: &str, etag: &'static str) -> Published {
        Published {
            body: release(version),
            etag,
            last_modified: "Fri, 04 Dec 2026 18:29:28 GMT",
            unannounced: false,
        }
    }

    fn installer<'a>(store: &'a Store, server: &'a Server, now: u64) -> Installer<'a> {
        Installer {
            store,
            base_url: &server.url,
            artifact: "soloist_release_test.tar.gz",
            verify: accept,
            now,
        }
    }

    #[test]
    fn the_renewal_window_opens_30_days_before_the_90_day_expiry() {
        assert_eq!(days_left(BUILT, BUILT), 90);
        assert_eq!(freshness(BUILT, BUILT), Freshness::Fresh);
        assert_eq!(freshness(BUILT, BUILT + 60 * DAY - 1), Freshness::Fresh);
        assert_eq!(days_left(BUILT, BUILT + 60 * DAY - 1), 30);
        assert_eq!(freshness(BUILT, BUILT + 60 * DAY), Freshness::RenewalDue);
        assert_eq!(
            freshness(BUILT, BUILT + 90 * DAY - 1),
            Freshness::RenewalDue
        );
        assert_eq!(days_left(BUILT, BUILT + 90 * DAY - 1), 0);
        assert_eq!(freshness(BUILT, BUILT + 90 * DAY), Freshness::Expired);
        assert_eq!(days_left(BUILT, BUILT + 91 * DAY), -1);
        assert_eq!(
            freshness(BUILT, BUILT - DAY),
            Freshness::Fresh,
            "a clock behind the build"
        );
    }

    #[test]
    fn every_published_platform_has_its_archive() {
        assert_eq!(
            artifact("macos", "aarch64"),
            Some("soloist_release_osx_arm64.tar.gz")
        );
        assert_eq!(
            artifact("linux", "aarch64"),
            Some("soloist_release_arm64.tar.gz")
        );
        assert_eq!(
            artifact("linux", "x86_64"),
            Some("soloist_release_x86_64.tar.gz")
        );
        assert_eq!(
            artifact("linux", "arm"),
            Some("soloist_release_arm32.tar.gz")
        );
        assert_eq!(artifact("macos", "x86_64"), None);
        assert_eq!(artifact("windows", "x86_64"), None);
    }

    #[tokio::test]
    async fn ensure_installs_then_stays_offline_until_renewal_is_due() {
        let root = test_dir("ensure");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;

        let checked = installer(&store, &server, BUILT)
            .ensure(true, false)
            .await
            .unwrap();
        assert_eq!((checked.status, checked.usable), ("missing", false));
        assert!(!root.join("data").exists(), "check-only writes nothing");

        let report = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!(
            (report.status, report.action, report.usable),
            ("ok", "installed", true)
        );
        let build = report.build.unwrap();
        assert_eq!((build.version.as_str(), build.days_left), ("1.0", 90));
        assert_eq!(build.sha256, {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(release("1.0")))
        });
        let binary = report.binary.unwrap();
        assert_eq!(binary, store.build_dir(&build.sha256).join("soloist"));
        assert_eq!(
            std::fs::metadata(&binary).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(root.join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert!(
            std::fs::read_dir(store.staging()).is_err(),
            "staging is cleared"
        );

        let later = installer(&store, &server, BUILT + 59 * DAY)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!((later.status, later.action), ("ok", "none"));
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "a fresh build needs no network"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_due_build_is_renewed_and_the_old_one_becomes_previous() {
        let root = test_dir("renew");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let old = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        let old = old.build.unwrap().sha256;
        let due = BUILT + 60 * DAY;

        let unchanged = installer(&store, &server, due)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!(
            (unchanged.status, unchanged.action, unchanged.usable),
            ("renewal_due", "none", true)
        );
        assert!(
            server.requests.lock().unwrap()[1].contains("if-none-match: \"v1\""),
            "the installed build is not downloaded again"
        );

        *server.published.lock().unwrap() = publish("2.0", "\"v2\"");
        let renewed = installer(&store, &server, due)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!(renewed.action, "renewed");
        assert_eq!(renewed.previous.as_deref(), Some(old.as_str()));
        let new = renewed.build.unwrap();
        assert_eq!(new.version, "2.0");
        assert_ne!(new.sha256, old);
        assert!(store.binary(&old).exists(), "the old build stays in place");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_build_that_fails_verification_never_becomes_current() {
        let root = test_dir("reject");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let mut strict = installer(&store, &server, BUILT);
        strict.verify = reject;
        let report = strict.ensure(false, false).await.unwrap();
        assert_eq!((report.status, report.usable), ("missing", false));
        assert!(report.detail.unwrap().contains("not signed by Spotify"));
        assert_eq!(store.pointer(CURRENT), None);
        assert!(
            std::fs::read_dir(root.join("data/builds"))
                .unwrap()
                .next()
                .is_none()
        );
        assert!(
            std::fs::read_dir(store.staging()).is_err(),
            "the download is discarded"
        );

        // A hostile archive is refused the same way.
        server.published.lock().unwrap().body = tarball(&[
            Entry::File("soloist", b"#!/bin/sh\n", 0o755),
            Entry::RawFile(b"../../escaped", b"x"),
        ]);
        let report = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!(report.status, "missing");
        assert!(
            !root.join("data/escaped").exists(),
            "nothing lands outside staging"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_tampered_or_expired_build_is_not_usable() {
        let root = test_dir("tamper");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let report = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        let binary = report.binary.unwrap();

        let expired = installer(&store, &server, BUILT + 90 * DAY)
            .ensure(true, false)
            .await
            .unwrap();
        assert_eq!((expired.status, expired.usable), ("expired", false));

        std::fs::write(&binary, b"#!/bin/sh\necho tampered\n").unwrap();
        let tampered = installer(&store, &server, BUILT)
            .ensure(true, false)
            .await
            .unwrap();
        assert_eq!((tampered.status, tampered.usable), ("invalid", false));
        assert!(
            tampered
                .detail
                .unwrap()
                .contains("changed after it was installed")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn two_early_crashes_roll_back_to_the_previous_build() {
        let root = test_dir("rollback");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let old = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        let old = old.build.unwrap().sha256;
        *server.published.lock().unwrap() = publish("2.0", "\"v2\"");
        let due = BUILT + 60 * DAY;
        let new = installer(&store, &server, due)
            .ensure(false, true)
            .await
            .unwrap();
        let new = new.build.unwrap().sha256;

        let first = installer(&store, &server, due + 5).exited("1").unwrap();
        assert_eq!((first.verdict, first.rolled_back), ("early_crash", false));
        installer(&store, &server, due + 10)
            .ensure(false, true)
            .await
            .unwrap();
        let second = installer(&store, &server, due + 15).exited("SEGV").unwrap();
        assert_eq!((second.verdict, second.rolled_back), ("bad", true));
        assert_eq!(second.current.as_deref(), Some(old.as_str()));
        assert_eq!(store.pointer(PREVIOUS), None);
        assert!(
            store.binary(&new).exists(),
            "a build that may still run is not touched"
        );

        // The bad build is still published: it is neither fetched nor installed again.
        let requests = server.requests.lock().unwrap().len();
        let after = installer(&store, &server, due + 20)
            .ensure(false, false)
            .await
            .unwrap();
        assert_eq!((after.status, after.action), ("renewal_due", "none"));
        assert_eq!(after.build.unwrap().sha256, old);
        let seen = server.requests.lock().unwrap();
        assert_eq!(seen.len(), requests + 1);
        assert!(
            seen[requests].contains("\"v2\""),
            "the bad build's ETag is sent"
        );
        drop(seen);
        assert!(
            !store.build_dir(&new).exists(),
            "the unused bad build is pruned"
        );

        assert_eq!(
            installer(&store, &server, due + 30)
                .exited("1")
                .unwrap()
                .verdict,
            "ignored"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_api_key_reaches_soloist_on_stdin_and_never_in_its_arguments() {
        let root = test_dir("setup-key");
        let store = Store::at(root.join("data"));
        assert!(setup_key(&store, accept, None, std::process::Stdio::null(), BUILT).is_err());
        let server = server(publish("1.0", "\"v1\"")).await;
        let report = installer(&store, &server, BUILT)
            .ensure(false, false)
            .await
            .unwrap();
        let binary = report.binary.unwrap();

        let key = root.join("key");
        std::fs::write(&key, b"secret-api-key\n").unwrap();
        let stdin = std::fs::File::open(&key).unwrap().into();
        let status = setup_key(
            &store,
            accept,
            Some(Path::new("/soloist/data")),
            stdin,
            BUILT,
        )
        .unwrap();
        assert!(status.success());
        let args = std::fs::read_to_string(format!("{}.args", binary.display())).unwrap();
        assert_eq!(args, "setup-api-key\n--data-dir\n/soloist/data\n");
        let piped = std::fs::read_to_string(format!("{}.stdin", binary.display())).unwrap();
        assert_eq!(piped, "secret-api-key\n");
        std::fs::remove_dir_all(root).unwrap();
    }
}
