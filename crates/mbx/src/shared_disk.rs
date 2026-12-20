//! Other accounts' mbx caches on the same disk.
//!
//! Each account's cache is collected only by that account's own mbx: its
//! builds start the sweeps, and nobody else may delete its files. An account
//! that stops building stops collecting, whatever the disk it shares with the
//! others has left. The others' collections can then free nothing more and
//! warn that the disk is still short, and until now could not say why.
//!
//! So every real collection records here, in a directory all accounts on the
//! machine share, which cache it collected, how large it was left and when.
//! A collection that cannot free enough, and `mbx doctor`, read the others'
//! records and name the caches on their disk, and the account to run
//! `mbx gc` as. Only that account, or root, can collect them.
//!
//! The directory is world-writable and sticky, like `/var/tmp` itself, so
//! anyone may add a record and nobody may remove another's. A record counts
//! only when its file belongs to the account it names, and everything in it is
//! another account's data: it is only ever reported, never acted on.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the records are: one machine-wide directory, outside every account's
/// own, that survives a reboot.
#[cfg(all(unix, not(test)))]
const ROOT: &str = "/var/tmp/mbx-caches";

/// A record larger than this is not one mbx wrote.
#[cfg(unix)]
const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// The shared directory, or `None` where there is none to use: unit tests,
/// which must not write outside their scratch directories, and platforms
/// without one.
pub(crate) fn root() -> Option<PathBuf> {
    #[cfg(all(unix, not(test)))]
    {
        Some(PathBuf::from(ROOT))
    }
    #[cfg(any(not(unix), test))]
    {
        None
    }
}

/// Space one cache takes in one directory tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Holding {
    pub path: PathBuf,
    /// The device the path is on, as the filesystem reports it.
    pub device: u64,
    pub bytes: u64,
}

impl Holding {
    /// `bytes` in `path`, if the path can be examined.
    pub(crate) fn at(path: &Path, bytes: u64) -> Option<Self> {
        // Absolute, so the same relative path from two directories is two
        // caches, and others can find it.
        let path = std::path::absolute(path).ok()?;
        Some(Self {
            device: device(&path)?,
            path,
            bytes,
        })
    }
}

/// Written and read only where the registry exists.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Record {
    version: u8,
    uid: u32,
    collected_unix_secs: u64,
    holdings: Vec<Holding>,
}

/// Another account's cache on a disk, as it last recorded itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Neighbor {
    pub owner: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub collected: SystemTime,
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    std::fs::metadata(existing)
        .ok()
        .map(|metadata| metadata.dev())
}

#[cfg(not(unix))]
fn device(_path: &Path) -> Option<u64> {
    None
}

/// Record that this account's cache occupies `holdings`, as a collection left
/// it. Best effort: a machine where the directory cannot be used only loses
/// the names in other accounts' warnings.
pub(crate) fn record(root: &Path, holdings: &[Holding]) {
    #[cfg(unix)]
    if let Err(error) = unix::record(root, holdings) {
        log::debug!("this cache was not recorded in {}: {error}", root.display());
    }
    #[cfg(not(unix))]
    let _ = (root, holdings);
}

/// Other accounts' caches recorded on the disk holding `path`, largest first.
/// A cache of this account's own is never one: its collection just ran.
pub(crate) fn neighbors(root: &Path, path: &Path) -> Vec<Neighbor> {
    #[cfg(unix)]
    {
        unix::neighbors(root, path)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, path);
        Vec::new()
    }
}

/// One sentence naming the caches, for a warning or a check.
pub(crate) fn describe(neighbors: &[Neighbor], now: SystemTime) -> Option<String> {
    if neighbors.is_empty() {
        return None;
    }
    let caches: Vec<String> = neighbors
        .iter()
        .map(|neighbor| {
            format!(
                "{}'s at {} ({} when it last collected, {})",
                neighbor.owner,
                printable(&neighbor.path.display().to_string()),
                bytesize::ByteSize::b(neighbor.bytes).display().iec(),
                ago(now, neighbor.collected),
            )
        })
        .collect();
    let mut owners: Vec<&str> = Vec::new();
    for neighbor in neighbors {
        if !owners.contains(&neighbor.owner.as_str()) {
            owners.push(&neighbor.owner);
        }
    }
    Some(format!(
        "other accounts' mbx {} on this disk: {}; only their own account or root can collect them, with `mbx gc` run as {}",
        if neighbors.len() == 1 {
            "cache"
        } else {
            "caches"
        },
        caches.join(", "),
        owners.join(" or "),
    ))
}

fn ago(now: SystemTime, then: SystemTime) -> String {
    let elapsed = now.duration_since(then).unwrap_or_default();
    let days = elapsed.as_secs() / (24 * 60 * 60);
    match days {
        0 if elapsed < Duration::from_secs(60 * 60) => "within the hour".to_owned(),
        0 => format!("{} hours ago", elapsed.as_secs() / (60 * 60)),
        1 => "a day ago".to_owned(),
        days => format!("{days} days ago"),
    }
}

/// Another account wrote it: no control characters reach a terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

