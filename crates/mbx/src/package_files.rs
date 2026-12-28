//! Notice what a build script writes into its own package.
//!
//! A cached run restores `OUT_DIR` and nothing else. A script can also generate
//! files beside its sources, for `include_str!("../dist/a.html")` say, and a
//! fresh checkout does not have them when they are ignored by git. The package
//! is therefore listed before and after a run, and what changed goes into the
//! run's key by content: the run is replayed only where those files already
//! hold what the script would write.

use crate::materialize::normalize_output_text_with_aliases;
use eyre::{Result, bail};
use mbx_cache_core::CacheDigest;
use mbx_cache_rustc::PathMapping;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The most bytes of file names a prediction holds, which keeps it well below
/// [`mbx_cache_core::MAX_ACTION_PREDICTION_PAYLOAD`]. The result of a script
/// that writes more, such as one that installs `node_modules`, is not stored.
pub(crate) const NAMES_LIMIT: usize = 128 * 1024;

/// What one path in the package looked like, without reading it.
#[derive(Debug, PartialEq, Eq)]
enum Stamp {
    /// A directory's own times change with its entries, which are listed too.
    Directory { empty: bool },
    Other {
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        inode: u64,
        executable: bool,
    },
}

/// Whether anyone may execute the file, the one permission git keeps too.
fn is_executable(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(metadata);
        #[cfg(not(unix))]
        let inode = 0;
        Self::Other {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            inode,
            executable: is_executable(metadata),
        }
    }
}

/// The files, symlinks and directories of a package.
#[derive(Debug, Default)]
pub(crate) struct Listing(BTreeMap<PathBuf, Stamp>);

impl Listing {
    /// List `package`, leaving out `excluded`, version-control metadata, other
    /// packages nested in it, and directories tagged as caches. Those are not
    /// the script's to generate, and other processes write to them during a
    /// build.
    pub(crate) fn read(package: &Path, excluded: &[PathBuf]) -> Self {
        let mut listing = Self::default();
        let mut pending = vec![package.to_path_buf()];
        while let Some(directory) = pending.pop() {
            // Another process can remove an entry while it is being listed.
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            let mut empty = true;
            for entry in entries.flatten() {
                empty = false;
                let path = entry.path();
                let (Ok(kind), Ok(relative)) = (entry.file_type(), path.strip_prefix(package))
                else {
                    continue;
                };
                if kind.is_dir() {
                    let skipped = [".git", ".hg", ".jj", ".svn"]
                        .iter()
                        .any(|name| entry.file_name() == *name)
                        || excluded.contains(&path)
                        || path.join("Cargo.toml").is_file()
                        || path.join("CACHEDIR.TAG").is_file();
                    if !skipped {
                        pending.push(path);
                    }
                } else if (kind.is_file() || kind.is_symlink())
                    && let Ok(metadata) = entry.metadata()
                {
                    listing
                        .0
                        .insert(relative.to_path_buf(), Stamp::of(&metadata));
                }
            }
            if let Ok(relative) = directory.strip_prefix(package)
                && !relative.as_os_str().is_empty()
            {
                listing
                    .0
                    .insert(relative.to_path_buf(), Stamp::Directory { empty });
            }
        }
        listing
    }

    /// What a run that started at `before` and ended at `self` changed: files it
    /// created, wrote again or removed, and empty directories it created or
    /// removed. Paths are relative to the package and use `/`.
    pub(crate) fn written_since(&self, before: &Self) -> Result<BTreeSet<String>> {
        // A directory with entries is named by them.
        let named = |stamp: &Stamp| !matches!(stamp, Stamp::Directory { empty: false });
        let written = self.0.iter().filter(|(path, stamp)| match stamp {
            Stamp::Directory { empty } => *empty && !before.0.contains_key(*path),
            Stamp::Other { .. } => before.0.get(*path) != Some(*stamp),
        });
        let removed = before
            .0
            .iter()
            .filter(|(path, stamp)| named(stamp) && !self.0.contains_key(*path));
        written
            .chain(removed)
            .map(|(path, _)| {
                let mut name = String::new();
                for component in path {
                    let Some(component) = component.to_str() else {
                        bail!(
                            "the build script wrote a file whose name is not UTF-8: {}",
                            path.display()
                        );
                    };
                    if !name.is_empty() {
                        name.push('/');
                    }
                    name.push_str(component);
                }
                Ok(name)
            })
            .collect()
    }
}

