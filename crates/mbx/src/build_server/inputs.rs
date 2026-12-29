//! What a build server keeps on its own disk: the inputs clients send, named
//! by content, and one sandbox per compilation.
//!
//! The server itself only runs on Linux, but `mbx gc`, `mbx cache stats`,
//! `mbx stats` and `mbx doctor` read and collect this on any machine, so the
//! layout and its collection live here rather than in the worker.
//!
//! ```text
//! <cache>/build-server/
//!   inputs/<first two hex digits>/<hash>-<size>[.x]   received inputs
//!   work/job-*/                                       one per compilation
//!   pruned                                            last prune, and what it left
//!   added                                             bytes added since then
//! ```
//!
//! Inputs are evicted least recently used first, by access time. A server
//! sets it when a compilation uses an input, and a compilation holds a link of
//! its own to every input it uses (see the worker's `InputStore`), so evicting
//! one while a compilation uses it removes only the store's name for it.

use jdx_err::{Result, WrapErr};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Where a server keeps received inputs and sandboxes, under the cache
/// directory.
pub(crate) const STATE_DIR: &str = "build-server";
/// How long a received input may go unused before it is removed, whatever
/// the budget.
pub(crate) const INPUT_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The longest a server goes between walks of its inputs, however little it
/// has received since the last.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PRUNE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// A sandbox directory older than this belongs to a process that died.
const ABANDONED_SANDBOX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// A partly received input unchanged this long belongs to a transfer that
/// ended. A client that sends nothing for a minute is cut off.
const ABANDONED_TRANSFER_AGE: Duration = Duration::from_secs(60 * 60);
/// How far under its budget a server's own prune takes the inputs, as a
/// divisor of the budget. Pruning to exactly the budget would leave the next
/// compilation that receives anything to walk the store again.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PRUNE_HEADROOM_DIVISOR: u64 = 10;

const INPUTS: &str = "inputs";
const WORK: &str = "work";
/// Written by every prune: its modification time is when, its contents how
/// many bytes of inputs it left.
const PRUNED: &str = "pruned";
/// One line per compilation that added inputs, with how many bytes. Removed by
/// each prune, so together with [`PRUNED`] it estimates the store's size
/// without a walk.
const ADDED: &str = "added";
/// Held by whoever walks the inputs, so servers finishing together do not all
/// walk them, and `mbx gc` does not count what a server is removing.
const LOCK: &str = "prune.lock";
/// The prefix `tempfile` gives a file it creates: an input being received.
const TEMPORARY_PREFIX: &str = ".tmp";
/// Held in a sandbox by the compilation using it, for as long as it runs.
const LIVE: &str = "live.lock";

/// The build-server directory under a cache directory.
pub(crate) fn state_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join(STATE_DIR)
}

pub(crate) fn inputs_dir(state: &Path) -> PathBuf {
    state.join(INPUTS)
}

pub(crate) fn work_dir(state: &Path) -> PathBuf {
    state.join(WORK)
}

/// What a collection removed and left. Bytes are file lengths.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PruneOutcome {
    pub removed_inputs: u64,
    /// Sandboxes left behind by server processes that died.
    pub removed_sandboxes: u64,
    /// Inputs, sandbox files no input shares, and abandoned transfers.
    pub removed_bytes: u64,
    pub remaining_inputs: u64,
    /// Inputs and transfers still in progress.
    pub remaining_bytes: u64,
    /// Directories of inputs that could not be listed. What they hold is in
    /// none of the counts above.
    pub unlisted: u64,
}

impl PruneOutcome {
    pub(crate) fn removed_anything(&self) -> bool {
        self.removed_inputs > 0 || self.removed_sandboxes > 0 || self.removed_bytes > 0
    }

    /// Add a later collection of the same store: removals add up, and what
    /// remains is what the later one left.
    pub(crate) fn add(&mut self, later: &Self) {
        self.removed_inputs = self.removed_inputs.saturating_add(later.removed_inputs);
        self.removed_sandboxes = self
            .removed_sandboxes
            .saturating_add(later.removed_sandboxes);
        self.removed_bytes = self.removed_bytes.saturating_add(later.removed_bytes);
        self.remaining_inputs = later.remaining_inputs;
        self.remaining_bytes = later.remaining_bytes;
        self.unlisted = later.unlisted;
    }
}

