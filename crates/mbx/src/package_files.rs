//! Notice what a build script writes into its own package.
//!
//! A cached run restores `OUT_DIR` and nothing else. A script can also generate
//! files beside its sources, for `include_str!("../dist/a.html")` say, and a
//! fresh checkout does not have them when they are ignored by git. The package
//! is therefore listed before and after a run, and what changed goes into the
//! run's key by content: the run is replayed only where those files already
//! hold what the script would write.

use crate::materialize::normalize_output_text_with_aliases;
use jdx_err::{Result, bail};
use mbx_cache_core::CacheDigest;
use mbx_cache_rustc::PathMapping;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// The most bytes of file names a prediction holds, which keeps it well below
/// [`mbx_cache_core::MAX_ACTION_PREDICTION_PAYLOAD`]. The result of a script
/// that writes more, such as one that installs `node_modules`, is not stored.
pub(crate) const NAMES_LIMIT: usize = 128 * 1024;

/// Whether an entry is version-control metadata. In a linked worktree or a
/// submodule `.git` is a file.
fn is_version_control(name: &std::ffi::OsStr) -> bool {
    [".git", ".hg", ".jj", ".svn"]
        .iter()
        .any(|known| name == *known)
}

/// What one path in the package looked like, without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stamp {
    /// A directory's own times change with its entries, which are listed too.
    /// An empty one has none to list, so its change time says whether the
    /// script cleared it or made it again.
    Directory {
        empty: bool,
        changed: Option<(i64, i64)>,
    },
    /// A directory whose entries could not be listed. When it is `reachable`,
    /// a script that knows a file's name can still write that file. One that
    /// owns the directory can make it reachable for a moment, which moves the
    /// change time.
    Unreadable {
        reachable: bool,
        changed: Option<(i64, i64)>,
    },
    Other {
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        inode: u64,
        /// The change time, which moves even when the modification time is
        /// put back. Unix only.
        changed: Option<(i64, i64)>,
        executable: bool,
    },
}

