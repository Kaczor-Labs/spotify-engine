//! Bounded, traversal-safe unpacking of a Soloist release archive.
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

pub const MAX_ARCHIVE_BYTES: u64 = 80 * 1024 * 1024;
pub const MAX_EXPANDED_BYTES: u64 = 160 * 1024 * 1024;
const MAX_ENTRIES: usize = 1024;
/// Room for tar headers and padding on top of the file bytes.
const FRAMING_BYTES: u64 = 4 * 1024 * 1024;

/// The entry path below the destination. An absolute path or one with `..`
/// is refused; `None` names the destination itself.
fn inside(path: &Path) -> Result<Option<PathBuf>> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            _ => bail!("the archive entry {path:?} leaves the destination"),
        }
    }
    Ok((!relative.as_os_str().is_empty()).then_some(relative))
}

/// Unpacks a gzip tarball into the existing empty directory `dest` and returns
/// the file bytes written. Only regular files and directories are accepted:
/// a link or device entry fails the whole archive, and so does more than
/// `limit` bytes of content. Nothing is ever written through a link or over
/// an existing file.
pub fn extract(archive: impl Read, dest: &Path, limit: u64) -> Result<u64> {
    // The decompressed stream is cut off as well, so padding and headers
    // cannot grow without bound either.
    let unpacked = flate2::read::GzDecoder::new(archive).take(limit + FRAMING_BYTES);
    let mut written = 0u64;
    for (index, entry) in tar::Archive::new(unpacked)
        .entries()
        .context("the Soloist archive is not a gzip tarball")?
        .enumerate()
    {
        if index >= MAX_ENTRIES {
            bail!("the Soloist archive has more than {MAX_ENTRIES} entries");
        }
        let mut entry = entry.context("the Soloist archive is damaged")?;
        let kind = entry.header().entry_type();
        if kind == EntryType::XGlobalHeader {
            continue;
        }
        let path = entry.path().context("the Soloist archive is damaged")?;
        let Some(relative) = inside(&path)? else {
            if kind == EntryType::Directory {
                continue;
            }
            bail!("the archive entry {path:?} has no name");
        };
        let target = dest.join(&relative);
        let mut folders = fs::DirBuilder::new();
        folders.recursive(true).mode(0o700);
        match kind {
            EntryType::Directory => folders.create(&target)?,
            EntryType::Regular | EntryType::Continuous => {
                let room = limit - written;
                if entry.size() > room {
                    bail!("the Soloist archive unpacks to more than {limit} bytes");
                }
                if let Some(parent) = target.parent() {
                    folders.create(parent)?;
                }
                let executable = entry.header().mode().is_ok_and(|mode| mode & 0o111 != 0);
                // `create_new` fails on any existing name, so no entry can
                // overwrite an earlier one.
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(if executable { 0o700 } else { 0o600 })
                    .open(&target)
                    .with_context(|| format!("could not unpack {relative:?}"))?;
                written += std::io::copy(&mut (&mut entry).take(room), &mut file)
                    .context("the Soloist archive is damaged")?;
            }
            _ => bail!("the archive entry {relative:?} is a link or a special file"),
        }
    }
    Ok(written)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::private::test_dir;
    use std::os::unix::fs::PermissionsExt;

    pub enum Entry<'a> {
        File(&'a str, &'a [u8], u32),
        /// A name written as raw bytes, as a hostile archive would.
        RawFile(&'a [u8], &'a [u8]),
        Symlink(&'a str, &'a str),
        Hardlink(&'a str, &'a str),
        Directory(&'a str),
    }

    pub fn tarball(entries: &[Entry]) -> Vec<u8> {
        let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gzip);
        for entry in entries {
            let mut header = tar::Header::new_gnu();
            match entry {
                Entry::File(name, data, mode) => {
                    header.set_size(data.len() as u64);
                    header.set_mode(*mode);
                    header.set_entry_type(EntryType::Regular);
                    builder.append_data(&mut header, name, *data).unwrap();
                }
                Entry::RawFile(name, data) => {
                    header.as_old_mut().name[..name.len()].copy_from_slice(name);
                    header.set_size(data.len() as u64);
                    header.set_mode(0o644);
                    header.set_entry_type(EntryType::Regular);
                    header.set_cksum();
                    builder.append(&header, *data).unwrap();
                }
                Entry::Symlink(name, target) | Entry::Hardlink(name, target) => {
                    header.set_size(0);
                    header.set_mode(0o777);
                    header.set_entry_type(if matches!(entry, Entry::Symlink(..)) {
                        EntryType::Symlink
                    } else {
                        EntryType::Link
                    });
                    header.set_link_name(target).unwrap();
                    builder
                        .append_data(&mut header, name, std::io::empty())
                        .unwrap();
                }
                Entry::Directory(name) => {
                    header.set_size(0);
                    header.set_mode(0o755);
                    header.set_entry_type(EntryType::Directory);
                    builder
                        .append_data(&mut header, name, std::io::empty())
                        .unwrap();
                }
            }
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn unpack(entries: &[Entry], limit: u64) -> (PathBuf, Result<u64>) {
        let root = test_dir("archive");
        let dest = root.join("tree");
        crate::private::private_dir(&dest).unwrap();
        let result = extract(tarball(entries).as_slice(), &dest, limit);
        (root, result)
    }

    #[test]
    fn regular_files_are_unpacked_with_private_modes() {
        let (root, result) = unpack(
            &[
                Entry::File("soloist", b"binary", 0o555),
                Entry::Directory("docs"),
                Entry::File("docs/CHANGELOG.md", b"notes", 0o644),
            ],
            1024,
        );
        assert_eq!(result.unwrap(), 11);
        let tree = root.join("tree");
        assert_eq!(fs::read(tree.join("soloist")).unwrap(), b"binary");
        let mode =
            |name: &str| fs::metadata(tree.join(name)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("soloist"), 0o700);
        assert_eq!(mode("docs/CHANGELOG.md"), 0o600);
        assert_eq!(mode("docs"), 0o700);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_that_leaves_the_destination_is_refused() {
        for name in [
            &b"../evil"[..],
            b"docs/../../evil",
            b"/tmp/spotify-engine-evil",
            b"..",
        ] {
            let (root, result) = unpack(&[Entry::RawFile(name, b"x")], 1024);
            assert!(result.is_err(), "{}", String::from_utf8_lossy(name));
            assert!(
                !root.join("evil").exists(),
                "nothing lands outside the tree"
            );
            assert!(fs::read_dir(root.join("tree")).unwrap().next().is_none());
            fs::remove_dir_all(root).unwrap();
        }
        assert!(!Path::new("/tmp/spotify-engine-evil").exists());
    }

    #[test]
    fn links_are_refused_even_inside_the_destination() {
        for link in [
            Entry::Symlink("link", "soloist"),
            Entry::Symlink("link", "../outside"),
            Entry::Hardlink("link", "soloist"),
            Entry::Hardlink("link", "/etc/hosts"),
        ] {
            let (root, result) = unpack(&[Entry::File("soloist", b"binary", 0o755), link], 1024);
            assert!(result.is_err());
            assert!(fs::symlink_metadata(root.join("tree/link")).is_err());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn the_expanded_size_is_bounded_across_all_files() {
        let big = vec![0u8; 700];
        let (root, result) = unpack(&[Entry::File("a", &big, 0o644)], 1000);
        assert_eq!(result.unwrap(), 700);
        fs::remove_dir_all(root).unwrap();

        let (root, result) = unpack(
            &[Entry::File("a", &big, 0o644), Entry::File("b", &big, 0o644)],
            1000,
        );
        assert!(result.is_err(), "1400 bytes do not fit a 1000 byte limit");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_second_entry_never_overwrites_the_first() {
        let (root, result) = unpack(
            &[
                Entry::File("soloist", b"first", 0o755),
                Entry::File("soloist", b"second", 0o755),
            ],
            1024,
        );
        assert!(result.is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_archive_is_refused() {
        let root = test_dir("archive-broken");
        assert!(extract(&b"not a gzip stream"[..], &root, 1024).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn entry_paths_are_made_relative_to_the_destination() {
        assert_eq!(
            inside(Path::new("./docs/a.txt")).unwrap(),
            Some(PathBuf::from("docs/a.txt"))
        );
        assert_eq!(inside(Path::new("./")).unwrap(), None);
        assert!(inside(Path::new("../a")).is_err());
        assert!(inside(Path::new("/a")).is_err());
        assert!(inside(Path::new("a/../../b")).is_err());
    }
}
