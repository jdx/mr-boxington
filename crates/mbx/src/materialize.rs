//! Cache machinery shared by every compiler adapter.
//!
//! Restoring an action result is the same problem whatever produced it: verify
//! blobs against their digests, stage them beside their destination, and rename
//! them into place or roll the whole set back. Only deciding *which* files an
//! action should produce is adapter-specific, so that part stays with each
//! adapter and everything here is driven by a plain file list.

use crate::session::{self, STAGING_ENV};
use jdx_err::{Result, WrapErr as _, bail};
use mbx_cache_core::{
    ActionDiagnostic, AgentRequest, AgentResponse, CacheDigest, CacheFileNode, RestoreStats,
    canonical_json,
};
use mbx_cache_rustc::PathMapping;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

/// A compilation reconstructed from the cache.
pub(crate) struct CachedCompilation {
    pub(crate) action: CacheDigest,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) outputs: Vec<CachedOutput>,
    pub(crate) restore: RestoreStats,
}

/// One restored file and the properties it must have on disk.
pub(crate) struct CachedOutput {
    pub(crate) path: PathBuf,
    pub(crate) digest: CacheDigest,
    pub(crate) executable: bool,
    pub(crate) mode: u32,
}

/// Restored files waiting to be renamed into place.
pub(crate) struct StagedOutputs {
    /// Kept alive so the staging directory outlives the files inside it.
    pub(crate) directory: tempfile::TempDir,
    pub(crate) files: Vec<(tempfile::TempPath, PathBuf)>,
}

/// How a cached output reached its staging path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Materialization {
    Reflink,
    Hardlink,
    Copy,
}

/// Digests asked about in one agent request. A digest serializes to about a
/// hundred bytes, so this stays far below the agent's request size limit
/// however many files an output tree holds.
const MAX_BLOB_LOOKUP_BATCH: usize = 4096;

/// A cached result names a blob that neither the local store nor the remote
/// holds. What needed it is a miss like any other, so it is not warned about.
#[derive(Debug)]
pub(crate) struct MissingBlob(pub(crate) String);

impl std::fmt::Display for MissingBlob {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "cached action is missing blob {}", self.0)
    }
}

impl std::error::Error for MissingBlob {}

/// Look up every blob, failing if the action is missing any of them.
pub(crate) fn find_blobs(digests: &[CacheDigest]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::with_capacity(digests.len());
    for batch in digests.chunks(MAX_BLOB_LOOKUP_BATCH) {
        paths.extend(find_blob_batch(batch)?);
    }
    Ok(paths)
}

fn find_blob_batch(digests: &[CacheDigest]) -> Result<Vec<PathBuf>> {
    let responses = session::request_agent(&[AgentRequest::FindBlobs {
        digests: digests.to_vec(),
    }])?;
    let Some(response) = responses.into_iter().next() else {
        bail!("cache agent did not return a blob lookup response");
    };
    match response {
        AgentResponse::Blobs { paths } if paths.len() == digests.len() => paths
            .into_iter()
            .zip(digests)
            .map(|(path, digest)| match path {
                Some(path) => Ok(path),
                None => Err(MissingBlob(digest.hash.clone()).into()),
            })
            .collect(),
        AgentResponse::Blobs { .. } => {
            bail!("cache agent returned an incomplete blob lookup response")
        }
        AgentResponse::Blob { path: Some(path) } if digests.len() == 1 => Ok(vec![path]),
        AgentResponse::Blob { path: None } if digests.len() == 1 => {
            Err(MissingBlob(digests[0].hash.clone()).into())
        }
        AgentResponse::Error { message } => bail!(message),
        _ => bail!("cache agent returned an unexpected blob lookup response"),
    }
}

/// Read a JSON record, requiring the exact canonical bytes its digest names.
pub(crate) fn read_canonical_blob<T>(
    path: &Path,
    digest: &CacheDigest,
    description: &str,
) -> Result<T>
where
    T: DeserializeOwned + Serialize,
{
    let bytes = read_verified_blob(path, digest, description)?;
    let value = serde_json::from_slice(&bytes)
        .wrap_err_with(|| format!("cached {description} is not valid JSON"))?;
    if canonical_json(&value)? != bytes {
        bail!("cached {description} is not canonical JSON");
    }
    Ok(value)
}

/// Read a blob and confirm it hashes to the digest that named it.
pub(crate) fn read_verified_blob(
    path: &Path,
    digest: &CacheDigest,
    description: &str,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.read_to_end(&mut bytes)?;
    if !digest.matches_bytes(&bytes)? {
        bail!("cached {description} failed digest verification");
    }
    Ok(bytes)
}

/// Clone a verified cache object into a staging directory beside its
/// destination.
///
/// `may_link` false keeps the output from sharing the store's object by hard
/// link even where `restore_hardlink` would, for a file someone may rewrite
/// in place: it is cloned or copied, and writable.
pub(crate) fn stage_verified_cached_output(
    directory: &Path,
    index: usize,
    source: &Path,
    node: &CacheFileNode,
    may_link: bool,
) -> Result<(tempfile::TempPath, Materialization)> {
    stage_verified_cached_output_linking(
        directory,
        index,
        source,
        node,
        may_link,
        |source, destination| reflink_copy::reflink(source, destination),
    )
}

