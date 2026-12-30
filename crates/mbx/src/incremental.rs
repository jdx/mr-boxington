//! Persistent per-checkout state for learned incremental compilation.

use crate::retired::{self, RetiredTree};
use jdx_err::{Context, Result};
use mbx_cache_core::CacheDigest;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) mod archive;
pub(crate) mod exposure;

const SESSION_START_GRACE_SECS: u64 = 60;

/// The generation private incremental state is named under: part of every
/// unit's directory name, so state written under another generation is never
/// found. An incremental archive records it so that state from another
/// generation is not imported only to be collected.
pub(crate) const STATE_GENERATION: &str = "mbx-incremental-state-v2";

/// Where a checkout's units live, `<checkout>/blake3/<unit>`: the algorithm
/// prefix of the unit's digest key.
const UNITS_DIR: &str = "blake3";
/// An incremental archive import stages its units in
/// `blake3/archive.import-<pid>-<random>`, holding [`IMPORT_STAGING_LOCK`]
/// inside it while it runs. Collection treats one as a leftover staging
/// directory.
const IMPORT_STAGING_PREFIX: &str = "archive.import-";
const IMPORT_STAGING_LOCK: &str = "import.lock";

/// A unit's last-use stamp, `<unit>.use` beside its directory and churn
/// record. Its mtime is the unit's last use; its content is empty, or
/// `r <budget-bytes>` while the compile path's backstop rejects the unit's
/// state under that budget. Nothing ever locks it.
const USE_STAMP_EXTENSION: &str = "use";
/// A cache hit refreshes a stamp at most this often.
const USE_STAMP_THROTTLE_SECS: u64 = 60;
/// Under budget pressure, a live checkout keeps the sessions of units used
/// this recently, unless they have expired, outgrown the backstop, or the
/// disk is short.
const HOT_FLOOR_SECS: u64 = 60 * 60;

/// What last left a unit without a finished session, kept as an empty file
/// `<unit>.emptied-<reason>` beside the unit. Its mtime is when. The next
/// compile that starts empty reports the latest (see [`empty_reason`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emptied {
    /// Collected to meet the size budget.
    Size,
    /// Collected because the unit was unused for `gc.incremental_max_age`.
    Age,
    /// Collected because the disk was short of `gc.min_free_size`.
    Disk,
    /// Discarded after a compile, because it could hide a changed file.
    Discarded,
    /// Discarded because rustc failed when it started from it.
    Failing,
    /// rustc was started without state. Once it saves a session, that session
    /// says so instead; until then it failed, or is still running.
    Unfinished,
}

impl Emptied {
    const ALL: [Self; 6] = [
        Self::Size,
        Self::Age,
        Self::Disk,
        Self::Discarded,
        Self::Failing,
        Self::Unfinished,
    ];

    fn reason(self) -> &'static str {
        match self {
            Self::Size => "collected-size",
            Self::Age => "collected-age",
            Self::Disk => "collected-disk",
            Self::Discarded => "discarded",
            Self::Failing => "rustc-failed",
            Self::Unfinished => NO_SESSION,
        }
    }

    fn marker(self, unit: &Path) -> PathBuf {
        unit.with_extension(format!("{EMPTIED_EXTENSION_PREFIX}{}", self.reason()))
    }
}

const EMPTIED_EXTENSION_PREFIX: &str = "emptied-";
/// A removal explains an empty start for this long.
const EMPTIED_MARKER_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

const RECORD_FILE: &str = "checkout.json";
const RECORD_VERSION: u8 = 1;
pub(crate) const LOCKS_DIR: &str = ".locks";
const REGISTRAR_FILE: &str = "registrar.lock";
const EPOCH_FILE: &str = "epoch";
const COPY_STATE_EPOCH: u64 = 1;

#[derive(Serialize, Deserialize)]
struct StateEpoch {
    epoch: u64,
    pending: Vec<String>,
}

fn read_epoch(root: &Path) -> Option<StateEpoch> {
    serde_json::from_slice(&std::fs::read(root.join(EPOCH_FILE)).ok()?).ok()
}

fn copy_state_ready(root: &Path) -> bool {
    read_epoch(root)
        .is_some_and(|state| state.epoch >= COPY_STATE_EPOCH && state.pending.is_empty())
}

/// Older seeds shared writable files, and corruption can remain after the
/// links disappear. Discard all old state once, waiting for active builds.
fn discard_pre_copy_state(root: &Path) -> Result<()> {
    if copy_state_ready(root) {
        return Ok(());
    }
    let registrar_path = registrar_path(root);
    std::fs::create_dir_all(registrar_path.parent().expect("registrar has a parent"))?;
    let mut registrar = mbx_cache_core::open_shared_lock(&registrar_path)?;
    registrar.lock()?;
    let state = read_epoch(root);
    let state = match state {
        Some(state) if state.epoch >= COPY_STATE_EPOCH => state,
        _ => {
            let mut pending = Vec::new();
            for entry in std::fs::read_dir(root)? {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && entry.file_name() != LOCKS_DIR
                    && !retired::is_retired_name(&entry.file_name())
                {
                    pending.push(
                        entry
                            .file_name()
                            .into_string()
                            .map_err(|_| jdx_err::err!("incremental checkout name is not UTF-8"))?,
                    );
                }
            }
            pending.sort();
            let state = StateEpoch {
                epoch: COPY_STATE_EPOCH,
                pending,
            };
            // Save the original set before renaming anything. After a crash,
            // newly created checkouts must not become migration candidates.
            crate::util::write_atomic_shared(&root.join(EPOCH_FILE), &serde_json::to_vec(&state)?)?;
            state
        }
    };
    if state.pending.is_empty() {
        return Ok(());
    }
    let mut pending = Vec::new();
    let mut retired_count = 0;
    for key in state.pending {
        let result = (|| -> Result<bool> {
            // Epoch keys name direct children, never paths outside the root.
            if Path::new(&key).components().count() != 1
                || !matches!(
                    Path::new(&key).components().next(),
                    Some(std::path::Component::Normal(_))
                )
                || key == LOCKS_DIR
                || retired::is_retired_name(key.as_ref())
            {
                jdx_err::bail!("invalid incremental checkout key {key:?}");
            }
            let locks = lock_dir(root, &key);
            if probe_leases(&locks, true)? {
                return Ok(false);
            }
            if let Some(tree) = RetiredTree::retire(&root.join(&key))? {
                match std::fs::remove_file(tree.path().join(RECORD_FILE)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        // Leave a failed retirement at its original name so
                        // the pending key still refers to the old state.
                        std::fs::rename(tree.path(), root.join(&key))?;
                        return Err(error.into());
                    }
                }
                retired_count += 1;
            }
            cleanup_lock_dir(&locks);
            Ok(true)
        })();
        match result {
            Ok(true) => {}
            Ok(false) => pending.push(key),
            Err(error) => {
                log::warn!("could not discard old incremental state for {key}: {error}");
                pending.push(key);
            }
        }
    }
    crate::util::write_atomic_shared(
        &root.join(EPOCH_FILE),
        &serde_json::to_vec(&StateEpoch { pending, ..state })?,
    )?;
    drop(registrar);
    if retired_count > 0 {
        log::info!(
            "discarded incremental state from {retired_count} checkouts left by an older mbx version; it will be rebuilt because hard-linked seeds could overwrite another checkout's state"
        );
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutRecord {
    version: u8,
    workspace_root: PathBuf,
    updated_secs: u64,
    /// The checkout's volume, when it is not the one this record is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
}

impl CheckoutRecord {
    /// Whether the checkout is still on disk, or may be on a volume that is
    /// not mounted now.
    fn checkout_is_live(&self, root: &Path) -> bool {
        crate::store::recorded_checkout_is_live(root, &self.workspace_root, self.volume.as_deref())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub directories: u64,
    pub units: u64,
    pub bytes: u64,
    pub live_checkouts: u64,
    pub stale_checkouts: u64,
    pub untracked_directories: u64,
}

#[derive(Debug, Default)]
pub(crate) struct PruneOutcome {
    pub removed_units: u64,
    pub remaining_units: u64,
    pub skipped_active_units: u64,
    pub removed_directories: u64,
    pub removed_bytes: u64,
    pub remaining_directories: u64,
    pub remaining_bytes: u64,
    pub skipped_active_directories: u64,
    pub untracked_directories: u64,
    /// Finished rustc sessions removed from units of live checkouts.
    pub removed_sessions: u64,
    /// The units of live checkouts those sessions came from, by directory,
    /// so that passes over the same units count each once.
    pub session_units: std::collections::BTreeSet<PathBuf>,
    /// Units of live checkouts kept because they were used in the last hour.
    pub kept_hot_units: u64,
}

/// A session's proof that one checkout may be using learned incremental state.
pub(crate) struct ActiveLease {
    lock: Option<fslock::LockFile>,
    path: PathBuf,
    registrar_path: PathBuf,
}

impl Drop for ActiveLease {
    fn drop(&mut self) {
        let mut registrar = mbx_cache_core::open_shared_lock(&self.registrar_path).ok();
        if let Some(registrar) = &mut registrar {
            let _ = registrar.lock();
        }
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.path);
        if let Some(locks) = self.path.parent() {
            cleanup_lock_dir(locks);
        }
    }
}

pub(crate) struct Checkout {
    pub directory: PathBuf,
    pub lease: ActiveLease,
}

/// Refresh one checkout's claim, mark it active, and return its private state.
pub(crate) fn touch(root: &Path, workspace_root: &Path) -> Result<Checkout> {
    discard_pre_copy_state(root)?;
    let key = checkout_key(workspace_root);
    let directory = root.join(&key);
    let lease = acquire_lease(root, &key)?;
    std::fs::create_dir_all(&directory).wrap_err_with(|| {
        format!(
            "failed to create the incremental state directory {}",
            directory.display()
        )
    })?;
    let record = CheckoutRecord {
        version: RECORD_VERSION,
        workspace_root: workspace_root.to_path_buf(),
        updated_secs: now_secs(),
        volume: crate::store::checkout_volume(root, workspace_root),
    };
    crate::util::write_advisory(&directory.join(RECORD_FILE), &serde_json::to_vec(&record)?)?;
    Ok(Checkout { directory, lease })
}

/// Inspect all traceable learned incremental checkout state.
pub(crate) fn stats(root: &Path) -> Result<Stats> {
    let mut stats = Stats::default();
    let snapshot = entries(root, true)?;
    stats.bytes = snapshot.inodes.bytes;
    for entry in snapshot.entries {
        stats.directories += 1;
        stats.units += entry.units.len() as u64;
        match entry
            .record
            .as_ref()
            .map(|record| record.checkout_is_live(root))
        {
            Some(true) => stats.live_checkouts += 1,
            Some(false) => stats.stale_checkouts += 1,
            None => stats.untracked_directories += 1,
        }
    }
    Ok(stats)
}

/// List workspaces with readable learned incremental state records.
pub(crate) fn workspaces(root: &Path) -> Result<Vec<PathBuf>> {
    let listing = match std::fs::read_dir(root) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut workspaces = Vec::new();
    for entry in listing {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || entry.file_name() == LOCKS_DIR
            || retired::is_retired_name(&entry.file_name())
        {
            continue;
        }
        if let Some(record) = read_record(&entry.path().join(RECORD_FILE)) {
            workspaces.push(record.workspace_root);
        }
    }
    Ok(workspaces)
}

/// Whether the cache disk has the free space mbx keeps, during a collection.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Disk {
    Ample,
    /// Short of `gc.min_free_size`, so `max_bytes` may be lower than the size
    /// settings ask for: they alone would have stopped at `size_limit`.
    Short {
        size_limit: Option<u64>,
    },
}

/// Collect expired units, then prefer deleted checkouts under size pressure.
/// Within each group, collect least recently used units first.
/// Deleted checkouts remain recorded until their last unit is collected.
///
/// A unit of a live checkout keeps its directory: only its finished rustc
/// sessions go, each under rustc's own lock (see [`evict_session`]). Unless
/// the disk is short, such a unit used in the last hour is kept, unless it expired
/// or its state outgrew the backstop the compiler applies, half of
/// `backstop_budget`. That is the incremental budget compilers are given,
/// not `max_bytes`, which generated sources and a combined budget can
/// narrow: a unit the compiler accepts must not count as oversized here.
pub(crate) fn collect(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    disk: Disk,
    backstop_budget: Option<u64>,
) -> Result<PruneOutcome> {
    collect_with_unlink(
        root,
        max_bytes,
        max_age,
        dry_run,
        disk,
        backstop_budget,
        unlink_retired_checkout_record,
    )
}

fn collect_with_unlink(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    disk: Disk,
    backstop_budget: Option<u64>,
    unlink: impl FnMut(&RetiredTree, Option<&mut Inodes>) -> std::io::Result<u64>,
) -> Result<PruneOutcome> {
    collect_with_retire_and_unlink(
        root,
        max_bytes,
        max_age,
        dry_run,
        disk,
        backstop_budget,
        CollectHooks {
            retire: RetiredTree::retire,
            unlink,
        },
    )
}

/// Where the size settings alone would stop, followed beside a collection that
/// a short disk makes go further.
///
/// Both remove the same things in the same order, except what the size settings
/// spare. So what they would hold is what the collection does, and the files of
/// the spared that it removed.
struct SizeOnly {
    limit: u64,
    done: bool,
}

impl SizeOnly {
    /// Whether they would remove the next thing the collection does, which
    /// has left `inodes`. Once something fits, they are done.
    fn takes(&mut self, inodes: &Inodes) -> bool {
        self.done |= inodes.bytes.saturating_add(inodes.spared_bytes) <= self.limit;
        !self.done
    }
}

struct CollectHooks<R, U> {
    retire: R,
    unlink: U,
}