/// The inode change time, which no program can set. Unix only.
fn change_time(metadata: &Metadata) -> Option<(i64, i64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some((metadata.ctime(), metadata.ctime_nsec()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn directory_change_time(directory: &Path) -> Option<(i64, i64)> {
    change_time(&std::fs::symlink_metadata(directory).ok()?)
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
            changed: change_time(metadata),
            executable: is_executable(metadata),
        }
    }
}

/// The files, symlinks and directories of a package.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
            let stamp = match listing.read_directory(package, &directory, excluded, &mut pending) {
                Ok(empty) => Stamp::Directory {
                    empty,
                    changed: empty.then(|| directory_change_time(&directory)).flatten(),
                },
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                // Looking anything up in a directory needs permission to search
                // it, and so does writing a file there.
                Err(_) => Stamp::Unreadable {
                    reachable: std::fs::symlink_metadata(directory.join(".")).is_ok(),
                    changed: directory_change_time(&directory),
                },
            };
            let relative = directory.strip_prefix(package).unwrap_or(&directory);
            listing.0.insert(relative.to_path_buf(), stamp);
        }
        listing
    }

    /// A directory whose entries are unknown although a program that knows
    /// their names can open them.
    pub(crate) fn unlisted(&self) -> Option<&Path> {
        self.0
            .iter()
            .find(|(_, stamp)| {
                matches!(
                    stamp,
                    Stamp::Unreadable {
                        reachable: true,
                        ..
                    }
                )
            })
            .map(|(path, _)| path.as_path())
    }

    /// Everything listed that is neither a directory nor version-control
    /// metadata, relative to the package.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        self.0
            .iter()
            .filter(|(path, stamp)| {
                matches!(stamp, Stamp::Other { .. })
                    && !path.file_name().is_some_and(is_version_control)
            })
            .map(|(path, _)| path.as_path())
    }

    /// List the entries of `directory` itself, leaving the directories among
    /// them in `pending`, and say whether it has none.
    fn read_directory(
        &mut self,
        package: &Path,
        directory: &Path,
        excluded: &[PathBuf],
        pending: &mut Vec<PathBuf>,
    ) -> std::io::Result<bool> {
        let mut empty = true;
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            empty = false;
            let path = entry.path();
            // Another process can remove an entry while it is being listed.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_dir() {
                let skipped = is_version_control(&entry.file_name())
                    || excluded.contains(&path)
                    || path.join("Cargo.toml").is_file()
                    || path.join("CACHEDIR.TAG").is_file();
                if !skipped {
                    pending.push(path);
                }
            } else {
                // Special files too: one the script made cannot be keyed.
                let relative = path.strip_prefix(package).unwrap_or(&path);
                self.0.insert(relative.to_path_buf(), Stamp::of(&metadata));
            }
        }
        Ok(empty)
    }

    /// What a run that started at `before` and ended at `self` changed: files it
    /// created, wrote again or removed, and empty directories it created or
    /// removed. Paths are relative to the package and use `/`. Fails when the
    /// run may have changed a directory that cannot be listed.
    pub(crate) fn written_since(&self, before: &Self) -> Result<BTreeSet<String>> {
        // What happened in a directory that could not be listed, before the run
        // or after it, is unknown. One the script cannot reach into, such as
        // another user's, is no reason to stop caching it.
        for (listing, other) in [(self, before), (before, self)] {
            if let Some((path, _)) = listing.0.iter().find(|(path, stamp)| match stamp {
                Stamp::Unreadable { reachable, .. } => {
                    *reachable || other.0.get(*path) != Some(*stamp)
                }
                _ => false,
            }) {
                bail!(
                    "a directory in the package cannot be listed: {}",
                    path.display()
                );
            }
        }
        // A directory with entries is named by them.
        let named = |stamp: &Stamp| !matches!(stamp, Stamp::Directory { empty: false, .. });
        let written = self.0.iter().filter(|(path, stamp)| match stamp {
            Stamp::Directory { empty, .. } => *empty && before.0.get(*path) != Some(*stamp),
            Stamp::Unreadable { .. } => false,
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

/// The names a run changed together with the ones `known` from earlier runs.
///
/// A generator that puts a hash in each name adds names with every change, so
/// known names of files that are gone from `package` are dropped once there
/// are too many. What this run changed is always kept, even over the limit.
pub(crate) fn with_known(
    written: BTreeSet<String>,
    known: &[String],
    package: &Path,
) -> BTreeSet<String> {
    let bytes = |names: &BTreeSet<String>| names.iter().map(String::len).sum::<usize>();
    let mut names = written.clone();
    names.extend(known.iter().cloned());
    if bytes(&names) > NAMES_LIMIT {
        names.retain(|name| {
            // Another error does not say that the file is gone.
            written.contains(name)
                || !std::fs::symlink_metadata(package.join(name)).is_err_and(|error| {
                    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                })
        });
    }
    names
}

/// What a path the script wrote holds now, as the run's key names it.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum State {
    Missing,
    /// The script left it empty, so leftovers in it are a difference.
    Directory {
        empty: bool,
    },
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
    /// Read `name`, a path relative to `package`. `None` when it cannot be
    /// keyed: it leaves the package, by a symlink here in place of a directory
    /// say, it is something other than a file, such as a FIFO, or it is a
    /// symlink whose target is not UTF-8 or holds a placeholder.
    pub(crate) fn read(
        package: &Path,
        name: &str,
        mappings: &[PathMapping],
    ) -> Result<Option<Self>> {
        let name = Path::new(name);
        if !name
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Ok(None);
        }
        for parent in name.ancestors().skip(1) {
            if !parent.as_os_str().is_empty()
                && std::fs::symlink_metadata(package.join(parent))
                    .is_ok_and(|metadata| metadata.is_symlink())
            {
                return Ok(None);
            }
        }
        let path = &package.join(name);
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(Some(Self::Missing));
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Some(if metadata.is_dir() {
            Self::Directory {
                empty: std::fs::read_dir(path)?.next().transpose()?.is_none(),
            }
        } else if metadata.is_symlink() {
            let target = std::fs::read_link(path)?;
            // Two targets could read the same once made valid UTF-8.
            let Some(target) = target.to_str() else {
                return Ok(None);
            };
            // It would read the same as a path under the root it names.
            if target.contains("${") {
                return Ok(None);
            }
            // A relative target names no root, whatever text it holds.
            let target = if Path::new(target).is_absolute() {
                normalize_output_text_with_aliases(target.as_bytes(), mappings)
            } else {
                target.as_bytes().to_vec()
            };
            Self::Symlink {
                target: String::from_utf8_lossy(&target).into_owned(),
            }
        } else if metadata.is_file() {
            Self::File {
                digest: CacheDigest::blake3_file(path)?,
                executable: is_executable(&metadata),
            }
        } else {
            return Ok(None);
        }))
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
        let read = || State::read(package.path(), "helper", &[]).unwrap();
        let plain = read();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(read(), plain);
        assert_eq!(
            Listing::read(package.path(), &[])
                .written_since(&before)
                .unwrap(),
            BTreeSet::from(["helper".to_string()])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_leaves_the_package_or_is_no_file_has_no_state() {
        let package = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        write(elsewhere.path(), "a", "");
        std::os::unix::fs::symlink(elsewhere.path(), package.path().join("dist")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(package.path().join("fifo"))
            .status()
            .unwrap();
        assert!(fifo.success());
        use std::os::unix::ffi::OsStrExt as _;
        let target = std::ffi::OsStr::from_bytes(b"x\xff");
        let mut names = vec!["dist/a", "../a", "/a", "fifo"];
        // Some file systems take only UTF-8.
        if std::os::unix::fs::symlink(target, package.path().join("link")).is_ok() {
            names.push("link");
        }
        std::os::unix::fs::symlink("${workspace}/a", package.path().join("placeholder")).unwrap();
        names.push("placeholder");
        for name in names {
            assert_eq!(
                State::read(package.path(), name, &[]).unwrap(),
                None,
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rewrite_that_puts_the_modification_time_back_is_named() {
        let package = tempfile::tempdir().unwrap();
        write(package.path(), "a", "one");
        let path = package.path().join("a");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = Listing::read(package.path(), &[]);
        // Longer than a tick of the clock file times come from.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&path, "two").unwrap();
        crate::materialize::set_modified(&path, modified).unwrap();
        let written = Listing::read(package.path(), &[])
            .written_since(&before)
            .unwrap();
        assert_eq!(written, BTreeSet::from(["a".to_string()]));
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_must_be_out_of_reach() {
        use std::os::unix::fs::PermissionsExt as _;
        let package = tempfile::tempdir().unwrap();
        write(package.path(), "dist/a", "one");
        let dist = package.path().join("dist");
        let set_mode = |mode| {
            std::fs::set_permissions(&dist, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o300);
        // Root can list any directory.
        if std::fs::read_dir(&dist).is_err() {
            let before = Listing::read(package.path(), &[]);
            // A rewrite in place does not move the directory's own times.
            std::fs::write(dist.join("a"), "two").unwrap();
            assert!(
                Listing::read(package.path(), &[])
                    .written_since(&before)
                    .is_err()
            );
            // Names can be listed here, but nothing about them.
            set_mode(0o600);
            assert!(
                Listing::read(package.path(), &[])
                    .written_since(&before)
                    .is_err()
            );
            // Unlisted before the run, and listed after it.
            set_mode(0o700);
            std::fs::remove_file(dist.join("a")).unwrap();
            assert!(
                Listing::read(package.path(), &[])
                    .written_since(&before)
                    .is_err()
            );
            write(package.path(), "dist/a", "one");
            set_mode(0o000);
            let before = Listing::read(package.path(), &[]);
            let after = Listing::read(package.path(), &[]);
            assert!(after.written_since(&before).unwrap().is_empty());
            assert!(after.written_since(&Listing::default()).is_err());
            // Longer than a tick of the clock file times come from.
            std::thread::sleep(std::time::Duration::from_millis(50));
            set_mode(0o300);
            std::fs::write(dist.join("a"), "three").unwrap();
            set_mode(0o000);
            assert!(
                Listing::read(package.path(), &[])
                    .written_since(&after)
                    .is_err()
            );
        }
        set_mode(0o700);
    }

    #[test]
    fn an_empty_directory_in_place_of_a_file_is_named() {
        let package = tempfile::tempdir().unwrap();
        write(package.path(), "dist", "");
        std::fs::create_dir(package.path().join("unchanged")).unwrap();
        let before = Listing::read(package.path(), &[]);
        std::fs::remove_file(package.path().join("dist")).unwrap();
        std::fs::create_dir(package.path().join("dist")).unwrap();
        let written = Listing::read(package.path(), &[])
            .written_since(&before)
            .unwrap();
        assert_eq!(written, BTreeSet::from(["dist".to_string()]));
    }

    #[test]
    fn too_many_names_drop_only_absent_files_of_earlier_runs() {
        let package = tempfile::tempdir().unwrap();
        write(package.path(), "present", "");
        let written = BTreeSet::from(["removed".to_string()]);
        let few = ["present", "absent"].map(String::from);
        let names = |known: &[String]| with_known(written.clone(), known, package.path());
        assert_eq!(
            names(&few),
            BTreeSet::from(["absent", "present", "removed"].map(String::from))
        );
        let mut many = few.to_vec();
        many.extend((0..NAMES_LIMIT / 100).map(|index| format!("{index:0>101}")));
        assert_eq!(
            names(&many),
            BTreeSet::from(["present", "removed"].map(String::from))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_special_file_the_script_made_is_named() {
        let package = tempfile::tempdir().unwrap();
        let before = Listing::read(package.path(), &[]);
        let _socket =
            std::os::unix::net::UnixListener::bind(package.path().join("socket")).unwrap();
        let written = Listing::read(package.path(), &[])
            .written_since(&before)
            .unwrap();
        assert_eq!(written, BTreeSet::from(["socket".to_string()]));
        assert_eq!(State::read(package.path(), "socket", &[]).unwrap(), None);
    }

    #[test]
    fn a_directory_the_script_left_empty_differs_from_one_with_leftovers() {
        let package = tempfile::tempdir().unwrap();
        std::fs::create_dir(package.path().join("dist")).unwrap();
        let read = || State::read(package.path(), "dist", &[]).unwrap();
        let empty = read();
        write(package.path(), "dist/leftover", "");
        assert_ne!(read(), empty);
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_directory_made_again_is_named() {
        let package = tempfile::tempdir().unwrap();
        let dist = package.path().join("dist");
        std::fs::create_dir(&dist).unwrap();
        let before = Listing::read(package.path(), &[]);
        // Longer than a tick of the clock file times come from.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::remove_dir(&dist).unwrap();
        std::fs::create_dir(&dist).unwrap();
        let written = Listing::read(package.path(), &[])
            .written_since(&before)
            .unwrap();
        assert_eq!(written, BTreeSet::from(["dist".to_string()]));
    }

    #[cfg(unix)]
    #[test]
    fn only_an_absolute_symlink_target_names_a_root() {
        let package = tempfile::tempdir().unwrap();
        let mappings = [PathMapping::new("/checkout", "workspace")];
        let target = |target: &str| {
            let link = package.path().join("link");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(target, link).unwrap();
            State::read(package.path(), "link", &mappings).unwrap()
        };
        let symlink = |target: &str| {
            Some(State::Symlink {
                target: target.into(),
            })
        };
        assert_eq!(target("/checkout/a"), symlink("${workspace}/a"));
        assert_eq!(target("x/checkout/a"), symlink("x/checkout/a"));
    }

    #[test]
    fn a_state_follows_content() {
        let package = tempfile::tempdir().unwrap();
        let path = package.path().join("a");
        let read = || State::read(package.path(), "a", &[]).unwrap();
        assert_eq!(read(), Some(State::Missing));
        std::fs::write(&path, "one").unwrap();
        let one = read();
        std::fs::write(&path, "two").unwrap();
        assert_ne!(read(), one);
        std::fs::write(&path, "one").unwrap();
        assert_eq!(read(), one);
        assert_eq!(
            State::read(package.path(), "a/below", &[]).unwrap(),
            Some(State::Missing)
        );
    }
}