/// [`stage_verified_cached_output`] with the clone spelled out, so a test can
/// exercise what happens on a filesystem that has no clone support without
/// needing one.
#[cfg(test)]
pub(crate) fn stage_verified_cached_output_with(
    directory: &Path,
    index: usize,
    source: &Path,
    node: &CacheFileNode,
    clone: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(tempfile::TempPath, Materialization)> {
    stage_verified_cached_output_linking(directory, index, source, node, true, clone)
}

fn stage_verified_cached_output_linking(
    directory: &Path,
    index: usize,
    source: &Path,
    node: &CacheFileNode,
    may_link: bool,
    clone: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(tempfile::TempPath, Materialization)> {
    let temporary = directory.join(format!("output-{index}"));
    let materialization = materialize_cached_output(source, &temporary, node, may_link, clone)
        .wrap_err_with(|| format!("failed to materialize cached output {}", node.name))?;
    let temporary = tempfile::TempPath::try_from_path(temporary)?;
    // A hard link *is* the store's object, so its mode is the object's mode
    // and cannot be adjusted for this one destination. It is deliberately left
    // read-only: a compiler that would write over a restored output finds it
    // unwritable and says so, instead of rewriting the bytes every other
    // checkout linked to. `clear_linked_outputs` unlinks it before mbx runs a
    // real compiler, which is how a rebuild through mbx still writes here.
    if materialization != Materialization::Hardlink {
        make_owner_writable(&temporary)?;
    }
    // Deliberately not fsynced. These are build artifacts in a target
    // directory, and cargo does not sync its own outputs either, so syncing
    // here buys no durability the build relies on -- it only costs one fsync
    // per restored file, which on a large workspace is most of the restore.
    // `source` is a session-verified CAS path returned by `FindBlobs`. Hashing
    // the result again would read every output a second time and, for a
    // reflink, eagerly fault the shared data blocks that cloning was intended
    // to leave deferred. A reflink is a CoW snapshot and the copy fallback
    // reports the number of bytes it wrote, so checking the staged length is
    // sufficient after the agent's content verification.
    if std::fs::metadata(&temporary)?.len() != node.digest.size {
        bail!(
            "materialized cached output has the wrong size: {}",
            node.name
        );
    }
    // A cache hit stands in for work Cargo decided was stale. Reflinks and
    // some copy implementations preserve the CAS blob's older mtime, which
    // can leave this output older than the dependency that triggered the
    // invocation and make Cargo repeat it forever. A real compiler would have
    // produced the file now, so give the restored output the same ordering.
    //
    // A hard link has no timestamp of its own, so this moves the store
    // object's. No other target directory sees that: an object one already
    // holds is not linked again (`hard_link_cached_output`). It does
    // cost this session's remembered identity for that blob, which the agent
    // re-establishes by reading it again if some later action asks for the
    // same bytes. Output blobs are asked for about once per build, so the
    // re-read is rare and a copy of every restored byte is not.
    set_modified_now(&temporary)?;
    // Last, because this is the step that can take away the access the ones
    // above needed. A recorded mode carries no promise of read permission --
    // nothing rejects `0o200` -- and a staged file that cannot be opened is
    // one nothing else here could have finished with.
    if materialization != Materialization::Hardlink {
        apply_file_mode(&temporary, node.mode, node.executable)?;
    }
    Ok((temporary, materialization))
}

/// Put the store's bytes at `destination`: share them where the filesystem
/// can, copy them where it cannot.
///
/// A reflink comes first wherever it works. The restored file is then an
/// independent inode that merely shares data blocks, so it carries its own
/// mode and timestamps and a writer breaks the sharing rather than the store.
///
/// A hard link shares the object itself, which is why it is second, why the
/// object is made read-only before a link to it exists, and why only one target
/// directory at a time gets one. It is not a nicety on
/// a filesystem with no clone support: ext4 is what most Linux CI and most
/// Linux developer machines run, and there the alternative is copying every
/// restored byte -- on a warm build of a mid-size workspace, gigabytes of
/// them.
fn materialize_cached_output(
    source: &Path,
    destination: &Path,
    node: &CacheFileNode,
    may_link: bool,
    clone: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<Materialization> {
    if clone(source, destination).is_ok() {
        return Ok(Materialization::Reflink);
    }
    // A failed clone may still have created the destination, and a hard link
    // will not replace an existing name. The staging path is this process's
    // own, so removing it takes nothing from anybody.
    let _ = std::fs::remove_file(destination);
    if may_link
        && session::restore_hardlink_requested()
        && hard_link_cached_output(source, destination, node)
    {
        return Ok(Materialization::Hardlink);
    }
    let written = std::fs::copy(source, destination)?;
    if written != node.digest.size {
        bail!(
            "materialized cached output has the wrong size: {}",
            node.name
        );
    }
    Ok(Materialization::Copy)
}

/// Link the store's object into place, or report that this output cannot have
/// one. Every failure here is answered by copying, so none of them is an
/// error.
#[cfg(unix)]
fn hard_link_cached_output(source: &Path, destination: &Path, node: &CacheFileNode) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let wanted = linkable_mode(node);
    if !readable_by_owner(wanted) {
        return false;
    }
    // Inspected and relabelled through one open handle, so the object this
    // decides about is the object it changes. Reading a path's mode and then
    // setting the mode of that path are two lookups of a name, and a name can
    // come to mean a different file between them -- the store republishes a
    // blob it found torn by renaming a new one over it. The permissions would
    // then land on bytes nothing here ever checked, which is how a rule about
    // what may be relabelled stops being a rule.
    let Ok(file) = std::fs::File::open(source) else {
        return false;
    };
    // Held for the rest of this function, and the reason the link count and
    // mode are read after it rather than before.
    //
    // "Only ever take permissions away" is not a property a process can
    // establish on its own, because it compares against a mode it read
    // earlier. Two restores of one object can each read the same starting
    // mode, each find its own target narrower than that, and apply them in
    // an order where the second undoes the first: an output already linked
    // and verified as owner-private is handed back the readership the other
    // one wanted. Both followed the rule against the value they had; the
    // value was stale.
    //
    // Reading under the lock makes the comparison mean what it says, since
    // nothing else relabels an object without holding this. The lock is
    // never waited on: two restores wanting the same object at the same
    // instant is rare, and copying is a fine answer for the loser.
    if !take_exclusive_lock(&file) {
        return false;
    }
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    // Every name of this object has the same modification time, and every
    // restore moves it to now. A second name is a file in a target directory,
    // where Cargo would read the new time as a rebuild and recompile whatever
    // depends on it. So the store's name is the only other one a link may
    // have; a later restore copies, and its checkout gets a time of its own.
    if metadata.nlink() > 1 {
        return false;
    }
    let current = metadata.permissions().mode() & 0o7777;
    // A link carries no mode of its own, so the object's mode is the mode of
    // every path linked to it, including ones linked after this one is gone.
    // Matching already is the ordinary case and the one that keeps this cheap.
    //
    // Otherwise the object is relabelled, under one rule: a relabel may only
    // take readership away, and may never touch whether the object runs.
    // Restores of the same digest race each other, so the mode has to be safe
    // under whichever order they land in, and the way to get that is to let it
    // move in one direction only.
    //
    // Readership tightens safely in any order: the worst outcome is an output
    // less readable than its record asked for, and the owner running the build
    // can still read it. Widening it is not safe -- it would publish another
    // checkout's owner-private artifact to every local user who can reach that
    // directory.
    //
    // The executable bit is neither. It is not a degree of access that can be
    // given up harmlessly: taking it from a shared object stops every binary
    // already linked to it from running at all, and a restore of these bytes
    // as a non-executable output has no business deciding that. So it is not
    // relabelled in either direction, and an output whose executability
    // differs from the object's gets a private copy.
    if current & 0o111 != wanted & 0o111 {
        return false;
    }
    if current != wanted {
        if wanted & !current != 0 {
            return false;
        }
        if file
            .set_permissions(std::fs::Permissions::from_mode(wanted))
            .is_err()
        {
            return false;
        }
    }
    if std::fs::hard_link(source, destination).is_err() {
        return false;
    }
    // The link was made by name, so confirm it reached the object just
    // inspected rather than one that replaced it in flight. A link to the
    // wrong object is not wrong in its content -- a blob is its digest -- but
    // its mode was never checked against this output, so it is unlinked and
    // the caller copies instead.
    let linked = std::fs::metadata(destination);
    match linked {
        Ok(linked)
            if linked.ino() == metadata.ino() && linked.permissions().mode() & 0o7777 == wanted =>
        {
            true
        }
        _ => {
            let _ = std::fs::remove_file(destination);
            false
        }
    }
}

#[cfg(windows)]
fn hard_link_cached_output(_source: &Path, _destination: &Path, _node: &CacheFileNode) -> bool {
    // Windows hard links exist, but a read-only file there cannot be deleted
    // until the attribute is cleared, which is exactly the protection the
    // shared object relies on. Copying keeps the store unshared and the
    // target directory ordinary.
    false
}

/// The mode a store object must carry before anything links to it: the
/// readership the compiler gave this output, executable where the output was,
/// and writable by nobody.
///
/// Derived from the recorded mode rather than fixed at `0o444`, because an
/// output a compiler restricted to its owner -- what a `0o077` umask
/// produces -- must not become world-readable by being restored through a
/// link into a directory other local users can traverse.
#[cfg(unix)]
fn linkable_mode(node: &CacheFileNode) -> u32 {
    (node.mode & 0o444) | if node.executable { 0o111 } else { 0 }
}

/// Take the advisory lock that serializes relabelling one store object, or
/// report that another restore holds it.
///
/// Advisory rather than mandatory, which is enough: the only code that changes
/// a published object's mode is the caller of this, so every writer
/// participates. Readers of the bytes do not take it and are not delayed by
/// it.
#[cfg(unix)]
fn take_exclusive_lock(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd as _;
    // SAFETY: `file` owns this descriptor for the whole call, and `flock`
    // only reads it. The lock is released when the descriptor closes.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Whether a mode leaves the object readable by the user who owns the store.
///
/// A recorded mode with no read bits is valid -- nothing rejects `0o200` --
/// and linking under one would set the store's own copy of those bytes to a
/// mode that cannot be opened, which outlives this restore and takes the
/// cache entry with it. Such an output gets a private copy.
#[cfg(unix)]
fn readable_by_owner(mode: u32) -> bool {
    mode & 0o400 != 0
}

/// Whether a restore may move `destination`'s modification time to now without
/// also moving it for a file in another target directory.
///
/// Wherever mbx makes files in two target directories one file, it is
/// read-only, so a writable file is safe to stamp. A read-only one is safe
/// while `object`, the store's, is the only other name it has.
#[cfg(unix)]
pub(crate) fn may_restamp(destination: &Path, object: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(metadata) = std::fs::metadata(destination) else {
        return false;
    };
    owner_can_write(&metadata)
        || metadata.nlink() == 1
        || (metadata.nlink() == 2
            && std::fs::metadata(object).is_ok_and(|object| {
                (object.dev(), object.ino()) == (metadata.dev(), metadata.ino())
            }))
}

/// Windows restores are never hard links.
#[cfg(windows)]
pub(crate) fn may_restamp(_destination: &Path, _object: &Path) -> bool {
    true
}

/// Give a file the modification time a compiler writing it now would.
///
/// Linux's VFS includes the multigrain timestamp floor in `UTIME_NOW`, but
/// ZFS writes use the coarse clock without that floor. Only there, sample an
/// ordinary write so Cargo's later writes do not look older. Other
/// filesystems keep the kernel-selected timestamp.
pub(crate) fn set_modified_now(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let file = std::fs::OpenOptions::new().read(true).open(path)?;
        #[cfg(target_os = "linux")]
        if let Some(device) = zfs_write_clock_device(&file) {
            return set_modified_from_clock(&file, || filesystem_write_time(path, device));
        }
        set_modified_now_unix(&file)
    }
    #[cfg(not(unix))]
    set_modified(path, std::time::SystemTime::now())
}

#[cfg(unix)]
fn set_modified_now_unix(file: &std::fs::File) -> Result<()> {
    use std::os::unix::io::AsRawFd as _;
    let omit = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT,
    };
    let now = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_NOW,
    };
    let times = [omit, now];
    // SAFETY: `file` is an open descriptor and `times` holds the two
    // timespecs futimens reads (access, then modification).
    if unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn zfs_write_clock_device(file: &std::fs::File) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::AsRawFd as _;
    use std::sync::{Mutex, OnceLock};
    static FILESYSTEMS: OnceLock<Mutex<std::collections::HashMap<u64, bool>>> = OnceLock::new();
    let device = file.metadata().ok()?.dev();
    cached_write_clock(FILESYSTEMS.get_or_init(Mutex::default), device, || {
        // SAFETY: the descriptor stays open and fstatfs initializes stats
        // before it is read. No paths are resolved a second time.
        let mut stats = unsafe { std::mem::zeroed::<libc::statfs>() };
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stats) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(stats)
    })
    .then_some(device)
}

#[cfg(target_os = "linux")]
fn cached_write_clock(
    filesystems: &std::sync::Mutex<std::collections::HashMap<u64, bool>>,
    device: u64,
    detect: impl FnOnce() -> std::io::Result<libc::statfs>,
) -> bool {
    let mut filesystems = filesystems
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(&sample) = filesystems.get(&device) {
        return sample;
    }
    // Cache query failures too: use the legacy clock for this process rather
    // than retrying an unavailable statfs for every output.
    let sample = detect().is_ok_and(|stats| stats.f_type == 0x2fc12fc1); // ZFS_SUPER_MAGIC
    filesystems.insert(device, sample);
    sample
}

#[cfg(target_os = "linux")]
fn open_write_clock(directory: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // No named fallback: O_TMPFILE is anonymous from creation, including if
    // this process crashes before writing or closing it. Older filesystems
    // without support fall back to UTIME_NOW instead of leaving probe files.
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_TMPFILE)
        .mode(0o600)
        .open(directory)
}

