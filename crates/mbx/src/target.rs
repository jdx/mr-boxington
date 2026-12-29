//! Managed target directories.
//!
//! Cargo puts build outputs in `<workspace>/target`, which means a checkout's
//! outputs live and die with the checkout, and nothing but `rm -rf` ever
//! reclaims them. A managed target directory moves them under a root mbx owns,
//! keyed by the checkout that builds there, and leaves a symlink behind so the
//! paths people type still work.
//!
//! What that buys is collection. A target directory whose checkout no longer
//! exists is unambiguous garbage -- nothing can ever ask for it again -- and it
//! is usually the largest thing on the disk by an order of magnitude. It costs
//! nothing in cache hits: the shim maps the target directory to `${target}`
//! before anything else, so an action keys the same wherever its outputs land.
//!
//! ```text
//! <root>/v1/<digest of the workspace root>/       the target directory itself
//! <root>/v1/<digest of the workspace root>.json   which checkout it belongs to
//! <root>/v1/<digest of the workspace root>.lock   held shared by every command using the directory
//! ```
//!
//! The record sits beside the directory rather than inside it because `cargo
//! clean` empties the directory, and a target directory nothing can trace back
//! to a checkout could never be collected.
//!
//! The lock file is the view's usage lease. Every `mbx cargo` command that may
//! use the directory holds it shared from before placement until the command
//! exits, which covers tests, benchmarks and the program `cargo run` starts as
//! well as compilation. Collection and `mbx clean` must take it exclusively,
//! without waiting, before they move a directory aside, so a view in use is
//! never removed. The file sits beside the directory for the same reason as
//! the record, and because Windows refuses to rename a directory while a file
//! inside it is open. Unlinking it while a command has opened it but not yet
//! locked it would let that command lock a file nobody else can find, so every
//! command holds `<root>/v1/.coordination` shared from before it opens a lock
//! file until it has locked it. Collection removes the lock file of a view
//! whose directory and record are both gone only while holding that file
//! exclusively, and only after taking the lock file itself exclusively
//! (`prune_unused_locks`). Cargo's own `.cargo-lock` and the record refresh at
//! placement still count as in use, for a build that runs Cargo directly
//! through the `target` link and so takes no lease. A program started from
//! `target/` by hand takes none either; a budget collection finds it by
//! asking the operating system which processes run, map or hold open files
//! inside a view (see `crate::target_processes`).

use crate::config::Config;
use crate::disk_usage::{Ledger, Removal};
use jdx_err::{Context, Result};
use mbx_cache_core::CacheDigest;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const VIEWS_DIR: &str = "v1";
/// Marks a view moved aside for removal; never part of a view's own name,
/// which is a bare hex digest.
pub(crate) const REMOVAL_SUFFIX: &str = ".removing-";
const VIEW_RECORD_VERSION: u8 = 1;
/// How recently a view's record must have been refreshed for collection to
/// treat a build as having just claimed it. Records carry whole seconds, so a
/// refresh in the same second as the selection is invisible to a comparison;
/// a record this fresh is a build starting, whatever the selection said.
const RECENTLY_CLAIMED: u64 = 2;

/// The clock records and collection share: whole seconds since the epoch.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or_default()
}

/// Which checkout a managed target directory belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewRecord {
    version: u8,
    workspace_root: PathBuf,
    updated_secs: u64,
    /// The checkout's volume, when it is not the one this record is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
}

impl ViewRecord {
    /// Whether the checkout is still on disk, or may be on a volume that is
    /// not mounted now.
    fn checkout_is_live(&self, root: &Path) -> bool {
        crate::store::recorded_checkout_is_live(root, &self.workspace_root, self.volume.as_deref())
    }
}

/// Checkouts whose managed targets collection treats apart from the rest:
/// `target.keep` and `target.evict_first`.
///
/// An absolute entry names a directory and matches the checkouts at or under
/// it. A relative entry matches wherever its components appear together in a
/// checkout's path, so `.claude/worktrees` covers every checkout under a
/// `.claude/worktrees` directory in any repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Precedence {
    pub keep: Vec<PathBuf>,
    pub evict_first: Vec<PathBuf>,
}

/// Where one checkout's target stands in collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Standing {
    /// Over a budget, these go before any other.
    EvictFirst,
    Normal,
    /// Never collected for age or size, nor its unused units; only for its
    /// checkout being gone.
    Keep,
}

impl Precedence {
    pub(crate) fn standing(&self, workspace_root: &Path) -> Standing {
        self.standing_among(&[workspace_root])
    }

    /// Where a checkout known by several spellings stands: the deepest keep
    /// and the deepest evict entry across all of them, compared once, so the
    /// answer does not depend on which spelling still resolves.
    pub(crate) fn standing_among(&self, spellings: &[&Path]) -> Standing {
        if self.keep.is_empty() && self.evict_first.is_empty() {
            return Standing::Normal;
        }
        // Recorded as the build found it, which may be through a symlink the
        // configured entry was written without, or the other way round.
        let resolved: Vec<PathBuf> = spellings
            .iter()
            .filter_map(|spelling| std::fs::canonicalize(spelling).ok())
            .collect();
        let deepest = |entries: &[PathBuf]| {
            spellings
                .iter()
                .copied()
                .chain(resolved.iter().map(PathBuf::as_path))
                .filter_map(|spelling| deepest_match(entries, spelling))
                .max()
        };
        let keep = deepest(&self.keep);
        let evict = deepest(&self.evict_first);
        // The entry that names more of the path is the more deliberate one:
        // keeping `~/src/app` does not keep an agent's worktree under
        // `~/src/app/.claude/worktrees`, while keeping that one worktree by
        // name does. A tie keeps, since a wrong keep costs disk and a wrong
        // eviction costs a rebuild somebody asked not to have.
        match (keep, evict) {
            (Some(keep), Some(evict)) if evict > keep => Standing::EvictFirst,
            (Some(_), _) => Standing::Keep,
            (None, Some(_)) => Standing::EvictFirst,
            (None, None) => Standing::Normal,
        }
    }
}

/// How far into `workspace_root` the deepest of `entries` reaches, counted
/// in path components, then how many components that entry names; `None`
/// when none matches. The second breaks ties between entries that end at the
/// same place: `/src/app/.claude/worktrees` says more about a checkout there
/// than `worktrees` does.
fn deepest_match(entries: &[PathBuf], workspace_root: &Path) -> Option<(usize, usize)> {
    let components: Vec<_> = workspace_root.components().collect();
    entries
        .iter()
        .filter_map(|entry| {
            let wanted: Vec<_> = entry.components().collect();
            if wanted.is_empty() {
                return None;
            }
            if entry.is_absolute() {
                return components
                    .starts_with(&wanted)
                    .then_some((wanted.len(), wanted.len()));
            }
            components
                .windows(wanted.len())
                .rposition(|window| window == wanted.as_slice())
                .map(|start| (start + wanted.len(), wanted.len()))
        })
        .max()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ViewStats {
    /// Every managed target directory, those without a record included.
    pub views: u64,
    /// The part of `views` with no record beside it, so no checkout to
    /// collect them for: only an age or size limit removes these.
    pub untracked: u64,
    pub bytes: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    pub removed_views: u64,
    pub removed_bytes: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CollectionOutcome {
    pub removed_views: u64,
    pub removed_bytes: u64,
    pub removed_stale_views: u64,
    pub removed_live_views: u64,
    /// Directories with no record, removed by an age or size limit. Counted
    /// in `removed_views` and in neither of the two above.
    pub removed_untracked_views: u64,
    /// Selected for removal, then found in use by a running command, or
    /// claimed by a build that started after the selection was made.
    pub kept_active_views: u64,
    /// Units no build will use again, and crates' incremental state left
    /// behind, removed from target directories that were kept.
    pub removed_units: u64,
    /// Logical bytes of those units, not counted in `removed_bytes`, plus any
    /// an interrupted collection had already moved aside. The latter adds
    /// bytes without adding units.
    pub removed_unit_bytes: u64,
    /// The part of the removed bytes, whole directories and units together,
    /// whose files had no link outside the managed target directories, so the
    /// disk got it back. A file also linked from the store or anything else
    /// outside them stays on disk.
    pub released_bytes: u64,
    /// Files deleted, whatever they counted for: in removed directories and
    /// units, and in leftovers an interrupted collection moved aside.
    pub deleted_files: u64,
    pub remaining_bytes: u64,
    pub remaining_views: u64,
}

impl CollectionOutcome {
    /// Count one removed directory by why it was a candidate.
    fn count_removed(&mut self, live: bool, untracked: bool) {
        if untracked {
            self.removed_untracked_views += 1;
        } else if live {
            self.removed_live_views += 1;
        } else {
            self.removed_stale_views += 1;
        }
    }

    /// Logical bytes removed, whole directories and units together.
    pub(crate) fn freed_bytes(&self) -> u64 {
        self.removed_bytes.saturating_add(self.removed_unit_bytes)
    }

    /// Whether the collection deleted anything, a directory moved aside
    /// whose deletion then failed included.
    pub(crate) fn removed_anything(&self) -> bool {
        self.removed_views > 0 || self.removed_units > 0 || self.deleted_files > 0
    }

    /// Credit a deletion of whole directories, or of leftovers of them.
    fn credit_views(&mut self, removal: &Removal) {
        self.removed_bytes = self.removed_bytes.saturating_add(removal.release.logical);
        self.released_bytes = self.released_bytes.saturating_add(removal.release.physical);
        self.deleted_files = self.deleted_files.saturating_add(removal.deleted_files);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub managed: Option<PathBuf>,
    /// Present only when the old directory was actually removed.
    pub removed_bytes: Option<u64>,
}

/// What adopting an existing target directory produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AdoptionOutcome {
    /// The managed directory now holding the outputs; `None` when placement
    /// declined and the directory was put back where it was.
    pub managed: Option<PathBuf>,
    /// Logical bytes the adopted outputs occupy.
    pub adopted_bytes: u64,
}

/// An adoption that moved the outputs but could neither link them nor put them
/// back. Every other adoption failure leaves the outputs where they were.
#[derive(Debug)]
pub struct StrandedAdoption {
    /// Where the outputs now are.
    pub retained: PathBuf,
}

impl std::fmt::Display for StrandedAdoption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the old target directory was retained at {}",
            self.retained.display()
        )
    }
}

/// What removing one checkout's managed target directory did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// No managed target directory is recorded for the checkout.
    Missing,
    /// The directory, its record and the checkout's link were removed; the
    /// logical bytes the directory held.
    Removed(u64),
    /// A running command holds the view's lease, so nothing was removed.
    Active,
}

/// Held shared by commands using a view, and exclusively by a command that
/// replaces the view wholesale or collects it.
///
/// The lock is released when the value is dropped, including when the process
/// exits for any reason, so a command that crashes leaves nothing to clean up.
pub(crate) struct ViewLease {
    _file: std::fs::File,
}

impl ViewLease {
    /// Reserve a view exclusively without waiting for commands using it.
    pub(crate) fn reserve(root: &Path, workspace_root: &Path) -> Result<Option<Self>> {
        Ok(try_reserve_view(&view_dir(root, workspace_root)))
    }

    /// Take a shared lock on `<root>/v1/<digest>.lock`, waiting for it.
    ///
    /// Commands using a view share this lock. They wait while collection holds
    /// it exclusively to rename the view and remove its record, or for a whole
    /// prune pass over a live view. They also wait for `mbx cache import` to
    /// finish restoring workspace state or standalone `mbx adopt` to finish
    /// adopting outputs: each holds it exclusively for its whole operation.
    /// These reservations keep commands from using outputs while they are
    /// being moved, restored, or removed.
    pub(crate) fn acquire(root: &Path, workspace_root: &Path) -> Result<Self> {
        Self::share(&view_lock_path(&view_dir(root, workspace_root)))
    }

    /// Take a shared lock on the lock file at `path`, waiting for it.
    pub(crate) fn share(path: &Path) -> Result<Self> {
        let opened = open_gated_lock(path, true)
            .wrap_err_with(|| format!("could not open {}", path.display()))?
            .expect("waited for the gate");
        let locked = opened
            .file
            .lock_shared()
            .wrap_err_with(|| format!("could not lock {}", path.display()));
        let file = opened.finish();
        locked?;
        Ok(Self { _file: file })
    }

    /// Whether the lock file this lease holds is still the one at `path`,
    /// and not one removed from there since it was opened.
    #[cfg(unix)]
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        match (self._file.metadata(), std::fs::metadata(path)) {
            (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
            _ => false,
        }
    }
}

