//! Owner-only directories for logins, installed builds and their state.
use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// Creates `path` when missing and guarantees it is a real directory owned by
/// this user with mode `0700`. A symlink is refused, never followed.
pub fn private_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| format!("could not create {}", path.display()));
        }
    }
    let found = fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if found.file_type().is_symlink() || !found.is_dir() {
        bail!(
            "{} must be a real directory, not a symlink or a file",
            path.display()
        );
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    if found.uid() != unsafe { libc::geteuid() } {
        bail!("{} is owned by another user", path.display());
    }
    if found.mode() & 0o7777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not make {} private", path.display()))?;
    }
    Ok(())
}

/// Replaces `path` atomically with `bytes`, readable by the owner only.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .with_context(|| format!("could not write {}", temporary.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path).with_context(|| format!("could not replace {}", path.display()))
}

#[cfg(test)]
pub fn test_dir(label: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "spotify-engine-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    private_dir(&path).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_directory_is_created_and_tightened_to_0700() {
        let root = test_dir("private");
        let fresh = root.join("a/b");
        private_dir(&fresh).unwrap();
        assert_eq!(fs::metadata(&fresh).unwrap().mode() & 0o7777, 0o700);

        fs::set_permissions(&fresh, fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&fresh).unwrap();
        assert_eq!(fs::metadata(&fresh).unwrap().mode() & 0o7777, 0o700);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_symlink_or_a_file_is_refused() {
        let root = test_dir("private-link");
        let real = root.join("real");
        private_dir(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(private_dir(&link).is_err());
        let file = root.join("file");
        fs::write(&file, b"x").unwrap();
        assert!(private_dir(&file).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_private_file_replaces_the_old_one_with_mode_0600() {
        let root = test_dir("private-file");
        let path = root.join("state.json");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        fs::remove_dir_all(root).unwrap();
    }
}