fn collect_with_retire_and_unlink(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    disk: Disk,
    backstop_budget: Option<u64>,
    mut hooks: CollectHooks<
        impl FnMut(&Path) -> std::io::Result<Option<RetiredTree>>,
        impl FnMut(&RetiredTree, Option<&mut Inodes>) -> std::io::Result<u64>,
    >,
) -> Result<PruneOutcome> {
    let swept_bytes = sweep_retired(root, dry_run);
    if !dry_run {
        let externs = root.join(LOCKS_DIR).join(crate::stable_externs::DIRECTORY);
        crate::stable_externs::sweep(&externs);
    }
    let now = now_secs();
    // A preview's retired sweep is projected separately; real sweeps leave
    // any survivors in the snapshot so their bytes stay against the budget.
    let Snapshot {
        entries,
        mut inodes,
    } = entries(root, !dry_run)?;
    let mut remaining = entries
        .iter()
        .map(|entry| entry.units.len())
        .collect::<Vec<_>>();
    let mut outcome = PruneOutcome {
        remaining_directories: entries.len() as u64,
        remaining_units: remaining.iter().sum::<usize>() as u64,
        remaining_bytes: inodes.bytes,
        untracked_directories: entries
            .iter()
            .filter(|entry| entry.record.is_none())
            .count() as u64,
        ..PruneOutcome::default()
    };
    let mut active = HashSet::new();
    let mut removed = HashSet::new();
    let mut kept_records = HashSet::new();
    let mut trimming = HashMap::new();
    let expired =
        |unit: &Unit| max_age.is_some_and(|age| now.saturating_sub(unit.last_used) > age.as_secs());
    let over_budget = max_bytes.is_some_and(|limit| inodes.bytes > limit);
    let mut units = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(record) = &entry.record else {
            continue;
        };
        // Probe once per checkout, never from inside the sort comparator.
        let deleted = over_budget && !entry.units.is_empty() && !record.checkout_is_live(root);
        for unit in &entry.units {
            let group = if expired(unit) {
                0
            } else if deleted {
                1
            } else {
                2
            };
            units.push((index, unit, group));
        }
    }
    units.sort_by_key(|&(_, unit, group)| (group, unit.last_used, &unit.directory));
    let mut size_only = match disk {
        Disk::Short {
            size_limit: Some(limit),
        } if !dry_run => Some(SizeOnly { limit, done: false }),
        _ => None,
    };
    // What to record when a unit loses its state. A short disk is the reason
    // only for what the size settings alone would have left.
    let emptied = |unit: &Unit, by_size: bool| {
        if expired(unit) {
            Emptied::Age
        } else if by_size || matches!(disk, Disk::Ample) {
            Emptied::Size
        } else {
            Emptied::Disk
        }
    };
    let satisfied =
        |unit: &Unit, bytes: u64| !expired(unit) && max_bytes.is_none_or(|budget| bytes <= budget);
    for (index, unit, _) in units {
        if satisfied(unit, inodes.bytes) {
            break;
        }
        let entry = &entries[index];
        // Checkout leases protect state while a build is using it.
        let guard = match deletion_guard(root, &entry.key, !dry_run) {
            Ok(guard) => guard,
            Err(error) => {
                log::debug!("incremental checkout disappeared or could not be reserved: {error}");
                continue;
            }
        };
        if guard.active {
            // Lease creation must not wait for session eviction.
            drop(guard);
            active.insert(index);
            // The compiler's backstop, by the same measure: state it would
            // reject is not kept however recently hits refreshed it.
            let spared = !expired(unit)
                && now.saturating_sub(unit.last_used) < HOT_FLOOR_SECS
                && !exceeds_backstop(&unit.directory, backstop_budget);
            if spared && matches!(disk, Disk::Ample) {
                outcome.kept_hot_units += 1;
                continue;
            }
            if !dry_run && let Err(error) = lease_for_trimming(&mut trimming, root, &entry.key) {
                log::debug!("incremental checkout could not be leased: {error}");
                outcome.skipped_active_units += 1;
                continue;
            }
            let mut evicted = false;
            let before = markers(&unit.directory);
            for session in &unit.sessions {
                if satisfied(unit, inodes.bytes) {
                    break;
                }
                if !session_is_settled(session, now) {
                    continue;
                }
                if dry_run {
                    inodes.release(&session.files);
                    outcome.removed_sessions += 1;
                    evicted = true;
                    continue;
                }
                // Bytes are credited only for files whose last link went,
                // inside `evict_session`. A file another owner holds, or that
                // a compile linked after the snapshot, is still on
                // disk however many measured owners it has left.
                let by_size = size_only.as_mut().is_some_and(|sweep| {
                    if spared {
                        inodes.spare(&session.files);
                    }
                    !spared && sweep.takes(&inodes)
                });
                let why = emptied(unit, by_size);
                let mark = || {
                    if !holds_finished_session(&unit.directory) {
                        mark_emptied_since(&unit.directory, why, &before);
                    }
                };
                let Some(whole) =
                    evict_session(session, &mut inodes, fslock::LockFile::try_lock, mark)
                else {
                    continue;
                };
                // The removal touched the crate's directory after the marker.
                mark();
                evicted = true;
                // Renamed out of rustc's reach but only partly removed, the
                // unit was still trimmed. rustc's own cleanup of unfinished
                // sessions, or the unit's removal, takes the rest.
                if whole {
                    outcome.removed_sessions += 1;
                }
            }
            if evicted {
                outcome.session_units.insert(unit.directory.clone());
            } else {
                outcome.skipped_active_units += 1;
            }
            continue;
        }
        let Some(locks) = unit_locks(&unit.directory, dry_run)? else {
            active.insert(index);
            outcome.skipped_active_units += 1;
            continue;
        };
        // The session locks proved no compiler is using the unit. Close them
        // before the rename: Windows cannot rename a directory while a file
        // inside it is open, and these lock files are inside. The registrar is
        // still held, so no mbx compile can start in the unit meanwhile.
        drop(locks);
        let by_size = size_only.as_mut().is_some_and(|sweep| sweep.takes(&inodes));
        // Detach the unit and its stamps before another lease can recreate
        // either name. The recursive walk runs without the registrar.
        let mut retired_records = Vec::new();
        let retired_unit = if dry_run {
            None
        } else {
            let mut record_failure = None;
            for record in &unit.records {
                match (hooks.retire)(record) {
                    Ok(Some(tree)) => retired_records.push((record.clone(), tree)),
                    Ok(None) => {}
                    Err(error) => {
                        record_failure = Some((record, error));
                        break;
                    }
                }
            }
            if let Some((record, error)) = record_failure {
                log::warn!(
                    "could not retire incremental record {}: {error}",
                    record.display()
                );
                restore_unit_records(&retired_records, &error);
                kept_records.insert(index);
                continue;
            }
            // Recorded before the directory goes, so that a collection stopped
            // in between still leaves the reason: until then the finished
            // session is there, and nothing reads it. A unit with no session
            // to lose keeps its reason, which its directory may be the only
            // sign of. A staging directory has no markers of its own.
            if !is_leftover_staging(&unit.directory) {
                // Not the scan's sessions: a build may have finished one since.
                if holds_finished_session(&unit.directory) {
                    mark_emptied(&unit.directory, emptied(unit, by_size));
                } else if empty_reason(&unit.directory) == NO_SESSION {
                    mark_emptied(&unit.directory, Emptied::Unfinished);
                }
            }
            match (hooks.retire)(&unit.directory) {
                Ok(tree) => tree,
                Err(error) => {
                    log::warn!(
                        "could not retire incremental unit {}: {error}",
                        unit.directory.display()
                    );
                    restore_unit_records(&retired_records, &error);
                    kept_records.insert(index);
                    continue;
                }
            }
        };
        drop(guard);
        let unit_removed = dry_run
            || retired_unit
                .as_ref()
                .is_none_or(|tree| remove_tree(tree.path(), false, &mut inodes));
        if unit_removed {
            if dry_run {
                inodes.release(&unit.files);
            }
            let records_removed = if dry_run {
                true
            } else {
                // Try every stamp even if an earlier deletion failed.
                retired_records
                    .iter()
                    .filter(|(_, record)| !remove_tree(record.path(), false, &mut inodes))
                    .count()
                    == 0
            };
            if records_removed {
                if dry_run {
                    inodes.release(&unit.record_files);
                }
            } else {
                kept_records.insert(index);
            }
            remaining[index] -= 1;
            removed.insert(unit.directory.clone());
            outcome.removed_units += 1;
        }
    }
    // A stamp whose unit is gone is left over from an interrupted removal, or
    // a hit that raced one. A lease means a build may be recreating its unit.
    for entry in entries.iter().filter(|entry| entry.record.is_some()) {
        if entry.orphan_stamps.is_empty() {
            continue;
        }
        // A preview probes the lease as a real run does, and counts what it
        // would remove without removing it.
        match deletion_guard(root, &entry.key, !dry_run) {
            Ok(guard) if !guard.active => {
                for (stamp, files) in &entry.orphan_stamps {
                    // A build since the scan may have made the unit again, or
                    // written this marker anew. None can start now.
                    if !is_leftover_record(stamp) {
                        continue;
                    }
                    if remove_tree(stamp, dry_run, &mut inodes) && dry_run {
                        inodes.release(files);
                    }
                }
            }
            Ok(_) => {}
            Err(error) => log::debug!("incremental checkout could not be reserved: {error}"),
        }
    }
    // Only empty, deleted checkouts lose their bookkeeping. An abandoned
    // checkout with usable units is still counted, regardless of its path.
    for (index, entry) in entries.iter().enumerate() {
        let Some(record) = &entry.record else {
            continue;
        };
        if remaining[index] != 0 || kept_records.contains(&index) || record.checkout_is_live(root) {
            continue;
        }
        let guard = match deletion_guard(root, &entry.key, !dry_run) {
            Ok(guard) => guard,
            Err(error) => {
                log::debug!("incremental checkout could not be reserved: {error}");
                continue;
            }
        };
        if guard.active {
            active.insert(index);
            continue;
        }
        // A compiler may have added a unit since enumeration. The registrar
        // now prevents a new lease; do not remove newly discovered state.
        if nested_entries(&entry.directory.join("blake3"))
            .iter()
            .any(|unit| {
                unit.file_type().is_ok_and(|kind| kind.is_dir())
                    && !retired::is_retired_name(&unit.file_name())
                    && (!dry_run || !removed.contains(&unit.path()))
            })
        {
            continue;
        }
        let tree = if dry_run {
            None
        } else {
            let tree = match RetiredTree::retire(&entry.directory) {
                Ok(tree) => tree,
                Err(error) => {
                    log::warn!(
                        "could not retire incremental checkout {}: {error}",
                        entry.directory.display()
                    );
                    continue;
                }
            };
            if let Some(tree) = &tree
                && let Err(error) = (hooks.unlink)(tree, Some(&mut inodes))
            {
                restore_retired_checkout(tree, &entry.directory, &error)?;
                log::warn!(
                    "could not unlink incremental checkout record {}: {error}",
                    entry.directory.display()
                );
                continue;
            }
            guard.cleanup();
            tree
        };
        drop(guard);
        let removed = if dry_run {
            inodes.release(&entry.files);
            true
        } else {
            tree.as_ref()
                .is_none_or(|tree| remove_tree(tree.path(), false, &mut inodes))
        };
        if removed {
            outcome.removed_directories += 1;
        }
    }
    outcome.removed_bytes = outcome
        .remaining_bytes
        .saturating_sub(inodes.bytes)
        .saturating_add(swept_bytes);
    outcome.remaining_bytes = inodes.bytes;
    outcome.skipped_active_directories = active.len() as u64;
    outcome.remaining_directories -= outcome.removed_directories;
    outcome.remaining_units -= outcome.removed_units;
    if let Some(max_bytes) = max_bytes
        && outcome.remaining_bytes > max_bytes
    {
        log::warn!(
            "learned incremental state still holds {} after collection, over the {} budget; active units, untracked checkouts, and checkout bookkeeping are kept",
            bytesize::ByteSize::b(outcome.remaining_bytes)
                .display()
                .iec(),
            bytesize::ByteSize::b(max_bytes).display().iec(),
        );
    }
    Ok(outcome)
}

fn restore_unit_records(records: &[(PathBuf, RetiredTree)], cause: &std::io::Error) {
    for (live, retired) in records {
        if let Err(restore_error) = std::fs::rename(retired.path(), live) {
            log::warn!(
                "could not restore incremental record {} from {} after retirement failed ({cause}): {restore_error}",
                live.display(),
                retired.path().display()
            );
        }
    }
}

/// Delete retired trees a crash or an upgrade left behind, returning the bytes
/// freed. A preview deletes nothing and returns what deleting would free.
///
/// Before the live-state snapshot, all retired trees are measured together
/// and a file is credited only when its last link goes. A file linked from
/// two retired trees counts once, and one still linked from a live checkout
/// frees nothing. Survivors are then measured alongside live state so they
/// remain visible to the budget.
fn sweep_retired(root: &Path, dry_run: bool) -> u64 {
    let trees = retired_trees(root);
    if dry_run {
        return reclaimable(&trees);
    }
    let mut inodes = Inodes::default();
    for tree in &trees {
        inodes.measure(tree, &HashSet::new());
    }
    let measured = inodes.bytes;
    for tree in &trees {
        remove_tree(tree, false, &mut inodes);
    }
    measured.saturating_sub(inodes.bytes)
}

fn retired_trees(root: &Path) -> Vec<PathBuf> {
    let mut trees = retired_children(root);
    for entry in nested_entries(root) {
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry.file_name() != LOCKS_DIR
            && !retired::is_retired_name(&entry.file_name())
        {
            trees.extend(retired_children(&entry.path().join("blake3")));
        }
    }
    trees
}

/// What deleting `trees` would free: each file once, and only when every link
/// it has is inside them, which is when a real removal would credit it.
fn reclaimable(trees: &[PathBuf]) -> u64 {
    let mut files: HashMap<FileKey, (u64, u64, Option<u64>)> = HashMap::new();
    for tree in trees {
        let mut pending = vec![tree.clone()];
        while let Some(path) = pending.pop() {
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                pending.extend(nested_entries(&path).into_iter().map(|entry| entry.path()));
            } else if metadata.is_file() {
                let (key, links) = file_identity(&path, &metadata);
                files.entry(key).or_insert((metadata.len(), 0, links)).1 += 1;
            }
        }
    }
    files
        .values()
        .filter(|(_, seen, links)| links.is_some_and(|links| *seen >= links))
        .map(|(bytes, ..)| bytes)
        .sum()
}

fn retired_children(parent: &Path) -> Vec<PathBuf> {
    nested_entries(parent)
        .into_iter()
        .filter(|entry| retired::is_retired_name(&entry.file_name()))
        .map(|entry| entry.path())
        .collect()
}

/// Remove a tree or a single file. A file whose every link went is forgotten
/// in the ledger whichever owners still reference it: the data is gone. Other
/// files are released by their owners as before.
///
/// The removal is `std::fs::remove_dir_all`, which never follows a link, even
/// one swapped in for a directory while it runs; symlinks inside are removed
/// themselves and free nothing measured.
fn remove_tree(directory: &Path, dry_run: bool, inodes: &mut Inodes) -> bool {
    if dry_run {
        return true;
    }
    let removal = crate::disk_usage::remove_tree_reporting(
        directory,
        |path, metadata| metadata.is_file().then(|| file_identity(path, metadata)),
        |(key, _)| key.clone(),
    );
    // Link counts are from before the removal, so a file linked twice inside
    // the tree went only when both links did.
    let mut removed = HashMap::<FileKey, (u64, Option<u64>)>::new();
    for (key, links) in removal.files {
        removed.entry(key).or_insert((0, links)).0 += 1;
    }
    for (key, (paths, links)) in removed {
        if links.is_some_and(|links| paths >= links) {
            inodes.forget(&key);
        }
    }
    match removal.result {
        Ok(()) => true,
        Err(error) => {
            log::warn!(
                "could not remove incremental state {}: {error}",
                directory.display()
            );
            false
        }
    }
}

struct Unit {
    directory: PathBuf,
    /// Every owner's references: the finished sessions' and the rest's.
    files: Vec<FileKey>,
    last_used: u64,
    /// Finished sessions, oldest first, each its own owner in the ledger.
    sessions: Vec<Session>,
    /// The churn record and last-use stamp beside the unit, which go with it.
    records: Vec<PathBuf>,
    record_files: Vec<FileKey>,
}

fn nested_entries(directory: &Path) -> Vec<std::fs::DirEntry> {
    match std::fs::read_dir(directory) {
        Ok(listing) => listing
            .filter_map(|entry| match entry {
                Ok(entry) => Some(entry),
                Err(error) => {
                    warn_walk_error(directory, &error);
                    None
                }
            })
            .collect(),
        Err(error) => {
            warn_walk_error(directory, &error);
            Vec::new()
        }
    }
}

fn warn_walk_error(path: &Path, error: &std::io::Error) {
    if error.kind() != std::io::ErrorKind::NotFound {
        log::warn!(
            "could not inspect incremental state {}: {error}",
            path.display()
        );
    }
}

/// A checkout's units, and what is left over beside them: last-use stamps
/// whose unit is gone, and markers too old to explain anything.
fn units(directory: &Path, inodes: &mut Inodes) -> (Vec<Unit>, Vec<(PathBuf, Vec<FileKey>)>) {
    let mut units = Vec::new();
    let mut orphans = Vec::new();
    for entry in nested_entries(&directory.join("blake3")) {
        if retired::is_retired_name(&entry.file_name()) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            units.extend(measure_unit(path, inodes));
        } else if kind.is_file() && is_leftover_record(&path) {
            let files = inodes.measure(&path, &HashSet::new());
            orphans.push((path, files));
        }
    }
    (units, orphans)
}

/// Whether a file beside the units is a last-use stamp whose unit is gone, or
/// a removal marker whose unit is gone and that is too old to explain an empty
/// start. While the unit is there, the marker says rustc did not empty it.
fn is_leftover_record(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    if path.with_extension("").exists() {
        return false;
    }
    extension == USE_STAMP_EXTENSION
        || (extension.starts_with(EMPTIED_EXTENSION_PREFIX)
            && std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(marker_is_stale))
}

/// When a unit was last used: the newest of its last-use stamp, which a cache
/// hit refreshes, and its newest rustc session, or the directory's own mtime
/// when it has no session yet.
fn last_used(directory: &Path) -> Option<u64> {
    let metadata = std::fs::metadata(directory).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    // A leftover staging directory's stamp path is its destination unit's.
    let stamp = (!is_leftover_staging(directory))
        .then(|| std::fs::metadata(use_stamp_path(directory)).ok())
        .flatten()
        .and_then(|stamp| stamp.modified().ok());
    let used = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| std::fs::read_dir(entry.path()).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("s-"))
        .filter_map(|entry| {
            entry
                .metadata()
                .ok()
                .filter(|metadata| metadata.is_dir())?
                .modified()
                .ok()
        })
        .max()
        .or_else(|| metadata.modified().ok())
        .max(stamp)
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |age| age.as_secs());
    Some(used)
}

/// A finished rustc session, `<unit>/<crate>/s-<time>-<random>-<hash>`.
struct Session {
    directory: PathBuf,
    lock: PathBuf,
    files: Vec<FileKey>,
}

impl Session {
    /// The name rustc gives this session while writing it, and an eviction
    /// while removing it.
    fn unfinished(&self) -> PathBuf {
        let mut unfinished = self.lock.with_extension("").into_os_string();
        unfinished.push("-working");
        PathBuf::from(unfinished)
    }
}

/// A unit's finished sessions and their lock files, oldest first. Sessions
/// are only ever directly inside a crate's directory.
fn finished_sessions(unit: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut sessions = Vec::new();
    for krate in nested_entries(unit) {
        if !krate.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for session in nested_entries(&krate.path()) {
            let name = session.file_name();
            let Some(lock) = session_lock_name(&name) else {
                continue;
            };
            if !name.to_string_lossy().starts_with("s-") || is_unfinished_session(&name) {
                continue;
            }
            let Some(modified) = session
                .metadata()
                .ok()
                .filter(|metadata| metadata.is_dir())
                .and_then(|metadata| metadata.modified().ok())
            else {
                continue;
            };
            sessions.push((modified, session.path(), krate.path().join(lock)));
        }
    }
    sessions.sort();
    sessions
        .into_iter()
        .map(|(_, session, lock)| (session, lock))
        .collect()
}

fn measure_unit(directory: PathBuf, inodes: &mut Inodes) -> Option<Unit> {
    let last_used = last_used(&directory)?;
    // A leftover staging directory's adjacent records are its destination
    // unit's, so do not collect them.
    let records = if is_leftover_staging(&directory) {
        Vec::new()
    } else {
        vec![directory.with_extension("json"), use_stamp_path(&directory)]
    };
    // Each finished session is an owner of its own, so removing one frees
    // only what no other session, working session, or unit still holds.
    let sessions = finished_sessions(&directory)
        .into_iter()
        .map(|(session, lock)| Session {
            files: inodes.measure(&session, &HashSet::new()),
            directory: session,
            lock,
        })
        .collect::<Vec<_>>();
    let excluded = sessions
        .iter()
        .map(|session| session.directory.clone())
        .collect::<HashSet<_>>();
    let mut files = inodes.measure(&directory, &excluded);
    for session in &sessions {
        files.extend(session.files.iter().cloned());
    }
    let mut record_files = Vec::new();
    for record in &records {
        record_files.extend(inodes.measure(record, &HashSet::new()));
    }
    Some(Unit {
        files,
        sessions,
        directory,
        last_used,
        records,
        record_files,
    })
}

/// Whether a unit's state exceeds the backstop: more than half the budget.
/// The compile path then stops using it, and collection stops keeping it for
/// recent use.
///
/// This runs on every learned compile, so it sums sizes first, one directory
/// listing per directory. The sum counts a linked file once per link and so
/// never undercounts; only a sum over the limit is measured again, link-aware,
/// which on Windows opens every file.
pub(crate) fn exceeds_backstop(unit: &Path, budget: Option<u64>) -> bool {
    budget.is_some_and(|budget| {
        let limit = budget / 2;
        listed_bytes(unit) > limit && tree_bytes(unit) > limit
    })
}

/// The sizes of every file under `root`, each link counted.
fn listed_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in listing.flatten() {
            // Not followed: a symlink is neither descended into nor counted.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

fn use_stamp_path(unit: &Path) -> PathBuf {
    unit.with_extension(USE_STAMP_EXTENSION)
}

/// A `<unit>.seeding-<pid>` directory that an mbx version which seeded state
/// from other checkouts left behind, whose name `with_extension` maps to the
/// destination unit's records and stamp; or an archive import's staging
/// directory, which has no records of its own.
fn is_leftover_staging(directory: &Path) -> bool {
    directory.file_name().is_some_and(|name| {
        name.to_string_lossy().contains(".seeding-") || archive::is_import_staging(name)
    })
}

fn rejection(budget: u64) -> Vec<u8> {
    format!("r {budget}").into_bytes()
}

/// Set a stamp's content and mtime, creating it if needed.
fn write_stamp(stamp: &Path, content: &[u8], modified: SystemTime) {
    let written = std::fs::File::create(stamp).and_then(|mut file| {
        std::io::Write::write_all(&mut file, content)?;
        file.set_modified(modified)
    });
    if let Err(error) = written {
        log::debug!(
            "could not update the incremental use stamp {}: {error}",
            stamp.display()
        );
    }
}

/// Record a cache hit as a use of `unit`, a unit directory of this checkout,
/// so collection does not mistake state restored on every build for idle
/// state. Only a unit with state here gets a stamp. At most one write a
/// minute, and none while the compile path's backstop rejects the unit's
/// state under the current `budget`: that state is waiting to be collected.
pub(crate) fn stamp_use(unit: &Path, budget: Option<u64>) {
    if !unit.is_dir() {
        return;
    }
    let stamp = use_stamp_path(unit);
    if let Ok(metadata) = std::fs::metadata(&stamp) {
        let recent = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() < USE_STAMP_THROTTLE_SECS);
        if recent
            || budget.is_some_and(|budget| {
                metadata.len() > 0
                    && std::fs::read(&stamp).is_ok_and(|held| held == rejection(budget))
            })
        {
            return;
        }
    }
    write_stamp(&stamp, b"", SystemTime::now());
}