impl Drop for ViewLease {
    fn drop(&mut self) {
        // Closing the file would release the lock only if no other descriptor
        // refers to the same open file. A child this process forks inherits
        // every descriptor until it execs, and a lock on an inherited one
        // outlives the drop here. Unlocking explicitly ends the lease now, so
        // a collector or a replacement does not find the view in use by a
        // command that has already let it go.
        let _ = self._file.unlock();
    }
}

/// Whether a record exists for this checkout.
pub(crate) fn is_recorded(root: &Path, workspace_root: &Path) -> bool {
    view_record_path(root, workspace_root).exists()
}

/// List workspaces with readable managed target records.
pub(crate) fn workspaces(root: &Path) -> Result<Vec<PathBuf>> {
    let mut workspaces = Vec::new();
    for (record_path, _) in views(root)? {
        if let Some(record) = read_view_record(&record_path) {
            workspaces.push(record.workspace_root);
        }
    }
    Ok(workspaces)
}

/// `<root>/v1/<digest>.lock` for the view directory `<root>/v1/<digest>`.
fn view_lock_path(directory: &Path) -> PathBuf {
    directory.with_extension("lock")
}

/// Name of the file that coordinates opening lock files with removing them.
/// It has no extension, so nothing listing `.lock` files mistakes it for one.
const COORDINATION: &str = ".coordination";

/// A lock file opened for use, with the coordination lock held shared until
/// the lease on it has been taken (or given up on).
struct OpenedLock {
    file: std::fs::File,
    /// Absent when the coordination file could not be had; see
    /// [`open_gated_lock`].
    gate: Option<std::fs::File>,
}

impl OpenedLock {
    /// The lock file, once the caller has locked it or failed to.
    fn finish(self) -> std::fs::File {
        if let Some(gate) = &self.gate {
            let _ = gate.unlock();
        }
        self.file
    }
}

