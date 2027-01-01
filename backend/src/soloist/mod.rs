//! Installs, verifies and renews the official Spotify Soloist player.
mod archive;
mod fetch;
mod store;
mod trial;
mod verify;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
pub use store::Store;
use store::{BuildMeta, CURRENT, PREVIOUS, StoreLock};
use trial::{Trial, Verdict};

pub const BASE_URL: &str = "https://soloist-builds.spotifycdn.com";
const DAY: u64 = 86_400;
/// Spotify lets a build run for 90 days from its build date.
const BUILD_LIFETIME_SECS: u64 = 90 * DAY;
/// A newer build is fetched once 30 days or less are left, so after 60 days.
const RENEW_WINDOW_SECS: u64 = 30 * DAY;
/// How long a download may take in all.
const INSTALL_LIMIT: Duration = Duration::from_secs(900);
/// The same while a build that works waits to play. The largest archive, 14.5
/// MB, needs about 2 Mbit/s for it. A slower line keeps the build until it
/// expires, and then has [`INSTALL_LIMIT`].
const RENEWAL_LIMIT: Duration = Duration::from_secs(60);

pub type Verify = fn(&Path) -> Result<()>;

/// The archive Spotify publishes for a system, by Rust's `OS` and `ARCH` names.
fn artifact(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("soloist_release_osx_arm64.tar.gz"),
        ("linux", "aarch64") => Some("soloist_release_arm64.tar.gz"),
        ("linux", "x86_64") => Some("soloist_release_x86_64.tar.gz"),
        ("linux", "arm") => Some("soloist_release_arm32.tar.gz"),
        _ => None,
    }
}

/// Where a new build is downloaded from.
pub struct ReleaseSource<'a> {
    pub base_url: &'a str,
    pub artifact: &'a str,
    /// Refuse anything but HTTPS. Only tests turn it off, for a loopback server.
    pub https_only: bool,
}

impl ReleaseSource<'static> {
    /// Spotify's build server, for a system by Rust's `OS` and `ARCH` names.
    pub fn for_platform(os: &str, arch: &str) -> Option<Self> {
        Some(Self {
            base_url: BASE_URL,
            artifact: artifact(os, arch)?,
            https_only: true,
        })
    }
}

/// Where builds are kept unless `--data-dir` says otherwise.
pub fn default_data_dir() -> Result<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        crate::platform::home().map(|home| home.join("Library/Application Support"))
    } else {
        crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share")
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

/// Seconds until the build expires; negative once it has. Counted wide, so
/// no build time or clock wraps, and then held to what an `i64` holds.
fn remaining_secs(built_at: u64, now: u64) -> i64 {
    let left = i128::from(built_at) + i128::from(BUILD_LIFETIME_SECS) - i128::from(now);
    i64::try_from(left).unwrap_or(if left < 0 { i64::MIN } else { i64::MAX })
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

/// The state of the current build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    RenewalDue,
    Expired,
    Missing,
    Invalid,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::RenewalDue => "renewal_due",
            Self::Expired => "expired",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
        }
    }
}

/// What `ensure` changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    None,
    Installed,
    Renewed,
    RolledBack,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Installed => "installed",
            Self::Renewed => "renewed",
            Self::RolledBack => "rolled_back",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub status: Status,
    /// Whether `binary` is a verified build that Spotify still lets run.
    pub usable: bool,
    pub action: Action,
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
                self.status.name(),
                build.days_left
            ),
            None => format!("Soloist: {}", self.status.name()),
        };
        if self.action != Action::None {
            text.push_str(&format!(" [{}]", self.action.name()));
        }
        if let Some(detail) = &self.detail {
            text.push_str(&format!("\n{detail}"));
        }
        text
    }
}

/// The installed builds of one data directory, judged at `now`.
pub struct Installer<'a> {
    pub store: &'a Store,
    pub verify: Verify,
    /// Unix seconds.
    pub now: u64,
}