/// The compile path's backstop rejected `unit`'s state under `budget`. Hits
/// stop refreshing it until a compile accepts it or the budget changes, so
/// it ages like unused state. Its last use stays as it was.
pub(crate) fn mark_rejected(unit: &Path, budget: u64) {
    let stamp = use_stamp_path(unit);
    let content = rejection(budget);
    if std::fs::read(&stamp).is_ok_and(|held| held == content) {
        return;
    }
    let modified = std::fs::metadata(&stamp)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(UNIX_EPOCH);
    write_stamp(&stamp, &content, modified);
}

/// A compile accepted `unit`'s state: clear any earlier rejection.
pub(crate) fn clear_rejection(unit: &Path) {
    let stamp = use_stamp_path(unit);
    if std::fs::metadata(&stamp).is_ok_and(|metadata| metadata.len() > 0) {
        write_stamp(&stamp, b"", SystemTime::now());
    }
}

/// Record that rustc is about to run in `unit`, which holds no finished
/// session. One that stops at a syntax error leaves no other sign of it.
pub(crate) fn mark_started_empty(unit: &Path) {
    mark_emptied(unit, Emptied::Unfinished);
}

/// Record why `unit` has no finished session left.
fn mark_emptied(unit: &Path, why: Emptied) {
    mark_emptied_since(unit, why, &markers(unit));
}

/// Record why `unit` has no finished session left, where `before` are its
/// markers from before the sessions were removed.
///
/// Compiles do not wait for a collection, so one may have started on the empty
/// unit since. It wrote a marker then, which is the later news and stays.
/// Otherwise this marker has to be the latest: an earlier one that is not
/// older, because the file system's times are coarse or the clock went back,
/// is removed.
fn mark_emptied_since(unit: &Path, why: Emptied, before: &Markers) {
    let others = || {
        Emptied::ALL
            .into_iter()
            .zip(before)
            .filter(|(other, _)| *other != why)
    };
    // One that is gone was removed below, for an earlier session of this unit.
    if others().any(|(other, at)| marker_time(unit, other).is_some_and(|now| Some(now) != *at)) {
        return;
    }
    write_stamp(&why.marker(unit), b"", SystemTime::now());
    let Some(written) = marker_time(unit, why) else {
        return;
    };
    for (other, at) in others() {
        if at.is_some_and(|at| at >= written) && marker_time(unit, other) == *at {
            let _ = std::fs::remove_file(other.marker(unit));
        }
    }
}

/// When each of [`Emptied::ALL`] was last recorded for a unit.
type Markers = [Option<SystemTime>; Emptied::ALL.len()];

fn markers(unit: &Path) -> Markers {
    Emptied::ALL.map(|why| marker_time(unit, why))
}

fn marker_time(unit: &Path, why: Emptied) -> Option<SystemTime> {
    std::fs::metadata(why.marker(unit))
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn marker_is_stale(modified: SystemTime) -> bool {
    modified
        .elapsed()
        .is_ok_and(|age| age.as_secs() > EMPTIED_MARKER_MAX_AGE_SECS)
}

/// rustc ran in the unit and left no finished session.
const NO_SESSION: &str = "no-finished-session";
const NO_EARLIER_STATE: &str = "no-earlier-state";

/// Why `unit`, which holds no finished session, has none.
///
/// The latest marker says. A crate's directory inside the unit also says that
/// rustc ran there, for state from an mbx version that wrote no markers: its
/// mtime moves whenever rustc starts or drops a session, so a marker holds only
/// if that is not later. A marker too old to name its reason still means that
/// no later run failed. The unit's own directory says nothing: mbx creates it
/// before a lookup that can still hit.
pub(crate) fn empty_reason(unit: &Path) -> &'static str {
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    };
    let emptied = Emptied::ALL
        .into_iter()
        .filter_map(|why| Some((marker_time(unit, why)?, why)))
        .max_by_key(|(at, _)| *at);
    let last_run = std::fs::read_dir(unit)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| modified(&entry.path()))
        .max();
    match (emptied, last_run) {
        (Some((at, why)), last_run) if last_run.is_none_or(|run| run <= at) => {
            if marker_is_stale(at) {
                NO_EARLIER_STATE
            } else {
                why.reason()
            }
        }
        (_, Some(_)) => NO_SESSION,
        (_, None) => NO_EARLIER_STATE,
    }
}

/// Hold all existing rustc session locks through deletion; a held lock means
/// the unit is in use. Never wait for a compiler while collecting.
fn unit_locks(directory: &Path, dry_run: bool) -> Result<Option<Vec<fslock::LockFile>>> {
    let now = now_secs();
    let mut paths = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let listing = match std::fs::read_dir(&directory) {
            Ok(listing) => listing,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn_walk_error(&directory, &error);
                return Ok(None);
            }
        };
        for entry in listing {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warn_walk_error(&directory, &error);
                    return Ok(None);
                }
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warn_walk_error(&entry.path(), &error);
                    return Ok(None);
                }
            };
            if kind.is_dir() {
                pending.push(entry.path());
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let session = kind.is_dir() && name.starts_with("s-");
            // An archive import holds its staging directory's lock while it
            // runs, as a compiler holds a session's.
            let lock = kind.is_file()
                && ((name.starts_with("s-") && name.ends_with(".lock"))
                    || name == IMPORT_STAGING_LOCK);
            if session || lock {
                let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
                    Ok(modified) => modified,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        warn_walk_error(&entry.path(), &error);
                        return Ok(None);
                    }
                }
                .duration_since(UNIX_EPOCH)
                .map_or(now, |time| time.as_secs());
                // rustc creates its lock file before flocking it. Do not win
                // that race against a starting compiler; a unit used within
                // the last minute is not an eviction candidate anyway.
                if now.saturating_sub(modified) <= SESSION_START_GRACE_SECS {
                    return Ok(None);
                }
            }
            if lock {
                paths.push(entry.path());
            }
        }
    }
    let mut locks = Vec::new();
    // A preview must never take a compiler's lock, even momentarily.
    if !dry_run {
        for path in paths {
            let mut lock = match fslock::LockFile::open(&path) {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    warn_walk_error(&path, &error);
                    return Ok(None);
                }
            };
            match lock.try_lock() {
                Ok(true) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                result => {
                    if let Err(error) = result {
                        warn_walk_error(&path, &error);
                    }
                    return Ok(None);
                }
            }
            locks.push(lock);
        }
    }
    Ok(Some(locks))
}

/// Whether a finished session and its lock file are past the grace a
/// starting compiler gets between creating its lock file and locking it.
/// Takes no lock: a preview decides with this alone.
fn session_is_settled(session: &Session, now: u64) -> bool {
    [&session.directory, &session.lock].into_iter().all(|path| {
        std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                let modified = modified
                    .duration_since(UNIX_EPOCH)
                    .map_or(now, |time| time.as_secs());
                now.saturating_sub(modified) > SESSION_START_GRACE_SECS
            })
    })
}

/// Remove one finished session of a live checkout the way rustc's own
/// collector does: only under an exclusive lock on its lock file. A compiler
/// starting from the session, or a compiler reusing it, holds that lock shared.
/// `lock_session` takes the lock, and the session is kept when it returns
/// `false`.
///
/// Under the lock, the session is first renamed to the unfinished name rustc
/// gives a session it is writing, so if removal stops halfway no compiler or
/// compiler ever starts from what is left; rustc collects such a directory once
/// its lock is free. The lock file goes once the session has.
///
/// `on_unavailable` runs once the session has that name and is still locked,
/// before the removal, which can take a while.
///
/// Returns `None` when the session was kept, and otherwise whether it is
/// gone entirely. Only files whose last link went are credited.
fn evict_session(
    session: &Session,
    inodes: &mut Inodes,
    lock_session: impl FnOnce(&mut fslock::LockFile) -> Result<bool, fslock::Error>,
    on_unavailable: impl FnOnce(),
) -> Option<bool> {
    // fslock creates a missing file. A missing lock file means rustc is
    // removing the session, or already has.
    if !std::fs::symlink_metadata(&session.lock).is_ok_and(|metadata| metadata.is_file()) {
        return None;
    }
    let mut lock = fslock::LockFile::open(&session.lock).ok()?;
    if !lock_session(&mut lock).ok()? {
        return None;
    }
    if !std::fs::symlink_metadata(&session.directory).is_ok_and(|metadata| metadata.is_dir()) {
        return None;
    }
    let unfinished = session.unfinished();
    let mut renamed = std::fs::rename(&session.directory, &unfinished);
    // An earlier eviction that stopped halfway may have left the name taken.
    // The lock held here guards that directory too.
    if renamed.is_err()
        && std::fs::symlink_metadata(&unfinished).is_ok_and(|metadata| metadata.is_dir())
        && remove_tree(&unfinished, false, inodes)
    {
        renamed = std::fs::rename(&session.directory, &unfinished);
    }
    if let Err(error) = renamed {
        warn_walk_error(&session.directory, &error);
        return None;
    }
    on_unavailable();
    let removed = remove_tree(&unfinished, false, inodes);
    if removed {
        // Removed while still held, as rustc does; rustc also removes a
        // stray lock file whose session is gone.
        let _ = std::fs::remove_file(&session.lock);
    }
    drop(lock);
    Some(removed)
}

/// Remove every session of `unit` that rustc has finished, waiting for whoever
/// is using one. A session a compiler is still writing is left to the build
/// that runs it, which checks what it was made from in turn.
///
/// Fails when one may still be there for a compiler to start from, which a
/// directory that cannot be listed counts as.
pub(crate) fn remove_finished_sessions(unit: &Path) -> Result<()> {
    remove_sessions(unit, Emptied::Discarded)
}

/// [`remove_finished_sessions`] for state that rustc fails with.
pub(crate) fn remove_failing_sessions(unit: &Path) -> Result<()> {
    remove_sessions(unit, Emptied::Failing)
}

fn remove_sessions(unit: &Path, why: Emptied) -> Result<()> {
    let list = |directory: &Path| -> Result<Vec<std::fs::DirEntry>> {
        match std::fs::read_dir(directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            listing => listing
                .and_then(Iterator::collect)
                .wrap_err_with(|| format!("could not list {}", directory.display())),
        }
    };
    let mut inodes = Inodes::default();
    let before = markers(unit);
    for krate in list(unit)? {
        // The directories of crates are the only ones here.
        if krate.file_type().is_ok_and(|kind| !kind.is_dir()) {
            continue;
        }
        for entry in list(&krate.path())? {
            let name = entry.file_name();
            // A lock file is not named as a session is.
            let Some(lock) = session_lock_name(&name) else {
                continue;
            };
            if is_unfinished_session(&name) {
                continue;
            }
            let session = Session {
                directory: entry.path(),
                lock: krate.path().join(lock),
                files: Vec::new(),
            };
            let mark = || mark_emptied_since(unit, why, &before);
            evict_session(
                &session,
                &mut inodes,
                |lock| lock.lock().map(|()| true),
                mark,
            );
            if !std::fs::symlink_metadata(&session.directory)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                jdx_err::bail!("{} could not be removed", session.directory.display());
            }
            // Now, not after the loop: a later session may fail to go.
            mark();
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RemoveOutcome {
    Missing,
    Removed(u64),
    Active,
}

/// Remove learned incremental state for exactly one workspace.
pub(crate) fn remove_workspace(root: &Path, workspace_root: &Path) -> Result<RemoveOutcome> {
    remove_workspace_with(root, workspace_root, || {})
}

fn remove_workspace_with(
    root: &Path,
    workspace_root: &Path,
    on_retired: impl FnOnce(),
) -> Result<RemoveOutcome> {
    remove_workspace_with_unlink(root, workspace_root, on_retired, |tree| {
        unlink_retired_checkout_record(tree, None)
    })
}

fn remove_workspace_with_unlink(
    root: &Path,
    workspace_root: &Path,
    on_retired: impl FnOnce(),
    unlink: impl FnOnce(&RetiredTree) -> std::io::Result<u64>,
) -> Result<RemoveOutcome> {
    let key = checkout_key(workspace_root);
    let directory = root.join(&key);
    let Some(record) = read_record(&directory.join(RECORD_FILE)) else {
        return Ok(RemoveOutcome::Missing);
    };
    if record.workspace_root != workspace_root {
        return Ok(RemoveOutcome::Missing);
    }
    let guard = deletion_guard(root, &key, true)?;
    if guard.active {
        return Ok(RemoveOutcome::Active);
    }
    let tree = RetiredTree::retire(&directory)?;
    let record_bytes = match tree.as_ref().map(unlink).transpose() {
        Ok(bytes) => bytes.unwrap_or(0),
        Err(error) => {
            restore_retired_checkout(tree.as_ref().unwrap(), &directory, &error)?;
            return Err(error.into());
        }
    };
    guard.cleanup();
    drop(guard);
    on_retired();
    let bytes = tree
        .as_ref()
        .map_or(0, RetiredTree::bytes)
        .saturating_add(record_bytes);
    if let Some(tree) = tree {
        tree.remove()?;
    }
    Ok(RemoveOutcome::Removed(bytes))
}

/// Restore under the registrar before a failed unlink can expose state.
fn restore_retired_checkout(
    tree: &RetiredTree,
    live: &Path,
    unlink_error: &std::io::Error,
) -> Result<()> {
    std::fs::rename(tree.path(), live).wrap_err_with(|| {
        format!(
            "failed to restore incremental checkout {} from {} after record unlink failed: {unlink_error}",
            live.display(),
            tree.path().display()
        )
    })
}

/// Remove the record under the registrar so older binaries cannot discover
/// the retired checkout as usable state, even though they scan its name.
fn unlink_retired_checkout_record(
    tree: &RetiredTree,
    inodes: Option<&mut Inodes>,
) -> std::io::Result<u64> {
    let path = tree.path().join(RECORD_FILE);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let (key, links) = file_identity(&path, &metadata);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    if let Some(inodes) = inodes
        && links == Some(1)
    {
        inodes.forget(&key);
    }
    Ok(metadata.len())
}

struct Entry {
    key: String,
    directory: PathBuf,
    units: Vec<Unit>,
    orphan_stamps: Vec<(PathBuf, Vec<FileKey>)>,
    files: Vec<FileKey>,
    record: Option<CheckoutRecord>,
}

struct Snapshot {
    entries: Vec<Entry>,
    inodes: Inodes,
}

fn entries(root: &Path, include_retired: bool) -> Result<Snapshot> {
    let mut snapshot = Snapshot {
        entries: Vec::new(),
        inodes: Inodes::default(),
    };
    let listing = match std::fs::read_dir(root) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(snapshot),
        Err(error) => return Err(error.into()),
    };
    for entry in listing {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn_walk_error(root, &error);
                continue;
            }
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || entry.file_name() == LOCKS_DIR
            || retired::is_retired_name(&entry.file_name())
        {
            continue;
        }
        let directory = entry.path();
        let record = read_record(&directory.join(RECORD_FILE));
        let (units, orphan_stamps) = units(&directory, &mut snapshot.inodes);
        let mut excluded = units
            .iter()
            .map(|unit| unit.directory.clone())
            .collect::<HashSet<_>>();
        excluded.extend(units.iter().flat_map(|unit| unit.records.iter().cloned()));
        excluded.extend(orphan_stamps.iter().map(|(stamp, _)| stamp.clone()));
        excluded.extend(
            nested_entries(&directory.join("blake3"))
                .into_iter()
                .filter(|entry| retired::is_retired_name(&entry.file_name()))
                .map(|entry| entry.path()),
        );
        let files = snapshot.inodes.measure(&directory, &excluded);
        snapshot.entries.push(Entry {
            key: entry.file_name().to_string_lossy().into_owned(),
            record,
            files,
            units,
            orphan_stamps,
            directory,
        });
    }
    if include_retired {
        // Retired state occupies space without being a usable checkout or
        // unit. Use the live ledger to count cross-boundary hard links once.
        for tree in retired_trees(root) {
            snapshot.inodes.measure(&tree, &HashSet::new());
        }
    }
    Ok(snapshot)
}

fn checkout_key(workspace_root: &Path) -> String {
    CacheDigest::blake3(workspace_root.as_os_str().as_encoded_bytes()).hash[..16].to_string()
}

fn lock_dir(root: &Path, key: &str) -> PathBuf {
    root.join(LOCKS_DIR).join(key)
}

fn registrar_path(root: &Path) -> PathBuf {
    root.join(LOCKS_DIR).join(REGISTRAR_FILE)
}