/// Open a view's lock file, creating it and its parent when missing.
///
/// Holds the directory's coordination file shared while it does, and hands it
/// back for the caller to release once its lock is taken: collection removes
/// an unused lock file only with that file held exclusively, so a file opened
/// here is never unlinked before it is locked.
///
/// Never truncated: the file holds nothing, and on Windows a write to a file
/// another process has locked fails.
fn open_gated_lock(path: &Path, wait: bool) -> std::io::Result<Option<OpenedLock>> {
    let parent = path.parent();
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    // A directory this process cannot create the coordination file in is one
    // it cannot create a lock file in either, so a lock opened without the
    // gate is one whose directory no other process can have gated for it. An
    // existing coordination file is used even when it can only be read, and one
    // that cannot be opened at all fails the open.
    let gate_path = parent.unwrap_or(Path::new(".")).join(COORDINATION);
    let gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&gate_path)
        // One this process may read but not write still takes a lock.
        .or_else(|_| std::fs::File::open(&gate_path));
    let gate = match gate {
        Ok(gate) => Some(gate),
        // A coordination file that exists and cannot be opened may still be
        // taken by a collector that can, so no lock is opened without it.
        Err(error) if std::fs::symlink_metadata(&gate_path).is_ok() => return Err(error),
        Err(_) => None,
    };
    if let Some(gate) = &gate {
        if wait {
            gate.lock_shared()?;
        } else {
            match gate.try_lock_shared() {
                Ok(()) => {}
                // A sweep is removing lock files. A caller that does not wait
                // for the view does not wait for that either.
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    Ok(Some(OpenedLock { file, gate }))
}

/// [`open_gated_lock`] for a caller that does not lock the file: the gate is
/// let go at once.
#[cfg(test)]
fn open_view_lock(path: &Path) -> std::io::Result<std::fs::File> {
    open_gated_lock(path, true).map(|opened| opened.expect("waited for").finish())
}

/// Remove the lock files of managed targets that no longer exist.
///
/// A lock file is unused when neither the view directory nor its record is
/// there. Each is removed with the coordination file held exclusively and the
/// lock file itself taken exclusively, both without waiting: anything else
/// holding either, or an error, leaves the file for the next sweep.
pub(crate) fn prune_unused_locks(root: &Path) {
    let directory = views_root(root);
    let Ok(listing) = std::fs::read_dir(&directory) else {
        return;
    };
    let candidates: Vec<PathBuf> = listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "lock"))
        .filter(|path| view_is_absent(path))
        .collect();
    if candidates.is_empty() {
        return;
    }
    let Ok(gate) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(COORDINATION))
    else {
        return;
    };
    if gate.try_lock().is_err() {
        return;
    }
    for path in candidates {
        // Judged again now that no command can be opening a lock file.
        if !view_is_absent(&path) {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        // Closed before the unlink: Windows may not remove an open file.
        let _ = file.unlock();
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
    let _ = gate.unlock();
}

/// Whether the view a lock file belongs to has neither directory nor record.
fn view_is_absent(lock: &Path) -> bool {
    let view = lock.with_extension("");
    matches!(
        std::fs::symlink_metadata(&view),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ) && matches!(
        std::fs::symlink_metadata(lock.with_extension("json")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Take a view's lease exclusively, without waiting.
///
/// The returned file holds the reservation until it is dropped. `None` means a
/// command is using the view, or that the lock could not be taken for another
/// reason; either way the view must be left alone.
fn try_reserve_view(directory: &Path) -> Option<ViewLease> {
    try_reserve_lock(&view_lock_path(directory), directory)
}

/// [`try_reserve_view`] for the lease of `directory` kept in the lock file at
/// `path`.
pub(crate) fn try_reserve_lock(path: &Path, directory: &Path) -> Option<ViewLease> {
    let opened = match open_gated_lock(path, false) {
        Ok(Some(opened)) => opened,
        // A sweep is pruning lock files; the view is left alone this time.
        Ok(None) => return None,
        Err(error) => {
            log::warn!(
                "could not tell whether {} is in use: {error}",
                directory.display()
            );
            return None;
        }
    };
    let locked = opened.file.try_lock();
    let file = opened.finish();
    match locked {
        Ok(()) => Some(ViewLease { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(error)) => {
            log::warn!(
                "could not tell whether {} is in use: {error}",
                directory.display()
            );
            None
        }
    }
}

/// Whether a command holds a view's lease, asked without changing anything.
///
/// For a dry run, which must not create the lock file: one that does not
/// exist is held by nobody. The exclusive lock a free file grants is let go
/// at once. A lock that cannot be checked counts as held, as it does for
/// [`try_reserve_view`], so the preview says what a real run would do.
fn view_in_use(directory: &Path) -> bool {
    lock_in_use(&view_lock_path(directory))
}

/// [`view_in_use`] for the lease kept in the lock file at `path`.
pub(crate) fn lock_in_use(path: &Path) -> bool {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    file.try_lock().is_err()
}

/// Move a view aside, in one step, for its files to be removed; returns the
/// path it now has.
///
/// A command that arrives after the rename finds no directory and places a
/// fresh one, the same as it would after the removal finished; a tree that is
/// half gone is never at a path a build can reach.
fn retire_view(directory: &Path) -> std::io::Result<PathBuf> {
    let aside = removal_path(directory);
    std::fs::rename(directory, &aside)?;
    Ok(aside)
}

// Try to keep a usable target path, but never sacrifice reclamation when
// replacement allocation fails: the next mbx build can recreate the directory.
fn retire_with_placeholder(
    directory: &Path,
    placeholder: bool,
    create: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let aside = retire_view(directory)?;
    if placeholder
        && let Err(error) = create(directory)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        log::warn!(
            "could not create target placeholder {}: {error}; continuing collection and retrying once the old outputs are gone",
            directory.display()
        );
    }
    Ok(aside)
}

// Reacquire ownership after deletion: a concurrent clean may have removed
// the record while the old outputs were being reclaimed.
fn retry_placeholder(directory: &Path, record_path: &Path) {
    if read_view_record(record_path).is_some()
        && let Some(_reservation) = try_reserve_view(directory)
        && read_view_record(record_path).is_some()
        && !directory.exists()
        && let Err(error) = std::fs::create_dir(directory)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        log::debug!(
            "could not create target placeholder {} after collection: {error}",
            directory.display()
        );
    }
}

/// Remove the `target` link in a checkout when it points at that checkout's
/// own managed view and the view is gone.
///
/// Collection removes a view but cannot remove the link inside a live
/// checkout, so the link is left dangling until the next build places the view
/// again. Cargo cannot create a directory through it, which fails a command
/// like `cargo clean -p` that has nothing to build. A link to anywhere else, or
/// to a view that still exists, is left alone. Returns whether a link was
/// removed.
pub fn remove_dangling_link(root: &Path, workspace_root: &Path) -> Result<bool> {
    let directory = view_dir(root, workspace_root);
    let link = workspace_root.join("target");
    if directory.try_exists()?
        || !std::fs::read_link(&link)
            .is_ok_and(|destination| same_link_target(&destination, &directory))
    {
        return Ok(false);
    }
    // A running command that holds the view's lease may be placing it again.
    let Some(_reservation) = try_reserve_view(&directory) else {
        return Ok(false);
    };
    // Re-read under the reservation: only the link this checkout's own view
    // owns may go, and a placement for another root could have replaced it.
    if directory.try_exists()?
        || !std::fs::read_link(&link)
            .is_ok_and(|destination| same_link_target(&destination, &directory))
    {
        return Ok(false);
    }
    match remove_link(&link) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Remove the managed target view owned by exactly one workspace.
///
/// A view a running command holds the lease on is left as it is, record and
/// link included.
pub fn remove_workspace(root: &Path, workspace_root: &Path) -> Result<RemoveOutcome> {
    let record_path = view_record_path(root, workspace_root);
    let Some(record) = read_view_record(&record_path) else {
        // Collection removes the record and directory but cannot remove a
        // link inside a live checkout. Let an explicit clean finish that job
        // once the destination is gone, without deleting an unrecorded view
        // that may still contain outputs.
        if remove_dangling_link(root, workspace_root)? {
            return Ok(RemoveOutcome::Removed(0));
        }
        return Ok(RemoveOutcome::Missing);
    };
    if record.workspace_root != workspace_root {
        return Ok(RemoveOutcome::Missing);
    }
    let directory = record_path.with_extension("");
    let Some(reservation) = try_reserve_view(&directory) else {
        return Ok(RemoveOutcome::Active);
    };
    // The directory, record and link all go while the reservation is held.
    // A command waiting for its lease then finds none of them and places the
    // checkout afresh; were the record removed after the reservation, it could
    // take the record that command had just written, leaving its new directory
    // untraceable. Only measuring and deleting the files come after the
    // release: both walk the whole tree, and a waiting command would otherwise
    // wait for the walk.
    let aside = match retire_view(&directory) {
        Ok(aside) => Some(aside),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    std::fs::remove_file(&record_path).or_else(|error| {
        (error.kind() == std::io::ErrorKind::NotFound)
            .then_some(())
            .ok_or(error)
    })?;
    let link = workspace_root.join("target");
    if std::fs::read_link(&link).is_ok_and(|destination| same_link_target(&destination, &directory))
    {
        remove_link(&link)?;
    }
    drop(reservation);
    let mut bytes = 0;
    if let Some(aside) = aside {
        // The moved directory is at no path a command looks at, so this is
        // nobody's wait. Without a record it is invisible to everything but
        // the next collection, which finishes removing it should this fail.
        bytes = tree_bytes(&aside);
        std::fs::remove_dir_all(&aside)
            .wrap_err_with(|| format!("could not remove {}", aside.display()))?;
    }
    Ok(RemoveOutcome::Removed(bytes))
}

/// Whether an interactive caller may offer to remove this target directory.
///
/// Match placement's eligibility rules exactly, then require a real directory.
/// The latter uses symlink metadata so a link to a directory is never offered
/// for recursive deletion.
pub fn can_remove_existing(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
) -> bool {
    config.target.views
        && !requested
        && target_dir == workspace_root.join("target")
        && std::fs::symlink_metadata(target_dir)
            .is_ok_and(|metadata| is_real_dir(target_dir, &metadata))
}

/// Replace a confirmed existing target directory without risking its outputs.
///
/// The old directory is first renamed into a temporary sibling on the same
/// filesystem. It is removed only after the managed link and record both
/// succeed; otherwise it is restored to its original path.
pub(crate) fn migrate_existing(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    lease: &ViewLease,
) -> Result<MigrationOutcome> {
    migrate_existing_with(config, workspace_root, target_dir, requested, || {
        place(config, workspace_root, target_dir, requested, lease)
    })
}

fn migrate_existing_with(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    place_target: impl FnOnce() -> Option<PathBuf>,
) -> Result<MigrationOutcome> {
    if !std::fs::symlink_metadata(target_dir)
        .is_ok_and(|metadata| is_real_dir(target_dir, &metadata))
    {
        jdx_err::bail!(
            "{} is no longer a real target directory, so it was not migrated",
            target_dir.display()
        );
    }
    if !can_remove_existing(config, workspace_root, target_dir, requested) {
        jdx_err::bail!("{} is not eligible for migration", target_dir.display());
    }

    let backup_root = tempfile::Builder::new()
        .prefix(".mbx-target-backup-")
        .tempdir_in(workspace_root)
        .wrap_err("could not create a temporary target backup")?;
    let backup = backup_root.path().join("target");
    std::fs::rename(target_dir, &backup)
        .wrap_err_with(|| format!("could not temporarily move {}", target_dir.display()))?;
    let old_bytes = tree_bytes(&backup);

    if let Some(managed) = place_target() {
        if let Err(error) = std::fs::remove_dir_all(&backup) {
            let retained = backup_root.keep().join("target");
            log::warn!(
                "the old target directory was retained at {}: {error}",
                retained.display()
            );
            return Ok(MigrationOutcome {
                managed: Some(managed),
                removed_bytes: None,
            });
        }
        return Ok(MigrationOutcome {
            managed: Some(managed),
            removed_bytes: Some(old_bytes),
        });
    }

    let managed = view_dir(&config.target.root, workspace_root);
    if let Err(error) = restore_backup(target_dir, &managed, &backup) {
        let retained = backup_root.keep().join("target");
        return Err(error).wrap_err_with(|| {
            format!(
                "the old target directory was retained at {}",
                retained.display()
            )
        });
    }
    Ok(MigrationOutcome::default())
}

/// Whether an existing target directory can be renamed into the managed root.
///
/// A rename cannot cross filesystems, and copying a target directory is not
/// worth the disk and time it would take, so a checkout on a different volume
/// from the managed root is offered removal instead of adoption. The nearest
/// existing ancestor of the view stands in for a root not created yet.
pub fn can_move_existing(config: &Config, workspace_root: &Path, target_dir: &Path) -> bool {
    let managed = view_dir(&config.target.root, workspace_root);
    managed
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .is_some_and(|existing| crate::store::same_filesystem_paths(target_dir, existing))
}

/// Move a confirmed existing target directory under the managed root, keeping
/// its outputs.
///
/// Cargo's own build locks prove no build is writing into the directory, and
/// holding them until the move keeps one from starting there meanwhile. The
/// directory is then renamed straight into the view and the link and record
/// are placed exactly as for a checkout that had no target directory, so at
/// no point does an empty view exist for a concurrent build to fill: a build
/// that starts after the move finds the outputs already there and the link
/// it would have made itself. Cargo keeps addressing the outputs through the
/// `target` link, so nothing recompiles. If placement declines, the directory
/// goes back where it was.
pub(crate) fn adopt_existing(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    lease: &ViewLease,
) -> Result<AdoptionOutcome> {
    adopt_existing_with(
        config,
        workspace_root,
        target_dir,
        requested,
        || place(config, workspace_root, target_dir, requested, lease),
        lease,
    )
}

fn adopt_existing_with(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    place_target: impl FnOnce() -> Option<PathBuf>,
    _lease: &ViewLease,
) -> Result<AdoptionOutcome> {
    if !std::fs::symlink_metadata(target_dir)
        .is_ok_and(|metadata| is_real_dir(target_dir, &metadata))
    {
        jdx_err::bail!(
            "{} is no longer a real target directory, so it was not adopted",
            target_dir.display()
        );
    }
    if !can_remove_existing(config, workspace_root, target_dir, requested) {
        jdx_err::bail!("{} is not eligible for adoption", target_dir.display());
    }
    if !can_move_existing(config, workspace_root, target_dir) {
        jdx_err::bail!(
            "{} is not on the same filesystem as the managed target root {}, so it was not adopted",
            target_dir.display(),
            config.target.root.display()
        );
    }
    // A build with views off recorded this directory as one mbx does not
    // manage. A collection cleaning it holds Cargo's locks as a build does,
    // and the directory's lease with them, so asking for the lease waits for
    // it to finish. A command with views off that is still running a test or
    // a program from here holds the lease long after Cargo's lock, and the
    // directory stays where that command expects it. Held alone until the
    // directory has moved, the lease keeps the next collection out: Cargo's
    // locks are let go before the rename, and a collection that started then
    // would remove by a path that has come to lead into the view.
    let Ok(_plain_lease) = crate::target_plain::lease_alone(&config.target.root, target_dir) else {
        jdx_err::bail!(
            "another command is using {}, so it was not adopted",
            target_dir.display()
        );
    };
    // A build writing here would keep writing at this path after the rename,
    // with nothing at it any more.
    let Some(build_locks) = cargo_locks(target_dir)? else {
        jdx_err::bail!(
            "Cargo is using {}, so it was not adopted",
            target_dir.display()
        );
    };
    let adopted_bytes = tree_bytes(target_dir);
    let managed = view_dir(&config.target.root, workspace_root);
    if let Some(parent) = managed.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("could not create {}", parent.display()))?;
    }
    // Recorded before the outputs move, as placement records before it
    // creates a directory: a view must never exist that collection cannot
    // trace to its checkout.
    let record_path = view_record_path(&config.target.root, workspace_root);
    let previous_record = read_record_state(&record_path)?;
    record_view(&config.target.root, workspace_root)?;
    // Held no further: an open handle inside the directory makes Windows
    // refuse to rename it.
    drop(build_locks);
    if let Err(error) = move_into_view(target_dir, &managed) {
        if let Err(restore_error) = restore_record_state(&record_path, previous_record) {
            log::warn!("the target record was not rolled back: {restore_error}");
        }
        return Err(error);
    }
    if let Some(placed) = place_target() {
        return Ok(AdoptionOutcome {
            managed: Some(placed),
            adopted_bytes,
        });
    }
    // Placement declined and undid its own link, so the original path is free
    // again unless something else took it.
    let restore = (|| -> Result<()> {
        match std::fs::symlink_metadata(target_dir) {
            Ok(_) => jdx_err::bail!(
                "{} was occupied while restoring the old target directory",
                target_dir.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).wrap_err("could not inspect the failed adoption"),
        }
        std::fs::rename(&managed, target_dir)
            .wrap_err_with(|| format!("could not restore {}", target_dir.display()))?;
        restore_record_state(&record_path, previous_record)
    })();
    match restore {
        Ok(()) => Ok(AdoptionOutcome::default()),
        Err(error) => Err(error.wrap_err(StrandedAdoption { retained: managed })),
    }
}

/// Rename a target directory into its view.
///
/// A POSIX rename replaces an empty directory in one step. Windows refuses
/// that, so an empty view is removed first; a view that is not empty holds
/// outputs this call was never asked to replace, and the failure is reported
/// before anything has moved.
fn move_into_view(target_dir: &Path, managed: &Path) -> Result<()> {
    let refused = match std::fs::rename(target_dir, managed) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if std::fs::symlink_metadata(managed).is_err() {
        // Nothing stood in the way, so the refusal is the rename's own.
        return Err(refused)
            .wrap_err_with(|| format!("could not move the outputs into {}", managed.display()));
    }
    std::fs::remove_dir(managed).wrap_err_with(|| {
        format!(
            "could not replace the managed target directory {}",
            managed.display()
        )
    })?;
    std::fs::rename(target_dir, managed)
        .wrap_err_with(|| format!("could not move the outputs into {}", managed.display()))
}

/// Put a backed-up target directory back at its original path, removing the
/// link a failed placement may have left there.
fn restore_backup(target_dir: &Path, managed: &Path, backup: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target_dir) {
        Ok(metadata)
            if is_directory_link(target_dir, &metadata)
                && std::fs::read_link(target_dir)
                    .is_ok_and(|link| same_link_target(&link, managed)) =>
        {
            remove_link(target_dir).wrap_err("could not remove the failed managed link")?;
        }
        Ok(_) => jdx_err::bail!(
            "{} was occupied while restoring the old target directory",
            target_dir.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).wrap_err("could not inspect the failed migration"),
    }
    std::fs::rename(backup, target_dir)
        .wrap_err_with(|| format!("could not restore {}", target_dir.display()))
}

/// Whether placement could use the managed root, without changing any paths.
/// Locks or a later filesystem error can still make placement decline.
pub(crate) fn placement_candidate(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
) -> bool {
    if !config.target.views || requested || target_dir != workspace_root.join("target") {
        return false;
    }
    let managed = view_dir(&config.target.root, workspace_root);
    match std::fs::read_link(target_dir) {
        Ok(existing) => {
            same_link_target(&existing, &managed)
                || replaceable_managed_link(&existing, &managed, workspace_root)
        }
        Err(_) => !target_dir.exists(),
    }
}

/// Where this checkout's outputs should be written, if mbx is placing them.
///
/// `None` leaves cargo's own answer alone, and every reason for that is a
/// reason not to be clever:
///
/// - the feature was explicitly turned off;
/// - a flag or the environment named the target directory, so moving it would
///   be overriding the person who said where it goes. This is asked separately
///   from where the directory actually is, because `--target-dir target` names
///   the default location and still means the caller chose it -- and cargo
///   prefers that flag over the `CARGO_TARGET_DIR` placement would set, so
///   relocating anyway leaves cargo writing one place while the shim maps
///   another and the build quietly stops using the cache at all;
/// - the target directory is not the one cargo would have picked by default,
///   which means a cargo configuration named it;
/// - `<workspace>/target` is a real directory, which is somebody's build
///   outputs. Replacing it with a link would strand them, and deleting it is
///   not this function's business.
pub(crate) fn place(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    lease: &ViewLease,
) -> Option<PathBuf> {
    place_with(config, workspace_root, target_dir, requested, lease, || {})
}

fn place_with(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    requested: bool,
    _lease: &ViewLease,
    before_prepare: impl FnOnce(),
) -> Option<PathBuf> {
    if !config.target.views {
        return None;
    }
    if requested {
        log::debug!(
            "leaving the target directory at {} where it was asked for",
            target_dir.display()
        );
        return None;
    }
    if target_dir != workspace_root.join("target") {
        log::debug!(
            "leaving the target directory at {} where it was asked for",
            target_dir.display()
        );
        return None;
    }
    let managed = view_dir(&config.target.root, workspace_root);
    if !managed.is_absolute() {
        // This path becomes the shim's `${target}` mapping, and the shim runs
        // with cargo's working directory rather than this one, so a relative
        // one would map nothing and bypass the cache for the whole build.
        log::warn!(
            "the managed target directory {} is not absolute, so the target directory was left alone",
            managed.display()
        );
        return None;
    }
    // Cargo keeps its build lock in the old view, and a command using it holds
    // its lease. Hold both across the link swap, or leave the view alone if a
    // command is still using it. Merely changing the link can strand Cargo's
    // resolved diagnostic-output paths.
    let mut build_locks = match lock_replaced_view(target_dir, &managed, workspace_root) {
        Ok(locks) => locks,
        Err(error) => {
            log::debug!("leaving the managed target directory in place: {error:#}");
            return None;
        }
    };
    // The link is what decides whether placement happens at all, so it goes
    // first and nothing is written until it is in place. A refusal has to leave
    // no trace: an unused directory and record would be counted and reported
    // for a checkout nothing manages, and worse, a refusal must not disturb a
    // record an earlier placement wrote -- the directory that one names may be
    // full of outputs, and the record is the only thing that can trace it.
    let link = match link_view(target_dir, &managed, workspace_root) {
        Ok(link) => link,
        Err(error) => {
            // Placement is best-effort: existing build outputs, a custom
            // link, or a platform that cannot create the link are all normal
            // reasons to let cargo keep its own target directory. This was a
            // warning while managed targets were opt-in, but would become
            // noise on every existing checkout now that they are the default.
            log::debug!("{error}");
            return None;
        }
    };
    let record_path = view_record_path(&config.target.root, workspace_root);
    let previous_record = match read_record_state(&record_path) {
        Ok(record) => record,
        Err(error) => {
            log::warn!("the existing target record could not be preserved: {error}");
            if let Err(error) = rollback_link(target_dir, &link) {
                log::warn!(
                    "the unused link {} was not rolled back: {error}",
                    target_dir.display()
                );
            }
            return None;
        }
    };
    // Recorded before the directory exists, so a directory can never exist that
    // `prune` has no way to see.
    if let Err(error) = record_view(&config.target.root, workspace_root) {
        log::warn!("the managed target directory was not recorded: {error}");
        // Undo this call's own link and nothing else. Left behind it would
        // redirect every later build into a directory no record names. A link
        // replaced during recovery goes back to its previous managed view.
        if let Err(error) = rollback_link(target_dir, &link) {
            log::warn!(
                "the unused link {} was not rolled back: {error}",
                target_dir.display()
            );
        }
        return None;
    }
    // Cargo's locks live inside the old view, so their open handles must go
    // before Windows can rename it. Keep the sibling reservation until the
    // old view and its record have both been replaced.
    build_locks.release_cargo();
    before_prepare();
    // Cargo would create this itself on the way to writing in it. Doing it here
    // keeps the link from dangling in the meantime, which is what someone
    // listing the workspace would see.
    if let Err(error) = prepare_view(&managed, &link) {
        log::warn!(
            "the managed target directory {} was not prepared: {error}",
            managed.display()
        );
        // A newly created link is the migration path: nothing used it before
        // this attempt, so both the link and record can be rolled back and an
        // existing target backup can be restored. Replacing an older managed
        // view may already have moved its directory, so keep the established
        // link and record in that recovery case.
        if matches!(&link, Link::Created) {
            match rollback_link(target_dir, &link) {
                Ok(()) => {
                    if let Err(error) = restore_record_state(&record_path, previous_record) {
                        log::warn!("the target record was not rolled back: {error}");
                    }
                }
                Err(error) => log::warn!(
                    "the unused link {} was not rolled back: {error}",
                    target_dir.display()
                ),
            }
            return None;
        }
    }
    if let Err(error) = ignore_managed_link(workspace_root, target_dir) {
        // Git integration is a courtesy, not a condition of placing build
        // outputs. A checkout with unusual metadata must still be buildable.
        log::debug!("the managed target link was not excluded from Git: {error:#}");
    }
    Some(managed)
}

/// Keep the managed link out of `git status` without changing tracked files.
///
/// Git gives directory-only patterns such as `target/` different semantics
/// for a symlink, so the pattern that ignored Cargo's directory stops matching
/// after placement. The repository-local exclude file is the right place for
/// mbx's implementation detail: it applies to this checkout while leaving the
/// project's `.gitignore` untouched.
fn ignore_managed_link(workspace_root: &Path, target_dir: &Path) -> Result<()> {
    if target_dir == workspace_root.join("target") && target_explicitly_ignored(workspace_root) {
        return Ok(());
    }
    let ignored = Command::new("git")
        .current_dir(workspace_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .args(["check-ignore", "--quiet", "--no-index", "--"])
        .arg(target_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if ignored.is_ok_and(|status| status.success()) {
        return Ok(());
    }

    let paths = Command::new("git")
        .current_dir(workspace_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .args([
            "rev-parse",
            "--show-prefix",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ])
        .output()
        .wrap_err("could not locate the Git repository")?;
    if !paths.status.success() {
        jdx_err::bail!("the workspace is not in a Git repository");
    }
    let paths = String::from_utf8(paths.stdout).wrap_err("Git returned non-UTF-8 paths")?;
    let mut paths = paths
        .split_terminator('\n')
        .map(|path| path.trim_end_matches('\r'));
    let prefix = PathBuf::from(
        paths
            .next()
            .ok_or_else(|| jdx_err::err!("Git did not report the workspace prefix"))?,
    );
    let exclude = PathBuf::from(
        paths
            .next()
            .ok_or_else(|| jdx_err::err!("Git did not report its exclude file"))?,
    );
    // Git may resolve a symlinked spelling of the worktree (notably `/var` to
    // `/private/var` on macOS). Its own prefix is stable across that boundary;
    // combine it with the part we know relative to Cargo's workspace instead
    // of trying to strip two differently spelled absolute roots.
    let relative = prefix.join(
        target_dir
            .strip_prefix(workspace_root)
            .wrap_err("the target link is outside the Cargo workspace")?,
    );
    let pattern = format!("/{}", gitignore_path(&relative)?);

    let existing = std::fs::read(&exclude).unwrap_or_default();
    if existing
        .split(|byte| *byte == b'\n')
        .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == pattern.as_bytes())
    {
        return Ok(());
    }
    if let Some(parent) = exclude.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)?;
    let mut addition = Vec::with_capacity(pattern.len() + 2);
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        addition.push(b'\n');
    }
    writeln!(addition, "{pattern}")?;
    file.write_all(&addition)?;
    Ok(())
}

// Only prove a literal match in the closest .gitignore. Leave directory
// patterns, negated globs and anything ambiguous to Git.
fn target_explicitly_ignored(workspace: &Path) -> bool {
    let path = workspace.join(".gitignore");
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 64 * 1024)
    {
        return false;
    }
    let Ok(rules) = std::fs::read_to_string(path) else {
        return false;
    };
    for rule in rules.lines().rev() {
        if matches!(rule, "/target" | "target") {
            return true;
        }
        if negation_may_match_target(rule) {
            return false;
        }
    }
    false
}

/// Whether a `.gitignore` rule is a `!` negation that could plausibly match
/// `target`, so we must defer to `git check-ignore`.
///
/// A negation is skipped only when it has no backslash escapes and its
/// normalized first path segment is a non-empty literal (no glob characters
/// `*`, `?`, `[`, `]`, and not `.` or `..`) that differs from `"target"` even
/// case-insensitively.
fn negation_may_match_target(rule: &str) -> bool {
    let Some(pattern) = rule.strip_prefix('!') else {
        return false;
    };
    if pattern.contains('\\') {
        return true;
    }
    let pattern = pattern.trim_end_matches([' ', '\r']);
    let rest = pattern.strip_prefix('/').unwrap_or(pattern);
    let first = rest.split('/').next().unwrap_or("");
    first.is_empty()
        || matches!(first, "." | "..")
        || first.contains(['*', '?', '[', ']'])
        || first.eq_ignore_ascii_case("target")
}

fn gitignore_path(path: &Path) -> Result<String> {
    let path = path.to_string_lossy().replace('\\', "/");
    if path.contains(['\n', '\r']) {
        jdx_err::bail!("the target path contains a newline");
    }
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '\\' | '*' | '?' | '[' | ']' | '#' | '!') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    Ok(escaped)
}

