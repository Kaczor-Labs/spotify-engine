//! The on-disk layout of installed Soloist builds:
//!
//! ```text
//! <data-dir>/              0700
//!   builds/<sha256>/       one unpacked archive plus build.json, never edited
//!   current  -> builds/<sha256>
//!   previous -> builds/<sha256>
//!   trial.json
//!   tmp/                   staging for one download
//!   lock
//! ```
use super::trial::Trial;
use crate::platform::read_bounded_utf8;
use crate::private::{private_dir, replace_symlink, write_private};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const BINARY: &str = "soloist";
pub const CURRENT: &str = "current";
pub const PREVIOUS: &str = "previous";
const META: &str = "build.json";
const TRIAL: &str = "trial.json";
const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildMeta {
    /// SHA-256 of the downloaded archive; also the directory name.
    pub sha256: String,
    pub binary_sha256: String,
    pub artifact: String,
    pub version: String,
    pub built_at: u64,
    pub installed_at: u64,
    pub etag: Option<String>,
}

pub struct Store {
    root: PathBuf,
}

/// A build is named by the lowercase SHA-256 of its archive.
pub fn is_build_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates the private layout. Staging is left alone: another caller may
    /// hold the lock and be downloading into it.
    fn prepare(&self) -> Result<()> {
        private_dir(&self.root)?;
        private_dir(&self.root.join("builds"))
    }

    /// Creates the private layout and waits until no other writer holds the
    /// data directory. Only the returned guard can change it.
    pub fn lock(&self) -> Result<StoreLock<'_>> {
        self.prepare()?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))
            .context("could not open the data directory lock")?;
        // SAFETY: the descriptor is open and owned by `file` for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("could not lock the data directory");
        }
        Ok(StoreLock {
            store: self,
            _file: file,
        })
    }

    pub fn staging(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn build_dir(&self, id: &str) -> PathBuf {
        self.root.join("builds").join(id)
    }

    pub fn binary(&self, id: &str) -> PathBuf {
        self.build_dir(id).join(BINARY)
    }

    /// The build `name` points at. Anything but a link to `builds/<sha256>`
    /// reads as no pointer.
    pub fn pointer(&self, name: &str) -> Option<String> {
        let target = fs::read_link(self.root.join(name)).ok()?;
        let id = target.strip_prefix("builds").ok()?.to_str()?;
        is_build_id(id).then(|| id.to_string())
    }

    pub fn meta(&self, id: &str) -> Option<BuildMeta> {
        let text = read_bounded_utf8(&self.build_dir(id).join(META), MAX_STATE_BYTES).ok()?;
        let meta: BuildMeta = serde_json::from_str(&text).ok()?;
        (meta.sha256 == id).then_some(meta)
    }

    /// The crash record, or a fresh one when there is none. A record that
    /// cannot be read is reported and replaced by the next save.
    pub fn trial(&self) -> Trial {
        let path = self.root.join(TRIAL);
        let text = match read_bounded_utf8(&path, MAX_STATE_BYTES) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Trial::default(),
            Err(error) => {
                log::warn!(
                    "could not read {}: {error}; starting a new one",
                    path.display()
                );
                return Trial::default();
            }
        };
        serde_json::from_str(&text).unwrap_or_else(|error| {
            log::warn!("{} is corrupt: {error}; starting a new one", path.display());
            Trial::default()
        })
    }
}

/// The data directory while this process is its only writer. The lock is
/// released when the guard is dropped.
pub struct StoreLock<'a> {
    store: &'a Store,
    _file: fs::File,
}