fn acquire_lease(root: &Path, key: &str) -> Result<ActiveLease> {
    let locks = lock_dir(root, key);
    let registrar_path = registrar_path(root);
    std::fs::create_dir_all(registrar_path.parent().expect("registrar has a parent"))?;
    let mut registrar = mbx_cache_core::open_shared_lock(&registrar_path)?;
    registrar.lock()?;
    std::fs::create_dir_all(&locks)?;
    // PIDs repeat across namespaces. Never wait on another session's lease
    // while holding the registrar its cleanup needs.
    let path = locks.join(format!(
        "{}-{}.lease",
        std::process::id(),
        crate::util::random_string(12)
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut lock = fslock::LockFile::open(&path)?;
    if !lock.try_lock()? {
        jdx_err::bail!("the incremental lease {} is already held", path.display());
    }
    drop(registrar);
    Ok(ActiveLease {
        lock: Some(lock),
        path,
        registrar_path,
    })
}

/// Lease a live checkout the collector trims, once, for the rest of the sweep.
///
/// The build's lease protects the checkout only while the build runs. Ours
/// keeps `mbx clean` or `mbx cache remove` from removing the checkout, and a
/// new build from recreating it under the same session names, between or
/// during the evictions of its units. Leases are per process, so builds are
/// not held up; later units of the checkout count as live for this sweep.
fn lease_for_trimming(
    leases: &mut HashMap<String, ActiveLease>,
    root: &Path,
    key: &str,
) -> Result<()> {
    if !leases.contains_key(key) {
        leases.insert(key.to_string(), acquire_lease(root, key)?);
    }
    Ok(())
}

struct DeletionGuard {
    _registrar: Option<fslock::LockFile>,
    locks: PathBuf,
    active: bool,
    cleanup: bool,
}

impl DeletionGuard {
    fn cleanup(&self) {
        if self.cleanup {
            cleanup_lock_dir(&self.locks);
        }
    }
}

fn deletion_guard(root: &Path, key: &str, cleanup: bool) -> Result<DeletionGuard> {
    let locks = lock_dir(root, key);
    let registrar_path = registrar_path(root);
    if !cleanup && !registrar_path.exists() {
        // Lease registration always creates the registrar first.
        return Ok(DeletionGuard {
            _registrar: None,
            locks,
            active: false,
            cleanup,
        });
    }
    // These are mbx's own lease files, not rustc session locks: the rule
    // against preview lock acquisition does not apply here. The registrar
    // makes probing safe against a lease being created but not yet locked.
    std::fs::create_dir_all(registrar_path.parent().expect("registrar has a parent"))?;
    let mut registrar = mbx_cache_core::open_shared_lock(&registrar_path)?;
    registrar.lock()?;
    let active = probe_leases(&locks, cleanup)?;
    Ok(DeletionGuard {
        _registrar: cleanup.then_some(registrar),
        locks,
        active,
        cleanup,
    })
}

/// The caller holds the registrar so no lease can be registered mid-probe.
fn probe_leases(locks: &Path, cleanup: bool) -> Result<bool> {
    let mut active = false;
    let listing = match std::fs::read_dir(locks) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for entry in listing {
        let entry = entry?;
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("lease") {
            continue;
        }
        let mut lease = fslock::LockFile::open(&entry.path())?;
        if lease.try_lock()? {
            drop(lease);
            if cleanup {
                let _ = std::fs::remove_file(entry.path());
            }
        } else {
            active = true;
        }
    }
    Ok(active)
}

fn cleanup_lock_dir(locks: &Path) {
    // Older development builds placed the registrar in each checkout's lock
    // directory. It is safe to remove while the global registrar is held.
    let _ = std::fs::remove_file(locks.join(REGISTRAR_FILE));
    let _ = std::fs::remove_dir(locks);
}

/// rustc names a session it is still writing `s-<time>-<random>-working`,
/// and renames it once the compilation finishes.
fn is_unfinished_session(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with("s-") && name.ends_with("-working"))
}

/// Whether a unit's directory holds a session rustc finished:
/// `<crate>-<hash>/s-...`.
pub(crate) fn holds_finished_session(unit: &Path) -> bool {
    let Ok(crates) = std::fs::read_dir(unit) else {
        return false;
    };
    crates.flatten().any(|krate| {
        std::fs::read_dir(krate.path()).is_ok_and(|sessions| {
            sessions.flatten().any(|session| {
                let name = session.file_name();
                session.path().is_dir()
                    && name.to_str().is_some_and(|name| name.starts_with("s-"))
                    && !is_unfinished_session(&name)
            })
        })
    })
}

/// Give the metadata saved in `unit`'s finished sessions the current time, for
/// a compiler about to start from them.
///
/// When a crate's metadata is unchanged from its session, rustc hard links the
/// saved file into place as the new `.rmeta`, with the time of the compilation
/// that first wrote it. A cache hit since then may have put other metadata
/// there and dependents may have been built against that. Cargo compares file
/// times, so it would take those dependents for newer than this `.rmeta` and
/// never rebuild them.
///
/// This has to happen before the compiler runs: Cargo starts dependents as soon
/// as it hears of the metadata, and a time set after that would make them look
/// out of date instead.
///
/// The file is never the store's: the store copies an output that has a second
/// name.
pub(crate) fn freshen_saved_metadata(unit: &Path) -> Result<()> {
    let list = |directory: &Path| -> Result<Vec<std::fs::DirEntry>> {
        std::fs::read_dir(directory)
            .and_then(Iterator::collect)
            .wrap_err_with(|| format!("could not list {}", directory.display()))
    };
    for krate in list(unit)? {
        if !krate.file_type()?.is_dir() {
            continue;
        }
        for session in list(&krate.path())? {
            let name = session.file_name();
            if session_lock_name(&name).is_none() || is_unfinished_session(&name) {
                continue;
            }
            let metadata = session.path().join("metadata.rmeta");
            // A program has none.
            if metadata.is_file() {
                crate::materialize::set_modified_now(&metadata).wrap_err_with(|| {
                    format!("could not set the time of {}", metadata.display())
                })?;
            }
        }
    }
    Ok(())
}

/// Whether a finished session of `unit` holds an object file that is cut short
/// or otherwise unreadable, which no linker or archiver accepts.
pub(crate) fn holds_damaged_object(unit: &Path) -> bool {
    finished_sessions(unit)
        .iter()
        .flat_map(|(session, _)| nested_entries(session))
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "o"))
        .any(|path| std::fs::read(path).is_ok_and(|bytes| object_is_damaged(&bytes)))
}

fn object_is_damaged(bytes: &[u8]) -> bool {
    use object::{Object as _, ObjectSection as _};

    // Kinds the reader is built without: WebAssembly, LLVM bitcode, and AIX's
    // 32-bit and 64-bit XCOFF.
    const UNREAD: [&[u8]; 5] = [
        b"\0asm",
        b"BC\xC0\xDE",
        b"\xDE\xC0\x17\x0B",
        b"\x01\xDF",
        b"\x01\xF7",
    ];
    if UNREAD.iter().any(|magic| bytes.starts_with(magic)) {
        return false;
    }
    match object::File::parse(bytes) {
        Ok(object) => object.sections().any(|section| section.data().is_err()),
        Err(_) => true,
    }
}

/// The name of the lock file rustc keeps beside a session: the session's name
/// up to its third `-`, `s-<time>-<random>.lock`, the same before and after
/// rustc finishes the session.
fn session_lock_name(session: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    let name = session.to_str()?;
    let (end, _) = name.match_indices('-').nth(2)?;
    Some(format!("{}.lock", &name[..end]).into())
}

fn read_record(path: &Path) -> Option<CheckoutRecord> {
    let bytes = std::fs::read(path).ok()?;
    let record = serde_json::from_slice::<CheckoutRecord>(&bytes).ok()?;
    (record.version == RECORD_VERSION).then_some(record)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

// A sweep owns one reference per unit (and per bookkeeping tree), even if
// multiple session paths in that owner hard-link the same file.
#[derive(Clone, PartialEq, Eq, Hash)]
enum FileKey {
    Object(u64, u64),
    #[cfg(not(unix))]
    Path(PathBuf),
}

fn file_key(path: &Path, metadata: &std::fs::Metadata) -> FileKey {
    file_identity(path, metadata).0
}

/// A file's key and, where the platform tells, its number of links.
#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &std::fs::Metadata) -> (FileKey, Option<u64>) {
    use std::os::unix::fs::MetadataExt as _;
    (
        FileKey::Object(metadata.dev(), metadata.ino()),
        Some(metadata.nlink()),
    )
}

#[cfg(windows)]
fn file_identity(path: &Path, _metadata: &std::fs::Metadata) -> (FileKey, Option<u64>) {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    if let Ok(file) = std::fs::File::open(path) {
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // The handle stays open and the output points to a correctly sized buffer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } != 0 {
            let info = unsafe { info.assume_init() };
            return (
                FileKey::Object(
                    u64::from(info.dwVolumeSerialNumber),
                    (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
                ),
                Some(u64::from(info.nNumberOfLinks)),
            );
        }
    }
    // An unknown count credits nothing.
    (FileKey::Path(path.to_path_buf()), None)
}

#[cfg(not(any(unix, windows)))]
fn file_identity(path: &Path, _metadata: &std::fs::Metadata) -> (FileKey, Option<u64>) {
    (FileKey::Path(path.to_path_buf()), None)
}

#[derive(Default)]
struct Inodes {
    files: HashMap<FileKey, (u64, usize)>,
    bytes: u64,
    /// Files the size settings alone would have kept, and the bytes of those
    /// that are gone.
    spared: HashSet<FileKey>,
    spared_bytes: u64,
}

impl Inodes {
    /// Walk each subtree once, deduplicating both inside an owner and across
    /// owners. Bookkeeping participates in the same whole-sweep accounting.
    fn measure(&mut self, root: &Path, excluded: &HashSet<PathBuf>) -> Vec<FileKey> {
        let mut files = HashSet::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            if excluded.contains(&path) {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                pending.extend(nested_entries(&path).into_iter().map(|entry| entry.path()));
            } else if metadata.is_file() {
                let key = file_key(&path, &metadata);
                self.files.entry(key.clone()).or_insert((metadata.len(), 0));
                files.insert(key);
            }
        }
        for key in &files {
            let (bytes, references) = self.files.get_mut(key).expect("measured inode");
            if *references == 0 {
                self.bytes = self.bytes.saturating_add(*bytes);
            }
            *references += 1;
        }
        files.into_iter().collect()
    }

    fn release(&mut self, files: &[FileKey]) {
        for key in files {
            let (bytes, references) = self.files.get_mut(key).expect("measured inode");
            // Already forgotten: its last link went with an evicted session.
            if *references == 0 {
                continue;
            }
            *references -= 1;
            if *references == 0 {
                self.bytes = self.bytes.saturating_sub(*bytes);
            }
        }
    }

    /// Follow `files`, which are about to go, as ones the size settings alone
    /// would have kept.
    fn spare(&mut self, files: &[FileKey]) {
        self.spared.extend(files.iter().cloned());
    }

    /// A file's last link was removed: whatever owners remain, the data is
    /// gone. A file this sweep never measured frees nothing it counted.
    fn forget(&mut self, key: &FileKey) {
        if let Some((bytes, references)) = self.files.get_mut(key)
            && *references > 0
        {
            *references = 0;
            self.bytes = self.bytes.saturating_sub(*bytes);
            if self.spared.contains(key) {
                self.spared_bytes = self.spared_bytes.saturating_add(*bytes);
            }
        }
    }
}

/// The size of learned state, each distinct file once however many links it
/// has: what the compiler's backstop and the collector both weigh.
pub(crate) fn tree_bytes(root: &Path) -> u64 {
    let mut inodes = Inodes::default();
    inodes.measure(root, &HashSet::new());
    inodes.bytes
}

// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;

    /// Collect with the last hour's units kept, or on a disk so short that they
    /// are not, where `budget` is also all the size settings ask for.
    fn collect(
        root: &Path,
        max_bytes: Option<u64>,
        max_age: Option<Duration>,
        dry_run: bool,
        hot_floor: bool,
        budget: Option<u64>,
    ) -> Result<PruneOutcome> {
        super::collect(
            root,
            max_bytes,
            max_age,
            dry_run,
            disk(hot_floor, budget),
            budget,
        )
    }

    fn disk(hot_floor: bool, size_limit: Option<u64>) -> Disk {
        if hot_floor {
            Disk::Ample
        } else {
            Disk::Short { size_limit }
        }
    }

    #[test]
    fn retired_checkouts_and_units_are_hidden_and_swept() {
        let cache = tempfile::tempdir().unwrap();
        let unit = "blake3/0123456789";
        let own = checkout_with_sessions(cache.path(), "own", 40, unit, &[]);
        let donor = checkout_with_sessions(cache.path(), "donor", 20, unit, &["s-2-b-finished"]);
        let retired = donor.with_file_name("donor.retired-123-leftover");
        std::fs::rename(&donor, &retired).unwrap();
        let nested = own.join("blake3/unused.retired-123-leftover");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("state"), b"nested").unwrap();
        let bytes = tree_bytes(&retired) + tree_bytes(&nested);
        assert_eq!(stats(cache.path()).unwrap().directories, 1);
        assert_eq!(stats(cache.path()).unwrap().units, 0);
        assert_eq!(
            workspaces(cache.path()).unwrap(),
            [PathBuf::from("/work/own")]
        );
        collect(cache.path(), None, None, true, false, None).unwrap();
        assert!(retired.exists());
        assert!(nested.exists());
        let outcome = collect(cache.path(), None, None, false, false, None).unwrap();
        assert!(outcome.removed_bytes >= bytes);
        assert!(!retired.exists());
        assert!(!nested.exists());
    }

    #[test]
    fn upgrading_defers_active_checkouts_and_never_discards_new_ones() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let unit = "blake3/0123456789";
        let busy = checkout_with_sessions(cache.path(), "busy", 20, unit, &["s-2-b-finished"]);
        checkout_with_sessions(cache.path(), "idle", 10, unit, &["s-1-a-finished"]);
        std::fs::remove_file(cache.path().join(EPOCH_FILE)).unwrap();
        let lease = acquire_lease(cache.path(), "busy").unwrap();
        assert!(deletion_guard(cache.path(), "busy", false).unwrap().active);
        let _checkout = touch(cache.path(), workspace.path()).unwrap();
        assert_eq!(read_epoch(cache.path()).unwrap().pending, ["busy"]);
        assert!(busy.exists());
        assert!(!cache.path().join("idle").exists());

        let fresh_workspace = tempfile::tempdir().unwrap();
        let fresh = touch(cache.path(), fresh_workspace.path()).unwrap();
        let session = fresh
            .directory
            .join(unit)
            .join("widget-0abc/s-3-c-finished");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("dep-graph.bin"), b"fresh state").unwrap();
        std::fs::write(session.with_file_name("s-3-c.lock"), b"").unwrap();
        drop(fresh);
        let _again = touch(cache.path(), workspace.path()).unwrap();
        assert!(session.exists());
        assert_eq!(read_epoch(cache.path()).unwrap().pending, ["busy"]);
        drop(lease);
        let _last = touch(cache.path(), workspace.path()).unwrap();
        assert!(!busy.exists());
        assert!(session.exists());
        assert!(copy_state_ready(cache.path()));
        assert!(!lock_dir(cache.path(), "busy").exists());
    }

    #[test]
    fn a_lease_from_another_pid_namespace_does_not_block_a_session() {
        // Isolate the old process-local counter, so the held name is exactly
        // the one the pre-fix implementation would try first.
        const CHILD_ENV: &str = "MBX_TEST_INCREMENTAL_LEASE_COLLISION";
        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "incremental::tests::a_lease_from_another_pid_namespace_does_not_block_a_session",
                    "--exact",
                    "--test-threads=1",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains("test result: ok. 1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let cache = tempfile::tempdir().unwrap();
        let key = "checkout";
        let locks = lock_dir(cache.path(), key);
        std::fs::create_dir_all(&locks).unwrap();
        let occupied = locks.join(format!("{}-0.lease", std::process::id()));
        std::fs::write(&occupied, b"another namespace's lease").unwrap();
        let mut other = fslock::LockFile::open(&occupied).unwrap();
        assert!(other.try_lock().unwrap());

        let root = cache.path().to_path_buf();
        let (sent, received) = std::sync::mpsc::channel();
        let acquiring = std::thread::spawn(move || {
            let _ = sent.send(acquire_lease(&root, key));
        });
        let own = received
            .recv_timeout(Duration::from_secs(5))
            .expect("lease acquisition must not wait for another namespace")
            .unwrap();
        acquiring.join().unwrap();
        assert_ne!(own.path, occupied);
        assert!(deletion_guard(cache.path(), key, false).unwrap().active);
        let own_path = own.path.clone();
        drop(own);
        assert!(!own_path.exists(), "normal lease drop removes its file");
        assert_eq!(
            std::fs::read(&occupied).unwrap(),
            b"another namespace's lease"
        );
        assert!(deletion_guard(cache.path(), key, false).unwrap().active);
        drop(other);
        let stale_contents = std::fs::read(&occupied).unwrap();
        assert!(!deletion_guard(cache.path(), key, false).unwrap().active);
        assert_eq!(
            std::fs::read(&occupied).unwrap(),
            stale_contents,
            "a preview must retain the stale lease file"
        );
        assert!(!deletion_guard(cache.path(), key, true).unwrap().active);
        assert!(!occupied.exists());
    }

    #[test]
    fn abandoned_checkout_state_is_kept_until_it_expires() {
        let cache = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let checkout_parent = parent.path().join("manager");
        std::fs::create_dir(&checkout_parent).unwrap();
        let checkout = checkout_parent.join("checkout");
        let key = checkout_key(&checkout);
        std::fs::create_dir(&checkout).unwrap();
        let state = touch(cache.path(), &checkout).unwrap();
        let directory = state.directory.clone();
        unit(&directory, "unit", 0);
        assert!(read_record(&directory.join(RECORD_FILE)).is_some());
        drop(state);

        std::fs::remove_dir(&checkout).unwrap();
        std::fs::remove_dir(&checkout_parent).unwrap();
        assert!(!crate::store::checkout_is_live_on(cache.path(), &checkout));
        let kept = collect(cache.path(), None, None, false, true, None).unwrap();
        assert_eq!(
            kept.removed_directories, 0,
            "its state remains available until collection"
        );
        assert!(directory.exists());

        // Expiry is measured in whole seconds.
        std::thread::sleep(Duration::from_millis(1100));
        let outcome = collect(cache.path(), None, Some(Duration::ZERO), false, true, None).unwrap();
        assert_eq!(outcome.removed_directories, 1);
        assert!(outcome.removed_bytes > 0);
        assert!(!directory.exists());
        assert!(!lock_dir(cache.path(), &key).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn checkout_on_another_filesystem_is_kept() {
        let Some(other_fs) = Path::new("/dev/shm")
            .exists()
            .then_some(Path::new("/dev/shm"))
        else {
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        if crate::store::same_filesystem_paths(cache.path(), other_fs) {
            return;
        }
        // An unwritable mount is not a test failure, as in
        // real_cross_device_probe_warns.
        let Ok(parent) = tempfile::Builder::new()
            .prefix("mbx-incremental-")
            .tempdir_in(other_fs)
        else {
            return;
        };
        let checkout_parent = parent.path().join("manager");
        std::fs::create_dir(&checkout_parent).unwrap();
        let checkout = checkout_parent.join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let state = touch(cache.path(), &checkout).unwrap();
        let directory = state.directory.clone();
        drop(state);

        std::fs::remove_dir(&checkout).unwrap();
        std::fs::remove_dir(&checkout_parent).unwrap();
        let outcome = collect(cache.path(), None, None, false, true, None).unwrap();

        assert_eq!(outcome.removed_directories, 0);
        assert!(directory.exists());
    }

    #[test]
    fn dry_run_does_not_create_checkout_lock_bookkeeping() {
        let cache = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let checkout = parent.path().join("checkout");
        let key = checkout_key(&checkout);
        std::fs::create_dir(&checkout).unwrap();
        let state = touch(cache.path(), &checkout).unwrap();
        drop(state);
        assert!(!lock_dir(cache.path(), &key).exists());

        std::fs::remove_dir(&checkout).unwrap();
        // Expiry is measured in whole seconds.
        std::thread::sleep(Duration::from_millis(1100));
        let outcome = collect(cache.path(), None, Some(Duration::ZERO), true, true, None).unwrap();

        assert_eq!(outcome.removed_directories, 1);
        assert!(!lock_dir(cache.path(), &key).exists());
    }

    #[test]
    fn active_checkout_state_is_not_pruned_or_removed() {
        let cache = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let checkout = parent.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        let state = touch(cache.path(), &checkout).unwrap();
        std::fs::remove_dir(&checkout).unwrap();
        // Expiry is measured in whole seconds.
        std::thread::sleep(Duration::from_millis(1100));

        let outcome = collect(
            cache.path(),
            Some(0),
            Some(Duration::ZERO),
            false,
            true,
            Some(0),
        )
        .unwrap();
        assert_eq!(outcome.removed_directories, 0);
        assert_eq!(outcome.skipped_active_directories, 1);
        assert_eq!(
            remove_workspace(cache.path(), &checkout).unwrap(),
            RemoveOutcome::Active
        );
        assert!(state.directory.exists());
    }

    fn unit(checkout: &Path, name: &str, used: u64) -> PathBuf {
        let unit = checkout.join("blake3").join(name);
        let session = unit.join("crate-id/s-session");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("dep-graph.bin"), vec![0; 32]).unwrap();
        crate::filetime_compat::set_file_mtime(
            &session,
            filetime::FileTime::from_unix_time(used as i64, 0),
        )
        .unwrap();
        unit
    }

    #[test]
    fn unit_lru_ignores_checkout_recency_and_keeps_empty_live_checkouts() {
        let cache = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let first_state = touch(cache.path(), first.path()).unwrap();
        let recent = unit(&first_state.directory, "recent", now_secs());
        drop(first_state.lease);
        let second_state = touch(cache.path(), second.path()).unwrap();
        let old = unit(&second_state.directory, "old", 1);
        let older = unit(&second_state.directory, "older", 0);
        drop(second_state.lease);
        let before = stats(cache.path()).unwrap();
        let outcome = collect(
            cache.path(),
            Some(before.bytes - 64),
            None,
            false,
            true,
            Some(before.bytes - 64),
        )
        .unwrap();
        assert_eq!(outcome.removed_units, 2);
        assert_eq!(outcome.remaining_units, 1);
        assert_eq!(outcome.removed_directories, 0);
        assert_eq!(outcome.remaining_bytes, before.bytes - 64);
        assert!(recent.exists());
        assert!(!old.exists());
        assert!(!older.exists());
        assert!(second_state.directory.join(RECORD_FILE).exists());
    }

    #[test]
    fn unit_eviction_removes_its_churn_record_and_counts_each_subtree_once() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit(&state.directory, "unit", 0);
        let record = directory.with_extension("json");
        std::fs::write(&record, b"churn").unwrap();
        std::fs::create_dir(state.directory.join("private")).unwrap();
        std::fs::write(state.directory.join("private/marker"), b"private").unwrap();
        std::fs::write(state.directory.join("blake3/orphan.json"), b"orphan").unwrap();
        drop(state.lease);
        let before = stats(cache.path()).unwrap();
        assert_eq!(before.bytes, tree_bytes(&state.directory));
        let preview = collect(cache.path(), Some(0), None, true, true, Some(0)).unwrap();
        assert_eq!(preview.removed_bytes, 32 + 5);
        assert!(record.exists());
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_bytes, 32 + 5);
        assert_eq!(outcome.remaining_bytes, tree_bytes(&state.directory));
        assert_eq!(
            before.bytes - outcome.remaining_bytes,
            outcome.removed_bytes
        );
        assert!(!record.exists());
        assert!(!directory.exists());
        assert!(state.directory.join("private/marker").exists());
        assert!(state.directory.join("blake3/orphan.json").exists());
    }

    #[test]
    fn failed_record_retirement_keeps_unit_and_all_records_live() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit(&state.directory, "unit", 0);
        let churn_record = directory.with_extension("json");
        let stamp_record = use_stamp_path(&directory);
        std::fs::write(&churn_record, b"churn").unwrap();
        std::fs::write(&stamp_record, b"stamp").unwrap();
        drop(state.lease);

        let mut attempts = 0;
        let outcome = collect_with_retire_and_unlink(
            cache.path(),
            Some(0),
            None,
            false,
            disk(false, None),
            None,
            CollectHooks {
                retire: |path: &Path| {
                    attempts += 1;
                    if attempts == 2 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "injected record retirement failure",
                        ));
                    }
                    RetiredTree::retire(path)
                },
                unlink: unlink_retired_checkout_record,
            },
        )
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(outcome.removed_units, 0);
        assert_eq!(outcome.remaining_units, 1);
        assert!(directory.is_dir());
        assert!(churn_record.is_file());
        assert!(stamp_record.is_file());
        assert!(retired_trees(cache.path()).is_empty());
    }

    #[test]
    fn vanished_units_and_sessions_do_not_abort_collection() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let vanished = unit(&state.directory, "vanished", 0);
        let listed = std::fs::read_dir(state.directory.join("blake3"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(&vanished).unwrap();
        assert!(measure_unit(listed.path(), &mut Inodes::default()).is_none());
        assert!(unit_locks(&vanished, false).unwrap().is_some());
        let surviving = unit(&state.directory, "surviving", 0);
        std::fs::remove_dir_all(surviving.join("crate-id/s-session")).unwrap();
        assert!(unit_locks(&surviving, false).unwrap().is_some());
        drop(state.lease);
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert!(!surviving.exists());
    }

    #[test]
    fn unit_age_ignores_a_checkout_touched_today() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let old = unit(&state.directory, "old", 0);
        let recent = unit(&state.directory, "recent", now_secs());
        drop(state.lease);
        let outcome = collect(
            cache.path(),
            None,
            Some(Duration::from_secs(60)),
            false,
            true,
            None,
        )
        .unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(state.directory.exists());
    }

    #[test]
    fn newest_session_wins_and_units_without_sessions_use_their_own_mtime() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let old = unit(&state.directory, "old", 0);
        let recent_session = old.join("crate-id/s-new");
        std::fs::create_dir_all(&recent_session).unwrap();
        let fallback = state.directory.join("blake3/fallback");
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(fallback.join("state"), b"no session yet").unwrap();
        drop(state.lease);
        let outcome = collect(
            cache.path(),
            None,
            Some(Duration::from_secs(60)),
            false,
            true,
            None,
        )
        .unwrap();
        assert_eq!(outcome.removed_units, 0);
        assert_eq!(outcome.remaining_units, 2);
        assert!(fallback.exists());
        assert!(old.exists());
    }

    #[test]
    fn held_session_lock_protects_only_its_unit_even_when_over_budget() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let active = unit(&state.directory, "active", 0);
        let inactive = unit(&state.directory, "inactive", 1);
        let mut lock = fslock::LockFile::open(&active.join("crate-id/s-session.lock")).unwrap();
        lock.lock().unwrap();
        crate::filetime_compat::set_file_mtime(
            active.join("crate-id/s-session.lock"),
            filetime::FileTime::from_unix_time(0, 0),
        )
        .unwrap();
        drop(state.lease);
        let preview = collect(cache.path(), Some(0), None, true, true, Some(0)).unwrap();
        assert_eq!(preview.removed_units, 2);
        assert_eq!(preview.skipped_active_units, 0);
        assert_eq!(preview.skipped_active_directories, 0);
        assert!(inactive.exists());
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(outcome.skipped_active_units, 1);
        assert_eq!(outcome.skipped_active_directories, 1);
        assert_eq!(outcome.remaining_units, 1);
        assert!(outcome.remaining_bytes > 0);
        assert!(active.exists());
        assert!(!inactive.exists());
    }

    #[test]
    fn fresh_sessions_and_unflocked_locks_receive_a_grace_period() {
        for fresh_lock in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let directory = unit(
                &state.directory,
                "unit",
                if fresh_lock { 0 } else { now_secs() },
            );
            let lock = directory.join("crate-id/s-session.lock");
            std::fs::write(&lock, b"").unwrap();
            if !fresh_lock {
                crate::filetime_compat::set_file_mtime(
                    &lock,
                    filetime::FileTime::from_unix_time(0, 0),
                )
                .unwrap();
            }
            drop(state.lease);
            for dry_run in [true, false] {
                let outcome = collect(cache.path(), Some(0), None, dry_run, true, Some(0)).unwrap();
                assert_eq!(outcome.skipped_active_units, 1);
                assert_eq!(outcome.removed_units, 0);
                assert!(directory.exists());
            }
        }
    }

    fn mtime(path: &Path) -> i64 {
        crate::filetime_compat::modified(&std::fs::metadata(path).unwrap()).unix_seconds()
    }

    fn set_mtime(path: &Path, secs: u64) {
        crate::filetime_compat::set_file_mtime(
            path,
            filetime::FileTime::from_unix_time(secs as i64, 0),
        )
        .unwrap();
    }

    #[test]
    fn a_hit_stamps_a_unit_with_state_at_most_once_a_minute() {
        let checkout = tempfile::tempdir().unwrap();
        let missing = checkout.path().join("blake3/missing");
        stamp_use(&missing, None);
        assert!(!use_stamp_path(&missing).exists(), "no state, no stamp");

        let directory = unit(checkout.path(), "unit", 0);
        let stamp = use_stamp_path(&directory);
        stamp_use(&directory, None);
        assert!(mtime(&stamp) >= now_secs() as i64 - 5);
        let recent = now_secs() - 30;
        set_mtime(&stamp, recent);
        stamp_use(&directory, None);
        assert_eq!(mtime(&stamp), recent as i64, "throttled");
        set_mtime(&stamp, now_secs() - 120);
        let expired = mtime(&stamp);
        stamp_use(&directory, None);
        assert!(mtime(&stamp) > expired, "refresh after a minute");
        set_mtime(&stamp, 1000);
        stamp_use(&directory, None);
        assert!(mtime(&stamp) >= now_secs() as i64 - 5);
    }

    #[test]
    fn a_rejected_unit_is_refreshed_by_hits_only_under_another_budget() {
        let checkout = tempfile::tempdir().unwrap();
        let directory = unit(checkout.path(), "unit", 0);
        let stamp = use_stamp_path(&directory);
        mark_rejected(&directory, 100);
        assert_eq!(std::fs::read(&stamp).unwrap(), b"r 100");
        assert_eq!(mtime(&stamp), 0, "a new rejection is not a use");
        set_mtime(&stamp, 1000);
        mark_rejected(&directory, 200);
        assert_eq!(std::fs::read(&stamp).unwrap(), b"r 200");
        assert_eq!(mtime(&stamp), 1000, "rejecting keeps the last use");

        stamp_use(&directory, Some(200));
        assert_eq!(mtime(&stamp), 1000);
        stamp_use(&directory, Some(300));
        assert!(mtime(&stamp) >= now_secs() as i64 - 5);
        assert_eq!(std::fs::read(&stamp).unwrap(), b"");

        mark_rejected(&directory, 300);
        set_mtime(&stamp, 1000);
        clear_rejection(&directory);
        assert_eq!(std::fs::read(&stamp).unwrap(), b"");
        assert!(mtime(&stamp) >= now_secs() as i64 - 5, "a compile is a use");
    }

    #[test]
    fn last_use_is_the_newest_of_stamp_session_and_fallback() {
        let checkout = tempfile::tempdir().unwrap();
        let directory = unit(checkout.path(), "unit", 100);
        assert_eq!(last_used(&directory), Some(100));
        std::fs::write(use_stamp_path(&directory), b"").unwrap();
        set_mtime(&use_stamp_path(&directory), 50);
        assert_eq!(last_used(&directory), Some(100), "an older stamp");
        set_mtime(&use_stamp_path(&directory), 200);
        assert_eq!(last_used(&directory), Some(200), "a newer stamp");

        let fallback = checkout.path().join("blake3/fallback");
        std::fs::create_dir_all(&fallback).unwrap();
        set_mtime(&fallback, 300);
        assert_eq!(last_used(&fallback), Some(300));
        std::fs::write(use_stamp_path(&fallback), b"").unwrap();
        set_mtime(&use_stamp_path(&fallback), 400);
        assert_eq!(last_used(&fallback), Some(400));
    }

    #[test]
    fn leftover_staging_ages_on_its_own_and_leaves_its_destinations_records() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let destination = unit(&state.directory, "unit", now_secs());
        let staging = state.directory.join("blake3/unit.seeding-123");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("partial"), b"partial").unwrap();
        set_mtime(&staging, 0);
        let stamp = use_stamp_path(&staging);
        assert_eq!(stamp, use_stamp_path(&destination));
        std::fs::write(&stamp, b"").unwrap();
        let churn = destination.with_extension("json");
        std::fs::write(&churn, b"destination churn").unwrap();
        assert_eq!(
            last_used(&staging),
            Some(0),
            "the destination's fresh stamp does not keep the staging directory"
        );
        drop(state.lease);
        let outcome = collect(
            cache.path(),
            None,
            Some(Duration::from_secs(60)),
            false,
            true,
            None,
        )
        .unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(outcome.removed_bytes, 7);
        assert!(!staging.exists());
        assert!(destination.exists() && stamp.exists() && churn.exists());
    }

    #[test]
    fn a_stamp_goes_with_its_unit_and_an_orphan_on_its_own() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit(&state.directory, "unit", 0);
        let stamp = use_stamp_path(&directory);
        std::fs::write(&stamp, b"r 1").unwrap();
        set_mtime(&stamp, 0);
        let orphan = state.directory.join("blake3/gone.use");
        std::fs::write(&orphan, b"r 22").unwrap();
        let before = stats(cache.path()).unwrap();
        assert_eq!(before.bytes, tree_bytes(&state.directory));

        // A live lease keeps the orphan: its build may be recreating the unit.
        collect(cache.path(), None, None, false, true, None).unwrap();
        assert!(orphan.exists());
        drop(state.lease);
        // A preview counts the orphan as the real run removes it.
        let preview = collect(cache.path(), Some(0), None, true, true, Some(0)).unwrap();
        assert_eq!(preview.removed_bytes, 32 + 3 + 4);
        assert!(stamp.exists() && orphan.exists());
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(outcome.removed_bytes, 32 + 3 + 4);
        assert_eq!(outcome.remaining_bytes, tree_bytes(&state.directory));
        assert!(!directory.exists());
        assert!(!stamp.exists());
        assert!(!orphan.exists());
    }

    /// A unit of finished rustc sessions, each 32 bytes of its own with an
    /// old lock file, last written at `used`.
    fn unit_with_sessions(checkout: &Path, name: &str, sessions: &[(&str, u64)]) -> PathBuf {
        let unit = checkout.join("blake3").join(name);
        for (session, used) in sessions {
            let session = unit.join("widget-0abc").join(session);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join("dep-graph.bin"), vec![0; 32]).unwrap();
            let lock =
                session.with_file_name(session_lock_name(session.file_name().unwrap()).unwrap());
            std::fs::write(&lock, b"").unwrap();
            set_mtime(&lock, 0);
            set_mtime(&session, *used);
        }
        unit
    }

    #[test]
    fn a_trimming_lease_is_taken_once_and_held_until_the_sweep_lets_go() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let key = state
            .directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let leases_on_disk = || {
            std::fs::read_dir(lock_dir(cache.path(), &key))
                .unwrap()
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "lease"))
                .count()
        };
        let mut trimming = HashMap::new();
        // Two of the checkout's units are trimmed; the build ends between them.
        lease_for_trimming(&mut trimming, cache.path(), &key).unwrap();
        drop(state.lease);
        lease_for_trimming(&mut trimming, cache.path(), &key).unwrap();
        assert_eq!(leases_on_disk(), 1);
        assert_eq!(
            remove_workspace(cache.path(), workspace.path()).unwrap(),
            RemoveOutcome::Active
        );

        drop(trimming);
        assert!(
            matches!(
                remove_workspace(cache.path(), workspace.path()).unwrap(),
                RemoveOutcome::Removed(_)
            ),
            "removable once the sweep let go"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_linked_after_the_snapshot_is_not_credited() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(&state.directory, "unit", &[("s-1-a-old", 10)]);
        let session = directory.join("widget-0abc/s-1-a-old");
        set_mtime(&session, 0);
        // A link the snapshot never measured, as when a compile
        // links the file after collection listed the unit.
        let elsewhere = tempfile::tempdir().unwrap();
        let kept = elsewhere.path().join("still-linked.bin");
        std::fs::hard_link(session.join("dep-graph.bin"), &kept).unwrap();
        let before = stats(cache.path()).unwrap().bytes;

        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_sessions, 1);
        assert!(!session.exists());
        assert!(kept.exists(), "its bytes are still on disk");
        assert_eq!(outcome.removed_bytes, 0, "nothing was freed");
        assert_eq!(outcome.remaining_bytes, before);
        drop(state);
    }

    #[cfg(unix)]
    #[test]
    fn a_session_removed_only_in_part_still_counts_its_unit_as_trimmed() {
        use std::os::unix::fs::PermissionsExt as _;
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(&state.directory, "unit", &[("s-1-a-old", 10)]);
        let session = directory.join("widget-0abc/s-1-a-old");
        // A file that cannot be removed stops the removal halfway.
        let stuck = session.join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("held"), b"held").unwrap();
        set_mtime(&session, 0);
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::write(stuck.join("probe"), b"").is_ok() {
            eprintln!("skipped: permissions are not enforced for this user");
            return;
        }

        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        let unfinished = directory.join("widget-0abc/s-1-a-working");
        std::fs::set_permissions(
            unfinished.join("stuck"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert!(!session.exists(), "out of rustc's reach");
        assert!(unfinished.join("stuck/held").exists());
        assert_eq!(outcome.removed_sessions, 0);
        assert_eq!(outcome.skipped_active_units, 0);
        assert_eq!(outcome.session_units.len(), 1);
        drop(state);
    }

    #[test]
    fn an_unfinished_leftover_under_the_same_name_does_not_block_eviction() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(&state.directory, "unit", &[("s-1-a-old", 0)]);
        // What an eviction that stopped halfway leaves behind.
        let leftover = directory.join("widget-0abc/s-1-a-working");
        std::fs::create_dir(&leftover).unwrap();
        std::fs::write(leftover.join("part.bin"), b"part").unwrap();

        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_sessions, 1);
        assert!(!directory.join("widget-0abc/s-1-a-old").exists());
        assert!(!leftover.exists());
        drop(state);
    }

    #[test]
    fn removing_finished_sessions_waits_for_readers_and_leaves_writers_alone() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(
            checkout.path(),
            "unit",
            &[("s-1-a-old", 1), ("s-2-b-new", 2)],
        );
        let krate = unit.join("widget-0abc");
        let writing = krate.join("s-3-c-working");
        std::fs::create_dir(&writing).unwrap();
        std::fs::write(writing.join("part.bin"), b"part").unwrap();
        std::fs::write(krate.join("s-3-c.lock"), b"").unwrap();
        let writer = std::fs::File::open(krate.join("s-3-c.lock")).unwrap();
        writer.try_lock().unwrap();
        let reader = lock_shared(&krate.join("s-2-b.lock"));

        std::thread::scope(|scope| {
            let removal = scope.spawn(|| remove_finished_sessions(&unit));
            // Which session it comes to first is up to the file system, so
            // nothing but the one being read is certain to be there or gone.
            std::thread::sleep(Duration::from_millis(100));
            assert!(krate.join("s-2-b-new/dep-graph.bin").exists());
            assert!(!removal.is_finished());
            drop(reader);
            removal.join().unwrap().unwrap();
        });
        assert!(!krate.join("s-1-a-old").exists());
        assert!(!krate.join("s-2-b-new").exists());
        assert!(writing.join("part.bin").exists());
        assert!(krate.join("s-3-c.lock").exists());
        // Nothing left, and a unit that never was, are both fine.
        remove_finished_sessions(&unit).unwrap();
        remove_finished_sessions(&checkout.path().join("absent")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn finished_sessions_that_cannot_be_listed_are_not_taken_for_removed() {
        use std::os::unix::fs::PermissionsExt;
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(checkout.path(), "unit", &[("s-1-a-old", 1)]);
        let krate = unit.join("widget-0abc");
        let allow = |mode| {
            std::fs::set_permissions(&krate, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o000);
        // Root reads it all the same.
        let hidden = std::fs::read_dir(&krate).is_err();
        let removed = remove_finished_sessions(&unit);
        allow(0o755);
        assert_eq!(removed.is_err(), hidden);
        assert_eq!(krate.join("s-1-a-old").exists(), hidden);
        remove_finished_sessions(&unit).unwrap();
        assert!(!krate.join("s-1-a-old").exists());
    }

    fn lock_shared(lock: &Path) -> std::fs::File {
        let file = std::fs::File::open(lock).unwrap();
        file.try_lock_shared().unwrap();
        file
    }

    #[test]
    fn a_live_checkout_loses_finished_sessions_but_keeps_its_structure() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(
            &state.directory,
            "unit",
            &[("s-1-a-old", 10), ("s-2-b-new", 20), ("s-3-c-working", 0)],
        );
        let krate = directory.join("widget-0abc");
        std::fs::write(krate.join("crate-level"), b"kept").unwrap();
        let record = directory.with_extension("json");
        std::fs::write(&record, b"churn").unwrap();
        let stamp = use_stamp_path(&directory);
        std::fs::write(&stamp, b"").unwrap();
        set_mtime(&stamp, 0);
        // A starting compiler reusing the older session.
        let reader = lock_shared(&krate.join("s-1-a.lock"));

        let preview = collect(cache.path(), Some(0), None, true, true, Some(0)).unwrap();
        assert_eq!(preview.removed_sessions, 2, "a preview probes no lock");
        assert_eq!(preview.session_units.len(), 1);
        assert_eq!(preview.removed_bytes, 64);
        assert!(krate.join("s-2-b-new").exists());

        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_sessions, 1);
        assert_eq!(outcome.session_units.len(), 1);
        assert_eq!(outcome.removed_units, 0);
        assert_eq!(outcome.skipped_active_directories, 1);
        assert_eq!(outcome.removed_bytes, 32);
        assert_eq!(
            outcome.remaining_bytes,
            stats(cache.path()).unwrap().bytes,
            "only what went is credited"
        );
        assert!(!krate.join("s-2-b-new").exists());
        assert!(!krate.join("s-2-b-working").exists());
        assert!(!krate.join("s-2-b.lock").exists());
        assert!(krate.join("s-1-a-old/dep-graph.bin").exists());
        assert!(krate.join("s-1-a.lock").exists());
        assert!(krate.join("s-3-c-working/dep-graph.bin").exists());
        assert!(krate.join("s-3-c.lock").exists());
        assert!(krate.join("crate-level").exists());
        assert!(record.exists() && stamp.exists());

        drop(reader);
        // A child process another test forks at this moment shares the open
        // lock until it execs, so the lock may stay held for an instant
        // after the drop. Retry briefly rather than race it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
            if outcome.removed_sessions > 0 || std::time::Instant::now() >= deadline {
                break outcome;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(outcome.removed_sessions, 1);
        assert!(!krate.join("s-1-a-old").exists());
        assert!(!krate.join("s-1-a.lock").exists());
        assert!(krate.join("s-3-c-working").exists());
        assert!(directory.exists() && record.exists() && stamp.exists());
        drop(state);
    }

    #[test]
    fn evicting_a_session_credits_only_files_whose_last_link_went() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(
            &state.directory,
            "unit",
            &[("s-1-a-old", 10), ("s-2-b-new", 20), ("s-3-c-working", 30)],
        );
        let krate = directory.join("widget-0abc");
        // rustc links what a new session reuses from the one it started from.
        for (from, to) in [
            ("s-1-a-old/dep-graph.bin", "s-2-b-new/reused.bin"),
            ("s-2-b-new/dep-graph.bin", "s-3-c-working/reused.bin"),
        ] {
            std::fs::hard_link(krate.join(from), krate.join(to)).unwrap();
        }
        for session in ["s-1-a-old", "s-2-b-new", "s-3-c-working"] {
            set_mtime(&krate.join(session), 0);
        }
        let before = stats(cache.path()).unwrap().bytes;

        // The older session's file is freed with its second link, in the
        // newer session; the newer one's own file lives on in the working one.
        let outcome = collect(
            cache.path(),
            Some(before - 1),
            None,
            false,
            true,
            Some(before - 1),
        )
        .unwrap();
        assert_eq!(outcome.removed_sessions, 2);
        assert_eq!(outcome.removed_bytes, 32);
        assert_eq!(outcome.remaining_bytes, before - 32);
        assert_eq!(stats(cache.path()).unwrap().bytes, before - 32);
        assert!(!krate.join("s-1-a-old").exists());
        assert!(!krate.join("s-2-b-new").exists());
        assert!(krate.join("s-3-c-working/reused.bin").exists());
        drop(state);
    }

    #[test]
    fn an_inode_shared_by_a_live_session_and_an_idle_unit_is_credited_once() {
        let cache = tempfile::tempdir().unwrap();
        let live = tempfile::tempdir().unwrap();
        let idle = tempfile::tempdir().unwrap();
        let live_state = touch(cache.path(), live.path()).unwrap();
        let session_unit = unit_with_sessions(&live_state.directory, "unit", &[("s-1-a-x", 0)]);
        let idle_state = touch(cache.path(), idle.path()).unwrap();
        let idle_unit = unit(&idle_state.directory, "unit", 10);
        drop(idle_state.lease);
        // A compiler linked the idle unit's file into the live one.
        let shared = session_unit.join("widget-0abc/s-1-a-x/dep-graph.bin");
        let linked = idle_unit.join("crate-id/s-session/dep-graph.bin");
        std::fs::remove_file(&linked).unwrap();
        std::fs::hard_link(&shared, &linked).unwrap();
        set_mtime(&session_unit.join("widget-0abc/s-1-a-x"), 0);
        set_mtime(&idle_unit.join("crate-id/s-session"), 10);
        let before = stats(cache.path()).unwrap().bytes;

        // The live session goes first, then the idle unit.
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_sessions, 1);
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(outcome.removed_bytes, 32, "freed with the second link");
        assert_eq!(outcome.remaining_bytes, before - 32);
        assert_eq!(stats(cache.path()).unwrap().bytes, before - 32);
        assert!(!idle_unit.exists());
        drop(live_state);
    }

    #[test]
    fn the_backstop_and_the_hot_floor_weigh_a_unit_alike() {
        let cache = tempfile::tempdir().unwrap();
        let untracked = cache.path().join("untracked");
        std::fs::create_dir(&untracked).unwrap();
        std::fs::write(untracked.join("state"), vec![0; 1000]).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory =
            unit_with_sessions(&state.directory, "unit", &[("s-1-a-x", 0), ("s-2-b-x", 0)]);
        // rustc linked the older session's file into the newer one.
        let krate = directory.join("widget-0abc");
        std::fs::remove_file(krate.join("s-2-b-x/dep-graph.bin")).unwrap();
        std::fs::hard_link(
            krate.join("s-1-a-x/dep-graph.bin"),
            krate.join("s-2-b-x/dep-graph.bin"),
        )
        .unwrap();
        for session in ["s-1-a-x", "s-2-b-x"] {
            set_mtime(&krate.join(session), 0);
        }
        let stamp = use_stamp_path(&directory);
        std::fs::write(&stamp, b"").unwrap();
        set_mtime(&stamp, now_secs() - 120);

        for (budget, oversized) in [(64, false), (63, true)] {
            assert_eq!(exceeds_backstop(&directory, Some(budget)), oversized);
            let outcome =
                collect(cache.path(), Some(budget), None, true, true, Some(budget)).unwrap();
            assert_eq!(
                outcome.kept_hot_units,
                u64::from(!oversized),
                "budget {budget}"
            );
        }
        drop(state);
    }

    /// rustc's two sessions of a unit share files: removing the unit removes
    /// every link, so the file's bytes are freed even though each path saw
    /// two links before the removal began.
    #[cfg(unix)]
    #[test]
    fn removing_a_tree_frees_a_file_whose_links_were_all_inside_it() {
        let tree = tempfile::tempdir().unwrap();
        let unit = tree.path().join("unit");
        std::fs::create_dir_all(unit.join("s-1")).unwrap();
        std::fs::create_dir_all(unit.join("s-2")).unwrap();
        std::fs::write(unit.join("s-1/shared.o"), vec![0; 64]).unwrap();
        std::fs::hard_link(unit.join("s-1/shared.o"), unit.join("s-2/shared.o")).unwrap();
        std::fs::write(unit.join("s-2/own.o"), vec![0; 8]).unwrap();
        let mut inodes = Inodes::default();
        inodes.measure(&unit, &HashSet::new());
        assert_eq!(inodes.bytes, 72);

        assert!(remove_tree(&unit, false, &mut inodes));

        assert!(!unit.exists());
        assert_eq!(inodes.bytes, 0);
    }

    #[test]
    fn removing_a_tree_removes_a_directory_symlink_without_following_it() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("kept"), b"kept").unwrap();
        let tree = tempfile::tempdir().unwrap();
        let unit = tree.path().join("unit");
        std::fs::create_dir(&unit).unwrap();
        std::fs::write(unit.join("state"), b"state").unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(outside.path(), unit.join("link"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(outside.path(), unit.join("link"));
        if let Err(error) = linked {
            eprintln!("skipped: cannot create a directory symlink here: {error}");
            return;
        }

        assert!(remove_tree(&unit, false, &mut Inodes::default()));
        assert!(!unit.exists());
        assert_eq!(std::fs::read(outside.path().join("kept")).unwrap(), b"kept");
    }

    #[test]
    fn the_backstop_counts_a_linked_file_once_only_when_the_sum_is_over() {
        let unit = tempfile::tempdir().unwrap();
        std::fs::write(unit.path().join("a"), vec![0; 20]).unwrap();
        std::fs::hard_link(unit.path().join("a"), unit.path().join("b")).unwrap();
        assert_eq!(listed_bytes(unit.path()), 40);
        assert_eq!(tree_bytes(unit.path()), 20);

        // Under the limit by the sum, the precise measure is never taken.
        assert!(!exceeds_backstop(unit.path(), Some(80)));
        // Over by the sum alone: one copy of the data fits.
        assert!(!exceeds_backstop(unit.path(), Some(40)));
        assert!(exceeds_backstop(unit.path(), Some(39)));
        assert!(!exceeds_backstop(unit.path(), None));
    }

    #[test]
    fn sessions_and_lock_files_inside_the_start_grace_are_kept() {
        for fresh_lock in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let used = if fresh_lock { 0 } else { now_secs() };
            let directory = unit_with_sessions(&state.directory, "unit", &[("s-1-a-x", used)]);
            let lock = directory.join("widget-0abc/s-1-a.lock");
            if fresh_lock {
                set_mtime(&lock, now_secs());
            }
            // Old by its stamp, so the floor does not decide this.
            std::fs::write(use_stamp_path(&directory), b"").unwrap();
            for dry_run in [true, false] {
                let outcome =
                    collect(cache.path(), Some(0), None, dry_run, false, Some(0)).unwrap();
                assert_eq!(outcome.removed_sessions, 0);
                assert_eq!(outcome.skipped_active_units, 1);
            }
            assert!(directory.join("widget-0abc/s-1-a-x").exists());
            drop(state);
        }
    }

    #[test]
    fn the_hot_floor_keeps_recent_units_unless_expired_oversized_or_short_of_disk() {
        let cache = tempfile::tempdir().unwrap();
        // Counted, never collected: keeps the budget under pressure.
        let untracked = cache.path().join("untracked");
        std::fs::create_dir(&untracked).unwrap();
        std::fs::write(untracked.join("state"), vec![0; 1000]).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit_with_sessions(&state.directory, "unit", &[("s-1-a-x", 0)]);
        let session = directory.join("widget-0abc/s-1-a-x");
        let stamp = use_stamp_path(&directory);
        std::fs::write(&stamp, b"").unwrap();
        set_mtime(&stamp, now_secs() - 120);

        for dry_run in [true, false] {
            let kept = collect(cache.path(), Some(100), None, dry_run, true, Some(100)).unwrap();
            assert_eq!(kept.kept_hot_units, 1);
            assert_eq!(kept.removed_sessions, 0);
        }
        assert!(session.exists());
        let expired = collect(
            cache.path(),
            Some(100),
            Some(Duration::from_secs(60)),
            true,
            true,
            Some(100),
        )
        .unwrap();
        assert_eq!(expired.kept_hot_units, 0);
        assert_eq!(expired.removed_sessions, 1);
        let oversized = collect(cache.path(), Some(63), None, true, true, Some(63)).unwrap();
        assert_eq!(oversized.kept_hot_units, 0);
        assert_eq!(oversized.removed_sessions, 1);
        // Generated sources or a combined budget can narrow collection's
        // limit below the budget compilers are given. A unit the compiler
        // accepts stays protected.
        let narrowed = collect(cache.path(), Some(63), None, true, true, Some(100)).unwrap();
        assert_eq!(narrowed.kept_hot_units, 1);
        assert_eq!(narrowed.removed_sessions, 0);
        let low_disk = collect(cache.path(), Some(100), None, false, false, Some(100)).unwrap();
        assert_eq!(low_disk.removed_sessions, 1);
        assert!(!session.exists());
        drop(state);
    }

    #[test]
    fn session_eviction_stops_once_under_budget() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let older =
            unit_with_sessions(&state.directory, "older", &[("s-1-a-x", 0), ("s-2-b-x", 1)]);
        let newer = unit_with_sessions(&state.directory, "newer", &[("s-3-c-x", 5)]);
        let before = stats(cache.path()).unwrap().bytes;
        let outcome = collect(
            cache.path(),
            Some(before - 32),
            None,
            false,
            true,
            Some(before - 32),
        )
        .unwrap();
        assert_eq!(outcome.removed_sessions, 1);
        assert_eq!(outcome.remaining_bytes, before - 32);
        assert!(!older.join("widget-0abc/s-1-a-x").exists());
        assert!(older.join("widget-0abc/s-2-b-x").exists());
        assert!(newer.join("widget-0abc/s-3-c-x").exists());
        drop(state);
    }

    #[test]
    fn active_checkout_lease_protects_all_units() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        unit(&state.directory, "first", 0);
        unit(&state.directory, "second", 1);
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_units, 0);
        assert_eq!(outcome.skipped_active_units, 2);
        assert_eq!(outcome.skipped_active_directories, 1);
    }

    #[test]
    fn gone_checkout_keeps_units_until_eviction_then_removes_bookkeeping() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        unit(&state.directory, "unit", 0);
        std::fs::write(crate::digest_ledger::path(&state.directory), b"bookkeeping").unwrap();
        drop(state.lease);
        workspace.close().unwrap();
        let before = stats(cache.path()).unwrap();
        let kept = collect(cache.path(), None, None, false, true, None).unwrap();
        assert_eq!(kept.removed_units, 0);
        assert_eq!(kept.removed_directories, 0);
        assert!(state.directory.exists());
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(outcome.removed_directories, 1);
        assert_eq!(outcome.removed_bytes, before.bytes);
        assert_eq!(outcome.remaining_bytes, 0);
        assert!(!state.directory.exists());
    }

    #[test]
    fn hard_linked_sessions_share_the_budget_and_only_free_the_last_reference() {
        let cache = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let first_state = touch(cache.path(), first.path()).unwrap();
        let old = unit(&first_state.directory, "unit", 0);
        let second_state = touch(cache.path(), second.path()).unwrap();
        let recent = unit(&second_state.directory, "unit", now_secs());
        let shared = old.join("crate-id/s-session/dep-graph.bin");
        let linked = recent.join("crate-id/s-session/dep-graph.bin");
        std::fs::remove_file(&linked).unwrap();
        std::fs::hard_link(&shared, &linked).unwrap();
        // Repeated links inside a unit also count only once.
        std::fs::hard_link(&shared, old.join("crate-id/s-session/alias.bin")).unwrap();
        // Creating the alias refreshed the session directory; keep this
        // donor old so the test exercises eviction rather than startup grace.
        crate::filetime_compat::set_file_mtime(
            old.join("crate-id/s-session"),
            filetime::FileTime::from_unix_time(0, 0),
        )
        .unwrap();
        drop(first_state.lease);
        drop(second_state.lease);
        let before = stats(cache.path()).unwrap();
        assert_eq!(
            before.bytes,
            tree_bytes(&first_state.directory) + tree_bytes(&second_state.directory) - 32
        );
        let within_budget = collect(
            cache.path(),
            Some(before.bytes + 16),
            None,
            false,
            true,
            Some(before.bytes + 16),
        )
        .unwrap();
        assert_eq!(within_budget.removed_units, 0);
        assert_eq!(within_budget.remaining_bytes, before.bytes);

        let preview = collect(
            cache.path(),
            None,
            Some(Duration::from_secs(60)),
            true,
            true,
            None,
        )
        .unwrap();
        assert_eq!(preview.removed_units, 1);
        assert_eq!(
            preview.removed_bytes, 0,
            "the other unit still owns the inode"
        );
        assert_eq!(preview.remaining_bytes, before.bytes);
        assert!(old.exists());
        assert!(linked.exists());

        let one_removed = collect(
            cache.path(),
            None,
            Some(Duration::from_secs(60)),
            false,
            true,
            None,
        )
        .unwrap();
        assert_eq!(one_removed.removed_units, 1);
        assert_eq!(
            one_removed.removed_bytes, 0,
            "the other unit still owns the inode"
        );
        assert_eq!(one_removed.remaining_bytes, before.bytes);
        assert_eq!(stats(cache.path()).unwrap().bytes, before.bytes);
        assert!(!old.exists());
        assert!(linked.exists());

        crate::filetime_compat::set_file_mtime(
            recent.join("crate-id/s-session"),
            filetime::FileTime::from_unix_time(0, 0),
        )
        .unwrap();
        let last_removed = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(last_removed.removed_units, 1);
        assert_eq!(last_removed.removed_bytes, 32);
    }

    #[test]
    fn bookkeeping_links_share_accounting_with_unit_files() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let directory = unit(&state.directory, "unit", 0);
        let private = state.directory.join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::hard_link(
            directory.join("crate-id/s-session/dep-graph.bin"),
            private.join("linked"),
        )
        .unwrap();
        drop(state.lease);
        let before = stats(cache.path()).unwrap();
        assert_eq!(before.bytes, tree_bytes(&state.directory));
        let removed = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(removed.removed_units, 1);
        assert_eq!(removed.removed_bytes, 0);
        assert_eq!(removed.remaining_bytes, before.bytes);
        assert!(private.join("linked").exists());
    }

    #[test]
    fn size_pressure_prefers_deleted_checkouts_in_lru_order() {
        let cache = tempfile::tempdir().unwrap();
        let live = tempfile::tempdir().unwrap();
        let gone = tempfile::tempdir().unwrap();
        let live_state = touch(cache.path(), live.path()).unwrap();
        let oldest = unit(&live_state.directory, "unit", 0);
        let gone_state = touch(cache.path(), gone.path()).unwrap();
        let older = unit(&gone_state.directory, "older", 100);
        let newer = unit(&gone_state.directory, "newer", 200);
        drop(live_state);
        drop(gone_state);
        gone.close().unwrap();

        // A missing path on an unavailable volume still belongs in the live group.
        let offline = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), offline.path()).unwrap();
        let unavailable = unit(&state.directory, "offline", 50);
        let path = state.directory.join(RECORD_FILE);
        let mut record = read_record(&path).unwrap();
        record.volume = Some("unmounted".into());
        std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
        drop(state);
        offline.close().unwrap();

        let before = stats(cache.path()).unwrap();
        let prune = |limit, dry_run| {
            collect(cache.path(), Some(limit), None, dry_run, true, Some(limit)).unwrap()
        };
        assert_eq!(prune(before.bytes, false).removed_units, 0);
        let preview = prune(before.bytes - 32, true);
        assert!(older.exists());
        let outcome = prune(before.bytes - 32, false);
        assert_eq!(preview.removed_units, outcome.removed_units);
        assert_eq!(outcome.removed_units, 1);
        assert!(!older.exists());
        assert!(newer.exists());
        assert!(oldest.exists());
        assert!(unavailable.exists());

        let outcome = prune(before.bytes - 64, false);
        assert_eq!(outcome.removed_directories, 1);
        assert!(!newer.exists());
        assert!(oldest.exists());
        assert!(unavailable.exists());
    }

    #[test]
    fn a_checkout_lease_protects_its_units_after_the_workspace_is_deleted() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let key = checkout_key(workspace.path());
        let state = touch(cache.path(), workspace.path()).unwrap();
        let donor = unit(&state.directory, "unit", 0);
        drop(state.lease);
        workspace.close().unwrap();
        let seeding = acquire_lease(cache.path(), &key).unwrap();
        for dry_run in [true, false] {
            let outcome = collect(cache.path(), Some(0), None, dry_run, true, Some(0)).unwrap();
            assert_eq!(outcome.removed_units, 0);
            assert_eq!(outcome.skipped_active_units, 1);
            assert_eq!(outcome.skipped_active_directories, 1);
            assert!(donor.exists());
        }
        drop(seeding);
        assert_eq!(
            collect(cache.path(), Some(0), None, false, true, Some(0))
                .unwrap()
                .removed_directories,
            1
        );
    }

    #[test]
    fn unreadable_state_is_counted_but_not_deleted() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path().join("untracked");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("state"), vec![0; 32]).unwrap();
        let untracked_unit = unit(&directory, "unit", 0);

        let stats = stats(cache.path()).unwrap();
        assert_eq!(stats.directories, 1);
        assert_eq!(stats.untracked_directories, 1);
        assert_eq!(stats.bytes, 64);
        assert_eq!(stats.units, 1);
        let outcome = collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert_eq!(outcome.untracked_directories, 1);
        assert_eq!(outcome.remaining_bytes, 64);
        assert_eq!(outcome.remaining_units, 1);
        assert!(untracked_unit.exists());
        assert!(directory.exists());
    }

    #[test]
    fn removal_releases_registrar_before_deleting_and_allows_same_workspace() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let checkout = touch(cache.path(), workspace.path()).unwrap();
        let live = checkout.directory.clone();
        std::fs::write(live.join("old-state"), b"old").unwrap();
        let expected_bytes = tree_bytes(&live);
        drop(checkout);
        // This separate open must observe a held registrar. The pre-retirement
        // implementation kept this guard through the recursive deletion.
        let guard = deletion_guard(cache.path(), &checkout_key(workspace.path()), true).unwrap();
        let mut probe = fslock::LockFile::open(&registrar_path(cache.path())).unwrap();
        assert!(!probe.try_lock().unwrap());
        drop(guard);
        let mut fresh = None;
        let mut retired = None;
        let outcome = remove_workspace_with(cache.path(), workspace.path(), || {
            assert!(
                probe.try_lock().unwrap(),
                "deletion must not hold the registrar"
            );
            probe.unlock().unwrap();
            let path = std::fs::read_dir(cache.path())
                .unwrap()
                .flatten()
                .find(|entry| retired::is_retired_name(&entry.file_name()))
                .unwrap()
                .path();
            assert!(path.join("old-state").exists());
            assert!(!path.join(RECORD_FILE).exists());
            fresh = Some(touch(cache.path(), workspace.path()).unwrap());
            assert!(live.exists());
            assert!(path.exists());
            retired = Some(path);
        })
        .unwrap();
        assert_eq!(outcome, RemoveOutcome::Removed(expected_bytes));
        assert!(!retired.unwrap().exists());
        assert!(fresh.unwrap().directory.exists());
        assert!(!live.join("old-state").exists());
    }

    #[test]
    fn record_unlink_failure_restores_live_checkout_and_preserves_locks() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let checkout = touch(cache.path(), workspace.path()).unwrap();
        let live = checkout.directory.clone();
        drop(checkout);
        let locks = lock_dir(cache.path(), &checkout_key(workspace.path()));
        std::fs::create_dir_all(&locks).unwrap();
        let error = remove_workspace_with_unlink(
            cache.path(),
            workspace.path(),
            || panic!("failed retirement must not proceed to deletion"),
            |tree| {
                assert!(!live.exists());
                assert!(tree.path().join(RECORD_FILE).is_file());
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected record unlink failure",
                ))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected record unlink failure"));
        assert!(live.join(RECORD_FILE).is_file());
        assert!(locks.exists());
        assert!(retired_trees(cache.path()).is_empty());
        let mut registrar = fslock::LockFile::open(&registrar_path(cache.path())).unwrap();
        assert!(registrar.try_lock().unwrap());
    }

    #[test]
    fn collection_restores_failed_record_unlink_and_continues_to_next_checkout() {
        let cache = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let workspace = tempfile::tempdir().unwrap();
            drop(touch(cache.path(), workspace.path()).unwrap());
            std::fs::create_dir_all(lock_dir(cache.path(), &checkout_key(workspace.path())))
                .unwrap();
            // Dropping the workspace makes this empty checkout abandoned.
        }
        let mut restored = None;
        let mut attempts = 0;
        let outcome = collect_with_unlink(
            cache.path(),
            Some(0),
            None,
            false,
            disk(false, None),
            None,
            |tree, inodes| {
                attempts += 1;
                if attempts == 1 {
                    let record = read_record(&tree.path().join(RECORD_FILE)).unwrap();
                    restored = Some(checkout_key(&record.workspace_root));
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected record unlink failure",
                    ))
                } else {
                    unlink_retired_checkout_record(tree, inodes)
                }
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        let key = restored.unwrap();
        let live = cache.path().join(&key);
        assert!(live.join(RECORD_FILE).is_file());
        assert!(lock_dir(cache.path(), &key).exists());
        assert!(retired_trees(cache.path()).is_empty());
        assert_eq!(outcome.remaining_directories, 1);
        assert_eq!(outcome.removed_directories, 1);
        assert_eq!(outcome.remaining_bytes, stats(cache.path()).unwrap().bytes);
    }

    #[test]
    fn record_unlink_rollback_failure_reports_both_errors() {
        let cache = tempfile::tempdir().unwrap();
        let live = cache.path().join("checkout");
        std::fs::create_dir(&live).unwrap();
        let tree = RetiredTree::retire(&live).unwrap().unwrap();
        // A nonempty destination makes the restore fail on every platform.
        std::fs::create_dir(&live).unwrap();
        std::fs::write(live.join("occupied"), b"occupied").unwrap();
        let unlink_error = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected record unlink failure",
        );
        let error = restore_retired_checkout(&tree, &live, &unlink_error).unwrap_err();
        let message = format!("{error:?}");
        assert!(message.contains("injected record unlink failure"));
        assert!(message.contains("failed to restore incremental checkout"));
        assert!(message.contains(&tree.path().display().to_string()));
        assert!(
            error.source().is_some(),
            "retain the rename error as a cause"
        );
    }

    #[test]
    fn retired_bytes_share_stats_ledger_with_live_state() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let before = stats(cache.path()).unwrap().bytes;
        let retired = cache.path().join("donor.retired-123-leftover");
        std::fs::create_dir_all(&retired).unwrap();
        std::fs::write(retired.join("shared"), b"leftover").unwrap();
        std::fs::hard_link(retired.join("shared"), state.directory.join("shared")).unwrap();
        let nested = state.directory.join("blake3/unit.retired-123-leftover");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("state"), b"unit").unwrap();
        std::fs::write(cache.path().join("stamp.retired-123-leftover"), b"use").unwrap();
        let measured = stats(cache.path()).unwrap();
        assert_eq!(measured.bytes, before + 8 + 4 + 3);
        assert_eq!(measured.directories, 1);
        assert_eq!(measured.units, 0);
        let preview = collect(cache.path(), None, None, true, false, None).unwrap();
        assert_eq!(
            preview.removed_bytes, 7,
            "the live hard link keeps eight bytes"
        );
        assert_eq!(preview.remaining_bytes, before + 8);
        let outcome = collect(cache.path(), None, None, false, false, None).unwrap();
        assert_eq!(outcome.removed_bytes, preview.removed_bytes);
        assert_eq!(outcome.remaining_bytes, preview.remaining_bytes);
        assert_eq!(stats(cache.path()).unwrap().bytes, before + 8);
    }

    #[cfg(unix)]
    #[test]
    fn failed_retired_incremental_deletion_stays_counted_until_retry() {
        use std::os::unix::fs::PermissionsExt as _;
        // Root can bypass the directory permissions used to force failure.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let _state = touch(cache.path(), workspace.path()).unwrap();
        let before = stats(cache.path()).unwrap().bytes;
        let retired = cache.path().join("stamp.retired-123-leftover");
        std::fs::write(&retired, b"leftover").unwrap();
        let permissions = std::fs::metadata(cache.path()).unwrap().permissions();
        std::fs::set_permissions(cache.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = collect(cache.path(), None, None, false, false, None);
        std::fs::set_permissions(cache.path(), permissions).unwrap();
        let outcome = outcome.unwrap();
        assert_eq!(outcome.removed_bytes, 0);
        assert_eq!(outcome.remaining_bytes, before + 8);
        assert_eq!(stats(cache.path()).unwrap().bytes, before + 8);
        assert!(retired.exists());
        let outcome = collect(cache.path(), None, None, false, false, None).unwrap();
        assert_eq!(outcome.removed_bytes, 8);
        assert_eq!(outcome.remaining_bytes, before);
        assert!(!retired.exists());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn unlinking_checkout_record_forgets_its_measured_identity() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path().join("checkout");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(RECORD_FILE), b"record").unwrap();
        let tree = RetiredTree::retire(&directory).unwrap().unwrap();
        let mut inodes = Inodes::default();
        inodes.measure(tree.path(), &HashSet::new());
        assert_eq!(inodes.bytes, 6);
        assert_eq!(
            unlink_retired_checkout_record(&tree, Some(&mut inodes)).unwrap(),
            6
        );
        assert_eq!(inodes.bytes, 0);
        assert!(!tree.path().join(RECORD_FILE).exists());
    }

    #[test]
    fn explicit_removal_targets_one_workspace() {
        let cache = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let selected_state = touch(cache.path(), selected.path()).unwrap();
        let kept_state = touch(cache.path(), kept.path()).unwrap();
        let selected_directory = selected_state.directory.clone();
        drop(selected_state);
        drop(kept_state.lease);

        assert!(matches!(
            remove_workspace(cache.path(), selected.path()).unwrap(),
            RemoveOutcome::Removed(_)
        ));
        assert!(!selected_directory.exists());
        assert!(kept_state.directory.exists());
    }

    /// A checkout recorded at `updated_secs`, holding the given rustc session
    /// directories for one unit, last written then too.
    fn checkout_with_sessions(
        cache: &Path,
        key: &str,
        updated_secs: u64,
        unit: &str,
        sessions: &[&str],
    ) -> PathBuf {
        crate::util::write_advisory(&cache.join(EPOCH_FILE), br#"{"epoch":1,"pending":[]}"#)
            .unwrap();
        let directory = cache.join(key);
        for session in sessions {
            let session = directory.join(unit).join("widget-0abc").join(session);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join("dep-graph.bin"), key).unwrap();
            let lock = session_lock_name(session.file_name().unwrap()).unwrap();
            std::fs::write(session.with_file_name(lock), b"").unwrap();
            crate::filetime_compat::set_file_mtime(
                &session,
                filetime::FileTime::from_unix_time(updated_secs as i64, 0),
            )
            .unwrap();
        }
        std::fs::create_dir_all(&directory).unwrap();
        let record = CheckoutRecord {
            version: RECORD_VERSION,
            workspace_root: PathBuf::from(format!("/work/{key}")),
            updated_secs,
            volume: None,
        };
        std::fs::write(
            directory.join(RECORD_FILE),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        directory
    }

    fn retired_checkouts(root: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| retired::is_retired_name(&entry.file_name()))
            .map(|entry| entry.path())
            .collect()
    }

    #[test]
    fn upgrading_discards_shared_state_once_and_collection_sweeps_it() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let unit = "blake3/0123456789";
        let own = checkout_with_sessions(
            cache.path(),
            &checkout_key(workspace.path()),
            10,
            unit,
            &["s-1-a-finished"],
        );
        let donor = checkout_with_sessions(cache.path(), "donor", 20, unit, &["s-2-b-finished"]);
        let source = own
            .join(unit)
            .join("widget-0abc/s-1-a-finished/state.pre-lto.bc");
        std::fs::write(&source, b"shared bitcode").unwrap();
        std::fs::hard_link(
            &source,
            donor
                .join(unit)
                .join("widget-0abc/s-2-b-finished/state.pre-lto.bc"),
        )
        .unwrap();
        std::fs::remove_file(cache.path().join(EPOCH_FILE)).unwrap();

        let checkout = touch(cache.path(), workspace.path()).unwrap();
        assert_eq!(checkout.directory, own);
        assert!(!own.join(unit).exists());
        assert!(!donor.exists());
        assert_eq!(
            std::fs::read(cache.path().join(EPOCH_FILE)).unwrap(),
            br#"{"epoch":1,"pending":[]}"#
        );
        let retired = retired_checkouts(cache.path());
        assert_eq!(retired.len(), 2);
        assert!(retired.iter().all(|path| !path.join(RECORD_FILE).exists()));
        // The shared bitcode is one file linked from both trees: it is freed,
        // and counted, once.
        let mut measured = Inodes::default();
        for path in &retired {
            measured.measure(path, &HashSet::new());
        }
        let bytes = measured.bytes;
        assert!(bytes < retired.iter().map(|path| tree_bytes(path)).sum::<u64>());
        assert!(bytes >= b"shared bitcode".len() as u64);
        assert_eq!(stats(cache.path()).unwrap().directories, 1);
        assert_eq!(stats(cache.path()).unwrap().units, 0);
        assert_eq!(workspaces(cache.path()).unwrap(), [workspace.path()]);
        let preview = collect(cache.path(), None, None, true, false, None).unwrap();
        assert_eq!(preview.removed_bytes, bytes);
        assert!(retired.iter().all(|path| path.exists()));
        let outcome = collect(cache.path(), None, None, false, false, None).unwrap();
        assert_eq!(outcome.removed_bytes, bytes);
        assert!(retired.iter().all(|path| !path.exists()));
        std::fs::write(own.join("new-state"), b"keep").unwrap();
        drop(checkout);
        let _next = touch(cache.path(), workspace.path()).unwrap();
        assert!(own.join("new-state").exists());
        assert!(retired_checkouts(cache.path()).is_empty());
    }

    #[test]
    fn fresh_roots_record_the_copy_epoch_without_retiring_anything() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("incremental");
        let workspace = tempfile::tempdir().unwrap();
        let _checkout = touch(&root, workspace.path()).unwrap();
        assert_eq!(
            std::fs::read(root.join(EPOCH_FILE)).unwrap(),
            br#"{"epoch":1,"pending":[]}"#
        );
        assert!(retired_checkouts(&root).is_empty());
        assert_eq!(stats(&root).unwrap().directories, 1);
        assert_eq!(workspaces(&root).unwrap(), [workspace.path()]);
        let outcome = collect(&root, None, None, false, false, None).unwrap();
        assert_eq!(outcome.remaining_directories, 1);
        assert_eq!(outcome.removed_bytes, 0);
    }

    /// One finished session of a unit used at `used`, in a checkout of its own.
    fn collected(
        used: u64,
        max_bytes: Option<u64>,
        max_age: Option<Duration>,
        hot_floor: bool,
        budget: Option<u64>,
        live: bool,
    ) -> &'static str {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let unit = unit_with_sessions(&state.directory, "unit", &[("s-1-a-only", used)]);
        let directory = state.directory.clone();
        let lease = live.then_some(state.lease);
        let preview = collect(cache.path(), max_bytes, max_age, true, hot_floor, budget).unwrap();
        assert!(preview.removed_bytes > 0);
        assert!(
            Emptied::ALL.iter().all(|why| !why.marker(&unit).exists()),
            "a preview records nothing"
        );
        collect(cache.path(), max_bytes, max_age, false, hot_floor, budget).unwrap();
        assert!(!holds_finished_session(&unit));
        assert_eq!(unit.is_dir(), live);
        assert!(directory.join(RECORD_FILE).exists());
        drop(lease);
        empty_reason(&unit)
    }

    #[test]
    fn a_collected_unit_says_why_it_is_empty() {
        let day = Duration::from_secs(24 * 60 * 60);
        let recent = now_secs() - 40 * 60;
        for live in [false, true] {
            assert_eq!(
                collected(1, Some(0), None, true, Some(0), live),
                "collected-size"
            );
            assert_eq!(
                collected(1, Some(0), Some(day), true, Some(0), live),
                "collected-age"
            );
            // The size budget had room for it; only the short disk did not.
            assert_eq!(
                collected(recent, Some(0), None, false, Some(1 << 20), live),
                "collected-disk"
            );
            // The disk was short, but the size budget would have taken it too.
            assert_eq!(
                collected(1, Some(0), None, false, Some(0), live),
                "collected-size"
            );
        }
        // The budget takes last-hour state from an idle checkout, but only a
        // short disk takes it from one a build is using, unless it outgrew
        // the backstop.
        assert_eq!(
            collected(recent, Some(0), None, false, Some(0), true),
            "collected-size"
        );
        assert_eq!(
            collected(recent, Some(0), None, true, Some(80), false),
            "collected-size"
        );
        // Its 32 bytes are within the backstop of 40, but with the checkout's
        // record the total is over the budget of 80.
        assert_eq!(
            collected(recent, Some(0), None, false, Some(80), true),
            "collected-disk"
        );
    }

    #[test]
    fn an_empty_unit_reports_what_happened_last() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = checkout.path().join("blake3/unit");
        assert_eq!(empty_reason(&unit), "no-earlier-state");
        // mbx creates the directory before a lookup that can still hit.
        std::fs::create_dir_all(&unit).unwrap();
        assert_eq!(empty_reason(&unit), "no-earlier-state");

        // rustc leaves the crate's directory behind when it fails.
        let krate = unit.join("widget-0abc");
        std::fs::create_dir(&krate).unwrap();
        assert_eq!(empty_reason(&unit), "no-finished-session");

        // A removal explains it until rustc runs again.
        set_mtime(&krate, now_secs() - 60);
        mark_emptied(&unit, Emptied::Size);
        assert_eq!(empty_reason(&unit), "collected-size");
        set_mtime(&krate, now_secs() + 60);
        assert_eq!(empty_reason(&unit), "no-finished-session");

        // The latest of several removals counts.
        set_mtime(&krate, 1);
        set_mtime(&Emptied::Size.marker(&unit), 2);
        mark_emptied(&unit, Emptied::Disk);
        assert_eq!(empty_reason(&unit), "collected-disk");
    }

    #[test]
    fn discarded_sessions_are_told_apart_from_a_failed_compile() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(checkout.path(), "unit", &[("s-1-a-only", 1)]);
        remove_finished_sessions(&unit).unwrap();
        assert_eq!(empty_reason(&unit), "discarded");
        // With nothing to remove, a failed compile stays the reason.
        let failed = checkout.path().join("blake3/failed");
        std::fs::create_dir_all(failed.join("widget-0abc")).unwrap();
        remove_finished_sessions(&failed).unwrap();
        assert_eq!(empty_reason(&failed), "no-finished-session");
    }

    #[test]
    fn state_rustc_failed_with_is_removed_and_says_why() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(checkout.path(), "unit", &[("s-1-a-only", 1)]);
        assert!(holds_finished_session(&unit));
        remove_failing_sessions(&unit).unwrap();
        assert!(!holds_finished_session(&unit));
        assert_eq!(empty_reason(&unit), "rustc-failed");
    }

    #[test]
    fn only_an_object_cut_short_counts_as_damaged() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(checkout.path(), "unit", &[("s-1-a-only", 1)]);
        assert!(!holds_damaged_object(&unit));
        let mut object = object::write::Object::new(
            object::BinaryFormat::Elf,
            object::Architecture::X86_64,
            object::Endianness::Little,
        );
        let text = object.section_id(object::write::StandardSection::Text);
        object.append_section_data(text, &[0x90; 256], 16);
        let bytes = object.write().unwrap();
        let session = finished_sessions(&unit).remove(0).0;
        let path = session.join("one.o");
        std::fs::write(&path, &bytes).unwrap();
        assert!(!holds_damaged_object(&unit));
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(holds_damaged_object(&unit));
        // rustc keeps LLVM bitcode under the same name for some builds.
        // The reader knows neither that nor AIX's XCOFF.
        for unread in [b"BC\xc0\xde and more".as_slice(), b"\x01\xf7 and more"] {
            std::fs::write(&path, unread).unwrap();
            assert!(!holds_damaged_object(&unit));
        }
    }

    #[test]
    fn a_limit_narrowed_by_other_settings_still_counts_as_size() {
        for (size_limit, reason) in [(0, "collected-size"), (1 << 20, "collected-disk")] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let unit = unit_with_sessions(&state.directory, "unit", &[("s-1-a-only", 1)]);
            drop(state.lease);
            // The incremental budget has room; what is left of it, after
            // generated sources or a combined budget, may not.
            super::collect(
                cache.path(),
                Some(0),
                None,
                false,
                Disk::Short {
                    size_limit: Some(size_limit),
                },
                Some(1 << 20),
            )
            .unwrap();
            assert_eq!(empty_reason(&unit), reason);
        }
    }

    /// Run a sweep that a short disk drives to nothing, over units of a checkout
    /// a build is using, where the size settings alone stop at `size_limit`
    /// bytes above the checkout's bookkeeping.
    fn drained(units: &[&[(&str, u64)]], size_limit: u64, budget: u64) -> Vec<&'static str> {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let bookkeeping = stats(cache.path()).unwrap().bytes;
        let units: Vec<_> = units
            .iter()
            .enumerate()
            .map(|(index, sessions)| {
                unit_with_sessions(&state.directory, &format!("unit{index}"), sessions)
            })
            .collect();
        super::collect(
            cache.path(),
            Some(0),
            None,
            false,
            Disk::Short {
                size_limit: Some(bookkeeping + size_limit),
            },
            Some(budget),
        )
        .unwrap();
        units.iter().map(|unit| empty_reason(unit)).collect()
    }

    #[test]
    fn the_reason_is_what_removed_the_last_session() {
        let sessions: &[_] = &[("s-1-a-old", 1), ("s-2-b-new", 2)];
        // The size settings take the older 32 bytes and stop; the disk takes
        // the session that was left.
        assert_eq!(drained(&[sessions], 32, 1000), ["collected-disk"]);
        assert_eq!(drained(&[sessions], 31, 1000), ["collected-size"]);
    }

    #[test]
    fn what_only_the_disk_removed_does_not_count_as_room_in_the_budget() {
        let recent = now_secs() - 40 * 60;
        // 96 bytes against a limit of 70. The size settings spare the first
        // unit for its recent use, so they still take the second, which is
        // over the backstop of 40, although by then the disk took the first.
        assert_eq!(
            drained(
                &[
                    &[("s-1-a-only", recent)],
                    &[("s-1-a-old", recent + 1), ("s-2-b-new", recent + 2)],
                ],
                40,
                80
            ),
            ["collected-disk", "collected-size"]
        );
    }

    /// rustc hard-links its output into the session, so removing a session can
    /// free less than it holds. The size settings then go on to the next unit.
    #[test]
    fn a_file_linked_outside_the_cache_makes_no_room_in_the_budget() {
        for live in [false, true] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let bookkeeping = stats(cache.path()).unwrap().bytes;
            let older = unit_with_sessions(&state.directory, "older", &[("s-1-a-only", 1)]);
            std::fs::hard_link(
                older.join("widget-0abc/s-1-a-only/dep-graph.bin"),
                workspace.path().join("libwidget.rmeta"),
            )
            .unwrap();
            let unit = unit_with_sessions(&state.directory, "unit", &[("s-1-a-only", 2)]);
            let lease = live.then_some(state.lease);
            super::collect(
                cache.path(),
                Some(0),
                None,
                false,
                Disk::Short {
                    size_limit: Some(bookkeeping + 32),
                },
                Some(1000),
            )
            .unwrap();
            drop(lease);
            assert_eq!(empty_reason(&unit), "collected-size", "live: {live}");
        }
    }

    /// A build can finish a unit's first session between the scan and the
    /// removal.
    #[test]
    fn a_session_finished_after_the_scan_is_named_as_collected() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let unit = state.directory.join("blake3/unit");
        std::fs::create_dir_all(unit.join("widget-0abc")).unwrap();
        std::fs::write(use_stamp_path(&unit), b"").unwrap();
        assert_eq!(empty_reason(&unit), "no-finished-session");
        drop(state.lease);
        collect_with_retire_and_unlink(
            cache.path(),
            Some(0),
            None,
            false,
            Disk::Ample,
            None,
            CollectHooks {
                // The unit's stamp goes first, once the scan is over.
                retire: |path: &Path| {
                    if path == use_stamp_path(&unit) {
                        std::fs::create_dir(unit.join("widget-0abc/s-1-a-only")).unwrap();
                    }
                    RetiredTree::retire(path)
                },
                unlink: unlink_retired_checkout_record,
            },
        )
        .unwrap();
        assert!(!unit.exists());
        assert_eq!(empty_reason(&unit), "collected-size");
    }

    #[test]
    fn a_file_a_spared_unit_links_makes_no_room_in_the_budget() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let bookkeeping = stats(cache.path()).unwrap().bytes;
        let recent = now_secs() - 40 * 60;
        let spared = unit_with_sessions(&state.directory, "spared", &[("s-1-a-only", recent)]);
        // Over the backstop, so not spared. It shares its older session's file.
        let unit = unit_with_sessions(
            &state.directory,
            "unit",
            &[("s-1-a-old", recent + 1), ("s-2-b-new", recent + 2)],
        );
        let old = unit.join("widget-0abc/s-1-a-old");
        std::fs::remove_file(old.join("dep-graph.bin")).unwrap();
        std::fs::hard_link(
            spared.join("widget-0abc/s-1-a-only/dep-graph.bin"),
            old.join("dep-graph.bin"),
        )
        .unwrap();
        set_mtime(&old, recent + 1);
        // The size settings would keep the shared file with the spared unit,
        // so removing the older session leaves 64 bytes against 40.
        super::collect(
            cache.path(),
            Some(0),
            None,
            false,
            Disk::Short {
                size_limit: Some(bookkeeping + 40),
            },
            Some(80),
        )
        .unwrap();
        assert_eq!(empty_reason(&spared), "collected-disk");
        assert_eq!(empty_reason(&unit), "collected-size");
    }

    #[test]
    fn everything_the_size_settings_would_remove_makes_room_in_the_budget() {
        // A failed compile's leftovers, and an abandoned staging directory.
        for older in ["failed", "older.seeding-1"] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let bookkeeping = stats(cache.path()).unwrap().bytes;
            let older = state.directory.join("blake3").join(older);
            std::fs::create_dir_all(&older).unwrap();
            std::fs::write(older.join("leftover"), [0; 32]).unwrap();
            set_mtime(&older, 1);
            let unit = unit_with_sessions(&state.directory, "unit", &[("s-1-a-only", 2)]);
            drop(state.lease);
            // Without the older 32 bytes, the unit fits.
            super::collect(
                cache.path(),
                Some(0),
                None,
                false,
                Disk::Short {
                    size_limit: Some(bookkeeping + 32),
                },
                Some(1000),
            )
            .unwrap();
            assert!(!older.exists());
            assert!(!unit.exists());
            assert_eq!(empty_reason(&unit), "collected-disk");
        }
    }

    /// Removing a large session takes a while, and a compile may look for the
    /// reason meanwhile. The collection may also not get to finish.
    #[test]
    fn a_session_can_be_accounted_for_before_its_files_go() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = unit_with_sessions(checkout.path(), "unit", &[("s-1-a-only", 1)]);
        let (directory, lock) = finished_sessions(&unit).remove(0);
        let session = Session {
            directory,
            lock,
            files: Vec::new(),
        };
        let before = markers(&unit);
        let mut called = false;
        let removed = evict_session(
            &session,
            &mut Inodes::default(),
            fslock::LockFile::try_lock,
            || {
                called = true;
                assert!(!holds_finished_session(&unit));
                assert!(session.unfinished().join("dep-graph.bin").exists());
                let mut lock = fslock::LockFile::open(&session.lock).unwrap();
                assert!(!lock.try_lock().unwrap(), "still locked");
                mark_emptied_since(&unit, Emptied::Size, &before);
                assert_eq!(empty_reason(&unit), "collected-size");
            },
        );
        assert_eq!(removed, Some(true));
        assert!(called);
    }

    #[test]
    fn every_discarded_session_refreshes_the_marker() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = checkout.path().join("unit");
        let krate = unit.join("widget-0abc");
        std::fs::create_dir_all(&krate).unwrap();
        // The first discard finds a marker that is not older, and removes it.
        mark_started_empty(&unit);
        set_mtime(&Emptied::Unfinished.marker(&unit), now_secs() + 60);
        let before = markers(&unit);
        mark_emptied_since(&unit, Emptied::Discarded, &before);
        // The second session goes later, which the crate's directory shows.
        set_mtime(&Emptied::Discarded.marker(&unit), now_secs() - 600);
        set_mtime(&krate, now_secs() - 300);
        mark_emptied_since(&unit, Emptied::Discarded, &before);
        assert_eq!(empty_reason(&unit), "discarded");
    }

    #[test]
    fn a_compile_that_started_during_a_removal_is_the_later_news() {
        for removal in [Emptied::Size, Emptied::Disk, Emptied::Discarded] {
            let checkout = tempfile::tempdir().unwrap();
            let unit = checkout.path().join("unit");
            // One from long ago is not mistaken for the new one.
            mark_started_empty(&unit);
            set_mtime(&Emptied::Unfinished.marker(&unit), now_secs() - 600);
            let before = markers(&unit);
            // The sessions go here. A compile finds none and starts before the
            // removal is recorded.
            mark_started_empty(&unit);
            mark_emptied_since(&unit, removal, &before);
            assert_eq!(empty_reason(&unit), "no-finished-session");
            // With no compile in between, the removal is.
            mark_emptied_since(&unit, removal, &markers(&unit));
            assert_eq!(empty_reason(&unit), removal.reason());
        }
    }

    #[test]
    fn the_last_marker_written_wins_whatever_the_others_times_say() {
        for (earlier, later) in [
            (Emptied::Unfinished, Emptied::Discarded),
            (Emptied::Discarded, Emptied::Unfinished),
            (Emptied::Unfinished, Emptied::Size),
            (Emptied::Size, Emptied::Unfinished),
        ] {
            let checkout = tempfile::tempdir().unwrap();
            let unit = checkout.path().join("unit");
            mark_emptied(&unit, earlier);
            set_mtime(&earlier.marker(&unit), now_secs() + 60);
            mark_emptied(&unit, later);
            assert_eq!(empty_reason(&unit), later.reason());
        }
    }

    /// What a removal could not delete still takes room in the budget.
    #[cfg(unix)]
    #[test]
    fn a_partly_removed_unit_makes_room_only_for_what_went() {
        use std::os::unix::fs::PermissionsExt as _;
        for (live, shared) in [(false, false), (false, true), (true, false), (true, true)] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let bookkeeping = stats(cache.path()).unwrap().bytes;
            let older = unit_with_sessions(&state.directory, "older", &[("s-1-a-only", 1)]);
            let session = older.join("widget-0abc/s-1-a-only");
            let kept = session.join("kept");
            std::fs::create_dir(&kept).unwrap();
            if shared {
                // Its only file goes, and then the directory that held it
                // cannot. The next unit to be removed still links the file.
                let inner = kept.join("inner");
                std::fs::create_dir(&inner).unwrap();
                let file = inner.join("dep-graph.bin");
                std::fs::rename(session.join("dep-graph.bin"), &file).unwrap();
                let linked = unit_with_sessions(&state.directory, "linked", &[("s-1-a-only", 2)]);
                let linked = linked.join("widget-0abc/s-1-a-only");
                std::fs::remove_file(linked.join("dep-graph.bin")).unwrap();
                std::fs::hard_link(file, linked.join("dep-graph.bin")).unwrap();
                set_mtime(&linked, 2);
            } else {
                std::fs::write(kept.join("file"), [0; 4]).unwrap();
            }
            std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root deletes it all the same.
            let undeletable = std::fs::write(kept.join("probe"), b"").is_err();
            set_mtime(&session, 1);
            let unit = unit_with_sessions(&state.directory, "unit", &[("s-1-a-only", 3)]);
            let lease = live.then_some(state.lease);
            super::collect(
                cache.path(),
                Some(0),
                None,
                false,
                Disk::Short {
                    // Room for the last unit alone.
                    size_limit: Some(bookkeeping + 32),
                },
                Some(1000),
            )
            .unwrap();
            drop(lease);
            let mut pending = vec![cache.path().to_path_buf()];
            while let Some(directory) = pending.pop() {
                if directory.ends_with("kept") {
                    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                pending.extend(
                    nested_entries(&directory)
                        .into_iter()
                        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                        .map(|entry| entry.path()),
                );
            }
            if undeletable {
                let expected = if shared {
                    "collected-disk"
                } else {
                    "collected-size"
                };
                assert_eq!(empty_reason(&unit), expected, "live: {live}");
            }
        }
    }

    #[test]
    fn a_compile_that_leaves_nothing_behind_replaces_the_earlier_reason() {
        let checkout = tempfile::tempdir().unwrap();
        let unit = checkout.path().join("blake3/unit");
        std::fs::create_dir_all(&unit).unwrap();
        mark_emptied(&unit, Emptied::Size);
        set_mtime(&Emptied::Size.marker(&unit), now_secs() - 60);
        mark_started_empty(&unit);
        assert_eq!(empty_reason(&unit), "no-finished-session");
    }

    #[test]
    fn an_old_removal_is_not_mistaken_for_a_failed_compile() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let unit = state.directory.join("blake3/unit");
        let krate = unit.join("widget-0abc");
        std::fs::create_dir_all(&krate).unwrap();
        let removed = now_secs() - EMPTIED_MARKER_MAX_AGE_SECS - 60;
        mark_emptied(&unit, Emptied::Size);
        set_mtime(&Emptied::Size.marker(&unit), removed);
        set_mtime(&krate, removed - 60);
        drop(state.lease);
        assert_eq!(empty_reason(&unit), "no-earlier-state");
        // The unit's directory is still there, so the marker is too.
        collect(cache.path(), None, None, false, true, None).unwrap();
        assert_eq!(empty_reason(&unit), "no-earlier-state");
        set_mtime(&krate, removed + 60);
        assert_eq!(empty_reason(&unit), "no-finished-session");
    }

    #[test]
    fn collecting_an_empty_unit_keeps_its_reason() {
        for (failed_since, reason) in [(true, "no-finished-session"), (false, "collected-disk")] {
            let cache = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = touch(cache.path(), workspace.path()).unwrap();
            let unit = state.directory.join("blake3/unit");
            let krate = unit.join("widget-0abc");
            std::fs::create_dir_all(&krate).unwrap();
            std::fs::write(unit.join("leftover"), b"bytes").unwrap();
            mark_emptied(&unit, Emptied::Disk);
            let removed = now_secs() - 600;
            set_mtime(&Emptied::Disk.marker(&unit), removed);
            set_mtime(
                &krate,
                if failed_since {
                    removed + 60
                } else {
                    removed - 60
                },
            );
            drop(state.lease);
            collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
            assert!(!unit.exists());
            assert_eq!(empty_reason(&unit), reason);
        }
    }

    #[test]
    fn collecting_a_staging_directory_says_nothing_about_its_destination() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let staging = unit_with_sessions(&state.directory, "unit.seeding-1", &[("s-1-a-only", 1)]);
        drop(state.lease);
        collect(cache.path(), Some(0), None, false, true, Some(0)).unwrap();
        assert!(!staging.exists());
        assert_eq!(
            empty_reason(&state.directory.join("blake3/unit")),
            "no-earlier-state"
        );
    }

    #[test]
    fn a_marker_rewritten_during_the_sweep_is_kept() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        unit_with_sessions(&state.directory, "collected", &[("s-1-a-only", 1)]);
        let units = state.directory.join("blake3");
        let (rewritten, old) = (units.join("rewritten"), units.join("old"));
        for unit in [&rewritten, &old] {
            mark_emptied(unit, Emptied::Discarded);
            set_mtime(
                &Emptied::Discarded.marker(unit),
                now_secs() - EMPTIED_MARKER_MAX_AGE_SECS - 60,
            );
        }
        drop(state.lease);
        collect_with_retire_and_unlink(
            cache.path(),
            Some(0),
            None,
            false,
            Disk::Ample,
            None,
            CollectHooks {
                // After the scan, before leftovers are removed.
                retire: |path: &Path| {
                    mark_emptied(&rewritten, Emptied::Discarded);
                    RetiredTree::retire(path)
                },
                unlink: unlink_retired_checkout_record,
            },
        )
        .unwrap();
        assert_eq!(empty_reason(&rewritten), "discarded");
        assert!(!Emptied::Discarded.marker(&old).exists());
    }

    #[test]
    fn only_old_removal_markers_are_collected() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let state = touch(cache.path(), workspace.path()).unwrap();
        let units = state.directory.join("blake3");
        std::fs::create_dir(&units).unwrap();
        let (old, recent) = (units.join("old"), units.join("recent"));
        for unit in [&old, &recent] {
            mark_emptied(unit, Emptied::Size);
        }
        set_mtime(
            &Emptied::Size.marker(&old),
            now_secs() - EMPTIED_MARKER_MAX_AGE_SECS - 60,
        );
        drop(state.lease);
        collect(cache.path(), None, None, false, true, None).unwrap();
        assert_eq!(empty_reason(&old), "no-earlier-state");
        assert_eq!(empty_reason(&recent), "collected-size");
    }
}