/// Remove inputs unused for longer than `max_age`, then the least recently
/// used of the rest until they fit `max_bytes`, and sandboxes and transfers
/// that processes which died left behind.
///
/// A removed input costs one transfer: the next compilation that needs it
/// finds it missing and asks its client for it. A compilation that is using
/// it holds a link of its own, so it is not disturbed.
///
/// A dry run with neither limit only measures; one with a limit projects what
/// a collection would remove. Both go on past a directory of inputs that
/// cannot be listed, and count it in [`PruneOutcome::unlisted`]. The caller
/// holds [`lock`] for a real one.
pub(crate) fn collect(
    state: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
) -> Result<PruneOutcome> {
    walk(state, max_bytes, max_age, dry_run, false)
}

/// [`collect`], failing at a directory of inputs that cannot be listed when
/// `strict`.
fn walk(
    state: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    strict: bool,
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome::default();
    let measuring = dry_run && max_bytes.is_none() && max_age.is_none();
    if !state.is_dir() {
        return Ok(outcome);
    }
    if !dry_run {
        // Before the walk: what servers add during it counts toward the next
        // prune, at worst twice, and never not at all. The stamp goes first,
        // so a collection interrupted anywhere leaves the next prune due
        // rather than an old figure with nothing added to it.
        let _ = std::fs::remove_file(state.join(PRUNED));
        let _ = std::fs::remove_file(state.join(ADDED));
    }
    let now = SystemTime::now();
    let age = |at: std::io::Result<SystemTime>| {
        at.ok()
            .and_then(|at| now.duration_since(at).ok())
            .unwrap_or_default()
    };

    // Inputs by last use, oldest first.
    let mut inputs: Vec<(Duration, PathBuf, u64, Option<FileId>)> = Vec::new();
    // Files this collection removed from the store, already counted: a
    // sandbox that still links one gives back nothing more for it.
    let mut removed_files = HashSet::new();
    let mut remaining_bytes = 0_u64;
    for shard in entries(&inputs_dir(state))? {
        // Only a directory of its own: removing through a link to one
        // elsewhere would remove what is not the server's.
        if !std::fs::symlink_metadata(&shard).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let files = match entries(&shard) {
            Ok(files) => files,
            Err(error) if strict => return Err(error),
            Err(error) => {
                log::debug!("build-server inputs were not all listed: {error:#}");
                outcome.unlisted += 1;
                continue;
            }
        };
        for file in files {
            let Ok(metadata) = std::fs::symlink_metadata(&file) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let bytes = metadata.len();
            let transfer = file
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(TEMPORARY_PREFIX));
            if transfer {
                let abandoned = age(metadata.modified()) > ABANDONED_TRANSFER_AGE;
                if abandoned && !measuring && (dry_run || std::fs::remove_file(&file).is_ok()) {
                    outcome.removed_bytes = outcome.removed_bytes.saturating_add(bytes);
                } else {
                    remaining_bytes = remaining_bytes.saturating_add(bytes);
                }
                continue;
            }
            inputs.push((age(metadata.accessed()), file, bytes, file_id(&metadata)));
            remaining_bytes = remaining_bytes.saturating_add(bytes);
        }
    }
    inputs.sort_by_key(|input| std::cmp::Reverse(input.0));
    let mut remaining_inputs = inputs.len() as u64;
    for (unused, path, bytes, id) in &inputs {
        let expired = max_age.is_some_and(|max_age| *unused > max_age);
        let over_budget = max_bytes.is_some_and(|max_bytes| remaining_bytes > max_bytes);
        if !expired && !over_budget {
            // Everything after this one was used more recently, and the
            // inputs only get smaller from here.
            break;
        }
        let removed = if dry_run {
            true
        } else {
            match std::fs::remove_file(path) {
                Ok(()) => true,
                // Someone else removed it: gone, but not by this collection.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    remaining_bytes = remaining_bytes.saturating_sub(*bytes);
                    remaining_inputs -= 1;
                    continue;
                }
                Err(error) => {
                    log::debug!("{} was not removed: {error}", path.display());
                    false
                }
            }
        };
        if removed {
            remaining_bytes = remaining_bytes.saturating_sub(*bytes);
            remaining_inputs -= 1;
            outcome.removed_inputs += 1;
            outcome.removed_bytes = outcome.removed_bytes.saturating_add(*bytes);
            removed_files.extend(*id);
        }
    }
    outcome.remaining_inputs = remaining_inputs;
    outcome.remaining_bytes = remaining_bytes;

    if !measuring {
        // Every compilation makes its own sandbox and removes it when it ends,
        // so an old one belongs to a process that died, unless a compilation
        // still holds it: one may run longer than a day.
        let abandoned: Vec<PathBuf> = entries(&work_dir(state))
            .unwrap_or_default()
            .into_iter()
            .filter(|sandbox| {
                age(std::fs::symlink_metadata(sandbox).and_then(|metadata| metadata.modified()))
                    > ABANDONED_SANDBOX_AGE
                    && !in_use(sandbox)
            })
            .collect();
        // Measured together: a file two of them link is freed by removing
        // both, which neither shows alone.
        let bytes = unshared_bytes(&abandoned, &removed_files);
        let mut removed_all = true;
        for sandbox in &abandoned {
            if dry_run || std::fs::remove_dir_all(sandbox).is_ok() {
                outcome.removed_sandboxes += 1;
            } else {
                removed_all = false;
            }
        }
        if removed_all {
            outcome.removed_bytes = outcome.removed_bytes.saturating_add(bytes);
        }
    }

    if !dry_run {
        // Readable by every account that shares the cache, as the lock is.
        let _ = crate::util::write_atomic_shared(
            &state.join(PRUNED),
            outcome.remaining_bytes.to_string().as_bytes(),
        );
    }
    Ok(outcome)
}