#[cfg_attr(not(unix), allow(dead_code))]
fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(unix)]
mod unix {
    use super::{Holding, MAX_RECORD_BYTES, Neighbor, Record};
    use std::ffi::CString;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// Open the shared directory without following a link to it, and only if
    /// it is shared the way it must be: anyone may add, nobody may remove
    /// another's.
    fn open_root(root: &Path, create: bool) -> std::io::Result<std::fs::File> {
        if create {
            match std::fs::DirBuilder::new().mode(0o1777).create(root) {
                // Past the umask, which would keep other accounts out.
                Ok(()) => std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o1777))?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)?;
        let mode = directory.metadata()?.permissions().mode();
        if mode & 0o1002 != 0o1002 {
            return Err(std::io::Error::other(
                "the directory is not sticky and writable by every account",
            ));
        }
        Ok(directory)
    }

    fn name(text: &str) -> std::io::Result<CString> {
        CString::new(text).map_err(std::io::Error::other)
    }

    /// A file in `directory`, opened without following a link.
    fn open_at(
        directory: &std::fs::File,
        name: &CString,
        flags: libc::c_int,
        mode: libc::c_uint,
    ) -> std::io::Result<std::fs::File> {
        // SAFETY: `directory` is an open descriptor and `name` a valid C
        // string, both for the length of the call.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `openat` just returned this descriptor, and nothing else
        // owns it.
        Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn unlink_at(directory: &std::fs::File, name: &CString) {
        // SAFETY: as for `open_at`.
        unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
    }

    /// This cache's record: one per account and cache directory.
    fn record_name(uid: u32, holdings: &[Holding]) -> String {
        let key = holdings
            .first()
            .map(|holding| holding.path.as_os_str().as_bytes().to_vec())
            .unwrap_or_default();
        let hash = blake3::hash(&key).to_hex();
        format!("{uid}-{}.json", &hash[..16])
    }

    pub(super) fn record(root: &Path, holdings: &[Holding]) -> std::io::Result<()> {
        if holdings.is_empty() {
            return Ok(());
        }
        // SAFETY: `getuid` takes nothing and cannot fail.
        let uid = unsafe { libc::getuid() };
        let directory = open_root(root, true)?;
        let record = Record {
            version: 1,
            uid,
            collected_unix_secs: super::unix_secs(SystemTime::now()),
            holdings: holdings.to_vec(),
        };
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        let final_name = name(&record_name(uid, holdings))?;
        let temporary = name(&format!(
            ".{}.{}.tmp",
            record_name(uid, holdings),
            std::process::id()
        ))?;
        let written = (|| {
            let mut file = open_at(
                &directory,
                &temporary,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                0o644,
            )?;
            file.write_all(&bytes)?;
            // Readable by every account, whatever the umask.
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
            // SAFETY: as for `open_at`.
            let renamed = unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    temporary.as_ptr(),
                    directory.as_raw_fd(),
                    final_name.as_ptr(),
                )
            };
            if renamed != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })();
        if written.is_err() {
            unlink_at(&directory, &temporary);
        }
        forget_gone_caches(root, &directory, uid);
        written
    }

    /// Remove this account's records of caches that no longer exist, such as
    /// a test's. Only this account can see whether its own paths do.
    fn forget_gone_caches(root: &Path, directory: &std::fs::File, uid: u32) {
        for (file_name, record) in records(root, directory) {
            if record.uid == uid
                && record
                    .holdings
                    .first()
                    .is_some_and(|holding| !holding.path.exists())
                && let Ok(file_name) = name(&file_name)
            {
                unlink_at(directory, &file_name);
            }
        }
    }

    /// Every record whose file belongs to the account it names.
    fn records(root: &Path, directory: &std::fs::File) -> Vec<(String, Record)> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if file_name.starts_with('.') || !file_name.ends_with(".json") {
                continue;
            }
            let Ok(c_name) = name(&file_name) else {
                continue;
            };
            let Ok(mut file) = open_at(directory, &c_name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            else {
                continue;
            };
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES {
                continue;
            }
            let mut bytes = Vec::new();
            if Read::by_ref(&mut file)
                .take(MAX_RECORD_BYTES)
                .read_to_end(&mut bytes)
                .is_err()
            {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
                continue;
            };
            // An account can write a record naming another; it cannot make
            // the file that holds it belong to that account.
            if record.version == 1 && record.uid == metadata.uid() {
                found.push((file_name, record));
            }
        }
        found
    }

    pub(super) fn neighbors(root: &Path, path: &Path) -> Vec<Neighbor> {
        // SAFETY: as in `record`.
        neighbors_of(root, path, unsafe { libc::getuid() })
    }

    /// [`neighbors`] for the account `uid`.
    pub(super) fn neighbors_of(root: &Path, path: &Path, uid: u32) -> Vec<Neighbor> {
        let Some(device) = super::device(path) else {
            return Vec::new();
        };
        let Ok(directory) = open_root(root, false) else {
            return Vec::new();
        };
        let mut found: Vec<Neighbor> = records(root, &directory)
            .into_iter()
            .filter(|(_, record)| record.uid != uid)
            .filter_map(|(_, record)| {
                // A time past what this machine can represent is no record.
                let collected =
                    UNIX_EPOCH.checked_add(Duration::from_secs(record.collected_unix_secs))?;
                Some((record, collected))
            })
            .flat_map(|(record, collected)| {
                let owner = owner(record.uid);
                record
                    .holdings
                    .into_iter()
                    .filter(move |holding| holding.device == device && holding.bytes > 0)
                    .map(move |holding| Neighbor {
                        owner: owner.clone(),
                        path: holding.path,
                        bytes: holding.bytes,
                        collected,
                    })
            })
            .collect();
        found.sort_by_key(|neighbor| std::cmp::Reverse(neighbor.bytes));
        found
    }

    /// The account's name, or its number where it has none.
    pub(super) fn owner(uid: u32) -> String {
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buffer = vec![0 as libc::c_char; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is to storage that lives for the call, and
        // `buffer`'s length is what is passed.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        if status != 0 || result.is_null() || entry.pw_name.is_null() {
            return format!("uid {uid}");
        }
        // SAFETY: `getpwuid_r` succeeded, so `pw_name` points to a C string
        // inside `buffer`.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
        super::printable(&name.to_string_lossy())
    }
}

#[cfg(test)]
#[path = "shared_disk_tests.rs"]
mod tests;