#[cfg(target_os = "linux")]
fn filesystem_write_time(path: &Path, device: u64) -> std::io::Result<std::time::SystemTime> {
    use std::sync::{Mutex, OnceLock};
    static CLOCKS: OnceLock<Mutex<std::collections::HashMap<u64, std::fs::File>>> = OnceLock::new();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    cached_write_time(
        CLOCKS.get_or_init(Mutex::default),
        parent.unwrap_or_else(|| Path::new(".")),
        device,
    )
}

#[cfg(target_os = "linux")]
fn cached_write_time(
    clocks: &std::sync::Mutex<std::collections::HashMap<u64, std::fs::File>>,
    directory: &Path,
    device: u64,
) -> std::io::Result<std::time::SystemTime> {
    use std::collections::hash_map::Entry;
    use std::os::unix::fs::{FileExt as _, MetadataExt as _};
    let mut clocks = clocks.lock().unwrap_or_else(|error| error.into_inner());
    let clock = match clocks.entry(device) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let clock = open_write_clock(directory)?;
            // A symlink can reach a different filesystem than its parent.
            // Do not cache a probe from that parent under the output's device.
            if clock.metadata()?.dev() != device {
                return Err(std::io::Error::other(
                    "clock sample is on another filesystem",
                ));
            }
            entry.insert(clock)
        }
    };
    // Reuse the anonymous inode, never its timestamp. Serializing the write
    // and stat gives each stamp a fresh sample and bounds the file to one byte.
    clock.write_all_at(b"x", 0)?;
    clock.metadata()?.modified()
}

#[cfg(target_os = "linux")]
fn set_modified_from_clock(
    file: &std::fs::File,
    clock: impl FnOnce() -> std::io::Result<std::time::SystemTime>,
) -> Result<()> {
    if let Ok(modified) = clock()
        && file
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .is_ok()
    {
        return Ok(());
    }
    // The workaround must never turn a cache hit into a failed restore.
    set_modified_now_unix(file)
}

/// Stamp a file with a modification time.
///
/// Opened without write access, because anything downstream of a restore may
/// be looking at a hard link to the store's object, which is read-only on
/// purpose. A Unix owner may set times through a read-only handle. Windows
/// refuses write access to a read-only file but grants the attribute-only
/// access that setting times needs.
pub(crate) fn set_modified(path: &Path, modified: std::time::SystemTime) -> Result<()> {
    let times = std::fs::FileTimes::new().set_modified(modified);
    #[cfg(unix)]
    let file = std::fs::OpenOptions::new().read(true).open(path)?;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .access_mode(windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES)
            .open(path)?
    };
    file.set_times(times)?;
    Ok(())
}

/// Unlink a file even when Windows has `FILE_ATTRIBUTE_READONLY` set on it,
/// without clearing the attribute on the underlying file record.
///
/// On NTFS, `FILE_ATTRIBUTE_READONLY` is shared across hard links, so clearing
/// it before deleting a hard-linked restore would silently make the immutable
/// cache store blob writable. `FileDispositionInfoEx` with
/// `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` removes only this link.
#[cfg(windows)]
fn remove_file_allowing_readonly(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileDispositionInfoEx, SetFileInformationByHandle,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;

    let posix_info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            std::ptr::from_ref(&posix_info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    // Older Windows builds or non-NTFS volumes may reject POSIX semantics
    // while still honoring IGNORE_READONLY_ATTRIBUTE.
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    drop(file);
    // Volumes that do not support `FileDispositionInfoEx` (such as FAT/exFAT
    // or some network shares) can still delete ordinary writable files via
    // `remove_file`, which never clears `FILE_ATTRIBUTE_READONLY`.
    std::fs::remove_file(path).or(Err(error))
}

#[cfg(not(windows))]
fn remove_file_allowing_readonly(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(windows)]
fn is_readonly_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && !owner_can_write(&metadata))
}

#[cfg(windows)]
fn clear_readonly_if_present(path: &Path) {
    if is_readonly_file(path) {
        let _ = remove_file_allowing_readonly(path);
    }
}

/// Unlink outputs a previous restore left that a compiler could not write.
///
/// A hard-linked restore shares the store's object, so it is read-only, and
/// rustc refuses such a path outright: "output file ... is not writeable".
/// That refusal is the point -- it is what stops a rebuild from rewriting the
/// bytes every other checkout linked to -- but the compiler about to run here
/// is going to replace these files anyway. Removing the link first leaves it
/// the ordinary create it expects, and leaves every other link untouched.
///
/// On Windows, deleting a read-only file needs `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE`
/// so the store blob's read-only flag stays intact, and MSVC linkers
/// (`lld-link`, `link.exe`) also write sibling `.dll.lib`, `.dll.exp`, and
/// `.exp` files alongside a `.dll` proc-macro or cdylib.
///
/// Best effort by design: a path that cannot be removed is one the compiler
/// will report on in its own words, and a restore that never linked anything
/// leaves nothing here to find.
pub(crate) fn clear_linked_outputs<'a>(paths: impl IntoIterator<Item = &'a Path>) {
    for path in paths {
        if let Ok(metadata) = std::fs::symlink_metadata(path)
            && metadata.is_file()
            && !owner_can_write(&metadata)
        {
            let _ = remove_file_allowing_readonly(path);
        }
        #[cfg(windows)]
        if path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
        {
            let mut implib = path.as_os_str().to_os_string();
            implib.push(".lib");
            clear_readonly_if_present(Path::new(&implib));
            let mut dll_exp = path.as_os_str().to_os_string();
            dll_exp.push(".exp");
            clear_readonly_if_present(Path::new(&dll_exp));
            clear_readonly_if_present(&path.with_extension("exp"));
        }
    }
}

/// Give the target directory its own writable copy of every read-only output
/// a check build may rewrite, for a command whose compilers mbx does not see.
///
/// [`clear_linked_outputs`] runs in the rustc shim, and `cargo fix` can start
/// the compiler without it: its proxy runs the workspace wrapper directly, and
/// `cargo clippy --fix` sets that wrapper itself. A restored output is copied
/// rather than removed because Cargo may consider its unit fresh, and its
/// modification time is kept for the same reason.
///
/// Each profile is changed under Cargo's locks for it. Without them a copy
/// taken from an old output could be renamed over the one a concurrent build
/// has just written. Only a profile this command may build, going by the
/// `wanted` profiles relative to `directory`, is waited for. Another may be held by a Cargo that
/// is waiting on this very command, as when a build script starts it, so it is
/// changed only if it is free.
///
/// Best effort: a file that cannot be replaced is left for the compiler to
/// report.
///
/// `build` is where the command keeps intermediates, which is `directory`
/// unless it has a separate build directory.
pub(crate) fn unshare_readonly_outputs(directory: &Path, build: &Path, wanted: &[PathBuf]) {
    unshare_below(directory, build, directory, wanted);
}

fn unshare_below(root: &Path, build: &Path, directory: &Path, wanted: &[PathBuf]) {
    let children = subdirectories(directory);
    if !is_profile(directory, &children) {
        for child in children {
            unshare_below(root, build, &child, wanted);
        }
        return;
    }
    let wait = directory
        .strip_prefix(root)
        .is_ok_and(|relative| builds(root, build, relative, wanted));
    let (outputs, nested) = readonly_outputs(directory);
    // A target directory nested in this one has locks of its own.
    for nested in nested {
        unshare_below(root, build, &nested, wanted);
    }
    // A profile this command builds is waited for even with nothing to change
    // yet: the build holding it may be about to restore read-only outputs.
    if !wait && outputs.is_empty() {
        return;
    }
    let _locks = match lock_profile(directory, wait) {
        Ok(Some(locks)) => locks,
        Ok(None) => return,
        Err(error) => {
            log::debug!("could not lock {}: {error:#}", directory.display());
            return;
        }
    };
    // Listed again: the build just waited for may have replaced some.
    for path in readonly_outputs(directory).0 {
        if let Err(error) = replace_with_writable_copy(&path) {
            log::debug!("could not unshare {}: {error:#}", path.display());
        }
    }
}

/// Whether a command building the `wanted` profiles may build `profile`,
/// relative to a target or build directory. The first of `wanted` is the host's,
/// and Cargo may build the same profile for any target its configuration names,
/// so each directory laid out that way counts rather than the configuration
/// being read again here. A target has intermediates under `build`; a target
/// directory nested in `root` does not, or Cargo recorded its compiler in it.
/// Its build may be the one running this command.
fn builds(root: &Path, build: &Path, profile: &Path, wanted: &[PathBuf]) -> bool {
    if wanted.iter().any(|wanted| wanted == profile) {
        return true;
    }
    let mut components = profile.components();
    let (Some(triple), Some(name), None) =
        (components.next(), components.next(), components.next())
    else {
        return false;
    };
    wanted
        .first()
        .is_some_and(|host| host == Path::new(name.as_os_str()))
        && build.join(triple).is_dir()
        && [root, build]
            .iter()
            .all(|directory| !directory.join(triple).join(".rustc_info.json").exists())
}

fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn holds_cargo_lock(directory: &Path) -> bool {
    CARGO_LOCKS
        .iter()
        .any(|name| directory.join(name).is_file())
}

/// Whether Cargo builds in this directory: it holds one of Cargo's locks, or
/// the output directories of a profile whose locks were not kept, as after a
/// partial cache restore. A custom profile may be named like one of those
/// directories, and is told apart by holding a lock or outputs of its own.
fn is_profile(directory: &Path, children: &[PathBuf]) -> bool {
    holds_cargo_lock(directory)
        || children.iter().any(|child| {
            is_output_directory_name(child)
                && !holds_cargo_lock(child)
                && !subdirectories(child)
                    .iter()
                    .any(|grandchild| is_output_directory_name(grandchild))
        })
}

fn is_output_directory_name(directory: &Path) -> bool {
    matches!(
        directory.file_name().and_then(OsStr::to_str),
        Some("deps" | "build" | "examples" | ".fingerprint")
    )
}

