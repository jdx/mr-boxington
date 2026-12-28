//! Trees detached from their live names before slow deletion.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) struct RetiredTree(PathBuf);

impl RetiredTree {
    /// Call while holding the lock that owns the live name. Rename only
    /// after the final probe; finish bookkeeping before releasing that lock.
    pub(crate) fn retire(live: &Path) -> io::Result<Option<Self>> {
        let Some(name) = live.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tree has no name",
            ));
        };
        let mut retired = name.to_os_string();
        retired.push(format!(
            ".retired-{}-{}",
            std::process::id(),
            crate::util::random_string(24)
        ));
        // macOS requires a writable directory for rename. Do not change
        // file modes: incremental files can share inodes with other trees.
        #[cfg(unix)]
        if let Ok(metadata) = std::fs::symlink_metadata(live)
            && metadata.is_dir()
        {
            let (directory, permissions) = open_to_owner(live)?;
            if let Err(error) = std::fs::rename(live, live.with_file_name(&retired)) {
                let _ = directory.set_permissions(permissions);
                return if error.kind() == io::ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            return Ok(Some(Self(live.with_file_name(retired))));
        }
        match std::fs::rename(live, live.with_file_name(&retired)) {
            Ok(()) => Ok(Some(Self(live.with_file_name(retired)))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn bytes(&self) -> u64 {
        crate::incremental::tree_bytes(self.path())
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        remove_tree(self.path())
    }
}

pub(crate) fn is_retired_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.rsplit_once(".retired-").is_some_and(|(live, suffix)| {
            !live.is_empty()
                && suffix.split_once('-').is_some_and(|(pid, random)| {
                    !pid.is_empty()
                        && pid.bytes().all(|byte| byte.is_ascii_digit())
                        && !random.is_empty()
                        && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
        })
    })
}

#[derive(Default)]
pub(crate) struct SweepOutcome {
    pub(crate) removed: usize,
    pub(crate) bytes: u64,
}

/// Retired names have no live users. Callers must serialize sweeps with the
/// collector lock: concurrent sweeps could credit the same tree twice.
pub(crate) fn sweep(parent: &Path) -> SweepOutcome {
    sweep_with(parent, RetiredTree::remove)
}

/// The removal callback allows tests to inject a failed deletion.
pub(crate) fn sweep_with(
    parent: &Path,
    mut remove: impl FnMut(RetiredTree) -> io::Result<()>,
) -> SweepOutcome {
    let mut outcome = SweepOutcome::default();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return outcome;
    };
    for entry in entries.flatten() {
        if !is_retired_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let tree = RetiredTree(path.clone());
        let bytes = tree.bytes();
        if remove(tree).is_ok() {
            outcome.removed += 1;
            outcome.bytes = outcome.bytes.saturating_add(bytes);
        } else {
            let remaining = crate::incremental::tree_bytes(&path);
            outcome.bytes = outcome
                .bytes
                .saturating_add(bytes.saturating_sub(remaining));
        }
    }
    outcome
}

/// Let this user empty a directory, and nobody else see more of it: its files
/// may be readable by everyone and private only because the directory is.
/// Returns the directory and the permissions that it had.
///
/// Another user of a shared cache may be able to replace the directory. One
/// handle to look and to change means that whatever is at this path can only
/// gain its owner's access.
#[cfg(unix)]
fn open_to_owner(path: &Path) -> io::Result<(std::fs::File, std::fs::Permissions)> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let permissions = directory.metadata()?.permissions();
    let mode = permissions.mode();
    if mode & 0o700 != 0o700 {
        directory.set_permissions(std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    Ok((directory, permissions))
}

/// Unlinking needs writable directories on Unix. Windows also requires
/// clearing the read-only attribute on files before removing them.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    let result = (|| {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            #[cfg(not(unix))]
            if metadata.is_file() {
                let mut permissions = metadata.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                std::fs::set_permissions(path, permissions)?;
            }
            return std::fs::remove_file(path);
        }
        let mut pending = vec![path.to_path_buf()];
        while let Some(directory) = pending.pop() {
            #[cfg(unix)]
            open_to_owner(&directory)?;
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(entry.path());
                } else {
                    #[cfg(not(unix))]
                    if kind.is_file() {
                        let mut permissions = entry.metadata()?.permissions();
                        #[allow(clippy::permissions_set_readonly_false)]
                        permissions.set_readonly(false);
                        std::fs::set_permissions(entry.path(), permissions)?;
                    }
                }
            }
        }
        std::fs::remove_dir_all(path)
    })();
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn removal_does_not_follow_file_symlinks() {
        use std::os::windows::fs::symlink_file;

        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        let tree = directory.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        // Windows requires Developer Mode or symlink privileges.
        if let Err(error) = symlink_file(&outside, tree.join("link")) {
            assert_eq!(error.raw_os_error(), Some(1314), "{error}");
            return;
        }
        symlink_file(directory.path().join("missing"), tree.join("broken")).unwrap();
        let mut permissions = std::fs::metadata(&outside).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&outside, permissions).unwrap();

        let result = remove_tree(&tree);
        let still_readonly = std::fs::metadata(&outside)
            .unwrap()
            .permissions()
            .readonly();
        // Restore the attribute so TempDir can clean up even if an assertion fails.
        let mut permissions = std::fs::metadata(&outside).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&outside, permissions).unwrap();
        result.unwrap();
        assert!(!tree.exists());
        assert!(still_readonly);
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn removal_opens_a_directory_to_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        for (before, after) in [(0o500, 0o700), (0o555, 0o755), (0o550, 0o750)] {
            let path = directory.path().join(format!("{before:o}"));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(before)).unwrap();
            open_to_owner(&path).unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, after, "{before:o} became {mode:o}");
        }

        // Nor does it open what a symlink put in the directory's place names.
        let outside = directory.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(open_to_owner(&link).is_err());
        let mode = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o500);
    }

    #[test]
    fn a_recreated_live_tree_can_retire_before_its_previous_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let live = directory.path().join("tree");
        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("state"), b"first").unwrap();
        let first = RetiredTree::retire(&live).unwrap().unwrap();

        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("state"), b"second").unwrap();
        let second = RetiredTree::retire(&live).unwrap().unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(std::fs::read(first.path().join("state")).unwrap(), b"first");
        assert_eq!(
            std::fs::read(second.path().join("state")).unwrap(),
            b"second"
        );

        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("state"), b"current").unwrap();
        first.remove().unwrap();
        assert_eq!(
            std::fs::read(second.path().join("state")).unwrap(),
            b"second"
        );
        second.remove().unwrap();
        assert_eq!(std::fs::read(live.join("state")).unwrap(), b"current");
    }
}