/// Whether a link had to be made, or was already pointing the right way.
enum Link {
    Existing,
    Created,
    Replaced(PathBuf),
}

/// The locks that keep an outdated view unused while placement replaces it.
#[derive(Default)]
struct ReplacedViewLocks {
    /// Cargo's build locks in the old view.
    _cargo: CargoLocks,
    /// The old view's lease, held exclusively.
    _reservation: Option<ViewLease>,
}

impl ReplacedViewLocks {
    fn release_cargo(&mut self) {
        self._cargo.clear();
    }
}

/// Lock the outdated view the checkout's link still points at, or fail when
/// anything is using it.
///
/// Cargo's lock is in `<profile>/.cargo-lock`, or
/// `<target-triple>/<profile>/.cargo-lock` for cross-compilation. Do not follow
/// symlinks into arbitrary directories while inspecting the managed view.
/// Cargo's lock covers only compilation, so the old view's lease is taken as
/// well: a test or program another command started from the old view may
/// still be running.
fn lock_replaced_view(
    target_dir: &Path,
    managed: &Path,
    workspace_root: &Path,
) -> Result<ReplacedViewLocks> {
    let Ok(existing) = std::fs::read_link(target_dir) else {
        return Ok(ReplacedViewLocks::default());
    };
    if same_link_target(&existing, managed)
        || !replaceable_managed_link(&existing, managed, workspace_root)
        || !existing.parent().is_some_and(Path::exists)
    {
        return Ok(ReplacedViewLocks::default());
    }
    let cargo = if existing.exists() {
        let Some(cargo) = cargo_locks(&existing)? else {
            jdx_err::bail!("Cargo is using {}", existing.display());
        };
        cargo
    } else {
        Vec::new()
    };
    let Some(reservation) = try_reserve_view(&existing) else {
        jdx_err::bail!("a command is using {}", existing.display());
    };
    Ok(ReplacedViewLocks {
        _cargo: cargo,
        _reservation: Some(reservation),
    })
}

/// Acquired locks paired with the profiles they actually protect.
pub(crate) type CargoLocks = Vec<(PathBuf, fslock::LockFile)>;

/// Take every Cargo lock in a target directory, or report that one is held.
///
/// `None` means a build is running there. The locks come back held for the
/// caller that needs them held, such as a migration that replaces the view;
/// collection only asks and lets them go.
///
/// Cargo's lock is `<profile>/.cargo-lock`, or
/// `<target-triple>/<profile>/.cargo-lock` when cross-compiling, and an
/// editor's target directory nested one level down repeats that shape, so the
/// walk goes three levels deep. A directory holding a lock is a profile, and
/// the output directories Cargo fills a profile with hold thousands of entries
/// and never a lock, so those are not entered. The same names above a lock
/// are entered: a custom profile may be called `deps`.
pub(crate) fn cargo_locks(directory: &Path) -> Result<Option<CargoLocks>> {
    let mut pending = vec![(directory.to_path_buf(), 0)];
    let mut locks = Vec::new();
    while let Some((directory, depth)) = pending.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            // A directory that vanished under the walk holds no lock.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut is_profile = false;
        let mut children = Vec::new();
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() && entry.file_name() == ".cargo-lock" {
                let mut lock = fslock::LockFile::open(&entry.path())?;
                if !lock.try_lock()? {
                    return Ok(None);
                }
                locks.push((directory.clone(), lock));
                is_profile = true;
            } else if kind.is_dir() && depth < 3 {
                children.push((entry.file_name(), entry.path()));
            }
        }
        for (name, path) in children {
            if is_profile && is_profile_output_dir(&name) {
                continue;
            }
            pending.push((path, depth + 1));
        }
    }
    Ok(Some(locks))
}

/// Whether a directory name is one Cargo creates inside a profile directory
/// for outputs, beside the lock rather than above one.
pub(crate) fn is_profile_output_dir(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some("deps" | "build" | "incremental" | "examples" | ".fingerprint" | "doc")
    )
}

/// Point `target_dir` at `managed` so the paths people type keep working.
///
/// A missing link is not fatal on its own -- cargo is told where to write
/// either way -- but it is refused rather than forced when something real is
/// already there. Windows falls back to an NTFS junction when it refuses a
/// symlink for lack of privilege.
fn link_view(target_dir: &Path, managed: &Path, workspace_root: &Path) -> Result<Link> {
    link_view_with(target_dir, managed, workspace_root, || {})
}

fn link_view_with(
    target_dir: &Path,
    managed: &Path,
    workspace_root: &Path,
    before_link: impl FnOnce(),
) -> Result<Link> {
    let replaced = match std::fs::read_link(target_dir) {
        // Already pointing where it should. Re-linking would race a concurrent
        // build for no gain.
        Ok(existing) if same_link_target(&existing, managed) => return Ok(Link::Existing),
        Ok(existing) if replaceable_managed_link(&existing, managed, workspace_root) => {
            // This is one of our links, but no longer the view this checkout
            // should use. That happens after a checkout moves, its old view is
            // pruned, or the configured target root changes.
            remove_link(target_dir).wrap_err_with(|| {
                format!(
                    "could not replace the outdated managed target link {}",
                    target_dir.display()
                )
            })?;
            Some(existing)
        }
        Ok(existing) => {
            jdx_err::bail!(
                "{} already links to {}, so it was left alone",
                target_dir.display(),
                existing.display()
            );
        }
        Err(_) if target_dir.exists() => {
            jdx_err::bail!(
                "{} is a real directory holding build outputs, so it was left alone; remove it to use a managed target directory",
                target_dir.display()
            );
        }
        Err(_) => None,
    };
    before_link();
    if let Err(error) = symlink_dir(managed, target_dir) {
        if error.kind() == std::io::ErrorKind::AlreadyExists
            && std::fs::read_link(target_dir)
                .is_ok_and(|destination| same_link_target(&destination, managed))
        {
            return Ok(Link::Existing);
        }
        if let Some(previous) = replaced
            && let Err(restore_error) = symlink_dir(&previous, target_dir)
        {
            jdx_err::bail!(
                "could not link {} to a managed target directory: {error}; its previous managed link could not be restored: {restore_error}",
                target_dir.display()
            );
        }
        return Err(error).wrap_err_with(|| {
            format!(
                "could not link {} to a managed target directory",
                target_dir.display()
            )
        });
    }
    Ok(replaced.map_or(Link::Created, Link::Replaced))
}