impl StoreLock<'_> {
    /// Empties the staging directory.
    pub fn clear_staging(&self) -> Result<()> {
        let staging = self.store.staging();
        match fs::remove_dir_all(&staging) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not clear {}", staging.display()));
            }
        }
        private_dir(&staging)
    }

    /// Moves `name` to another build in one atomic rename, or removes it.
    pub fn point(&self, name: &str, id: Option<&str>) -> Result<()> {
        let link = self.store.root.join(name);
        let Some(id) = id else {
            return match fs::remove_file(&link) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error).with_context(|| format!("could not remove {}", link.display()))
                }
                _ => Ok(()),
            };
        };
        replace_symlink(&Path::new("builds").join(id), &link)
    }

    /// Moves the verified staging tree to `builds/<sha256>`. A directory that
    /// is already there is unlinked first, never written into, so a Soloist
    /// that still runs from it keeps its own files.
    pub fn install(&self, tree: &Path, meta: &BuildMeta) -> Result<()> {
        write_private(&tree.join(META), &serde_json::to_vec_pretty(meta)?)?;
        let dest = self.store.build_dir(&meta.sha256);
        if fs::symlink_metadata(&dest).is_ok() {
            fs::remove_dir_all(&dest)
                .with_context(|| format!("could not replace {}", dest.display()))?;
        }
        fs::rename(tree, &dest).with_context(|| format!("could not install {}", dest.display()))
    }

    pub fn save_trial(&self, trial: &Trial) -> Result<()> {
        write_private(
            &self.store.root.join(TRIAL),
            &serde_json::to_vec_pretty(trial)?,
        )
    }

    /// Builds on disk that neither pointer names are removed.
    pub fn prune(&self) -> Vec<String> {
        let keep: Vec<String> = [CURRENT, PREVIOUS]
            .iter()
            .filter_map(|name| self.store.pointer(name))
            .collect();
        if let Ok(entries) = fs::read_dir(self.store.root.join("builds")) {
            for entry in entries.flatten() {
                if !keep.iter().any(|id| entry.file_name() == id.as_str()) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private::test_dir;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn preparing_never_clears_staging_that_a_lock_holder_uses() {
        let root = test_dir("store-race");
        let store = Store::at(&root);
        let _held = store.lock().unwrap();
        private_dir(&store.staging()).unwrap();
        let download = store.staging().join("download");
        fs::write(&download, b"partial").unwrap();
        store.prepare().unwrap();
        assert!(download.exists(), "another caller's prepare wiped staging");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_pointer_moves_atomically_and_only_names_builds() {
        let root = test_dir("store");
        let store = Store::at(&root);
        let lock = store.lock().unwrap();
        assert_eq!(store.pointer(CURRENT), None);
        lock.point(CURRENT, Some(A)).unwrap();
        lock.point(CURRENT, Some(B)).unwrap();
        assert_eq!(store.pointer(CURRENT).as_deref(), Some(B));
        assert_eq!(
            fs::read_link(root.join(CURRENT)).unwrap(),
            Path::new("builds").join(B)
        );
        lock.point(CURRENT, None).unwrap();
        lock.point(CURRENT, None).unwrap();
        assert_eq!(store.pointer(CURRENT), None);

        std::os::unix::fs::symlink("/usr/bin", root.join(PREVIOUS)).unwrap();
        assert_eq!(
            store.pointer(PREVIOUS),
            None,
            "a foreign link is no pointer"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pruning_keeps_only_the_pointed_builds() {
        let root = test_dir("store-prune");
        let store = Store::at(&root);
        let lock = store.lock().unwrap();
        for id in [A, B, "stale"] {
            fs::create_dir(store.build_dir(id)).unwrap();
        }
        lock.point(CURRENT, Some(A)).unwrap();
        assert_eq!(lock.prune(), vec![A.to_string()]);
        assert!(store.build_dir(A).exists());
        assert!(!store.build_dir(B).exists());
        assert!(!store.build_dir("stale").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_ids_are_lowercase_sha256() {
        assert!(is_build_id(A));
        assert!(!is_build_id(&A.to_uppercase()));
        assert!(!is_build_id("../../etc"));
        assert!(!is_build_id(&A[1..]));
    }
}