#[derive(Clone)]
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
    fn inspect(&self, pointer: &str) -> Result<Option<Local>> {
        inspect(self.store, pointer, self.verify)
    }

    fn expired(&self, local: &Local) -> bool {
        freshness(local.meta.built_at, self.now) == Freshness::Expired
    }

    /// The inspected build when it may run: verified and not expired.
    fn usable<'l>(&self, inspected: &'l Result<Option<Local>>) -> Option<&'l Local> {
        inspected
            .as_ref()
            .ok()?
            .as_ref()
            .filter(|local| !self.expired(local))
    }

    fn report(
        &self,
        current: Result<Option<Local>>,
        trial: &Trial,
        action: Action,
        detail: Option<String>,
    ) -> Report {
        let (status, local, problem) = match current {
            Err(error) => (Status::Invalid, None, Some(format!("{error:#}"))),
            Ok(None) => (Status::Missing, None, None),
            Ok(Some(local)) => {
                let status = match freshness(local.meta.built_at, self.now) {
                    Freshness::Fresh => Status::Ok,
                    Freshness::RenewalDue => Status::RenewalDue,
                    Freshness::Expired => Status::Expired,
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
            usable: matches!(status, Status::Ok | Status::RenewalDue),
            action,
            data_dir: self.store.root().to_path_buf(),
            binary: local.as_ref().map(|local| self.store.binary(&local.id)),
            build: local.map(|local| BuildReport {
                bad: trial.is_bad(&local.id),
                days_left: days_left(local.meta.built_at, self.now),
                expires_at: local.meta.built_at.saturating_add(BUILD_LIFETIME_SECS),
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

    /// Downloads, checks and activates the published build. `None` means the
    /// server has nothing newer.
    async fn renew(
        &self,
        lock: &StoreLock<'_>,
        staging: &Path,
        source: &ReleaseSource<'_>,
        current: Option<&Local>,
        trial: &Trial,
    ) -> Result<Option<Local>> {
        let packed = staging.join("archive.tar.gz");
        let mut known = trial.bad_etags();
        known.extend(current.and_then(|local| local.meta.etag.as_deref()));
        let url = format!("{}/{}", source.base_url, source.artifact);
        let works = current.is_some_and(|local| !self.expired(local) && !trial.is_bad(&local.id));
        let time_limit = if works { RENEWAL_LIMIT } else { INSTALL_LIMIT };
        let Some(fetched) = fetch::download(
            &url,
            &packed,
            archive::MAX_ARCHIVE_BYTES,
            &known,
            time_limit,
            source.https_only,
        )
        .await?
        else {
            return Ok(None);
        };
        if trial.is_bad(&fetched.sha256) {
            bail!(
                "the published build {} was marked bad after repeated early crashes",
                &fetched.sha256[..12]
            );
        }
        if current.is_some_and(|local| local.id == fetched.sha256) {
            return Ok(None);
        }
        let tree = staging.join("tree");
        crate::private::private_dir(&tree)?;
        archive::extract(
            std::fs::File::open(&packed)?,
            &tree,
            archive::MAX_EXPANDED_BYTES,
        )?;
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
            artifact: source.artifact.to_string(),
            version: info.version,
            built_at,
            installed_at: self.now,
            etag: fetched.etag,
        };
        lock.install(&tree, &meta)?;
        if let Some(local) = current.filter(|local| !trial.is_bad(&local.id)) {
            lock.point(PREVIOUS, Some(&local.id))?;
        }
        lock.point(CURRENT, Some(&meta.sha256))?;
        Ok(Some(Local {
            id: meta.sha256.clone(),
            meta,
        }))
    }

    /// Makes `previous` the current build when the current one cannot run,
    /// and returns it.
    fn fall_back(&self, lock: &StoreLock<'_>, trial: &Trial) -> Result<Option<Local>> {
        let previous = self.inspect(PREVIOUS);
        let Some(previous) = self
            .usable(&previous)
            .filter(|previous| !trial.is_bad(&previous.id))
        else {
            return Ok(None);
        };
        lock.point(CURRENT, Some(&previous.id))?;
        lock.point(PREVIOUS, None)?;
        Ok(Some(previous.clone()))
    }

    /// `soloist ensure --check-only`: reports and changes nothing.
    pub fn check(&self) -> Report {
        self.report(
            self.inspect(CURRENT),
            &self.store.trial(),
            Action::None,
            None,
        )
    }

    /// `soloist ensure`. With `launch` the host says it starts the build now,
    /// which opens the crash watch that `exited` closes.
    pub async fn ensure(&self, source: &ReleaseSource<'_>, launch: bool) -> Result<Report> {
        let lock = self.store.lock()?;
        let staging = lock.staging()?;
        let mut trial = self.store.trial();
        let mut action = Action::None;
        let mut detail = None;
        let mut current = self.inspect(CURRENT);
        let healthy = matches!(&current, Ok(Some(local))
            if freshness(local.meta.built_at, self.now) == Freshness::Fresh
                && !trial.is_bad(&local.id));
        if !healthy {
            let had_build = self.store.pointer(CURRENT).is_some();
            let valid = current.as_ref().ok().and_then(Option::as_ref);
            match self
                .renew(&lock, staging.path(), source, valid, &trial)
                .await
            {
                Ok(Some(installed)) => {
                    action = if had_build {
                        Action::Renewed
                    } else {
                        Action::Installed
                    };
                    current = Ok(Some(installed));
                }
                Ok(None) => {}
                Err(error) => detail = Some(format!("renewal failed: {error:#}")),
            }
            let unusable = self
                .usable(&current)
                .is_none_or(|local| trial.is_bad(&local.id));
            if unusable {
                if let Some(previous) = self.fall_back(&lock, &trial)? {
                    action = Action::RolledBack;
                    current = Ok(Some(previous));
                }
            }
        }
        drop(staging);
        let installed = lock.prune();
        if launch {
            if let Some(local) = self.usable(&current) {
                trial.launch(&local.id, self.now);
            }
        }
        trial.retain(&installed);
        lock.save_trial(&trial)?;
        Ok(self.report(current, &trial, action, detail))
    }

    /// `soloist exited`: closes the crash watch. The second early crash of a
    /// new build (the third of a proven one) marks it bad and moves `current`
    /// back to `previous`.
    pub fn exited(&self, status: &str) -> Result<ExitReport> {
        let lock = self.store.lock()?;
        let mut trial = self.store.trial();
        let (verdict, build) = trial.exited(trial::is_crash(status), self.now, |id| {
            self.store.meta(id).and_then(|meta| meta.etag)
        });
        let mut rolled_back = false;
        if verdict == Verdict::Bad && build.is_some() && self.store.pointer(CURRENT) == build {
            rolled_back = self.fall_back(&lock, &trial)?.is_some();
        }
        lock.save_trial(&trial)?;
        Ok(ExitReport {
            verdict,
            rolled_back,
            current: self.store.pointer(CURRENT),
        })
    }

    /// `soloist setup-key`: hands `stdin` to `soloist setup-api-key`. The key
    /// goes from the caller's pipe straight into Soloist; it never enters an
    /// argument list, the environment or this process.
    pub fn setup_key(
        &self,
        soloist_data_dir: Option<&Path>,
        stdin: std::process::Stdio,
    ) -> Result<std::process::ExitStatus> {
        let local = self
            .inspect(CURRENT)?
            .context("no Soloist build is installed; run `soloist ensure` first")?;
        if self.expired(&local) {
            bail!("the installed Soloist build is expired; run `soloist ensure` first");
        }
        let mut command = std::process::Command::new(self.store.binary(&local.id));
        command.arg("setup-api-key").stdin(stdin);
        if let Some(dir) = soloist_data_dir {
            command.arg("--data-dir").arg(dir);
        }
        command
            .status()
            .context("could not run soloist setup-api-key")
    }
}

#[derive(Debug, Serialize)]
pub struct ExitReport {
    pub verdict: Verdict,
    pub rolled_back: bool,
    pub current: Option<String>,
}

pub fn platform_verify() -> Verify {
    verify::platform_signature
}

#[cfg(test)]
mod tests {
    use super::archive::tests::{Entry, tarball};
    use super::fetch::tests::{Published, Server, dripped, server, silent_server};
    use super::*;
    use crate::private::{STARTS_PROGRAMS, test_dir};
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

    fn installer(store: &Store, now: u64) -> Installer<'_> {
        Installer {
            store,
            verify: accept,
            now,
        }
    }

    fn source(server: &Server) -> ReleaseSource<'_> {
        ReleaseSource {
            base_url: &server.url,
            artifact: "soloist_release_test.tar.gz",
            https_only: false,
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
    fn a_build_time_or_a_clock_at_the_edge_never_wraps() {
        let edges = [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX];
        for built_at in edges {
            assert_eq!(freshness(built_at, BUILT), Freshness::Fresh, "{built_at}");
            assert!(days_left(built_at, BUILT) > 90, "{built_at}");
        }
        for now in edges {
            assert_eq!(freshness(BUILT, now), Freshness::Expired, "{now}");
            assert!(days_left(BUILT, now) < 0, "{now}");
        }
    }

    #[test]
    fn the_time_left_is_exact_when_the_build_and_the_clock_share_an_edge() {
        for edge in [0, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            assert_eq!(freshness(edge, edge), Freshness::Fresh, "{edge}");
            assert_eq!(days_left(edge, edge), 90, "{edge}");
        }
        assert_eq!(days_left(u64::MAX, u64::MAX - 100 * DAY), 190);
        assert_eq!(days_left(u64::MAX - 100 * DAY, u64::MAX), -10);
    }

    #[tokio::test]
    async fn a_build_time_at_the_edge_still_gives_a_report() {
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("edge");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let installed = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let id = installed.build.unwrap().sha256;
        let path = store.build_dir(&id).join("build.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        meta["built_at"] = u64::MAX.into();
        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let report = installer(&store, BUILT).check();
        assert_eq!(report.status, Status::Ok);
        assert_eq!(report.build.unwrap().expires_at, u64::MAX);
        std::fs::remove_dir_all(root).unwrap();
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
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("ensure");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;

        let checked = installer(&store, BUILT).check();
        assert_eq!((checked.status, checked.usable), (Status::Missing, false));
        assert!(!root.join("data").exists(), "check-only writes nothing");

        let report = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!(
            (report.status, report.action, report.usable),
            (Status::Ok, Action::Installed, true)
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            (&json["status"], &json["action"]),
            (&"ok".into(), &"installed".into())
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

        let later = installer(&store, BUILT + 59 * DAY)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!((later.status, later.action), (Status::Ok, Action::None));
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "a fresh build needs no network"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_due_build_is_renewed_and_the_old_one_becomes_previous() {
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("renew");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let old = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let old = old.build.unwrap().sha256;
        let due = BUILT + 60 * DAY;

        let unchanged = installer(&store, due)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!(
            (unchanged.status, unchanged.action, unchanged.usable),
            (Status::RenewalDue, Action::None, true)
        );
        assert!(
            server.requests.lock().unwrap()[1].contains("if-none-match: \"v1\""),
            "the installed build is not downloaded again"
        );

        *server.published.lock().unwrap() = publish("2.0", "\"v2\"");
        let renewed = installer(&store, due)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!(renewed.action, Action::Renewed);
        assert_eq!(renewed.previous.as_deref(), Some(old.as_str()));
        let new = renewed.build.unwrap();
        assert_eq!(new.version, "2.0");
        assert_ne!(new.sha256, old);
        assert!(store.binary(&old).exists(), "the old build stays in place");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_silent_build_server_does_not_hold_up_a_build_that_works() {
        let root = test_dir("silent");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();

        let half_sent = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf";
        for head in ["", half_sent] {
            let url = silent_server(head).await;
            let silent = ReleaseSource {
                base_url: &url,
                artifact: "soloist_release_test.tar.gz",
                https_only: false,
            };
            // A paused clock jumps to the next timer, so nothing really waits.
            tokio::time::pause();
            let asked = tokio::time::Instant::now();
            let report = installer(&store, BUILT + 61 * DAY)
                .ensure(&silent, true)
                .await
                .unwrap();
            let waited = asked.elapsed();
            tokio::time::resume();
            assert_eq!(
                (report.status, report.action, report.usable),
                (Status::RenewalDue, Action::None, true)
            );
            assert!(report.detail.unwrap().contains("renewal failed"));
            assert!(waited.as_secs() <= 30, "{head:?}: waited {waited:?}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_slow_drip_holds_up_a_build_that_works_for_a_minute_at_most() {
        let root = test_dir("drip");
        let server = server(publish("1.0", "\"v1\"")).await;
        let works = Store::at(root.join("works"));
        installer(&works, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let empty = Store::at(root.join("empty"));

        let endless = "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n";
        let gap = Duration::from_secs(9);
        tokio::time::pause();
        for (store, usable, limit) in [(&works, true, 60), (&empty, false, 900)] {
            let archive = store.staging().join("archive.tar.gz");
            let ask = async |url: String| {
                let slow = ReleaseSource {
                    base_url: &url,
                    artifact: "soloist_release_test.tar.gz",
                    https_only: false,
                };
                let now = BUILT + 61 * DAY;
                installer(store, now).ensure(&slow, true).await.unwrap()
            };
            let (report, took) = dripped(endless, gap, &archive, ask).await;
            assert_eq!((report.action, report.usable), (Action::None, usable));
            assert!(report.detail.unwrap().contains("renewal failed"));
            let took = took.as_secs();
            assert!((limit..=limit + 9).contains(&took), "{limit}: took {took}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_build_that_fails_verification_never_becomes_current() {
        let root = test_dir("reject");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let mut strict = installer(&store, BUILT);
        strict.verify = reject;
        let report = strict.ensure(&source(&server), false).await.unwrap();
        assert_eq!((report.status, report.usable), (Status::Missing, false));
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
        let report = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!(report.status, Status::Missing);
        assert!(
            !root.join("data/escaped").exists(),
            "nothing lands outside staging"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_tampered_or_expired_build_is_not_usable() {
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("tamper");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let report = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let binary = report.binary.unwrap();

        let expired = installer(&store, BUILT + 90 * DAY).check();
        assert_eq!((expired.status, expired.usable), (Status::Expired, false));

        std::fs::write(&binary, b"#!/bin/sh\necho tampered\n").unwrap();
        let tampered = installer(&store, BUILT).check();
        assert_eq!((tampered.status, tampered.usable), (Status::Invalid, false));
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
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("rollback");
        let store = Store::at(root.join("data"));
        let server = server(publish("1.0", "\"v1\"")).await;
        let old = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let old = old.build.unwrap().sha256;
        *server.published.lock().unwrap() = publish("2.0", "\"v2\"");
        let due = BUILT + 60 * DAY;
        let new = installer(&store, due)
            .ensure(&source(&server), true)
            .await
            .unwrap();
        let new = new.build.unwrap().sha256;

        let first = installer(&store, due + 5).exited("1").unwrap();
        assert_eq!(
            (first.verdict, first.rolled_back),
            (Verdict::EarlyCrash, false)
        );
        installer(&store, due + 10)
            .ensure(&source(&server), true)
            .await
            .unwrap();
        let second = installer(&store, due + 15).exited("SEGV").unwrap();
        assert_eq!((second.verdict, second.rolled_back), (Verdict::Bad, true));
        assert_eq!(second.current.as_deref(), Some(old.as_str()));
        assert_eq!(store.pointer(PREVIOUS), None);
        assert!(
            store.binary(&new).exists(),
            "a build that may still run is not touched"
        );

        // The bad build is still published: it is neither fetched nor installed again.
        let requests = server.requests.lock().unwrap().len();
        let after = installer(&store, due + 20)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        assert_eq!(
            (after.status, after.action),
            (Status::RenewalDue, Action::None)
        );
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
            installer(&store, due + 30).exited("1").unwrap().verdict,
            Verdict::Ignored
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_api_key_reaches_soloist_on_stdin_and_never_in_its_arguments() {
        let _alone = STARTS_PROGRAMS.lock().await;
        let root = test_dir("setup-key");
        let store = Store::at(root.join("data"));
        let soloist = installer(&store, BUILT);
        assert!(
            soloist
                .setup_key(None, std::process::Stdio::null())
                .is_err()
        );
        let server = server(publish("1.0", "\"v1\"")).await;
        let report = installer(&store, BUILT)
            .ensure(&source(&server), false)
            .await
            .unwrap();
        let binary = report.binary.unwrap();

        let key = root.join("key");
        std::fs::write(&key, b"secret-api-key\n").unwrap();
        let stdin = std::fs::File::open(&key).unwrap().into();
        let status = soloist
            .setup_key(Some(Path::new("/soloist/data")), stdin)
            .unwrap();
        assert!(status.success());
        let args = std::fs::read_to_string(format!("{}.args", binary.display())).unwrap();
        assert_eq!(args, "setup-api-key\n--data-dir\n/soloist/data\n");
        let piped = std::fs::read_to_string(format!("{}.stdin", binary.display())).unwrap();
        assert_eq!(piped, "secret-api-key\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prop_freshness_and_days_left_never_wrap_and_stay_monotonic() {
        use crate::prop;

        let rank = |f| match f {
            Freshness::Fresh => 2u8,
            Freshness::RenewalDue => 1,
            Freshness::Expired => 0,
        };
        prop::check("soloist_freshness", |rng, case| {
            let built_at = prop::edge_u64(rng);
            let now = prop::edge_u64(rng);
            let exact = i128::from(built_at) + i128::from(BUILD_LIFETIME_SECS) - i128::from(now);
            let expected_freshness = if exact <= 0 {
                Freshness::Expired
            } else if exact <= i128::from(RENEW_WINDOW_SECS) {
                Freshness::RenewalDue
            } else {
                Freshness::Fresh
            };
            assert_eq!(
                freshness(built_at, now),
                expected_freshness,
                "case {case}: built_at={built_at} now={now}"
            );
            assert_eq!(
                freshness(built_at, built_at),
                Freshness::Fresh,
                "case {case}: a build at its own build time must be fresh"
            );
            let later = now.max(prop::edge_u64(rng));
            assert!(
                rank(freshness(built_at, later)) <= rank(freshness(built_at, now)),
                "case {case}: freshness increased from {now} to {later}"
            );
            assert!(
                days_left(built_at, later) <= days_left(built_at, now),
                "case {case}: days_left increased from {now} to {later}"
            );
        });
    }
}