/// Put a link back the way it was before this placement attempt.
fn rollback_link(target_dir: &Path, link: &Link) -> Result<()> {
    match link {
        Link::Existing => Ok(()),
        Link::Created => remove_link(target_dir).map_err(Into::into),
        Link::Replaced(previous) => {
            remove_link(target_dir)?;
            symlink_dir(previous, target_dir).wrap_err("could not restore the previous link")
        }
    }
}

/// Create a new view, carrying forward and retiring an outdated one.
fn prepare_view(managed: &Path, link: &Link) -> Result<()> {
    let Link::Replaced(previous) = link else {
        return std::fs::create_dir_all(managed).map_err(Into::into);
    };
    match std::fs::rename(previous, managed) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(managed)?;
        }
        Err(_) => {
            // A root can cross filesystems, where rename cannot carry the old
            // view forward. Establish the new view before retiring the old
            // one; a rebuild is preferable to an orphan nothing will scan.
            std::fs::create_dir_all(managed)?;
            std::fs::remove_dir_all(previous).wrap_err_with(|| {
                format!(
                    "could not retire the old target view {}",
                    previous.display()
                )
            })?;
        }
    }
    let record = previous.with_extension("json");
    if let Err(error) = std::fs::remove_file(&record)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).wrap_err_with(|| {
            format!(
                "could not retire the old target record {}",
                record.display()
            )
        });
    }
    Ok(())
}

/// Whether a link target is a view mbx previously placed.
///
/// A view still carrying its record proves ownership directly. A pruned view
/// has lost that record and directory, so its digest-shaped path under the
/// configured views root is the remaining evidence. Other symlinks are never
/// replaced, including dangling ones.
fn replaceable_managed_link(existing: &Path, managed: &Path, workspace_root: &Path) -> bool {
    let Some(name) = existing.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !mbx_cache_core::is_task_identity(name) {
        return false;
    }
    if let Some(record) = read_view_record(&existing.with_extension("json"))
        && view_key(&record.workspace_root) == name
    {
        return record.workspace_root == workspace_root
            || !record.checkout_is_live(managed.parent().unwrap_or(managed));
    }
    // A collector removes the record and directory together. With neither
    // left, a digest-shaped dangling link under this root is safe to recover;
    // a directory with a missing or corrupt record is not evidence of ours to
    // move, and uncertainty must leave it alone.
    existing
        .parent()
        .zip(managed.parent())
        .is_some_and(|(existing_parent, managed_parent)| {
            same_link_target(existing_parent, managed_parent)
        })
        && matches!(existing.try_exists(), Ok(false))
}

/// Unlink a directory symlink or junction without following it.
///
/// Windows unlinks one with `remove_dir` -- it removes the link, never what the
/// link points at -- while `remove_file` refuses. Unix is the other way round.
fn remove_link(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::fs::remove_dir(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)
    }
}

/// Whether `metadata` describes a symlink (or, on Windows, a directory
/// junction). On Windows, unrelated reparse points such as cloud-files
/// placeholders also carry `FILE_ATTRIBUTE_REPARSE_POINT`, so we confirm with
/// `std::fs::read_link(path)`, which succeeds only for symlinks and mount
/// points (`IO_REPARSE_TAG_SYMLINK` / `IO_REPARSE_TAG_MOUNT_POINT`).
pub(crate) fn is_directory_link(path: &Path, metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_type().is_symlink()
            || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && std::fs::read_link(path).is_ok())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        metadata.file_type().is_symlink()
    }
}

/// Whether `metadata` from `symlink_metadata` describes a real directory
/// rather than a symlink or Windows NTFS junction.
///
/// On Windows, `symlink_metadata(junction).is_dir()` is `true` while
/// `is_symlink()` is `false`, so callers checking for an ordinary directory
/// must exclude directory links while leaving unrelated reparse-point
/// directories (such as cloud-files placeholders) intact.
pub(crate) fn is_real_dir(path: &Path, metadata: &std::fs::Metadata) -> bool {
    metadata.is_dir() && !is_directory_link(path, metadata)
}

/// Whether two link target paths refer to the same location.
///
/// On Windows, `std::fs::read_link` on a junction can return a `\\?\` verbatim
/// prefix (or differ in drive/path case) relative to the plain path passed when
/// creating the junction.
fn same_link_target(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let a_utf16: Vec<u16> = a.as_os_str().encode_wide().collect();
        let b_utf16: Vec<u16> = b.as_os_str().encode_wide().collect();
        same_windows_path_utf16(&a_utf16, &b_utf16)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(any(windows, test))]
fn same_windows_path_utf16(a: &[u16], b: &[u16]) -> bool {
    normalize_windows_path_utf16(a) == normalize_windows_path_utf16(b)
}

#[cfg(any(windows, test))]
fn normalize_windows_path_utf16(units: &[u16]) -> Vec<u16> {
    let mut normalized: Vec<u16> = units
        .iter()
        .map(|&unit| {
            let unit = if unit == b'/' as u16 {
                b'\\' as u16
            } else {
                unit
            };
            if (b'A' as u16..=b'Z' as u16).contains(&unit) {
                unit + (b'a' - b'A') as u16
            } else {
                unit
            }
        })
        .collect();
    if starts_with_ascii_ignore_case(&normalized, br"\\?\UNC\")
        || starts_with_ascii_ignore_case(&normalized, br"\??\UNC\")
    {
        let mut unc = vec![b'\\' as u16, b'\\' as u16];
        unc.extend_from_slice(&normalized[8..]);
        normalized = unc;
    } else if starts_with_ascii_ignore_case(&normalized, br"\\?\")
        || starts_with_ascii_ignore_case(&normalized, br"\??\")
    {
        normalized = normalized[4..].to_vec();
    }
    while normalized.len() > 3 && normalized.last() == Some(&(b'\\' as u16)) {
        normalized.pop();
    }
    normalized
}

#[cfg(unix)]
fn symlink_dir(source: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, link)
}

#[cfg(windows)]
fn symlink_dir(source: &Path, link: &Path) -> std::io::Result<()> {
    let result = std::os::windows::fs::symlink_dir(source, link);
    junction_on_privilege_error(source, link, result)
}

#[cfg(windows)]
fn junction_on_privilege_error(
    source: &Path,
    link: &Path,
    result: std::io::Result<()>,
) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    match result {
        Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) => {}
        result => return result,
    }

    // Stage the reparse point on the same volume. A failed junction creation
    // can leave an ordinary directory behind, and a concurrent build must
    // never see that directory at the final target path.
    let parent = link
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let staging = tempfile::Builder::new()
        .prefix(".mbx-target-link-")
        .tempdir_in(parent.unwrap_or_else(|| Path::new(".")))?;
    let staged_link = staging.path().join("link");
    create_junction(source, &staged_link)?;
    if let Err(error) = move_without_replacing(&staged_link, link) {
        let _ = remove_link(&staged_link);
        return Err(error);
    }
    Ok(())
}

/// Atomically move `from` to `to` without replacing an existing destination.
///
/// Unlike `std::fs::rename` (which sets `ReplaceIfExists = TRUE` on Windows
/// and can overwrite an existing junction), `MoveFileW` fails with
/// `ERROR_ALREADY_EXISTS` if `to` already exists. Both paths are resolved to
/// verbatim (`\\?\`) wide strings so moves past `MAX_PATH` (260 chars) succeed.
#[cfg(windows)]
fn move_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let encode = |path: &Path| -> std::io::Result<Vec<u16>> {
        let abs = std::path::absolute(path)?;
        let raw_utf16: Vec<u16> = abs.as_os_str().encode_wide().collect();
        windows_verbatim_wide_nul(&raw_utf16)
    };
    let from_wide = encode(from)?;
    let to_wide = encode(to)?;
    let ok = unsafe { MoveFileW(from_wide.as_ptr(), to_wide.as_ptr()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Format an absolute Windows UTF-16 path as a NUL-terminated verbatim
/// (`\\?\` or `\\?\UNC\`) path for direct Win32 API calls like `MoveFileW`.
#[cfg(any(windows, test))]
fn windows_verbatim_wide_nul(raw_utf16: &[u16]) -> std::io::Result<Vec<u16>> {
    const VERBATIM_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const VERBATIM_UNC: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    if raw_utf16.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains an interior NUL",
        ));
    }
    let normalized: Vec<u16> = raw_utf16
        .iter()
        .map(|&unit| {
            if unit == b'/' as u16 {
                b'\\' as u16
            } else {
                unit
            }
        })
        .collect();
    let mut wide = if starts_with_ascii_ignore_case(&normalized, br"\\?\")
        || starts_with_ascii_ignore_case(&normalized, br"\\.\")
    {
        normalized
    } else if starts_with_ascii_ignore_case(&normalized, br"\??\UNC\") {
        let mut out = VERBATIM_UNC.to_vec();
        out.extend_from_slice(&normalized[8..]);
        out
    } else if starts_with_ascii_ignore_case(&normalized, br"\??\") {
        let mut out = VERBATIM_PREFIX.to_vec();
        out.extend_from_slice(&normalized[4..]);
        out
    } else if starts_with_ascii_ignore_case(&normalized, br"\\") {
        let mut out = VERBATIM_UNC.to_vec();
        out.extend_from_slice(&normalized[2..]);
        out
    } else {
        let mut out = VERBATIM_PREFIX.to_vec();
        out.extend_from_slice(&normalized);
        out
    };
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
pub(crate) fn create_junction(target: &Path, link: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

    // `std::path::absolute` preserves non-existent targets (unlike
    // `canonicalize`), matching symlink creation before the view exists.
    let abs_target = std::path::absolute(target)?;
    let raw_utf16: Vec<u16> = abs_target
        .as_os_str()
        .encode_wide()
        .map(|u| if u == b'/' as u16 { b'\\' as u16 } else { u })
        .collect();
    let buffer = junction_reparse_buffer(
        &raw_utf16,
        IO_REPARSE_TAG_MOUNT_POINT,
        MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize,
    )?;
    let buffer_len = u32::try_from(buffer.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction reparse buffer exceeds u32::MAX",
        )
    })?;

    std::fs::create_dir(link)?;
    let set_result = (|| -> std::io::Result<()> {
        let dir = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let mut bytes_returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                dir.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast(),
                buffer_len,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    if set_result.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    set_result
}

#[cfg(any(windows, test))]
fn junction_reparse_buffer(
    target_utf16: &[u16],
    reparse_tag: u32,
    max_buffer_size: usize,
) -> std::io::Result<Vec<u8>> {
    let (substitute_utf16, print_utf16) = junction_reparse_names(target_utf16);
    let too_long = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target path exceeds maximum NTFS reparse buffer size",
        )
    };
    let sub_bytes = substitute_utf16.len().checked_mul(2).ok_or_else(too_long)?;
    let print_bytes = print_utf16.len().checked_mul(2).ok_or_else(too_long)?;
    let print_offset = sub_bytes.checked_add(2).ok_or_else(too_long)?;
    let path_buf_len = print_offset
        .checked_add(print_bytes)
        .and_then(|length| length.checked_add(2))
        .ok_or_else(too_long)?;
    // REPARSE_DATA_BUFFER header (8 bytes) + mount point header (8 bytes) + path buffer.
    let reparse_data_length = 8usize.checked_add(path_buf_len).ok_or_else(too_long)?;
    let total_len = 8usize
        .checked_add(reparse_data_length)
        .ok_or_else(too_long)?;
    if total_len > max_buffer_size {
        return Err(too_long());
    }
    let reparse_data_length_u16 = u16::try_from(reparse_data_length).map_err(|_| too_long())?;
    let sub_bytes_u16 = u16::try_from(sub_bytes).map_err(|_| too_long())?;
    let print_offset_u16 = u16::try_from(print_offset).map_err(|_| too_long())?;
    let print_bytes_u16 = u16::try_from(print_bytes).map_err(|_| too_long())?;

    let mut buffer = Vec::with_capacity(total_len);
    buffer.extend_from_slice(&reparse_tag.to_le_bytes());
    buffer.extend_from_slice(&reparse_data_length_u16.to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buffer.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buffer.extend_from_slice(&sub_bytes_u16.to_le_bytes()); // SubstituteNameLength
    buffer.extend_from_slice(&print_offset_u16.to_le_bytes()); // PrintNameOffset
    buffer.extend_from_slice(&print_bytes_u16.to_le_bytes()); // PrintNameLength
    for unit in substitute_utf16 {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }
    buffer.extend_from_slice(&0u16.to_le_bytes());
    for unit in print_utf16 {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }
    buffer.extend_from_slice(&0u16.to_le_bytes());
    Ok(buffer)
}

#[cfg(any(windows, test))]
fn starts_with_ascii_ignore_case(haystack: &[u16], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len()
        && haystack
            .iter()
            .zip(prefix.iter())
            .all(|(&unit, &byte)| u8::try_from(unit).is_ok_and(|b| b.eq_ignore_ascii_case(&byte)))
}

#[cfg(any(windows, test))]
fn junction_reparse_names(target_utf16: &[u16]) -> (Vec<u16>, Vec<u16>) {
    const NT_PREFIX: [u16; 4] = [b'\\' as u16, b'?' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 2] = [b'\\' as u16, b'\\' as u16];
    const NT_UNC: [u16; 8] = [
        b'\\' as u16,
        b'?' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];

    if starts_with_ascii_ignore_case(target_utf16, br"\??\UNC\") {
        let mut sub = NT_UNC.to_vec();
        sub.extend_from_slice(&target_utf16[8..]);
        let mut print = UNC_PREFIX.to_vec();
        print.extend_from_slice(&target_utf16[8..]);
        (sub, print)
    } else if starts_with_ascii_ignore_case(target_utf16, br"\??\") {
        let print = target_utf16[4..].to_vec();
        (target_utf16.to_vec(), print)
    } else if starts_with_ascii_ignore_case(target_utf16, br"\\?\UNC\") {
        let mut sub = NT_UNC.to_vec();
        sub.extend_from_slice(&target_utf16[8..]);
        let mut print = UNC_PREFIX.to_vec();
        print.extend_from_slice(&target_utf16[8..]);
        (sub, print)
    } else if starts_with_ascii_ignore_case(target_utf16, br"\\?\") {
        let mut sub = NT_PREFIX.to_vec();
        sub.extend_from_slice(&target_utf16[4..]);
        let print = target_utf16[4..].to_vec();
        (sub, print)
    } else if starts_with_ascii_ignore_case(target_utf16, br"\\") {
        let mut sub = NT_UNC.to_vec();
        sub.extend_from_slice(&target_utf16[2..]);
        (sub, target_utf16.to_vec())
    } else {
        let mut sub = NT_PREFIX.to_vec();
        sub.extend_from_slice(target_utf16);
        (sub, target_utf16.to_vec())
    }
}

/// Mark an existing managed view as used when this build wrote into it.
///
/// Placement records a view every time it happens, but a build can write into a
/// managed directory without placing it: turning `target.views` off, or naming a
/// target directory explicitly, leaves the symlink an earlier build created and
/// cargo keeps writing through it. The record would then stop being refreshed
/// while the directory stayed in daily use, and age-based collection would
/// eventually delete outputs somebody was still building against.
///
/// Only an existing record is refreshed. A directory that is not the managed
/// view for this workspace or a child of it gets nothing. A checkout that has
/// genuinely gone back to its own `target/` still expires on schedule.
pub fn touch_managed(config: &Config, workspace_root: &Path, target_dir: &Path) {
    finish_managed(config, workspace_root, target_dir, None);
}

/// Refresh a leased view, recording its built lockfile only on success.
pub(crate) fn finish_managed(
    config: &Config,
    workspace_root: &Path,
    target_dir: &Path,
    built_lockfile: Option<&str>,
) {
    let record_path = view_record_path(&config.target.root, workspace_root);
    if !record_path.exists() {
        return;
    }
    let managed = view_dir(&config.target.root, workspace_root);
    // Resolved on both sides: `target_dir` is typically the symlink, and the
    // managed root itself may sit behind one.
    let (Ok(written), Ok(expected)) = (
        std::fs::canonicalize(target_dir),
        std::fs::canonicalize(&managed),
    ) else {
        return;
    };
    if !written.starts_with(&expected) {
        return;
    }
    if let Some(lockfile) = built_lockfile
        && let Err(error) = crate::target_outdated::record_build(&expected, lockfile)
    {
        log::debug!("the built lockfile was not recorded: {error}");
    }
    if let Err(error) = record_view(&config.target.root, workspace_root) {
        log::debug!("the managed target record was not refreshed: {error}");
    }
}

fn is_placeholder(root: &Path, record: &ViewRecord, directory: &Path) -> bool {
    // Emptiness first: it is local, while checking the checkout can touch a
    // slow network mount.
    is_empty_dir(directory) && record.checkout_is_live(root)
}

fn is_empty_dir(directory: &Path) -> bool {
    std::fs::read_dir(directory).is_ok_and(|mut entries| entries.next().is_none())
}

/// Summarize the managed target directories under `root`.
pub fn stats(root: &Path) -> Result<ViewStats> {
    let mut directories = views(root)?
        .into_iter()
        // An empty recorded directory holds nothing to count, whether it is
        // a placeholder or not; telling which would mean reaching the
        // checkout, which can sit on a slow mount.
        .filter(|(_, directory)| !is_empty_dir(directory))
        .map(|(_, directory)| directory)
        .collect::<Vec<_>>();
    let untracked = untracked_views(root)?;
    directories.extend(untracked.iter().map(|(_, directory)| directory.clone()));
    Ok(ViewStats {
        views: directories.len() as u64,
        untracked: untracked.len() as u64,
        bytes: trees_bytes(directories),
    })
}

/// Remove the target directories of checkouts that no longer exist.
///
/// Only the checkout being gone counts. A checkout that is merely idle keeps
/// its outputs: collecting those would cost a rebuild of work the cache can
/// usually serve, but it would also delete something the person who owns that
/// directory can still see, which is a different kind of surprise.
pub fn prune(root: &Path) -> Result<PruneOutcome> {
    let outcome = collect(root, None, None, false)?;
    Ok(PruneOutcome {
        removed_views: outcome.removed_views,
        removed_bytes: outcome.removed_bytes,
    })
}

/// Collect abandoned, expired, and over-budget managed target directories.
///
/// Limits are opt-in. Abandoned checkouts are always collected; live views
/// are considered oldest-first only when an age or size policy requests it.
pub(crate) fn collect(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
) -> Result<CollectionOutcome> {
    collect_by(
        root,
        max_bytes,
        max_age,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        dry_run,
    )
}

/// Whether collection leaves alone a view a running program is using, found
/// by [`crate::target_processes`] rather than by a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunningPrograms {
    /// Keep such a view, as a budget collection does.
    Spare,
    /// Treat it like any other. A disk short of `gc.min_free_size` outranks
    /// a binary someone started from `target/` by hand: builds failing with
    /// "No space left on device" is the worse outcome. Only views are
    /// treated so; a target directory mbx does not manage is spared either
    /// way.
    Ignore,
}

/// The process scan behind [`RunningPrograms::Spare`], taken the first time
/// collection asks, so a collection with nothing to remove never walks the
/// process table.
struct Running<'a> {
    root: &'a Path,
    programs: RunningPrograms,
    scanned: Option<crate::target_processes::InUse>,
}