/// How many inputs a server holds, and their size.
///
/// `None` when the inputs cannot be listed: a caller reporting a size must
/// know it is missing a number rather than be handed a zero.
pub(crate) fn stats(state: &Path) -> Option<PruneOutcome> {
    walk(state, None, None, true, true).ok()
}

/// The inputs that can be listed, for deciding how far to collect them:
/// those are all a collection can remove.
pub(crate) fn listable(state: &Path) -> Option<PruneOutcome> {
    collect(state, None, None, true).ok()
}

/// Name this machine's build-server inputs, at `bytes`, to other accounts
/// whose disk they share. A record of their own, apart from the rest of the
/// cache: a machine that only serves never records the rest.
pub(crate) fn record_holding(state: &Path, bytes: u64) {
    let Some(root) = crate::shared_disk::root() else {
        return;
    };
    let holding: Vec<_> = crate::shared_disk::Holding::at(state, bytes)
        .into_iter()
        .collect();
    crate::shared_disk::record(&root, &holding);
}

/// Take the lock a collection of the inputs holds; `None` when there is
/// nothing to collect, or `wait` is false and someone else holds it.
pub(crate) fn lock(state: &Path, wait: bool) -> Option<fslock::LockFile> {
    if !state.is_dir() {
        return None;
    }
    let mut lock = mbx_cache_core::open_shared_lock(&state.join(LOCK)).ok()?;
    if wait {
        lock.lock().ok()?;
    } else if !lock.try_lock().ok()? {
        return None;
    }
    Some(lock)
}

/// Mark `sandbox` as in use until the returned lock is dropped, so no
/// collection takes it however long the compilation runs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn hold(sandbox: &Path) -> Result<fslock::LockFile> {
    let mut lock = fslock::LockFile::open(&sandbox.join(LIVE))?;
    lock.lock()?;
    Ok(lock)
}

/// Whether a compilation holds `sandbox`.
fn in_use(sandbox: &Path) -> bool {
    let path = sandbox.join(LIVE);
    if !path.is_file() {
        return false;
    }
    // A lock that cannot be opened may be held: leave the sandbox be.
    !fslock::LockFile::open(&path)
        .and_then(|mut lock| lock.try_lock())
        .is_ok_and(|acquired| acquired)
}