/// The files in a profile directory Cargo locks while it builds there. Older
/// releases have only the first.
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Take all of a profile's locks, or `None` when one is busy and `wait` is
/// unset. None is held while waiting for another, so
/// the order Cargo takes them in cannot deadlock with this.
fn lock_profile(profile: &Path, wait: bool) -> Result<Option<Vec<fslock::LockFile>>> {
    let mut waited = false;
    'retry: loop {
        let mut held = Vec::new();
        for name in CARGO_LOCKS {
            let mut lock = fslock::LockFile::open(&profile.join(name))?;
            if !lock.try_lock()? {
                drop(held);
                if !wait {
                    return Ok(None);
                }
                if !waited {
                    crate::session::note(&format!(
                        "mbx: waiting for another build in {}",
                        profile.display()
                    ));
                    waited = true;
                }
                lock.lock()?;
                continue 'retry;
            }
            held.push(lock);
        }
        return Ok(Some(held));
    }
}

/// The read-only outputs under a profile that a check build may rewrite, and
/// the directories below it that hold Cargo locks of their own.
fn readonly_outputs(profile: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut outputs = Vec::new();
    let mut nested = Vec::new();
    let mut pending = vec![profile.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if holds_cargo_lock(&path) {
                    nested.push(path);
                } else {
                    pending.push(path);
                }
            } else if kind.is_file()
                && rewritten_by_a_check(&path)
                && entry
                    .metadata()
                    .is_ok_and(|metadata| !owner_can_write(&metadata))
            {
                outputs.push(path);
            }
        }
    }
    (outputs, nested)
}

/// Whether a check build writes a file of this name: metadata, dep-info, proc
/// macros and build scripts. Rlibs and test programs are left shared, since
/// copying them would cost most of the space the links save.
fn rewritten_by_a_check(path: &Path) -> bool {
    let extension = path.extension().and_then(OsStr::to_str);
    matches!(extension, Some("rmeta" | "d" | "so" | "dylib"))
        || path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("build_script_"))
}

fn replace_with_writable_copy(path: &Path) -> Result<()> {
    let modified = std::fs::metadata(path)?.modified()?;
    let parent = path
        .parent()
        .ok_or_else(|| jdx_err::err!("output has no parent"))?;
    let temporary = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    // Takes the source's mode along, executable bit included.
    std::fs::copy(path, &temporary)?;
    make_owner_writable(&temporary)?;
    set_modified(&temporary, modified)?;
    persist_staged_file(temporary, path)?;
    Ok(())
}

#[cfg(unix)]
fn owner_can_write(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o200 != 0
}

#[cfg(windows)]
fn owner_can_write(metadata: &std::fs::Metadata) -> bool {
    !metadata.permissions().readonly()
}