impl Running<'_> {
    fn holds(&mut self, directory: &Path) -> bool {
        self.programs == RunningPrograms::Spare && self.scanned().holds(directory)
    }

    /// [`Running::holds`] for a target directory mbx does not manage, asked
    /// whatever `programs` says. A low-disk collection gives such a
    /// directory no budget to meet: it takes from it only what the hourly
    /// collection would, so sparing a program there costs the disk nothing
    /// but an hour.
    fn holds_plain(&mut self, directory: &Path) -> bool {
        self.scanned().holds_directory(directory)
    }

    /// One walk answers for the views and for the plain target directories.
    fn scanned(&mut self) -> &crate::target_processes::InUse {
        self.scanned.get_or_insert_with(|| {
            crate::target_processes::scan_with(
                &views_root(self.root),
                &crate::target_plain::directories(self.root),
            )
        })
    }
}

/// Whether Windows refused to move a view aside because a program inside it is
/// running or a file in it is open: the same answer as a view in use.
fn refused_while_open(error: &std::io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// Which units collection removes ahead of `target.max_age` from a target that
/// stays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EarlyRemoval {
    /// Builds of each executable to keep; `None` keeps all of them.
    pub max_executable_builds: Option<usize>,
    /// Remove units of dependency versions the lockfile no longer lists.
    pub outdated_dependencies: bool,
}

impl From<Option<usize>> for EarlyRemoval {
    fn from(max_executable_builds: Option<usize>) -> Self {
        Self {
            max_executable_builds,
            outdated_dependencies: false,
        }
    }
}

/// [`collect`], keeping the checkouts `precedence` keeps and taking the ones
/// it evicts first ahead of the rest, and removing from a target that stays
/// the units `early` selects.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_by(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    early: impl Into<EarlyRemoval>,
    precedence: &Precedence,
    programs: RunningPrograms,
    dry_run: bool,
) -> Result<CollectionOutcome> {
    let now = now_secs();
    let outcome = collect_with(
        root,
        max_bytes,
        max_age,
        early,
        precedence,
        programs,
        dry_run,
        now,
        |_| {},
        |_| {},
        || {},
        |_| {},
        || {},
    );
    if !dry_run {
        prune_unused_locks(root);
    }
    outcome
}