/// What a path the script wrote holds now, as the run's key names it.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum State {
    Missing,
    Directory,
    File {
        digest: CacheDigest,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        executable: bool,
    },
    Symlink {
        target: String,
    },
}

impl State {
    pub(crate) fn read(path: &Path, mappings: &[PathMapping]) -> Result<Self> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(Self::Missing);
            }
            Err(error) => return Err(error.into()),
        };
        Ok(if metadata.is_dir() {
            Self::Directory
        } else if metadata.is_symlink() {
            let target = std::fs::read_link(path)?;
            let target =
                normalize_output_text_with_aliases(target.to_string_lossy().as_bytes(), mappings);
            Self::Symlink {
                target: String::from_utf8_lossy(&target).into_owned(),
            }
        } else {
            Self::File {
                digest: CacheDigest::blake3_file(path)?,
                executable: is_executable(&metadata),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, name: &str, content: &str) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn a_listing_names_what_changed_in_the_package() {
        let package = tempfile::tempdir().unwrap();
        let root = package.path();
        write(root, "src/lib.rs", "");
        write(root, "dist/same", "same");
        write(root, "dist/rewritten", "old");
        write(root, "dist/removed", "");
        let before = Listing::read(root, &[]);
        assert!(
            Listing::read(root, &[])
                .written_since(&before)
                .unwrap()
                .is_empty()
        );

        write(root, "dist/rewritten", "newer");
        write(root, "dist/nested/created", "");
        std::fs::remove_file(root.join("dist/removed")).unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        assert_eq!(
            Listing::read(root, &[]).written_since(&before).unwrap(),
            BTreeSet::from(
                [
                    "dist/nested/created",
                    "dist/removed",
                    "dist/rewritten",
                    "empty"
                ]
                .map(String::from)
            )
        );
    }

    #[test]
    fn a_listing_leaves_out_what_other_processes_write() {
        let package = tempfile::tempdir().unwrap();
        let root = package.path();
        let excluded = [root.join("target")];
        let before = Listing::read(root, &excluded);
        write(root, "target/debug/app", "");
        write(root, ".git/index", "");
        write(root, "cache/CACHEDIR.TAG", "");
        write(root, "cache/entry", "");
        write(root, "crates/other/Cargo.toml", "");
        write(root, "crates/other/dist/a", "");
        write(root, "dist/a", "");
        let written = Listing::read(root, &excluded)
            .written_since(&before)
            .unwrap();
        assert_eq!(written, BTreeSet::from(["dist/a".to_string()]));
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_bit_is_part_of_what_a_script_wrote() {
        use std::os::unix::fs::PermissionsExt as _;
        let package = tempfile::tempdir().unwrap();
        let path = package.path().join("helper");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = Listing::read(package.path(), &[]);
        let plain = State::read(&path, &[]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(State::read(&path, &[]).unwrap(), plain);
        assert_eq!(
            Listing::read(package.path(), &[])
                .written_since(&before)
                .unwrap(),
            BTreeSet::from(["helper".to_string()])
        );
    }

    #[test]
    fn a_state_follows_content() {
        let package = tempfile::tempdir().unwrap();
        let path = package.path().join("a");
        let read = || State::read(&path, &[]).unwrap();
        assert_eq!(read(), State::Missing);
        std::fs::write(&path, "one").unwrap();
        let one = read();
        std::fs::write(&path, "two").unwrap();
        assert_ne!(read(), one);
        std::fs::write(&path, "one").unwrap();
        assert_eq!(read(), one);
        assert_eq!(
            State::read(&path.join("below"), &[]).unwrap(),
            State::Missing
        );
    }
}