/// Note that a compilation added `bytes` of inputs, for [`prune_due`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn record_added(state: &Path, bytes: u64) {
    if bytes == 0 {
        return;
    }
    // One short append per compilation: the kernel writes it whole.
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join(ADDED))
        .and_then(|mut file| file.write_all(format!("{bytes}\n").as_bytes()));
}

/// Whether a server should walk its inputs: a day has passed since the last
/// prune, or what it left plus what was added since is past `max_bytes`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn prune_due(state: &Path, max_bytes: Option<u64>) -> bool {
    let stamp = state.join(PRUNED);
    let pruned_at = std::fs::metadata(&stamp).and_then(|metadata| metadata.modified());
    let since = pruned_at
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok());
    if since.is_none_or(|since| since >= PRUNE_INTERVAL) {
        return true;
    }
    let Some(max_bytes) = max_bytes else {
        return false;
    };
    // A stamp with no size, such as an older server's, measured nothing.
    let Some(left) = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|left| left.trim().parse::<u64>().ok())
    else {
        return true;
    };
    let added = std::fs::read_to_string(state.join(ADDED))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse::<u64>().ok())
        .fold(0_u64, u64::saturating_add);
    left.saturating_add(added) > max_bytes
}

/// The prune a server runs after each compilation: when [`prune_due`], and
/// when no other server is already at it, collect the inputs to a tenth under
/// `max_bytes` and to [`INPUT_RETENTION`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn prune(state: &Path, max_bytes: Option<u64>) -> Option<PruneOutcome> {
    if !prune_due(state, max_bytes) {
        return None;
    }
    let _lock = lock(state, false)?;
    // Another server may have finished a prune between the check and the lock.
    if !prune_due(state, max_bytes) {
        return None;
    }
    let target = max_bytes.map(|max_bytes| max_bytes - max_bytes / PRUNE_HEADROOM_DIVISOR);
    collect(state, target, Some(INPUT_RETENTION), false)
        .inspect_err(|error| log::debug!("build-server inputs were not pruned: {error:#}"))
        .ok()
}

fn entries(directory: &Path) -> Result<Vec<PathBuf>> {
    match std::fs::read_dir(directory) {
        Ok(entries) => Ok(entries.flatten().map(|entry| entry.path()).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => {
            Err(error).wrap_err_with(|| format!("failed to read {}", directory.display()))
        }
    }
}

/// A file, whatever its names: device and inode.
type FileId = (u64, u64);

/// Bytes removing `directories` gives back: files with no name outside them,
/// each counted once however many names it has inside, and none of
/// `already_counted`.
fn unshared_bytes(directories: &[PathBuf], already_counted: &HashSet<FileId>) -> u64 {
    let mut total = 0_u64;
    // Names seen so far inside, and how many the file has in all.
    let mut linked: HashMap<FileId, (u64, u64, u64)> = HashMap::new();
    let mut pending = directories.to_vec();
    while let Some(directory) = pending.pop() {
        for path in entries(&directory).unwrap_or_default() {
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(path);
            } else if !metadata.is_file() {
                continue;
            } else if let Some(id) = file_id(&metadata) {
                let seen = linked
                    .entry(id)
                    .or_insert((0, links(&metadata), metadata.len()));
                seen.0 += 1;
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    for (id, (inside, links, bytes)) in linked {
        if inside >= links && !already_counted.contains(&id) {
            total = total.saturating_add(bytes);
        }
    }
    total
}

#[cfg(unix)]
fn links(metadata: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(metadata)
}

#[cfg(not(unix))]
fn links(_metadata: &std::fs::Metadata) -> u64 {
    1
}

#[cfg(unix)]
fn file_id(metadata: &std::fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

/// Where a file's identity is not at hand, every name counts as a file.
#[cfg(not(unix))]
fn file_id(_metadata: &std::fs::Metadata) -> Option<FileId> {
    None
}

#[cfg(test)]
#[path = "inputs_tests.rs"]
mod tests;