/// [`collect`] with the sweep's clock, and with hooks where a build can
/// arrive: between selecting views and removing them, while a selected view is
/// reserved but before it is checked for use, and between removing a directory
/// and its record. `while_reserved` gets the view directory. Tests stand in for
/// that build. `before_cargo_locks` also covers a plain build finishing as
/// compilation locks are acquired. Tests pass a fixed `now` so ages do not shift
/// while the sweep runs.
#[allow(clippy::too_many_arguments)]
fn collect_with(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    early: impl Into<EarlyRemoval>,
    precedence: &Precedence,
    programs: RunningPrograms,
    dry_run: bool,
    now: u64,
    mut before_cargo_locks: impl FnMut(&Path),
    mut before_unit_pruning: impl FnMut(&Path),
    before_removal: impl FnOnce(),
    mut while_reserved: impl FnMut(&Path),
    mut after_removal: impl FnMut(),
) -> Result<CollectionOutcome> {
    let mut outcome = CollectionOutcome::default();
    let mut running = Running {
        root,
        programs,
        scanned: None,
    };
    // One ledger for the sweep, so a file several views link is counted once,
    // and is freed only by removing the last of them.
    let mut ledger = Ledger::default();
    // Leftovers of a collector that died are measured with the views, so a
    // file both reach counts once, and are removed once everything is.
    let abandoned = if dry_run {
        Vec::new()
    } else {
        abandoned_removals(root)
    };
    let abandoned = abandoned
        .into_iter()
        .map(|leftover| {
            let measured = ledger.measure(&leftover, &HashSet::new());
            (leftover, measured)
        })
        .collect::<Vec<_>>();
    let mut entries = Vec::new();
    let mut total_views = 0_u64;
    // A record is refreshed by builds only, so a program run from `target/`
    // between them, by a hook or a link on `PATH`, would otherwise leave its
    // target ranked as unused as one nobody has touched since.
    let early = early.into();
    let unit_limits = crate::target_units::UnitLimits {
        max_age,
        max_executable_builds: early.max_executable_builds,
    };
    let prunes_units = unit_limits.any() || early.outdated_dependencies;
    // Ages come from access times, so without them only the lockfile can say
    // that a unit is unused.
    let runs_tracked = (max_bytes.is_some() || prunes_units)
        && crate::target_units::access_times_tracked(&views_root(root));
    // What a compiler that is gone built goes whether or not the filesystem
    // says when it was last used, and so does incremental state, which is
    // dated by its writes. Only the rules that go by a unit's last use need
    // `runs_tracked`.
    // Which compilers are installed is asked here and not in a build: it
    // runs each of them once. What this collection sees for itself decides,
    // never the record alone, and a preview records nothing.
    let compilers = if unit_limits.any() {
        crate::compilers::refresh(root, now, !dry_run)
    } else {
        crate::compilers::Compilers::none()
    };
    for (record_path, directory) in views(root)? {
        total_views += 1;
        let Some(record) = read_view_record(&record_path) else {
            // A record this build cannot read names no checkout, and a target
            // directory nobody can trace is not one to delete on a guess.
            ledger.measure(&directory, &HashSet::new());
            continue;
        };
        // A recorded empty directory is a stable placeholder, not a live
        // view. Keep its ownership record so abandonment can collect it.
        if is_placeholder(root, &record, &directory) {
            total_views -= 1;
            continue;
        }
        let files = ledger.measure(&directory, &HashSet::new());
        let last_run = runs_tracked
            .then(|| crate::target_units::last_run(&directory))
            .flatten()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());
        let written = crate::target_units::WriteTimes::read(&directory);
        let last_write = written
            .latest()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs().min(now));
        entries.push((
            record_path,
            directory,
            // When the target was last used, which is what age and the
            // budget's order go by.
            record.updated_secs.max(last_run.min(now)).max(last_write),
            files,
            record.checkout_is_live(root),
            precedence.standing(&record.workspace_root),
            // When a build last claimed it, which tells a build arriving
            // during the removal apart.
            record.updated_secs,
            false,
            // Keep the uncapped, subsecond timestamp for the reservation
            // recheck: plain Cargo never refreshes the record.
            (written, false),
        ));
    }
    // A directory whose record is gone names no checkout, so none can be
    // gone, and nothing ranks it but when it last changed. It is weighed like
    // a live target: left alone without an age or size limit, and removed by
    // either once it is old enough or the budget needs the room. Its lease,
    // Cargo's locks and the process scan keep one in use, as for any other.
    for (record_path, directory) in untracked_views(root)? {
        total_views += 1;
        let files = ledger.measure(&directory, &HashSet::new());
        // Only a limit looks at it, so a collection with none does not walk
        // the tree a second time.
        let (changed, seen) = if max_bytes.is_some() || max_age.is_some() {
            // An age that could not be read is no age: kept from the budget
            // as well, where ranking it newest would still let it go.
            let Some(secs) = newest_modification(&directory) else {
                continue;
            };
            (secs.min(now), secs)
        } else {
            (now, now)
        };
        entries.push((
            record_path,
            directory,
            changed,
            files,
            true,
            Standing::Normal,
            // What the walk saw, uncapped, for the recheck under the
            // reservation to compare against: a write after the sweep's
            // clock was read must still count as newer.
            seen,
            true,
            (crate::target_units::WriteTimes::default(), false),
        ));
    }
    // A file a view still links stays counted there; a deletion that stops
    // partway leaves what survived in the remaining total.
    let mut leftovers = Removal::default();
    for (leftover, measured) in &abandoned {
        leftovers.add(crate::disk_usage::remove_measured_tree(
            leftover,
            &mut ledger,
            measured,
        ));
    }
    outcome.credit_views(&leftovers);
    let expired = |updated: u64, standing: Standing| {
        standing != Standing::Keep
            && max_age.is_some_and(|age| now.saturating_sub(updated) > age.as_secs())
    };
    // Before the budget is weighed, so a checkout's unused units go ahead of
    // a whole directory somebody may still be using.
    if prunes_units
        && entries.iter().any(|entry| {
            entry.4 && !entry.7 && entry.5 != Standing::Keep && !expired(entry.2, entry.5)
        })
    {
        for (record_path, directory, updated, files, live, standing, built, untracked, written) in
            &mut entries
        {
            // A kept target keeps what it holds: one built for a bisect or a
            // release and left alone is exactly one whose units look unused.
            // One without a record is taken whole or not at all.
            if !*live || *untracked || *standing == Standing::Keep || expired(*updated, *standing) {
                continue;
            }
            // So does one only its programs' runs keep: no build has read its
            // fingerprints, so every unit looks unused, a library the program
            // loads from `deps/` or `build/` included.
            // A plain Cargo build writes without refreshing the record, but it
            // read the fingerprints all the same.
            let wrote = written
                .0
                .latest()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs().min(now));
            if expired((*built).max(wrote), *standing) {
                continue;
            }
            // With only the lockfile's rule on and no access times, there is
            // nothing to judge a target by until a build records its
            // lockfile, so no lock is taken for it.
            if !runs_tracked && !unit_limits.any() && !crate::target_outdated::recorded(directory) {
                continue;
            }
            // A program run from `target/` by hand takes no lease, but its
            // binary is a unit whose fingerprint looks as unused as any.
            if running.holds(directory) {
                continue;
            }
            // Cargo's lock ends with compilation, but a command can keep
            // executing binaries from `deps/`. Hold the view lease for the
            // whole pass too. A command starting meanwhile already waits on
            // Cargo's lock while pruning, so this adds no new wait.
            let _reservation = if dry_run {
                // A preview must not create lock files. An unreadable lock is
                // in use, just as it is for a real collection.
                if view_in_use(directory) {
                    continue;
                }
                None
            } else {
                let Some(reservation) = try_reserve_view(directory) else {
                    continue;
                };
                Some(reservation)
            };
            // Cargo's locks keep a build that starts meanwhile from reading a
            // fingerprint whose outputs are leaving.
            if !dry_run {
                before_cargo_locks(directory);
            }
            let locks = if dry_run {
                None
            } else {
                match cargo_locks(directory) {
                    Ok(Some(locks)) => Some(locks),
                    Ok(None) => continue,
                    Err(error) => {
                        log::warn!(
                            "could not tell whether {} is in use: {error}",
                            directory.display()
                        );
                        continue;
                    }
                }
            };
            // Remember any completed plain Cargo build before pruning, even
            // if the cleanup then removes its newest directory. Its activity
            // must survive cleanup removing the directory that recorded it.
            let activity = crate::target_units::WriteTimes::read(directory);
            written.1 |= activity.changed_since(&written.0);
            if let Some(time) = activity
                .latest()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            {
                *updated = (*updated).max(time.as_secs().min(now));
            }
            // Prune only profiles whose actual Cargo locks we acquired.
            // A later profile is neither pruned nor timestamp-restored.
            let profiles = crate::target_units::profiles(directory)
                .into_iter()
                .filter(|profile| {
                    locks
                        .as_ref()
                        .is_none_or(|locks| locks.iter().any(|(locked, _)| locked == profile))
                })
                .collect::<Vec<_>>();
            before_unit_pruning(directory);
            // Read under the locks, so no build is partway through changing
            // which lockfile this target was built with.
            let settled = (UNIX_EPOCH + Duration::from_secs(now))
                .checked_sub(crate::target_units::SUPERSEDED_GRACE);
            let locked = early
                .outdated_dependencies
                .then(|| read_view_record(record_path).zip(settled))
                .flatten()
                .and_then(|(record, settled)| {
                    crate::target_outdated::LockedPackages::built(
                        directory,
                        &record.workspace_root,
                        settled,
                    )
                });
            let units = crate::target_units::prune_by(
                &profiles,
                unit_limits,
                &compilers,
                crate::target_units::Scope {
                    access_times: runs_tracked,
                    managed: true,
                    locked: locked.as_ref(),
                },
                UNIX_EPOCH + Duration::from_secs(now),
                dry_run,
                &mut ledger,
            );
            // Keep the original snapshot: a new profile can appear while
            // pruning, and its Cargo lock was not in the earlier lock scan.
            // Existing-directory mtimes are restored by prune; removed paths
            // do not count as new activity in the retirement comparison.
            // The view no longer holds what went, so removing it later must
            // not count those files again.
            files.forget(&units.removal);
            outcome.removed_units += units.removed_units;
            outcome.removed_unit_bytes += units.removal.release.logical;
            outcome.released_bytes += units.removal.release.physical;
            outcome.deleted_files += units.removal.deleted_files;
        }
    }
    // The target directories mbx does not manage lose their unused units
    // too. They are never removed whole and count toward no budget.
    let plain = crate::target_plain::collect(
        root,
        unit_limits,
        &compilers,
        crate::target_plain::Guards {
            precedence,
            running: &mut |directory| running.holds_plain(directory),
        },
        UNIX_EPOCH + Duration::from_secs(now),
        dry_run,
    );
    outcome.removed_units += plain.removed_units;
    outcome.removed_unit_bytes += plain.removal.release.logical;
    outcome.released_bytes += plain.removal.release.physical;
    outcome.deleted_files += plain.removal.deleted_files;
    // A budget weighs each view by what removing it would free given the
    // views selected before it, released from a copy of the ledger: a file
    // two views link frees nothing until both are selected, and then counts
    // in full.
    let mut projection = max_bytes.map(|_| ledger.clone());
    let mut remaining = ledger.total();
    let mut selected = HashSet::new();
    for (record_path, _, updated, files, live, standing, _, _, _) in &entries {
        if !live || expired(*updated, *standing) {
            selected.insert(record_path.clone());
            if let Some(projection) = &mut projection {
                remaining = remaining.saturating_sub(projection.release(files).logical);
            }
        }
    }
    if let (Some(max_bytes), Some(projection)) = (max_bytes, projection.as_mut())
        && remaining > max_bytes
    {
        entries.sort_by_key(|entry| entry.2);
        let mut candidates: Vec<_> = entries
            .iter()
            .filter(|entry| !selected.contains(&entry.0) && entry.5 != Standing::Keep)
            .collect();
        // Stable, so each standing stays oldest-first.
        candidates.sort_by_key(|entry| entry.5);
        for entry in candidates {
            if remaining <= max_bytes {
                break;
            }
            if selected.insert(entry.0.clone()) {
                remaining = remaining.saturating_sub(projection.release(&entry.3).logical);
            }
        }
        if remaining > max_bytes {
            log::warn!(
                "managed target directories still hold {} after collection, over the {} budget; protected or untracked targets are kept",
                bytesize::ByteSize::b(remaining).display().iec(),
                bytesize::ByteSize::b(max_bytes).display().iec(),
            );
        }
    }

    before_removal();
    for (record_path, directory, _, files, live, _, updated, untracked, written) in entries {
        if !selected.contains(&record_path) {
            continue;
        }
        // The selection above is a snapshot, and collection runs in a process
        // of its own after the build that scheduled it: a command can begin in
        // one of the selected checkouts while the earlier ones are still being
        // removed, and one may have been running all along. Every `mbx cargo`
        // command holds the view's lease shared from before placement until it
        // exits, tests and `cargo run` included, so the reservation taken here
        // fails while any of them runs. Taking it also keeps one from starting
        // until the directory has been moved aside, which makes "not in use"
        // and the move a single step.
        //
        // A command that runs Cargo directly through the `target` link takes
        // no lease. For that, placement refreshes the record and Cargo holds
        // its lock for as long as it compiles, so either is also grounds to
        // leave the directory standing until the next sweep looks again.
        // Every selected view gets the checks, not only the live ones: a
        // checkout deleted and cloned again at the same path has the same
        // view, and the clone can start building it before its predecessor's
        // directory is gone.
        //
        // A program started from `target/` by hand takes no lease either, and
        // once its build is over nothing else marks the view. The process
        // scan finds it, kept the same as a lease would keep it, so a budget
        // stays over until the program exits rather than costing another
        // checkout its target. The scan is a snapshot: a program that starts
        // after it can lose the view, as it could before.
        if running.holds(&directory) {
            outcome.kept_active_views += 1;
            continue;
        }
        let reservation = if dry_run {
            // Told, not taken: a real run would keep this view, and a preview
            // that listed it for removal would be wrong about it.
            if view_in_use(&directory) || (untracked && record_path.exists()) {
                outcome.kept_active_views += 1;
                continue;
            }
            None
        } else {
            let Some(reservation) = try_reserve_view(&directory) else {
                outcome.kept_active_views += 1;
                continue;
            };
            while_reserved(&directory);
            Some(reservation)
        };
        let mut retirement_locks = None;
        if !dry_run {
            // A checkout that was missing at the selection may be back by now,
            // moved or mounted again. The next sweep weighs its view anew.
            let claimed_since = read_view_record(&record_path).is_some_and(|record| {
                recently_claimed(root, &record, updated, now)
                    || (!live && record.checkout_is_live(root))
            });
            // Before Cargo's locks are taken: releasing them truncates the
            // lock files, which would date this sweep's own touch as a build.
            // Selected on the age it had then. A build that took no lease can
            // have written to it since and finished before the reservation,
            // and an age that cannot be read again is no age: next sweep.
            let changed_since =
                untracked && newest_modification(&directory).is_none_or(|secs| secs > updated);
            before_cargo_locks(&directory);
            let (in_use, written_since) = match cargo_locks(&directory) {
                Ok(Some(locks)) => {
                    retirement_locks = Some(locks);
                    // Directory mtimes are unaffected by opening Cargo's lock
                    // files. Read them while the acquired locks exclude builds,
                    // so a build completing during lock acquisition counts too.
                    (
                        false,
                        !untracked
                            && (written.1
                                || crate::target_units::WriteTimes::read(&directory)
                                    .changed_since(&written.0)),
                    )
                }
                Ok(None) => (true, false),
                Err(error) => {
                    log::warn!(
                        "could not tell whether {} is in use: {error}",
                        directory.display()
                    );
                    (true, false)
                }
            };
            // A build that placed it meanwhile has written the record it
            // lacked, and is no longer an orphan to take.
            let recorded_since = untracked && record_path.exists();
            if claimed_since || in_use || recorded_since || changed_since || written_since {
                outcome.kept_active_views += 1;
                continue;
            }
        }
        // Retire and mkdir the replacement under the exclusive reservation.
        // Keep Cargo locks through this on Unix. Windows forbids renaming a
        // directory with open files: close our own handles immediately before
        // the rename, which still refuses a concurrent Cargo writer's handles.
        // Delete only the renamed tree, never the replacement path.
        #[cfg(windows)]
        drop(retirement_locks.take());
        let mut placeholder_failed = false;
        let aside = if dry_run {
            Ok(None)
        } else {
            retire_with_placeholder(&directory, live && !untracked, |path| {
                let created = std::fs::create_dir(path);
                placeholder_failed = created.is_err();
                created
            })
            .map(Some)
        };
        let aside = match aside {
            Ok(aside) => {
                outcome.removed_views += 1;
                if dry_run {
                    // What deleting it would free, given the views before it.
                    // Released by its measure, not by a walk without deleting:
                    // in a dry run the units pruned from it are still there.
                    outcome.credit_views(&Removal {
                        release: ledger.release(&files),
                        ..Removal::default()
                    });
                }
                outcome.count_removed(live, untracked);
                aside
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Something else removed it: gone from what remains, but not
                // freed by this collection.
                ledger.release(&files);
                outcome.removed_views += 1;
                outcome.count_removed(live, untracked);
                None
            }
            Err(error) if refused_while_open(&error) => {
                log::debug!(
                    "kept the target directory {}, which something is using: {error}",
                    directory.display()
                );
                outcome.kept_active_views += 1;
                continue;
            }
            Err(error) => {
                log::warn!(
                    "could not remove the target directory {}: {error}",
                    directory.display()
                );
                continue;
            }
        };
        let placeholder = !dry_run && live && !untracked && aside.is_some();
        if !dry_run {
            after_removal();
        }
        // After the directory, so a failed rename above leaves the record to
        // try again with. And only if it still describes the directory just
        // moved: a build that placed the checkout while the removal ran has
        // written a new record and made a new directory, and taking that
        // record would leave the directory invisible to every later
        // collection. A command holding its lease cannot have done so under
        // the reservation; this covers whatever wrote a record without one.
        let superseded = !dry_run
            && (read_view_record(&record_path)
                .is_some_and(|record| recently_claimed(root, &record, updated, now))
                || directory.exists());
        if !dry_run
            && !superseded
            && !placeholder
            && let Err(error) = std::fs::remove_file(&record_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "could not remove the target record {}: {error}",
                record_path.display()
            );
        }
        drop(retirement_locks);
        drop(reservation);
        if let Some(aside) = aside {
            // Each file is credited once it is gone. Should the deletion
            // fail partway, the view stays counted as removed: it is gone
            // from the path a build can reach, and the next collection
            // finishes deleting what was left aside. What is still on the
            // disk until then stays in what remains.
            let removal = crate::disk_usage::remove_measured_tree(&aside, &mut ledger, &files);
            outcome.credit_views(&removal);
            // A full disk can refuse the placeholder until the old outputs
            // are gone. Try once more now that they are, but only under a
            // fresh reservation and while the record still names this
            // checkout: `mbx clean` may have removed both meanwhile.
            if placeholder && placeholder_failed {
                retry_placeholder(&directory, &record_path);
            }
        }
    }
    outcome.remaining_bytes = ledger.total();
    outcome.remaining_views = total_views.saturating_sub(outcome.removed_views);
    Ok(outcome)
}