#[cfg(windows)]
fn persist_staged_file(temporary: tempfile::TempPath, destination: &Path) -> std::io::Result<()> {
    if is_readonly_file(&temporary) {
        // `TempPath::persist` resets file attributes to `FILE_ATTRIBUTE_NORMAL`
        // before renaming, which would strip `FILE_ATTRIBUTE_READONLY` from a
        // hard-linked store blob. `std::fs::rename` preserves attributes.
        let renamed = match std::fs::rename(&temporary, destination) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && is_readonly_file(destination) =>
            {
                match remove_file_allowing_readonly(destination) {
                    Ok(()) => std::fs::rename(&temporary, destination),
                    Err(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        if renamed.is_err() {
            let _ = remove_file_allowing_readonly(&temporary);
        }
        return renamed;
    }

    match temporary.persist(destination) {
        Ok(()) => Ok(()),
        Err(error)
            if error.error.kind() == std::io::ErrorKind::PermissionDenied
                && is_readonly_file(destination) =>
        {
            match remove_file_allowing_readonly(destination) {
                Ok(()) => error.path.persist(destination).map_err(|retry| retry.error),
                Err(_) => Err(error.error),
            }
        }
        Err(error) => Err(error.error),
    }
}

#[cfg(not(windows))]
fn persist_staged_file(temporary: tempfile::TempPath, destination: &Path) -> std::io::Result<()> {
    temporary.persist(destination).map_err(|error| error.error)
}

/// Rename every staged output into place, rolling the whole set back if any one
/// of them fails.
pub(crate) fn persist_outputs(staged: StagedOutputs) -> Result<()> {
    let StagedOutputs {
        directory: _directory,
        files,
    } = staged;
    let destinations = files
        .iter()
        .map(|(_, destination)| destination.clone())
        .collect::<Vec<_>>();
    for (temporary, destination) in files {
        let persisted = persist_staged_file(temporary, &destination)
            .wrap_err_with(|| format!("failed to atomically restore {}", destination.display()));
        if let Err(error) = persisted {
            for destination in &destinations {
                match remove_file_allowing_readonly(destination) {
                    Ok(()) => {}
                    Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(remove_error) => session::report_shim_warning(&format!(
                        "failed to roll back {}: {remove_error}",
                        destination.display()
                    )),
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Replay a cached compilation's diagnostics so a hit looks like a compile.
pub(crate) fn replay_bytes(stdout_bytes: &[u8], stderr_bytes: &[u8]) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&crate::out_dir::for_display(stdout_bytes))?;
    stdout.flush()?;
    let mut stderr = std::io::stderr().lock();
    stderr.write_all(&crate::out_dir::for_display(stderr_bytes))?;
    stderr.flush()?;
    Ok(())
}

/// A directory to assemble blobs in before publishing them.
pub(crate) fn staging_directory() -> Result<tempfile::TempDir> {
    let root = match std::env::var_os(STAGING_ENV).filter(|root| !root.is_empty()) {
        Some(root) => PathBuf::from(root),
        None => crate::config::Config::load()?
            .store_dir()
            .join("standalone-staging"),
    };
    std::fs::create_dir_all(&root)?;
    Ok(tempfile::tempdir_in(root)?)
}

/// Resolve a compiler to an absolute path, so its identity does not depend on
/// how `PATH` happened to be spelled.
pub(crate) fn resolve_executable(executable: &OsStr) -> Result<PathBuf> {
    let executable = PathBuf::from(executable);
    if executable.is_absolute() {
        return Ok(executable);
    }
    which::which(&executable).wrap_err_with(|| {
        format!(
            "failed to resolve compiler executable {}",
            executable.display()
        )
    })
}

/// Tell the session a cached result was used.
pub(crate) fn record_action_hit(action: &CacheDigest, restore: RestoreStats, crate_name: &str) {
    record_action_hit_with_diagnostic(action, restore, crate_name, None);
}

pub(crate) fn record_action_hit_with_diagnostic(
    action: &CacheDigest,
    restore: RestoreStats,
    crate_name: &str,
    diagnostic: Option<ActionDiagnostic>,
) {
    record_action_hit_with_metadata(action, restore, crate_name, diagnostic, None);
}

pub(crate) fn record_action_hit_with_metadata(
    action: &CacheDigest,
    restore: RestoreStats,
    crate_name: &str,
    diagnostic: Option<ActionDiagnostic>,
    metadata: Option<mbx_cache_core::CompileMetadata>,
) {
    let mut requests = Vec::new();
    if let Some(diagnostic) = diagnostic
        && let Some(request) =
            session::action_diagnostic_request("hit", Some(crate_name), diagnostic)
    {
        requests.push(request);
    }
    requests.extend(session::unit_outcome_requests("hit", Some(crate_name)));
    requests.push(AgentRequest::RecordActionHit {
        action: action.clone(),
        restore,
        crate_name: Some(crate_name.to_string()),
        metadata,
    });
    let responses = session::request_agent(&requests);
    match responses.map(|mut responses| responses.pop()) {
        Ok(Some(AgentResponse::ActionHitRecorded)) => {}
        Ok(Some(AgentResponse::Error { message })) => {
            session::report_shim_warning(&format!("hit was not recorded: {message}"));
        }
        Ok(_) => session::report_shim_warning("hit was not recorded"),
        Err(error) => {
            session::report_shim_warning(&format!("hit was not recorded: {error:#}"));
        }
    }
}

/// Identify the action before the details, so the session's warning deduplication
/// cannot merge different compilations that disagree in the same way.
pub(crate) fn verification_warning(
    adapter: &str,
    unit: &str,
    action: &CacheDigest,
    divergence: &str,
) -> String {
    format!(
        "shadow verification diverged from cached output: {adapter} action {} ({}): {divergence}",
        action.hash,
        unit.escape_default()
    )
}

/// Describe the first differing byte without emitting terminal controls or an
/// unbounded compiler diagnostic. Offsets are zero-based; lines are one-based.
pub(crate) fn stream_divergence(name: &str, cached: &[u8], compiled: &[u8]) -> Option<String> {
    if cached == compiled {
        return None;
    }
    let offset = cached
        .iter()
        .zip(compiled)
        .position(|(a, b)| a != b)
        .unwrap_or(cached.len().min(compiled.len()));
    let line = cached[..offset].iter().filter(|&&b| b == b'\n').count() + 1;
    let excerpt = |bytes: &[u8]| {
        let start = offset.saturating_sub(24);
        let end = bytes.len().min(offset.saturating_add(48));
        format!(
            "{}{}{}",
            if start > 0 { "..." } else { "" },
            bytes[start..end].escape_ascii(),
            if end < bytes.len() { "..." } else { "" }
        )
    };
    Some(format!(
        "{name} differs at byte {offset} (line {line}): cached=\"{}\", compiled=\"{}\"",
        excerpt(cached),
        excerpt(compiled)
    ))
}

/// Tell the session whether a shadow compilation agreed with the cache.
pub(crate) fn record_verification(
    matched: bool,
    restore: RestoreStats,
    metadata: Option<mbx_cache_core::CompileMetadata>,
) {
    let responses = session::request_agent(&[AgentRequest::RecordActionVerification {
        matched,
        restore,
        metadata,
    }]);
    match responses.map(|responses| responses.into_iter().next()) {
        Ok(Some(AgentResponse::ActionVerificationRecorded)) => {}
        Ok(Some(AgentResponse::Error { message })) => {
            session::report_shim_warning(&format!("verification was not recorded: {message}"));
        }
        Ok(_) => session::report_shim_warning("verification was not recorded"),
        Err(error) => {
            session::report_shim_warning(&format!("verification was not recorded: {error:#}"));
        }
    }
}

#[cfg(unix)]
pub(crate) fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o644
}

#[cfg(windows)]
pub(crate) fn file_mode(_metadata: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
pub(crate) fn validate_file_mode(node: &CacheFileNode, executable: bool) -> Result<()> {
    if node.executable != executable
        || node.mode & !0o777 != 0
        || node.mode & 0o111 != 0
        || node.mode & 0o022 != 0
    {
        bail!("cached output has an unsafe file mode: {}", node.name);
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_file_mode(node: &CacheFileNode, executable: bool) -> Result<()> {
    if node.executable != executable || node.mode != 0 {
        bail!("cached output has an unsafe file mode: {}", node.name);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn apply_file_mode(temporary: &Path, mode: u32, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let executable_mode = if executable { 0o111 } else { 0 };
    std::fs::set_permissions(
        temporary,
        std::fs::Permissions::from_mode(mode | executable_mode),
    )?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn apply_file_mode(_temporary: &Path, _mode: u32, _executable: bool) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn executable_mode_matches(metadata: &std::fs::Metadata, executable: bool) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    (metadata.permissions().mode() & 0o111 != 0) == executable
}

#[cfg(windows)]
pub(crate) fn executable_mode_matches(_metadata: &std::fs::Metadata, _executable: bool) -> bool {
    true
}

#[cfg(unix)]
pub(crate) fn make_owner_writable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

// The lint warns that this makes a Unix file world-writable. Windows has no
// such mode: it clears only the read-only attribute.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
pub(crate) fn make_owner_writable(path: &Path) -> Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Rewrite this machine's paths in a cached text output into the placeholders
/// the action key already uses.
///
/// Two outputs of a compilation are text that names where the compilation ran:
/// the dep-info file, whose rules are keyed by absolute output paths, and the
/// compiler's stderr, which carries an artifact notification per emitted file
/// when cargo asks for one. Both are the same compilation wherever it runs, but
/// neither is byte-identical across target directories, so storing them
/// verbatim means a restore hands the next checkout paths belonging to the one
/// that published them.
///
/// Only these two are rewritten. Compiled artifacts are opaque bytes that do
/// not carry the target directory, and rewriting inside them would be a
/// corruption rather than a translation.
pub(crate) fn normalize_output_text(bytes: &[u8], mappings: &[PathMapping]) -> Vec<u8> {
    let mut normalized = bytes.to_vec();
    for (root, placeholder) in root_spellings(mappings) {
        normalized = replace_bytes(&normalized, root.as_bytes(), placeholder.as_bytes());
    }
    normalized
}

/// Include resolved aliases when normalizing build-script text. Restoration
/// still uses the original mappings, so an alias becomes the receiver's literal
/// path rather than its resolved storage location.
pub(crate) fn normalize_output_text_with_aliases(
    bytes: &[u8],
    mappings: &[PathMapping],
) -> Vec<u8> {
    normalize_output_text(bytes, &with_resolved_root_aliases(mappings))
}

/// The literal and fully resolved roots whose spellings a build script may
/// emit. Missing roots retain their literal mapping without inventing an alias.
pub(crate) fn with_resolved_root_aliases(mappings: &[PathMapping]) -> Vec<PathMapping> {
    let mut aliases = mappings.to_vec();
    for mapping in mappings {
        if let Ok(resolved) = mapping.root.canonicalize()
            && resolved != mapping.root
        {
            aliases.push(PathMapping::new(resolved, &mapping.placeholder));
        }
    }
    aliases
}

/// Rewrite placeholders in a cached text output back into this machine's paths.
pub(crate) fn denormalize_output_text(bytes: &[u8], mappings: &[PathMapping]) -> Vec<u8> {
    let mut text = bytes.to_vec();
    for (root, placeholder) in root_spellings(mappings) {
        text = replace_bytes(&text, placeholder.as_bytes(), root.as_bytes());
    }
    text
}

/// [`denormalize_output_text`] for a line of JSON, where the path sits inside a
/// string. Whichever spelling a placeholder was stored for, the receiving root
/// has to appear as exactly one JSON string encoding of itself, whatever it
/// contains: the `:json` variant is that already, and the others are brought to
/// it from their own spelling.
pub(crate) fn denormalize_output_json(bytes: &[u8], mappings: &[PathMapping]) -> Vec<u8> {
    let mut text = bytes.to_vec();
    for (root, placeholder) in root_spellings(mappings) {
        let root = if placeholder.ends_with(":json}") {
            root
        } else if placeholder.ends_with(":escaped}") {
            json_escaped(&root.replace("\\\\", "\\"))
        } else {
            json_escaped(&root)
        };
        text = replace_bytes(&text, placeholder.as_bytes(), root.as_bytes());
    }
    text
}

pub(crate) fn json_escaped(text: &str) -> String {
    serde_json::to_string(text)
        .map(|quoted| quoted[1..quoted.len() - 1].to_owned())
        .unwrap_or_else(|_| text.to_owned())
}

/// The ways a tool writes one path into text, each with the suffix its
/// placeholder takes.
///
/// The literal spelling comes first, so a platform whose separator needs no
/// escaping keeps the plain placeholder rather than an escaped one that means
/// the same thing.
pub(crate) fn written_spellings(path: &str) -> [(String, &'static str); 4] {
    [
        (path.to_string(), ""),
        // `{:?}`, the usual way generated Rust quotes a path.
        (path.replace('\\', "\\\\"), ":escaped"),
        (path.replace('\\', "/"), ":slash"),
        // The spelling inside a JSON string, which also escapes quotes and
        // control characters. Equal to the escaped one for a plain backslash.
        (json_escaped(path), ":json"),
    ]
}

/// Every spelling a root can take in these outputs, paired with the
/// placeholder that stands for it.
///
/// rustc writes a path with the platform separator in some places and forward
/// slashes in others -- the reason [`carries`] searches both -- and stderr is
/// JSON, where a Windows separator arrives doubled. A spelling missed here is
/// a path from the publishing checkout left in place, so each is looked for,
/// and each gets its own placeholder because a restore has to know which one
/// to write back.
///
/// Deepest root first, so a target directory inside a workspace wins over the
/// workspace, and within a root the doubled spelling before the single one.
fn root_spellings(mappings: &[PathMapping]) -> Vec<(String, String)> {
    let mut spellings = Vec::new();
    for mapping in PathMapping::ordered(mappings) {
        let Some(root) = mapping.root.to_str() else {
            continue;
        };
        // A root arrives however its environment variable was written, and
        // `CARGO_TARGET_DIR=/work/target/` is as valid as the same path
        // without. Trailing separators are dropped so the boundary check sees
        // the separator before a child rather than the child's first letter,
        // which would otherwise reject every path under such a root and leave
        // it in the publishing checkout's spelling. A Windows drive root like
        // `C:\` trims to `C:`, which its own separator then follows.
        let root = root.trim_end_matches(['/', '\\']);
        if root.is_empty() {
            continue;
        }
        for (spelling, suffix) in written_spellings(root) {
            // Two variants can share a spelling here and still stand for
            // different placeholders in stored text, which a receiving root
            // that needs no escaping must restore all the same.
            let placeholder = format!("${{{}{suffix}}}", mapping.placeholder);
            if spellings
                .iter()
                .any(|(existing, stand_in)| existing == &spelling && stand_in == &placeholder)
            {
                continue;
            }
            spellings.push((spelling, placeholder));
        }
    }
    // An alias may lie under another mapped root, and escaped spellings may
    // be longer than literal ones. Compare all spellings together so a broad
    // root cannot consume a more specific alias before it is normalized.
    spellings.sort_by_key(|(root, _)| std::cmp::Reverse(root.len()));
    spellings
}

/// Whether a root matched at `end` stops there rather than running into a
/// longer name.
///
/// `/work/target` is not a prefix of `/work/target-backup` in any sense that
/// matters, but a plain substring search cannot tell them apart, and rewriting
/// the second would hand a restore a directory that never existed.
/// [`normalize_mapped_path`] gets this from comparing components; here the
/// following byte has to say it.
fn ends_at_boundary(haystack: &[u8], end: usize) -> bool {
    match haystack.get(end) {
        None => true,
        Some(byte) => !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
    }
}

pub(crate) fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut index = 0;
    while index <= haystack.len() - needle.len() {
        if &haystack[index..index + needle.len()] == needle
            && ends_at_boundary(haystack, index + needle.len())
        {
            out.extend_from_slice(replacement);
            index += needle.len();
        } else {
            out.push(haystack[index]);
            index += 1;
        }
    }
    out.extend_from_slice(&haystack[index..]);
    out
}

/// Reproduce a compiler's exit status as this process's own.
///
/// A shim that captured the compiler's output has to hand the status back
/// itself, and a compiler killed by a signal reports no exit code at all --
/// reporting 1 there would turn a crash into an ordinary failure.
#[cfg(unix)]
pub(crate) fn exit_code(status: ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt as _;
    ExitCode::from(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)) as u8,
    )
}

#[cfg(windows)]
pub(crate) fn exit_code(status: ExitStatus) -> ExitCode {
    // ExitProcess skips Rust destructors, including the invocation timer.
    crate::phase_timing::finish();
    // SAFETY: this process is only a compiler wrapper and must preserve the
    // compiler's full Windows status code, which stable ExitCode cannot hold.
    unsafe { windows_sys::Win32::System::Threading::ExitProcess(status.code().unwrap_or(1) as u32) }
}

#[cfg(test)]
mod verification_tests {
    use super::*;

    #[test]
    fn stream_comparison_handles_eof_and_reports_the_first_differing_line() {
        assert_eq!(stream_divergence("stderr", b"same", b"same"), None);
        let difference = stream_divergence("stderr", b"same\nold", b"same\nnew").unwrap();
        assert!(difference.contains("byte 5 (line 2)"), "{difference}");
        assert!(difference.contains(r"same\nold"), "{difference}");
        for (cached, compiled) in [
            (b"".as_slice(), b"extra".as_slice()),
            (b"extra".as_slice(), b"".as_slice()),
        ] {
            let difference = stream_divergence("stdout", cached, compiled).unwrap();
            assert!(difference.contains("byte 0 (line 1)"), "{difference}");
        }
    }

    #[test]
    fn excerpts_are_bounded_and_escape_binary_and_terminal_bytes() {
        let cached = vec![b'a'; 10_000];
        let mut compiled = cached.clone();
        compiled.extend_from_slice(b"\x1b\0\xff\n");
        let difference = stream_divergence("stderr", &cached, &compiled).unwrap();
        assert!(difference.contains("byte 10000"), "{difference}");
        assert!(difference.contains(r"\x1b\x00\xff\n"), "{difference}");
        assert!(!difference.contains(['\n', '\0', '\x1b']));
        assert!(difference.len() < 512, "{difference}");
    }

    #[test]
    fn verification_unit_names_escape_terminal_controls() {
        let warning = verification_warning(
            "cc",
            "cc:bad\x1b[2J\n\0.c",
            &CacheDigest::blake3(b"action"),
            "standard error differs",
        );
        assert!(!warning.chars().any(char::is_control), "{warning:?}");
        assert!(warning.contains(r"cc:bad\u{1b}[2J\n\u{0}.c"), "{warning}");
        assert!(warning.ends_with("standard error differs"));
    }

    #[test]
    fn different_actions_of_one_unit_keep_distinct_warning_identities() {
        let first = verification_warning(
            "rustc",
            "example",
            &CacheDigest::blake3(b"lib"),
            "standard error differs",
        );
        let second = verification_warning(
            "rustc",
            "example",
            &CacheDigest::blake3(b"test"),
            "standard error differs",
        );
        assert_ne!(
            first, second,
            "session deduplication must preserve both units"
        );
        assert!(first.contains("rustc action"));
        assert!(first.contains("(example)"));
    }
}

#[cfg(all(test, unix))]
mod materialization_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    /// A filesystem that cannot clone, so the fallback chain is what runs.
    fn no_clone(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    fn blob(directory: &Path, name: &str, contents: &[u8], mode: u32) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn node(contents: &[u8], executable: bool) -> CacheFileNode {
        // `mode` is what the adapter recorded for the output; callers that
        // care override it.
        CacheFileNode {
            digest: CacheDigest::blake3(contents),
            executable,
            mode: 0o644,
            name: "libdemo.rlib".into(),
        }
    }

    #[test]
    fn a_filesystem_without_clones_links_the_object_instead_of_copying_it() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"rlib", 0o644);
        // A restore within the same coarse tick may keep the original mtime.
        set_modified(
            &source,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
        )
        .unwrap();
        let before = std::fs::metadata(&source).unwrap();

        // Let the coarse ZFS timestamp tick advance before the restore stamps it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"rlib", false),
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Hardlink);
        let after = std::fs::metadata(&staged).unwrap();
        assert_eq!(after.ino(), before.ino(), "the link shares the object");
        // Read-only on purpose: a writer here would be writing into the store.
        assert_eq!(after.permissions().mode() & 0o777, 0o444);
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o444,
            "the object itself is what was made unwritable"
        );
        // Restored outputs still have to look freshly produced, or Cargo keeps
        // the unit stale forever. A link has no timestamp but the object's.
        assert!(after.modified().unwrap() > before.modified().unwrap());
    }

    #[test]
    fn an_executable_output_keeps_its_executable_bit_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"binary", 0o755);

        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"binary", true),
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Hardlink);
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }

    #[test]
    fn an_output_that_may_not_be_linked_is_a_writable_copy() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"binary", 0o755);
        let before = std::fs::metadata(&source).unwrap();

        let (staged, materialization) = stage_verified_cached_output_linking(
            root.path(),
            0,
            &source,
            &node(b"binary", true),
            false,
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Copy);
        let after = std::fs::metadata(&staged).unwrap();
        assert_ne!(after.ino(), before.ino(), "a file of its own");
        assert_eq!(after.permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o755,
            "the object keeps its mode"
        );
    }

    #[test]
    fn an_object_that_would_have_to_gain_permissions_is_copied() {
        let root = tempfile::tempdir().unwrap();
        // What a blob fetched from a remote looks like: the right bytes under
        // whatever mode the download happened to have. Linking would have to
        // add the executable bit to an object other checkouts may hold.
        let source = blob(root.path(), "blob", b"binary", 0o644);
        let before = std::fs::metadata(&source).unwrap();

        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"binary", true),
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Copy);
        assert_ne!(std::fs::metadata(&staged).unwrap().ino(), before.ino());
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o644,
            "an object nothing may widen keeps the mode it had"
        );
    }

    #[test]
    fn a_non_executable_output_never_takes_the_executable_bit_off_an_object() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"program", 0o555);

        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"program", false),
            no_clone,
        )
        .unwrap();

        // Readership can be given up harmlessly; the right to run cannot.
        assert_eq!(materialization, Materialization::Copy);
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o111,
            0o111,
            "the object still runs"
        );
    }

    /// Set in the child that plays the other restore, to the object it locks.
    const HOLD_RELABEL_LOCK_ENV: &str = "MBX_TEST_HOLD_RELABEL_LOCK";

    #[test]
    fn an_object_another_restore_is_relabelling_is_copied_rather_than_waited_on() {
        use std::io::BufRead as _;
        if let Some(source) = std::env::var_os(HOLD_RELABEL_LOCK_ENV) {
            let held = std::fs::File::open(source).unwrap();
            assert!(take_exclusive_lock(&held));
            // On stderr, which the harness leaves alone: its stdout puts
            // `test <name> ... ` in front of whatever a serial run prints.
            eprintln!("locked");
            // Held until the parent kills this process, or goes away itself
            // and closes the pipe.
            let _ = std::io::stdin().read_line(&mut String::new());
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"contended", 0o644);
        // Stand in for the other restore: hold the lock this one would need to
        // read a mode it can trust.
        //
        // From another process, as the other restore would be. A descriptor
        // this process held would be copied into every child that another
        // test forks while it is open, and the lock stays with that copy until
        // the child execs, so dropping it here would not reliably free it.
        let mut held = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "an_object_another_restore_is_relabelling_is_copied_rather_than_waited_on",
                "--nocapture",
            ])
            .env(HOLD_RELABEL_LOCK_ENV, &source)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = std::io::BufReader::new(held.stderr.take().unwrap());
        assert!(
            stderr
                .lines()
                .any(|line| line.is_ok_and(|line| line == "locked")),
            "the other restore never took the lock"
        );

        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"contended", false),
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Copy);
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o644,
            "the object is left to whoever holds the lock"
        );
        assert_eq!(std::fs::read(&staged).unwrap(), b"contended");
        // Reaped, so its descriptors are closed and the lock is free.
        held.kill().unwrap();
        held.wait().unwrap();

        // With the lock free, the same restore links as usual.
        let (_, materialization) = stage_verified_cached_output_with(
            root.path(),
            1,
            &source,
            &node(b"contended", false),
            no_clone,
        )
        .unwrap();
        assert_eq!(materialization, Materialization::Hardlink);
    }

    #[test]
    fn an_output_whose_recorded_mode_cannot_be_read_is_copied() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"write-only", 0o644);
        let mut unreadable = node(b"write-only", false);
        // Nothing rejects a recorded mode with no read bits. Linking under one
        // would leave the store's own copy of these bytes unopenable.
        unreadable.mode = 0o200;

        let (_staged, materialization) =
            stage_verified_cached_output_with(root.path(), 0, &source, &unreadable, no_clone)
                .unwrap();

        assert_eq!(materialization, Materialization::Copy);
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o644,
            "the store's object stays readable for every later lookup"
        );
    }

    #[test]
    fn a_clone_is_preferred_over_a_link_and_stays_a_private_writable_copy() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"rlib", 0o644);

        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"rlib", false),
            |source, destination| std::fs::copy(source, destination).map(|_| ()),
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Reflink);
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn an_owner_private_output_keeps_its_readership_through_a_link() {
        let root = tempfile::tempdir().unwrap();
        // What a compiler running under a 0o077 umask leaves behind.
        let source = blob(root.path(), "blob", b"private", 0o600);
        let mut private = node(b"private", false);
        private.mode = 0o600;

        let (staged, materialization) =
            stage_verified_cached_output_with(root.path(), 0, &source, &private, no_clone).unwrap();

        assert_eq!(materialization, Materialization::Hardlink);
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o400,
            "a link must not publish bytes the compiler kept to its owner"
        );
    }

    #[test]
    fn relabelling_an_object_takes_permissions_away() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"shared", 0o444);
        let mut private = node(b"shared", false);
        private.mode = 0o600;

        let (staged, materialization) =
            stage_verified_cached_output_with(root.path(), 0, &source, &private, no_clone).unwrap();

        assert_eq!(materialization, Materialization::Hardlink);
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }

    #[test]
    fn an_object_another_target_holds_is_copied_and_its_time_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"rlib", 0o644);
        let (theirs, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"rlib", false),
            no_clone,
        )
        .unwrap();
        assert_eq!(materialization, Materialization::Hardlink);
        // Cargo in that target compares this time with what it built later.
        let built = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        set_modified(&theirs, built).unwrap();

        let (ours, materialization) = stage_verified_cached_output_with(
            root.path(),
            1,
            &source,
            &node(b"rlib", false),
            no_clone,
        )
        .unwrap();

        assert_eq!(materialization, Materialization::Copy);
        let theirs = std::fs::metadata(&theirs).unwrap();
        assert_eq!(theirs.modified().unwrap(), built);
        let ours = std::fs::metadata(&ours).unwrap();
        assert_ne!(ours.ino(), theirs.ino());
        assert!(ours.modified().unwrap() > built);
        assert_eq!(ours.permissions().mode() & 0o777, 0o644);
    }

    #[test]
    fn only_a_file_no_other_target_holds_may_be_restamped() {
        let root = tempfile::tempdir().unwrap();
        let object = blob(root.path(), "blob", b"rlib", 0o444);
        let ours = root.path().join("ours");
        std::fs::hard_link(&object, &ours).unwrap();
        assert!(may_restamp(&ours, &object), "only the store shares it");

        let theirs = root.path().join("theirs");
        std::fs::hard_link(&object, &theirs).unwrap();
        assert!(!may_restamp(&ours, &object), "another target holds it too");

        // The store replaced its object, leaving two targets on the old one.
        std::fs::remove_file(&object).unwrap();
        let object = blob(root.path(), "blob", b"rlib", 0o444);
        assert!(!may_restamp(&ours, &object));
        std::fs::remove_file(&theirs).unwrap();
        assert!(may_restamp(&ours, &object), "nothing else names it");

        // Cargo's own uplift of a file a compiler wrote.
        let written = blob(root.path(), "written", b"rlib", 0o644);
        std::fs::hard_link(&written, root.path().join("uplifted")).unwrap();
        assert!(may_restamp(&written, &object));
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_stamp_is_never_ahead_of_a_write_that_follows_it() {
        // Cargo writes `invoked.timestamp` right after a restore and treats a
        // restored binary newer than it as a rebuilt dependency, so the stamp
        // must come from the clock the kernel uses for ordinary writes.
        let root = tempfile::tempdir().unwrap();
        for i in 0..500 {
            let restored = root.path().join(format!("restored-{i}"));
            let written = root.path().join(format!("written-{i}"));
            std::fs::write(&restored, b"bin").unwrap();
            set_modified_now(&restored).unwrap();
            std::fs::write(&written, b"ts").unwrap();
            assert!(
                std::fs::metadata(&written).unwrap().modified().unwrap()
                    >= std::fs::metadata(&restored).unwrap().modified().unwrap(),
                "iteration {i}: the restore stamp is ahead of a later write"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_restore_uses_the_write_clock_even_when_the_wall_clock_is_ahead() {
        let root = tempfile::tempdir().unwrap();
        let restored = root.path().join("restored");
        std::fs::write(&restored, b"bin").unwrap();
        // Model a filesystem write clock behind the VFS clock, without
        // depending on another filesystem advancing Linux's global floor.
        let write_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let file = std::fs::File::open(&restored).unwrap();
        set_modified_from_clock(&file, || Ok(write_time)).unwrap();
        assert_eq!(
            std::fs::metadata(&restored).unwrap().modified().unwrap(),
            write_time
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_write_clock_decision_is_cached_for_each_filesystem() {
        let filesystems = std::sync::Mutex::new(std::collections::HashMap::new());
        let filesystem = |kind| {
            // SAFETY: statfs contains integer fields and arrays, all valid
            // when zeroed. Only the filesystem type matters to this policy.
            let mut stats = unsafe { std::mem::zeroed::<libc::statfs>() };
            stats.f_type = kind;
            Ok(stats)
        };
        assert!(cached_write_clock(&filesystems, 1, || filesystem(
            0x2fc12fc1
        )));
        assert!(!cached_write_clock(&filesystems, 2, || filesystem(0xef53)));
        assert!(!cached_write_clock(&filesystems, 3, || filesystem(
            0x01021994
        )));
        assert!(cached_write_clock(&filesystems, 1, || panic!("cached ZFS")));
        assert!(!cached_write_clock(&filesystems, 2, || panic!(
            "cached ext4"
        )));
        assert!(!cached_write_clock(&filesystems, 3, || panic!(
            "cached tmpfs"
        )));
        assert!(!cached_write_clock(&filesystems, 4, || {
            Err(std::io::Error::other("statfs failed"))
        }));
        assert!(!cached_write_clock(&filesystems, 4, || panic!(
            "cached failure"
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cached_write_clock_samples_a_new_write_each_time() {
        let root = tempfile::tempdir().unwrap();
        let device = std::fs::metadata(root.path()).unwrap().dev();
        let clocks = std::sync::Mutex::new(std::collections::HashMap::new());
        // An unsupported O_TMPFILE is covered by the fallback path instead.
        if cached_write_time(&clocks, root.path(), device).is_err() {
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
            return;
        }
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let inode = {
            let clocks = clocks.lock().unwrap();
            let clock = &clocks[&device];
            clock
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
            clock.metadata().unwrap().ino()
        };
        assert_ne!(
            cached_write_time(&clocks, root.path(), device).unwrap(),
            old
        );
        let clocks = clocks.lock().unwrap();
        assert_eq!(clocks.len(), 1);
        let clock = &clocks[&device];
        let metadata = clock.metadata().unwrap();
        assert_eq!(metadata.ino(), inode);
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata.nlink(), 0);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_clock_falls_back_to_the_kernel_stamp() {
        let root = tempfile::tempdir().unwrap();
        let restored = root.path().join("restored");
        std::fs::write(&restored, b"bin").unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        set_modified(&restored, old).unwrap();
        let file = std::fs::File::open(&restored).unwrap();
        set_modified_from_clock(&file, || Err(std::io::Error::other("probe failed"))).unwrap();
        assert_ne!(file.metadata().unwrap().modified().unwrap(), old);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_clock_never_has_a_directory_entry() {
        let root = tempfile::tempdir().unwrap();
        if let Ok(mut clock) = open_write_clock(root.path()) {
            clock.write_all(b"x").unwrap();
            assert_eq!(clock.metadata().unwrap().nlink(), 0);
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_output_already_in_place_can_be_marked_restored_while_read_only() {
        let root = tempfile::tempdir().unwrap();
        let source = blob(root.path(), "blob", b"rlib", 0o644);
        let (staged, materialization) = stage_verified_cached_output_with(
            root.path(),
            0,
            &source,
            &node(b"rlib", false),
            no_clone,
        )
        .unwrap();
        assert_eq!(materialization, Materialization::Hardlink);
        let before = std::fs::metadata(&staged).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));

        // The next hit finds these bytes already here and only has to make
        // them look freshly produced. A read-only link must not defeat that.
        set_modified_now(&staged).expect("a linked output can be marked restored");

        assert!(std::fs::metadata(&staged).unwrap().modified().unwrap() > before);
    }

    #[cfg(unix)]
    #[test]
    fn unsharing_gives_check_outputs_a_private_writable_copy() {
        use std::os::unix::fs::MetadataExt as _;

        let root = tempfile::tempdir().unwrap();
        let unit = root.path().join("debug/build/fixture/0123456789abcdef/out");
        std::fs::create_dir_all(&unit).unwrap();
        let linked = |name: &str| {
            let object = blob(root.path(), &format!("{name}.object"), b"bytes", 0o444);
            let output = unit.join(name);
            std::fs::hard_link(&object, &output).unwrap();
            (object, output)
        };
        let (object, metadata) = linked("libfixture-0123456789abcdef.rmeta");
        let (rlib_object, rlib) = linked("libfixture-0123456789abcdef.rlib");
        let modified = std::fs::metadata(&metadata).unwrap().modified().unwrap();

        unshare_readonly_outputs(root.path(), root.path(), &[]);

        let unshared = std::fs::metadata(&metadata).unwrap();
        assert_ne!(unshared.ino(), std::fs::metadata(&object).unwrap().ino());
        assert!(owner_can_write(&unshared));
        assert_eq!(unshared.modified().unwrap(), modified);
        assert_eq!(std::fs::read(&metadata).unwrap(), b"bytes");
        assert!(!owner_can_write(&std::fs::metadata(&object).unwrap()));
        assert_eq!(
            std::fs::metadata(&rlib).unwrap().ino(),
            std::fs::metadata(&rlib_object).unwrap().ino()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsharing_waits_for_the_build_holding_a_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        let output = profile.join("deps/libfixture.rmeta");
        // Locked as Cargo locks it.
        let lock = std::fs::File::create(profile.join(".cargo-build-lock")).unwrap();
        lock.lock().unwrap();

        let root = root.path();
        std::thread::scope(|scope| {
            let wanted = [PathBuf::from("debug")];
            let sweep = scope.spawn(move || unshare_readonly_outputs(root, root, &wanted));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!sweep.is_finished(), "the sweep should wait for the build");
            // The build restores a read-only output before it lets go.
            blob(&profile.join("deps"), "libfixture.rmeta", b"new", 0o444);
            lock.unlock().unwrap();
        });

        assert!(owner_can_write(&std::fs::metadata(&output).unwrap()));
        assert_eq!(std::fs::read(&output).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn unsharing_leaves_a_busy_profile_the_command_does_not_build() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("release");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        let output = blob(&profile.join("deps"), "libfixture.rmeta", b"old", 0o444);
        let lock = std::fs::File::create(profile.join(".cargo-build-lock")).unwrap();
        lock.lock().unwrap();

        // Returns with the lock still held.
        unshare_readonly_outputs(root.path(), root.path(), &[PathBuf::from("debug")]);

        assert!(!owner_can_write(&std::fs::metadata(&output).unwrap()));
    }

    #[test]
    fn a_fix_command_builds_its_profile_for_any_target() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.path().join("wasm32-unknown-unknown")).unwrap();
        std::fs::write(nested.join(".rustc_info.json"), "{}").unwrap();
        let wanted = [PathBuf::from("debug")];
        let builds = |profile: &str| builds(root.path(), root.path(), Path::new(profile), &wanted);

        assert!(builds("debug"));
        assert!(builds("wasm32-unknown-unknown/debug"));
        assert!(!builds("release"));
        assert!(!builds("wasm32-unknown-unknown/release"));
        assert!(!builds("nested/debug"));
        assert!(!builds("debug/intermediate/debug"));
        // With a separate build directory a nested target has no record of its
        // own, and nothing there either.
        assert!(!builds("split/debug"));
        // Its record counts even where the build directory has the same name.
        let build = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(build.path().join("nested")).unwrap();
        assert!(!super::builds(
            root.path(),
            build.path(),
            Path::new("nested/debug"),
            &wanted
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unsharing_takes_a_nested_targets_own_locks() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("debug/deps");
        let nested = root.path().join("debug/intermediate/debug");
        std::fs::create_dir_all(&outer).unwrap();
        std::fs::create_dir_all(nested.join("deps")).unwrap();
        let ours = blob(&outer, "libfixture.rmeta", b"ours", 0o444);
        let theirs = blob(&nested.join("deps"), "libnested.rmeta", b"theirs", 0o444);
        let lock = std::fs::File::create(nested.join(".cargo-build-lock")).unwrap();
        lock.lock().unwrap();

        unshare_readonly_outputs(root.path(), root.path(), &[PathBuf::from("debug")]);

        assert!(owner_can_write(&std::fs::metadata(&ours).unwrap()));
        assert!(!owner_can_write(&std::fs::metadata(&theirs).unwrap()));
    }

    #[test]
    fn linked_outputs_are_unlinked_before_a_compiler_writes_where_they_were() {
        let root = tempfile::tempdir().unwrap();
        let linked = blob(root.path(), "restored.rlib", b"restored", 0o444);
        let written = blob(root.path(), "compiled.rlib", b"compiled", 0o644);
        let missing = root.path().join("never-restored.rlib");

        clear_linked_outputs([linked.as_path(), written.as_path(), missing.as_path()]);

        assert!(!linked.exists(), "a read-only restore is removed");
        assert!(written.exists(), "an ordinary output is left alone");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn resolved_aliases_prefer_specific_roots_and_restore_literal_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let storage = root.join("storage");
        let managed = storage.join("managed");
        std::fs::create_dir_all(managed.join("out")).unwrap();
        let publisher = root.join("publisher");
        let workspace = root.join("resolved-workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::os::unix::fs::symlink(&workspace, &publisher).unwrap();
        std::os::unix::fs::symlink(&managed, publisher.join("target")).unwrap();
        let mappings = [
            PathMapping::new(&storage, "storage"),
            PathMapping::new(&publisher, "workspace"),
            PathMapping::new(publisher.join("target"), "target"),
            PathMapping::new(publisher.join("target/out"), "build_script_out_dir"),
        ];
        let original = format!(
            "{}/dep.txt\n{}/other\n{}/target/out/dep.txt\n{}/managed-backup/keep\n{}/src.rs\n",
            managed.join("out").display(),
            managed.display(),
            publisher.display(),
            storage.display(),
            workspace.display(),
        );
        let normalized = normalize_output_text_with_aliases(original.as_bytes(), &mappings);
        assert_eq!(
            String::from_utf8_lossy(&normalized),
            "${build_script_out_dir}/dep.txt\n${target}/other\n${build_script_out_dir}/dep.txt\n${storage}/managed-backup/keep\n${workspace}/src.rs\n",
        );
        // The receiving target is itself a symlink, with a different resolved
        // destination: restoring must still choose its literal target path.
        let receiver = root.join("receiver");
        let receiving_view = root.join("different-view");
        std::fs::create_dir_all(receiving_view.join("out")).unwrap();
        std::fs::create_dir(&receiver).unwrap();
        std::os::unix::fs::symlink(&receiving_view, receiver.join("target")).unwrap();
        let receiving = [
            PathMapping::new(&storage, "storage"),
            PathMapping::new(&receiver, "workspace"),
            PathMapping::new(receiver.join("target"), "target"),
            PathMapping::new(receiver.join("target/out"), "build_script_out_dir"),
        ];
        assert_eq!(
            denormalize_output_text(&normalized, &receiving),
            format!("{0}/target/out/dep.txt\n{0}/target/other\n{0}/target/out/dep.txt\n{1}/managed-backup/keep\n{0}/src.rs\n", receiver.display(), storage.display()).as_bytes(),
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    fn write_readonly(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn clear_linked_outputs_removes_readonly_files_and_dll_implib_siblings_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let dll = root.path().join("serde_derive-abc.dll");
        let implib = root.path().join("serde_derive-abc.dll.lib");
        let dll_exp = root.path().join("serde_derive-abc.dll.exp");
        let exp = root.path().join("serde_derive-abc.exp");
        let upper_dll = root.path().join("UPPER.DLL");
        let upper_implib = root.path().join("UPPER.DLL.lib");
        let writable = root.path().join("ordinary.rlib");

        std::fs::write(&dll, b"dll").unwrap();
        write_readonly(&implib, b"implib");
        write_readonly(&dll_exp, b"dll-exp");
        write_readonly(&exp, b"exp");
        std::fs::write(&upper_dll, b"upper-dll").unwrap();
        write_readonly(&upper_implib, b"upper-implib");
        std::fs::write(&writable, b"rlib").unwrap();

        clear_linked_outputs([dll.as_path(), upper_dll.as_path(), writable.as_path()]);

        assert!(dll.exists(), "writable dll is left alone");
        assert!(upper_dll.exists(), "writable uppercase dll is left alone");
        assert!(writable.exists(), "writable rlib is left alone");
        assert!(!implib.exists(), "read-only .dll.lib sibling is removed");
        assert!(!dll_exp.exists(), "read-only .dll.exp sibling is removed");
        assert!(!exp.exists(), "read-only .exp sibling is removed");
        assert!(
            !upper_implib.exists(),
            "read-only .DLL.lib sibling is removed"
        );

        write_readonly(&dll, b"dll-ro");
        clear_linked_outputs([dll.as_path()]);
        assert!(!dll.exists(), "read-only dll itself is removed");
    }

    #[test]
    fn clear_linked_outputs_preserves_readonly_on_hardlinked_store_blob_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let store_blob = root.path().join("store-blob");
        let output = root.path().join("out.rlib");
        write_readonly(&store_blob, b"immutable-cache-object");
        std::fs::hard_link(&store_blob, &output).unwrap();

        clear_linked_outputs([output.as_path()]);

        assert!(!output.exists(), "hard-linked output is removed");
        assert_eq!(
            std::fs::read(&store_blob).unwrap(),
            b"immutable-cache-object"
        );
        assert!(
            std::fs::metadata(&store_blob)
                .unwrap()
                .permissions()
                .readonly(),
            "shared store blob must stay read-only"
        );
    }

    #[test]
    fn persist_outputs_replaces_readonly_hardlink_without_mutating_store_blob_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let store_blob = root.path().join("store-blob");
        let dest = root.path().join("out.rlib");
        write_readonly(&store_blob, b"old-readonly");
        std::fs::hard_link(&store_blob, &dest).unwrap();

        let staging = tempfile::tempdir_in(root.path()).unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(staging.path()).unwrap();
        std::io::Write::write_all(&mut temp, b"new-bytes").unwrap();
        let staged = StagedOutputs {
            directory: staging,
            files: vec![(temp.into_temp_path(), dest.clone())],
        };

        persist_outputs(staged).expect("persist_outputs must replace read-only Windows file");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new-bytes");
        assert_eq!(std::fs::read(&store_blob).unwrap(), b"old-readonly");
        assert!(
            std::fs::metadata(&store_blob)
                .unwrap()
                .permissions()
                .readonly(),
            "shared store blob must stay read-only"
        );
    }

    #[test]
    fn persist_outputs_rolls_back_readonly_hardlink_without_mutating_store_blob_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let store_blob = root.path().join("store-blob");
        write_readonly(&store_blob, b"immutable-cache-object");

        let staging = tempfile::tempdir_in(root.path()).unwrap();
        let first_staged_path = staging.path().join("first-staged");
        std::fs::hard_link(&store_blob, &first_staged_path).unwrap();
        let first_temp = tempfile::TempPath::try_from_path(first_staged_path).unwrap();
        let first_dest = root.path().join("first.rlib");

        let mut second_temp = tempfile::NamedTempFile::new_in(staging.path()).unwrap();
        std::io::Write::write_all(&mut second_temp, b"second").unwrap();
        let second_dest = root.path().join("missing-dir").join("second.rlib");

        let staged = StagedOutputs {
            directory: staging,
            files: vec![
                (first_temp, first_dest.clone()),
                (second_temp.into_temp_path(), second_dest),
            ],
        };

        assert!(
            persist_outputs(staged).is_err(),
            "persist_outputs must fail when a later destination cannot be persisted"
        );
        assert!(
            !first_dest.exists(),
            "first read-only hard-linked output must be rolled back"
        );
        assert_eq!(
            std::fs::read(&store_blob).unwrap(),
            b"immutable-cache-object"
        );
        assert!(
            std::fs::metadata(&store_blob)
                .unwrap()
                .permissions()
                .readonly(),
            "shared store blob must stay read-only after rollback"
        );
    }
}