/// Every other checkout's managed target directory, most recently used first,
/// for [`crate::target_seed`] to copy units from.
pub(crate) fn seed_donors(root: &Path, workspace_root: &Path) -> Vec<crate::target_seed::Donor> {
    let Ok(views) = views(root) else {
        return Vec::new();
    };
    let mut donors = views
        .into_iter()
        .filter_map(|(record_path, directory)| {
            let record = read_view_record(&record_path)?;
            (record.workspace_root != workspace_root && directory.is_dir()).then_some(
                crate::target_seed::Donor {
                    directory,
                    workspace_root: record.workspace_root,
                    updated_secs: record.updated_secs,
                },
            )
        })
        .collect::<Vec<_>>();
    donors.sort_by_key(|donor| std::cmp::Reverse(donor.updated_secs));
    donors
}

/// Whether a record read back during collection shows a build claiming the
/// view since it was selected on `updated`.
///
/// `now` is the sweep's own clock, the one the selection compared ages
/// against, so how fresh a record counts as does not depend on how long the
/// removals before this one took.
///
/// The grace for a same-second refresh applies only while the checkout
/// exists: a record written moments ago for a checkout that is already gone
/// is a test fixture or a deleted clone, not a build about to start.
fn recently_claimed(root: &Path, record: &ViewRecord, updated: u64, now: u64) -> bool {
    if record.updated_secs > updated {
        return true;
    }
    now.saturating_sub(record.updated_secs) <= RECENTLY_CLAIMED && record.checkout_is_live(root)
}

/// Where a view goes while its files are removed.
fn removal_path(directory: &Path) -> PathBuf {
    let name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    directory.with_file_name(format!(
        "{name}{REMOVAL_SUFFIX}{}-{}",
        std::process::id(),
        crate::util::random_string(12)
    ))
}

/// Views a collector that died left moved aside, for this sweep to finish
/// removing.
///
/// They have no record, so nothing else lists or protects them; a collector
/// still deleting one holds no lock either, but the removal is idempotent and
/// two of them racing only means the files go sooner.
fn abandoned_removals(root: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(views_root(root)) else {
        return Vec::new();
    };
    listing
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().contains(REMOVAL_SUFFIX)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect()
}

/// Every managed target directory under `root`, as record and directory.
fn views(root: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let directory = views_root(root);
    let listing = match std::fs::read_dir(&directory) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", directory.display()));
        }
    };
    let mut views = Vec::new();
    for entry in listing {
        let entry = entry?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            views.push((path.clone(), path.with_extension("")));
        }
    }
    Ok(views)
}

/// Whether `name` is shaped like a view directory's: the digest of a
/// checkout's path, which is all the directories placement makes.
fn is_view_name(name: &str) -> bool {
    name.len() == view_key(Path::new("")).len() && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Every managed target directory with no record beside it, as the record it
/// would have and the directory.
///
/// Placement writes the record before the directory exists, so a directory
/// without one lost it afterwards: to a collector that predates view leases,
/// or to a deletion by hand. Nothing names its checkout, so `views` cannot
/// reach it, and it would otherwise stay on disk unseen. Removal entries and
/// anything not named like a view are left out.
fn untracked_views(root: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let directory = views_root(root);
    let listing = match std::fs::read_dir(&directory) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", directory.display()));
        }
    };
    let mut untracked = Vec::new();
    for entry in listing {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_view_name(&name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let record = path.with_extension("json");
        if !record.exists() {
            untracked.push((record, path));
        }
    }
    Ok(untracked)
}

/// When anything under `directory` last changed, in seconds since the epoch.
/// Symlinks are not followed.
///
/// `None` when any part of the tree could not be inspected: what an unreadable
/// directory holds may be the newest change, so the age is unknown, and the
/// caller must treat it as just changed.
fn newest_modification(directory: &Path) -> Option<u64> {
    let mut newest: Option<std::time::SystemTime> = None;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let modified = std::fs::symlink_metadata(&current)
            .and_then(|metadata| metadata.modified())
            .ok()?;
        newest = newest.max(Some(modified));
        for entry in std::fs::read_dir(&current).ok()? {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                pending.push(entry.path());
            } else {
                newest = newest.max(Some(entry.metadata().ok()?.modified().ok()?));
            }
        }
    }
    newest?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
}

fn record_view(root: &Path, workspace_root: &Path) -> Result<()> {
    let record = ViewRecord {
        version: VIEW_RECORD_VERSION,
        workspace_root: workspace_root.to_path_buf(),
        updated_secs: now_secs(),
        volume: crate::store::checkout_volume(root, workspace_root),
    };
    let mut contents = serde_json::to_vec(&record)?;
    contents.push(b'\n');
    crate::util::write_advisory(&view_record_path(root, workspace_root), &contents)
}

fn read_record_state(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err_with(|| format!("could not read {}", path.display())),
    }
}

fn restore_record_state(path: &Path, previous: Option<Vec<u8>>) -> Result<()> {
    if let Some(contents) = previous {
        return crate::util::write_advisory(path, &contents);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| format!("could not remove {}", path.display())),
    }
}

fn read_view_record(path: &Path) -> Option<ViewRecord> {
    let bytes = std::fs::read(path).ok()?;
    let record = serde_json::from_slice::<ViewRecord>(&bytes).ok()?;
    (record.version == VIEW_RECORD_VERSION).then_some(record)
}

/// The directory holding every managed target directory.
///
/// Absolutized lexically, because these paths are handed to cargo and to the
/// shim, which run with a working directory of their own. Lexically and not by
/// canonicalizing: the directory may not exist yet, and resolving symlinks here
/// would break the very mapping it exists to serve.
pub(crate) fn views_root(root: &Path) -> PathBuf {
    let views = root.join(VIEWS_DIR);
    std::path::absolute(&views).unwrap_or(views)
}

pub(crate) fn view_dir(root: &Path, workspace_root: &Path) -> PathBuf {
    views_root(root).join(view_key(workspace_root))
}

fn view_record_path(root: &Path, workspace_root: &Path) -> PathBuf {
    views_root(root).join(format!("{}.json", view_key(workspace_root)))
}

/// Name a checkout's directory after a digest of its path.
///
/// Keyed by path and nothing else, so one checkout has one target directory
/// whatever it builds -- unlike a cache identity, which covers one command line
/// against one lockfile and would give the same checkout a fresh directory
/// every time either changed.
fn view_key(workspace_root: &Path) -> String {
    CacheDigest::blake3(workspace_root.to_string_lossy().as_bytes()).hash
}

pub(crate) use crate::disk_usage::tree_bytes;

/// The bytes under all of `roots`, walked by several threads, each file
/// counted once however many links inside them reach it.
///
/// Sizing is a stat per file, and a machine with many checkouts has millions of
/// them, so one thread spends nearly all its time waiting on the filesystem.
/// Directories go onto a shared queue that every worker pulls from, so one
/// enormous target tree is split up rather than left to a single thread.
pub(crate) fn trees_bytes(roots: Vec<PathBuf>) -> u64 {
    use std::sync::{Condvar, Mutex};

    const MAX_WORKERS: usize = 8;
    struct Queue {
        pending: Vec<PathBuf>,
        /// Directories handed to a worker that has not finished listing them.
        busy: usize,
    }
    let queue = Mutex::new(Queue {
        pending: roots,
        busy: 0,
    });
    let ready = Condvar::new();
    let total = Mutex::new(Ledger::default());
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .clamp(1, MAX_WORKERS);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut ledger = Ledger::default();
                loop {
                    let next = {
                        let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(next) = queue.pending.pop() {
                                queue.busy += 1;
                                break Some(next);
                            }
                            if queue.busy == 0 {
                                break None;
                            }
                            queue = ready.wait(queue).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let Some(next) = next else { break };
                    let mut found = Vec::new();
                    if let Ok(listing) = std::fs::read_dir(&next) {
                        for entry in listing.flatten() {
                            let Ok(file_type) = entry.file_type() else {
                                continue;
                            };
                            if file_type.is_dir() {
                                found.push(entry.path());
                            } else if file_type.is_file()
                                && let Ok(metadata) = entry.metadata()
                            {
                                ledger.count(|| entry.path(), &metadata);
                            }
                        }
                    }
                    let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.pending.extend(found);
                    queue.busy -= 1;
                    ready.notify_all();
                }
                total
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .merge(ledger);
            });
        }
    });
    total
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .total()
}

#[cfg(test)]
#[path = "target_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "target_lease_tests.rs"]
mod lease_tests;
