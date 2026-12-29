//! Store inspection and garbage collection.
//!
//! The store holds six trees: `cas/v1` for content-addressed objects,
//! `action-results/v1` for the results that reference them, `task-manifests/v1`
//! for the prediction index, `checkouts/v1` for the checkouts that have built
//! each identity, `build-receipts/v1` for exact completed build closures, and
//! `sessions/v1` for per-build event streams. Only the first two are collected
//! for size; receipts are small, checkout records expire with their checkout
//! claims, a manifest goes once no live checkout claims its identity, and
//! session streams are bounded by age and count because they are history
//! rather than cache content.

pub mod checkout_reads;
mod events;
#[cfg(test)]
mod filetime_compat;
mod locked;
mod volume;

use jdx_err::{Context, Result};
pub use locked::CC_PREDICTION_ADAPTER_PREFIX;
use locked::LockedPackages;
use mbx_cache_core::{
    ActionPrediction, ActionSlot, CacheDigest, CacheDirectory, CapturedOutput, LocalCas,
    RemoteActionResult, TaskActionManifest, is_task_identity, merge_task_action_predictions,
    read_task_manifest, task_manifest_actions, task_manifest_exists, write_task_manifest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
pub use volume::{checkout_volume, recorded_checkout_is_live};

const CAS_DIR: &str = "cas/v1";
const ACTION_RESULTS_DIR: &str = "action-results/v1";
const TASK_MANIFESTS_DIR: &str = "task-manifests/v1";
const CHECKOUTS_DIR: &str = "checkouts/v1";
const SWEEP_STAMP: &str = "gc/v1/last-sweep";
const SWEEP_LOCK: &str = "gc/v1/sweep.lock";
const CHECKOUT_RECORD_VERSION: u8 = 1;
const BUILD_RECEIPTS_DIR: &str = "build-receipts/v1";
const BUILD_RECEIPT_VERSION: u8 = 1;
const IMPORT_STAGING_DIR: &str = "import-staging";
const REMOTE_STAGING_DIR: &str = "remote";
const EXPORT_MANIFEST: &str = "mbx-cache-export-v1.json";
const EXPORT_VERSION: u8 = 2;
const LEGACY_EXPORT_VERSION: u8 = 1;

const IMPORT_STAGING_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const REMOTE_STAGING_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const SESSION_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long an unclaimed task manifest or its lock must sit untouched before a
/// sweep removes it.
///
/// A manifest is claimed through the checkout record of the build that uses it,
/// and that record is written when the build starts. An archive import or a
/// build from another embedder can still leave a manifest before any record
/// names it, and the collector has to leave that one for the build it was
/// written for.
const TASK_MANIFEST_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SESSIONS: usize = 256;

/// Limits on finished session event files. `None` disables a limit.
#[derive(Debug, Clone, Copy)]
pub struct SessionRetention {
    pub max_age: Option<Duration>,
    pub max_sessions: Option<usize>,
}

impl Default for SessionRetention {
    fn default() -> Self {
        Self {
            max_age: Some(SESSION_RETENTION),
            max_sessions: Some(MAX_SESSIONS),
        }
    }
}

/// How long a checkout's claim outlives the last build that renewed it.
///
/// Existence alone is not enough to keep a claim alive. An identity covers one
/// exact command line against one exact lockfile, so a checkout that lives for
/// years accumulates an identity per lockfile it ever had -- and every one of
/// them would go on rooting the actions of a build nobody will run again.
/// Without this bound the rooted set only grows, until everything is rooted and
/// the ordering means nothing. A build renews the claims it uses, so anything
/// this stale belongs to a command that has moved on.
const CHECKOUT_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub objects: u64,
    pub object_bytes: u64,
    pub action_results: u64,
    pub action_result_bytes: u64,
    pub live_checkouts: u64,
    /// Claims that root nothing any more: a checkout that is gone, or one that
    /// is still there but has not renewed this claim inside the retention
    /// window. Reported as stale rather than gone because those are different
    /// things and only one of them means the directory is missing.
    pub stale_checkouts: u64,
}

impl StoreStats {
    pub fn total_bytes(&self) -> u64 {
        self.object_bytes.saturating_add(self.action_result_bytes)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcOutcome {
    pub removed_objects: u64,
    pub removed_action_results: u64,
    pub removed_checkout_records: u64,
    /// Prediction manifests whose identity no live checkout claims. Their bytes
    /// are counted in `removed_bytes` but not in `remaining_bytes`, because
    /// manifests are not cache content.
    pub removed_task_manifests: u64,
    /// Event streams dropped on age or count. These bytes are not included in
    /// `remaining_bytes` because session history is not cache content.
    pub removed_session_streams: u64,
    pub removed_bytes: u64,
    pub remaining_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProjectUsage {
    pub workspace_root: PathBuf,
    pub identities: u64,
    pub action_bytes: u64,
    pub target_bytes: u64,
    pub live: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LargestEntry {
    pub kind: &'static str,
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub checked_objects: u64,
    pub checked_action_results: u64,
    pub problems: Vec<PathBuf>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RemoveProjectOutcome {
    pub removed_checkout_records: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TransferOutcome {
    pub actions: u64,
    pub objects: u64,
    pub bytes: u64,
}

/// A cache import together with named higher-level CAS roots it carried.
#[derive(Debug)]
#[non_exhaustive]
pub struct ImportOutcome {
    pub transfer: TransferOutcome,
    pub attachments: BTreeMap<String, CacheDigest>,
    /// The predictions the bundle recorded for each build command.
    pub tasks: Vec<TaskActionManifest>,
}

/// Extra CAS roots carried by a cache export for a higher-level transport.
#[derive(Debug, Default)]
pub struct ExportAdditions {
    /// Stable names by which the importer can discover selected objects.
    pub attachments: BTreeMap<String, CacheDigest>,
    /// Every object the attachments reach, including the named objects.
    pub objects: BTreeSet<CacheDigest>,
}

/// One Cargo workspace and the target directory recorded for its build.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkspaceTarget {
    pub workspace_root: PathBuf,
    pub target_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportManifest {
    version: u8,
    tasks: Vec<TaskActionManifest>,
    actions: Vec<CacheDigest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attachments: BTreeMap<String, CacheDigest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    objects: Vec<CacheDigest>,
}

/// The exact cache predictions completed by one top-level build command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildReceipt {
    version: u8,
    workspace_root: PathBuf,
    identity: String,
    completed_nanos: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// The restored record whose predictions this receipt carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<String>,
    /// The checkout's volume, when it is not the one this record is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
    predictions: Vec<ActionPrediction>,
}

/// Record an exact completed build for checkout and grouped exports.
pub fn record_build_receipt(
    store: &Path,
    run: &str,
    identity: &str,
    workspace_root: &Path,
    group: Option<&str>,
    predictions: Vec<ActionPrediction>,
) -> Result<()> {
    if !is_task_identity(run) || !is_task_identity(identity) {
        jdx_err::bail!("invalid build receipt identity");
    }
    if !(TaskActionManifest {
        version: 1,
        task: identity.to_owned(),
        predictions: predictions.clone(),
    })
    .validate()
    {
        jdx_err::bail!("invalid build receipt prediction");
    }
    if let Some(group) = group {
        validate_export_group(group)?;
    }
    let volume = checkout_volume(store, workspace_root);
    // A build that used exactly what the last one did leaves that receipt
    // standing. Only its timestamp would change, and the export it feeds
    // wants the prediction set, not the hour. A group receipt is per run and
    // always written.
    if group.is_none()
        && read_build_receipt(&latest_receipt_path(store, workspace_root)).is_some_and(|latest| {
            latest.identity == identity
                && latest.workspace_root == workspace_root
                && latest.group.is_none()
                && latest.volume == volume
                && latest.predictions == predictions
        })
    {
        // The receipt stands, but its file dates the last build for pruning.
        // One this process may not touch (another user's, in a shared cache)
        // is written again below instead, which replaces the file.
        if std::fs::OpenOptions::new()
            .write(true)
            .open(latest_receipt_path(store, workspace_root))
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok()
        {
            return Ok(());
        }
    }
    let mut lock = lock_receipts(store, workspace_root)?;
    lock.lock()?;
    let (predictions, restored) = if group.is_some() {
        carry_restored_predictions(store, workspace_root, identity, predictions)
    } else {
        (predictions, None)
    };
    let completed_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos().try_into().unwrap_or(u64::MAX))
        .unwrap_or_default();
    let mut receipt = BuildReceipt {
        version: BUILD_RECEIPT_VERSION,
        workspace_root: workspace_root.to_path_buf(),
        identity: identity.to_owned(),
        completed_nanos,
        group: group.map(str::to_owned),
        restored,
        volume,
        predictions,
    };
    let bytes = serde_json::to_vec(&receipt)?;
    write_atomic(&latest_receipt_path(store, workspace_root), &bytes)?;
    if let Some(group) = group {
        // Nothing asks whether a group receipt's checkout is live, and an older
        // mbx, which refuses the field, may be the one to export or protect it.
        receipt.volume = None;
        let bytes = serde_json::to_vec(&receipt)?;
        write_atomic(&group_receipt_path(store, group, run), &bytes)?;
    }
    Ok(())
}

fn lock_receipts(store: &Path, workspace_root: &Path) -> Result<fslock::LockFile> {
    let lock_path = store
        .join(BUILD_RECEIPTS_DIR)
        .join("locks")
        .join(format!("{}.lock", workspace_key(workspace_root)));
    std::fs::create_dir_all(lock_path.parent().expect("receipt lock has a parent"))?;
    Ok(mbx_cache_core::open_shared_lock(&lock_path)?)
}

/// The predictions a restored Cargo target stands for.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoredPredictions {
    version: u8,
    /// Names this restore, so an export retires only the record its receipts
    /// carried and not a newer restore that took its place.
    id: String,
    workspace_root: PathBuf,
    tasks: Vec<TaskActionManifest>,
}

/// Remember which actions the Cargo workspace state restored into a checkout
/// stands for.
///
/// Cargo skips every unit its restored fingerprints call fresh, so no compiler
/// runs for them and a grouped build would otherwise report none of the
/// actions that produced them. Each grouped receipt for this checkout carries
/// the ones the build did not recompile, and the record follows what those
/// builds recompiled; the grouped export retires it.
pub fn record_restored_predictions(
    store: &Path,
    workspace_root: &Path,
    tasks: &[TaskActionManifest],
) -> Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let id = CacheDigest::blake3(
        format!(
            "{}\0{nanos}\0{}",
            std::process::id(),
            workspace_root.display()
        )
        .as_bytes(),
    )
    .hash;
    let bytes = serde_json::to_vec(&RestoredPredictions {
        version: 1,
        id,
        workspace_root: workspace_root.to_path_buf(),
        tasks: tasks.to_vec(),
    })?;
    let mut lock = lock_receipts(store, workspace_root)?;
    lock.lock()?;
    write_atomic(&restored_predictions_path(store, workspace_root), &bytes)
}

/// Forget what a restored target stood for, because that target is gone.
pub fn clear_restored_predictions(store: &Path, workspace_root: &Path) -> Result<()> {
    let mut lock = lock_receipts(store, workspace_root)?;
    lock.lock()?;
    match std::fs::remove_file(restored_predictions_path(store, workspace_root)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Whether any checkout in this store has a restored record waiting.
pub fn restored_predictions_pending(store: &Path) -> bool {
    walk_files(&store.join(BUILD_RECEIPTS_DIR).join("restored"))
        .is_ok_and(|files| !files.is_empty())
}

fn restored_predictions_path(store: &Path, workspace_root: &Path) -> PathBuf {
    store
        .join(BUILD_RECEIPTS_DIR)
        .join("restored")
        .join(format!("{}.json", workspace_key(workspace_root)))
}

fn read_restored_predictions(store: &Path, workspace_root: &Path) -> Option<RestoredPredictions> {
    std::fs::read(restored_predictions_path(store, workspace_root))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RestoredPredictions>(&bytes).ok())
        .filter(|restored| restored.version == 1 && restored.workspace_root == workspace_root)
}

/// Add the restored predictions this build did not supersede to its own, and
/// the id of the record they came from.
///
/// A prediction for an invocation the build recompiled is replaced by the
/// build's, so an edited crate does not keep its old action, and the record
/// takes the replacement so a later fresh build does not bring the old one
/// back. One whose result is no longer in the store cannot be exported and is
/// left out. When the two together exceed a manifest's limit, the oldest
/// restored predictions go first. The caller holds the workspace's receipt lock.
fn carry_restored_predictions(
    store: &Path,
    workspace_root: &Path,
    identity: &str,
    predictions: Vec<ActionPrediction>,
) -> (Vec<ActionPrediction>, Option<String>) {
    let Some(mut restored) = read_restored_predictions(store, workspace_root) else {
        return (predictions, None);
    };
    let Some(task) = restored.tasks.iter_mut().find(|task| task.task == identity) else {
        return (predictions, None);
    };
    let action_cache = mbx_cache_core::LocalActionCache::new(store);
    let carried = task
        .predictions
        .iter()
        .filter(|prediction| {
            action_cache
                .path_for(&prediction.action)
                .is_ok_and(|path| path.is_file())
        })
        .cloned()
        .collect::<Vec<_>>();
    let protected = predictions
        .iter()
        .map(|prediction| prediction.invocation.clone())
        .collect::<BTreeSet<_>>();
    let Ok(combined) = merge_task_action_predictions(carried, predictions.clone(), &protected)
    else {
        return (predictions, None);
    };
    let valid = TaskActionManifest {
        version: 1,
        task: identity.to_owned(),
        predictions: combined.clone(),
    }
    .validate();
    if !valid {
        return (predictions, None);
    }
    task.predictions = combined.clone();
    let id = restored.id.clone();
    if let Ok(bytes) = serde_json::to_vec(&restored) {
        let _ = write_atomic(&restored_predictions_path(store, workspace_root), &bytes);
    }
    (combined, Some(id))
}

fn workspace_key(workspace_root: &Path) -> String {
    CacheDigest::blake3(workspace_root.to_string_lossy().as_bytes()).hash
}

fn latest_receipt_path(store: &Path, workspace_root: &Path) -> PathBuf {
    store
        .join(BUILD_RECEIPTS_DIR)
        .join("checkouts")
        .join(format!("{}.json", workspace_key(workspace_root)))
}

fn group_receipt_path(store: &Path, group: &str, run: &str) -> PathBuf {
    store
        .join(BUILD_RECEIPTS_DIR)
        .join("groups")
        .join(group_key(group))
        .join(format!("{run}.json"))
}

fn group_key(group: &str) -> String {
    CacheDigest::blake3(group.as_bytes()).hash
}

fn read_build_receipt(path: &Path) -> Option<BuildReceipt> {
    let bytes = std::fs::read(path).ok()?;
    let receipt = serde_json::from_slice::<BuildReceipt>(&bytes).ok()?;
    let valid = TaskActionManifest {
        version: 1,
        task: receipt.identity.clone(),
        predictions: receipt.predictions.clone(),
    }
    .validate();
    (receipt.version == BUILD_RECEIPT_VERSION && valid).then_some(receipt)
}

fn validate_export_group(group: &str) -> Result<()> {
    if group.is_empty() || group.len() > 256 || group.chars().any(char::is_control) {
        jdx_err::bail!("invalid build export group");
    }
    Ok(())
}

/// How an export is laid out on disk.
///
/// Both forms carry the same manifest and the same `cas/v1` and
/// `action-results/v1` layout; they differ only in whether that tree is
/// wrapped in a tar. A transport that archives and compresses a directory
/// itself, such as `actions/cache`, would otherwise write every byte twice:
/// once into the tar and once again when the importer unpacks it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExportForm {
    /// One tar file: portable, and what a standalone bundle should be.
    #[default]
    Tar,
    /// A directory tree, for transports that archive directories themselves.
    Directory,
}

impl std::str::FromStr for ExportForm {
    type Err = jdx_err::Report;

    fn from_str(text: &str) -> Result<Self> {
        match text {
            "tar" => Ok(Self::Tar),
            "directory" => Ok(Self::Directory),
            other => jdx_err::bail!("unknown export format {other:?}; expected tar or directory"),
        }
    }
}

/// Export the complete local cache closure of this checkout's most recent build.
pub fn export_checkout(
    store: &Path,
    workspace_root: &Path,
    archive: &Path,
) -> Result<TransferOutcome> {
    let receipt = read_build_receipt(&latest_receipt_path(store, workspace_root))
        .filter(|receipt| receipt.workspace_root == workspace_root)
        .ok_or_else(|| {
            jdx_err::err!(
                "no completed mbx build is recorded for {}",
                workspace_root.display()
            )
        })?;
    export_receipts(
        store,
        vec![receipt],
        archive,
        ExportAdditions::default(),
        ExportForm::Tar,
    )
}

/// Return the target directory recorded for this checkout's latest build.
pub fn checkout_workspace_target(
    store: &Path,
    workspace_root: &Path,
) -> Result<Option<WorkspaceTarget>> {
    let Some(receipt) = read_build_receipt(&latest_receipt_path(store, workspace_root))
        .filter(|receipt| receipt.workspace_root == workspace_root)
    else {
        return Ok(None);
    };
    Ok(workspace_target_for_receipt(store, &receipt))
}

/// Return every Cargo target represented by the pending receipts in a group.
pub fn group_workspace_targets(store: &Path, group: &str) -> Result<Vec<WorkspaceTarget>> {
    validate_export_group(group)?;
    let root = store
        .join(BUILD_RECEIPTS_DIR)
        .join("groups")
        .join(group_key(group));
    let targets = walk_files(&root)?
        .into_iter()
        .filter_map(|entry| read_build_receipt(&entry.path))
        .filter(|receipt| receipt.group.as_deref() == Some(group))
        .filter_map(|receipt| workspace_target_for_receipt(store, &receipt))
        .collect::<BTreeSet<_>>();
    Ok(targets.into_iter().collect())
}

fn workspace_target_for_receipt(store: &Path, receipt: &BuildReceipt) -> Option<WorkspaceTarget> {
    let record = read_checkout_record(&checkout_record_path(
        store,
        &receipt.identity,
        &receipt.workspace_root,
    ))?;
    (record.workspace_root == receipt.workspace_root && record.target_dir != record.workspace_root)
        .then_some(WorkspaceTarget {
            workspace_root: record.workspace_root,
            target_dir: record.target_dir,
        })
}

/// Export one checkout's closure together with higher-level CAS attachments.
pub fn export_checkout_with(
    store: &Path,
    workspace_root: &Path,
    archive: &Path,
    additions: ExportAdditions,
) -> Result<TransferOutcome> {
    let receipt = read_build_receipt(&latest_receipt_path(store, workspace_root))
        .filter(|receipt| receipt.workspace_root == workspace_root)
        .ok_or_else(|| {
            jdx_err::err!(
                "no completed mbx build is recorded for {}",
                workspace_root.display()
            )
        })?;
    export_receipts(store, vec![receipt], archive, additions, ExportForm::Tar)
}

/// Export one checkout's closure in the requested form.
pub fn export_checkout_as(
    store: &Path,
    workspace_root: &Path,
    destination: &Path,
    additions: ExportAdditions,
    form: ExportForm,
) -> Result<TransferOutcome> {
    let receipt = read_build_receipt(&latest_receipt_path(store, workspace_root))
        .filter(|receipt| receipt.workspace_root == workspace_root)
        .ok_or_else(|| {
            jdx_err::err!(
                "no completed mbx build is recorded for {}",
                workspace_root.display()
            )
        })?;
    export_receipts(store, vec![receipt], destination, additions, form)
}

/// Export the union of every completed build recorded under one CI group.
pub fn export_group(store: &Path, group: &str, archive: &Path) -> Result<TransferOutcome> {
    export_group_with(store, group, archive, ExportAdditions::default())
}

/// Export a grouped closure together with higher-level CAS attachments.
pub fn export_group_with(
    store: &Path,
    group: &str,
    archive: &Path,
    additions: ExportAdditions,
) -> Result<TransferOutcome> {
    export_group_as(store, group, archive, additions, ExportForm::Tar)
}

/// Export a grouped closure in the requested form.
pub fn export_group_as(
    store: &Path,
    group: &str,
    destination: &Path,
    additions: ExportAdditions,
    form: ExportForm,
) -> Result<TransferOutcome> {
    validate_export_group(group)?;
    let root = store
        .join(BUILD_RECEIPTS_DIR)
        .join("groups")
        .join(group_key(group));
    let receipts = walk_files(&root)?
        .into_iter()
        .filter_map(|entry| read_build_receipt(&entry.path).map(|receipt| (entry.path, receipt)))
        .filter(|(_, receipt)| receipt.group.as_deref() == Some(group))
        .collect::<Vec<_>>();
    if receipts.is_empty() {
        jdx_err::bail!("no completed mbx builds are recorded for export group {group:?}");
    }
    let outcome = export_receipts(
        store,
        receipts
            .iter()
            .map(|(_, receipt)| receipt.clone())
            .collect(),
        destination,
        additions,
        form,
    )?;
    // A receipt is a pending-export root. Retire only the files this export
    // consumed, and only after its complete archive has been published. A
    // concurrent build can add another uniquely named receipt to the group
    // without this cleanup deleting work the archive did not include.
    let mut carried = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    for (path, receipt) in receipts {
        std::fs::remove_file(path)?;
        let ids = carried.entry(receipt.workspace_root).or_default();
        ids.extend(receipt.restored);
    }
    let _ = std::fs::remove_dir(root);
    // The export carried what the restored state stood for, so the record has
    // done its job. Left behind, it would feed a later group in this store.
    // Only the record these receipts carried is retired: a restore that came
    // after them has not been exported yet.
    for (workspace_root, ids) in carried {
        let Ok(mut lock) = lock_receipts(store, &workspace_root) else {
            continue;
        };
        if lock.lock().is_err() {
            continue;
        }
        if read_restored_predictions(store, &workspace_root)
            .is_some_and(|restored| ids.contains(&restored.id))
        {
            let _ = std::fs::remove_file(restored_predictions_path(store, &workspace_root));
        }
    }
    Ok(outcome)
}

fn export_receipts(
    store: &Path,
    mut receipts: Vec<BuildReceipt>,
    archive: &Path,
    additions: ExportAdditions,
    form: ExportForm,
) -> Result<TransferOutcome> {
    receipts.sort_by(|left, right| {
        left.completed_nanos
            .cmp(&right.completed_nanos)
            .then_with(|| {
                // Concurrent commands may complete on the same clock tick. Use
                // their persisted predictions to break ties, not directory order.
                fn key(prediction: &ActionPrediction) -> (&CacheDigest, &CacheDigest, &str, &str) {
                    (
                        &prediction.invocation,
                        &prediction.action,
                        &prediction.adapter,
                        &prediction.payload,
                    )
                }
                left.predictions
                    .iter()
                    .map(key)
                    .cmp(right.predictions.iter().map(key))
            })
    });
    let mut actions = BTreeSet::new();
    let mut tasks = BTreeMap::new();
    for receipt in receipts {
        actions.extend(
            receipt
                .predictions
                .iter()
                .map(|prediction| prediction.action.clone()),
        );
        // Keep predictions from every command in receipt order. Deduplication
        // below makes the most recently completed command win an overlap.
        tasks
            .entry(receipt.identity)
            .or_insert_with(Vec::new)
            .extend(receipt.predictions);
    }
    let tasks = tasks
        .into_iter()
        .map(|(task, predictions)| {
            let mut invocations = BTreeSet::new();
            let mut predictions = predictions
                .into_iter()
                .rev()
                .filter(|prediction| invocations.insert(prediction.invocation.clone()))
                .collect::<Vec<_>>();
            predictions.reverse();
            TaskActionManifest {
                version: 1,
                task,
                predictions,
            }
        })
        .collect::<Vec<_>>();
    if tasks.iter().any(|task| !task.validate()) {
        jdx_err::bail!("combined export predictions exceed task manifest limits");
    }
    validate_export_additions(&additions)?;
    let mut closure = strict_closure(store, &actions)?;
    let cas = LocalCas::new(store);
    for digest in &additions.objects {
        require_object(&cas, &mut closure, digest)?;
    }
    // Hash the leaves before they are packed. An export is what another
    // machine will trust, so publishing a blob this store has since corrupted
    // would move the failure to whoever restores it.
    verify_pending(&mut closure.pending).wrap_err("cache closure is incomplete or corrupt")?;
    let parent = archive
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let manifest = serde_json::to_vec(&ExportManifest {
        version: if additions.attachments.is_empty() && additions.objects.is_empty() {
            LEGACY_EXPORT_VERSION
        } else {
            EXPORT_VERSION
        },
        tasks,
        actions: actions.iter().cloned().collect(),
        attachments: additions.attachments.clone(),
        objects: additions.objects.iter().cloned().collect(),
    })?;
    let members = closure
        .objects
        .iter()
        .chain(closure.results.iter())
        .collect::<Vec<_>>();
    let bytes = match form {
        ExportForm::Tar => write_tar_export(store, archive, parent, &manifest, &members)?,
        ExportForm::Directory => {
            write_directory_export(store, archive, parent, &manifest, &members)?
        }
    };
    Ok(TransferOutcome {
        actions: actions.len() as u64,
        objects: closure.objects.len() as u64,
        bytes,
    })
}

/// Write the export as one tar file, published atomically by rename.
fn write_tar_export(
    store: &Path,
    archive: &Path,
    parent: &Path,
    manifest: &[u8],
    members: &[&PathBuf],
) -> Result<u64> {
    let temporary = tempfile::Builder::new()
        .prefix(".mbx-export-")
        .tempfile_in(parent)?;
    let mut builder = tar::Builder::new(temporary.reopen()?);
    append_bytes(&mut builder, Path::new(EXPORT_MANIFEST), manifest)?;
    for path in members {
        append_file(&mut builder, store, path)?;
    }
    builder.finish()?;
    drop(builder);
    temporary
        .persist(archive)
        .map_err(|error| error.error)
        .wrap_err_with(|| format!("failed to publish {}", archive.display()))?;
    Ok(std::fs::metadata(archive)?.len())
}

/// Refuse to replace a destination that holds anything but a bundle.
///
/// Every name in it has to be one an export writes. Contents are not read, and
/// a part of a bundle, as an interrupted cache restore leaves it, still counts:
/// refusing it would stop a CI job from ever saving a good one over it.
///
/// `found` is where the contents are now, and `destination` is what the caller
/// asked to replace.
fn require_replaceable(found: &Path, destination: &Path) -> Result<()> {
    let context = || format!("failed to replace {}", destination.display());
    let metadata = match std::fs::symlink_metadata(found) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).wrap_err_with(context),
    };
    if !metadata.is_dir() {
        jdx_err::bail!(
            "{} exists and is not a directory; remove it or export somewhere else",
            destination.display()
        );
    }
    let mut pending = vec![found.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).wrap_err_with(context)? {
            let entry = entry.wrap_err_with(context)?;
            let kind = entry.file_type().wrap_err_with(context)?;
            let path = entry.path();
            if kind.is_dir() && is_bundle_directory(path.strip_prefix(found)?) {
                pending.push(path);
            } else if !(kind.is_file() && is_bundle_file(found, &path)) {
                jdx_err::bail!(
                    "{} holds {}, which is not part of a cache bundle; \
                     empty the directory or export somewhere else",
                    destination.display(),
                    path.strip_prefix(found)?.display()
                );
            }
        }
    }
    Ok(())
}

fn is_bundle_file(bundle: &Path, path: &Path) -> bool {
    path == bundle.join(EXPORT_MANIFEST)
        || addressed_digest(bundle, path, false).is_some()
        || addressed_digest(bundle, path, true).is_some()
}

/// Whether an export has a directory at `relative`: `cas` or `action-results`,
/// then `v1`, the digest algorithm, and the first two digits of the hash.
fn is_bundle_directory(relative: &Path) -> bool {
    let known: [fn(&str) -> bool; 4] = [
        |name| matches!(name, "cas" | "action-results"),
        |name| name == "v1",
        |name| matches!(name, "blake3" | "sha256"),
        |name| {
            name.len() == 2
                && name
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        },
    ];
    let names = relative.components().collect::<Vec<_>>();
    names.len() <= known.len()
        && names
            .iter()
            .zip(known)
            .all(|(name, known)| name.as_os_str().to_str().is_some_and(known))
}

/// Write the export as a directory, published atomically by rename.
///
/// Built beside the destination and moved into place, so an interrupted export
/// leaves a `.mbx-export-` directory rather than a bundle that looks complete
/// and is not.
fn write_directory_export(
    store: &Path,
    destination: &Path,
    parent: &Path,
    manifest: &[u8],
    members: &[&PathBuf],
) -> Result<u64> {
    // Without a trailing slash, which would make a link stand for its target.
    let destination = &destination.components().collect::<PathBuf>();
    require_replaceable(destination, destination)?;
    let staging = tempfile::Builder::new()
        .prefix(".mbx-export-")
        .tempdir_in(parent)?;
    std::fs::write(staging.path().join(EXPORT_MANIFEST), manifest)?;
    let mut bytes = manifest.len() as u64;
    for path in members {
        let relative = path.strip_prefix(store)?;
        let target = staging.path().join(relative);
        std::fs::create_dir_all(target.parent().expect("export member has a parent"))?;
        bytes += std::fs::copy(path, &target)?;
    }
    publish_directory(staging.path(), destination, parent)?;
    // Published under another name, so there is nothing left to clean up.
    let _ = staging.keep();
    Ok(bytes)
}

/// Move a finished bundle into place, over an earlier one if there is one.
/// On failure the destination is left as it was.
fn publish_directory(staged: &Path, destination: &Path, parent: &Path) -> Result<()> {
    // `rename` will not replace a populated directory, so an existing bundle
    // has to move out of the way first. Move it aside rather than deleting it:
    // if publication then fails, deleting first would have left no bundle at
    // all, which is worse than the stale one the caller started with.
    let retired = match std::fs::symlink_metadata(destination) {
        Ok(_) => {
            let holder = tempfile::Builder::new()
                .prefix(".mbx-export-retired-")
                .tempdir_in(parent)?;
            let moved = holder.path().join("bundle");
            std::fs::rename(destination, &moved)
                .wrap_err_with(|| format!("failed to replace {}", destination.display()))?;
            Some((holder, moved))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("failed to replace {}", destination.display()));
        }
    };
    // Copying the bundle takes a while, and something may have been written to
    // the destination since it was checked. Look again at what was moved aside,
    // which is what gets deleted.
    let published = match &retired {
        Some((_, moved)) => require_replaceable(moved, destination),
        None => Ok(()),
    }
    .and_then(|()| {
        std::fs::rename(staged, destination)
            .wrap_err_with(|| format!("failed to publish {}", destination.display()))
    });
    if let Err(error) = published {
        if let Some((holder, moved)) = retired
            && std::fs::rename(&moved, destination).is_err()
        {
            // Putting the old bundle back has failed too, and letting the
            // holder drop here would delete the only remaining copy of it.
            // Keep it instead, and say where it went: a stale bundle the
            // caller has to move back by hand still beats no bundle at all.
            let kept = holder.keep();
            log::warn!(
                "could not restore {} after a failed export; its previous contents are at {}",
                destination.display(),
                kept.join("bundle").display()
            );
        }
        return Err(error);
    }
    // The replaced bundle is only discarded once the new one is in place.
    drop(retired);
    Ok(())
}

/// Validate a cache export in isolation, then publish its objects and actions.
pub fn import_archive(store: &Path, archive: &Path) -> Result<TransferOutcome> {
    Ok(import_archive_with_attachments(store, archive)?.transfer)
}

/// Import a cache archive and return its named higher-level CAS roots.
pub fn import_archive_with_attachments(store: &Path, archive: &Path) -> Result<ImportOutcome> {
    // A directory bundle is read where it lies. Unpacking one into staging
    // would write every byte a second time, which is the whole cost the
    // directory form exists to avoid.
    let staged;
    let _staging_lock;
    let root = if archive.is_dir() {
        _staging_lock = None;
        validate_directory_bundle(archive)?;
        archive
    } else {
        // Stage inside the store, not the system temp directory. Publication
        // moves the verified files with `fs::rename`, which only works within
        // one filesystem; a `$TMPDIR` on another device silently downgrades
        // every object to a copy and a second hash, and unpacking a
        // multi-gigabyte export into a container's `/tmp` can run out of room.
        let staging_root = store.join(IMPORT_STAGING_DIR);
        std::fs::create_dir_all(&staging_root)?;
        staged = tempfile::Builder::new()
            .prefix("import-")
            .tempdir_in(&staging_root)?;
        // Held for the rest of the import so a concurrent sweep can tell this
        // tree from one a killed process abandoned. The gap between creating
        // the directory and taking the lock needs no closing: a sweep only
        // considers trees a day old, and this one is new.
        _staging_lock = Some(lock_import_staging(staged.path())?);
        unpack_archive(archive, staged.path())?;
        staged.path()
    };
    // Measure a directory bundle now: publication moves its objects into the
    // store, so by the end there is nothing left to measure.
    let bundle_bytes = archive.is_dir().then(|| tree_bytes(archive));
    let manifest: ExportManifest =
        serde_json::from_slice(&std::fs::read(root.join(EXPORT_MANIFEST))?)?;
    let actions = manifest.actions.iter().cloned().collect::<BTreeSet<_>>();
    let task_identities = manifest
        .tasks
        .iter()
        .map(|task| task.task.as_str())
        .collect::<BTreeSet<_>>();
    if !matches!(manifest.version, LEGACY_EXPORT_VERSION | EXPORT_VERSION)
        || (manifest.version == LEGACY_EXPORT_VERSION
            && (!manifest.attachments.is_empty() || !manifest.objects.is_empty()))
        || manifest.tasks.is_empty()
        || actions.len() != manifest.actions.len()
        || task_identities.len() != manifest.tasks.len()
        || manifest.tasks.iter().any(|task| !task.validate())
        || manifest
            .actions
            .iter()
            .any(|action| action.algorithm != "blake3" || action.validate().is_err())
        || manifest.tasks.iter().any(|task| {
            task.predictions
                .iter()
                .any(|prediction| !actions.contains(&prediction.action))
        })
        || manifest
            .attachments
            .keys()
            .any(|name| !valid_attachment_name(name))
        || manifest.attachments.values().any(|digest| {
            digest.algorithm != "blake3"
                || digest.validate().is_err()
                || !manifest.objects.contains(digest)
        })
        || manifest.objects.iter().collect::<BTreeSet<_>>().len() != manifest.objects.len()
        || manifest
            .objects
            .iter()
            .any(|digest| digest.algorithm != "blake3" || digest.validate().is_err())
    {
        jdx_err::bail!("unsupported or invalid cache export manifest");
    }
    let mut closure =
        strict_closure(root, &actions).wrap_err("cache export is incomplete or corrupt")?;
    let staged_cas = LocalCas::new(root);
    for digest in &manifest.objects {
        require_object(&staged_cas, &mut closure, digest)
            .wrap_err("cache export attachment is incomplete or corrupt")?;
    }
    verify_pending(&mut closure.pending).wrap_err("cache export is incomplete or corrupt")?;

    // Read every action result before anything is published. Publication moves
    // a directory bundle's objects into the store, and a bundle cannot be
    // re-imported once that has happened, so every failure that can be moved
    // ahead of it should be: a malformed result has to fail while the bundle
    // is still whole. Publication can still fail (for example on store I/O or
    // a concurrent invalid action write); it does not roll back moved objects.
    // Intact conflicting results follow the first-writer rule and are kept.
    let results = closure
        .results
        .iter()
        .map(|path| {
            let result: RemoteActionResult = serde_json::from_slice(&std::fs::read(path)?)
                .wrap_err_with(|| format!("action result is invalid: {}", path.display()))?;
            Ok(result)
        })
        .collect::<Result<Vec<_>>>()
        .wrap_err("cache export is incomplete or corrupt")?;

    #[cfg(windows)]
    if let Err(error) = prepare_export_run_lock(store) {
        log::debug!("could not prepare the export lock before importing cache objects: {error}");
    }
    let cas = LocalCas::new(store);
    for path in &closure.objects {
        let relative = path.strip_prefix(root)?;
        let source = root.join(relative);
        let digest = addressed_digest(root, &source, false)
            .ok_or_else(|| jdx_err::err!("invalid cache object path {}", relative.display()))?;
        // `strict_closure` verified every path in `objects` against its
        // content-addressed name. Preserve that proof and move the owned
        // staging file instead of hashing or copying the bytes again.
        cas.adopt_verified_file(&digest, &source)?;
    }
    let action_cache = mbx_cache_core::LocalActionCache::new(store);
    let mut kept_existing = 0;
    for result in &results {
        if action_cache.store_unless_restorable(result, |existing| {
            extend_result_closure(
                &cas,
                &mut Closure::default(),
                &mut BTreeSet::new(),
                existing,
                false,
            )
            .is_ok()
        })? == mbx_cache_core::ActionStoreOutcome::KeptExisting
        {
            kept_existing += 1;
        }
    }
    if kept_existing > 0 {
        log::debug!(
            "cache import kept {kept_existing} intact existing results that differed from the bundle"
        );
    }
    for task in manifest.tasks.iter().cloned() {
        merge_imported_manifest(store, task)?;
    }
    let bytes = match bundle_bytes {
        Some(bytes) => {
            // Publication moved the objects out of the bundle, so what is left
            // is a shell of empty directories. Removing it keeps a restored
            // bundle out of the job's disk budget for the rest of the run.
            std::fs::remove_dir_all(archive)
                .wrap_err_with(|| format!("failed to remove {}", archive.display()))?;
            bytes
        }
        None => std::fs::metadata(archive)?.len(),
    };
    Ok(ImportOutcome {
        transfer: TransferOutcome {
            actions: actions.len() as u64,
            objects: closure.objects.len() as u64,
            bytes,
        },
        attachments: manifest.attachments,
        tasks: manifest.tasks,
    })
}

fn validate_export_additions(additions: &ExportAdditions) -> Result<()> {
    if additions
        .attachments
        .keys()
        .any(|name| !valid_attachment_name(name))
        || additions
            .attachments
            .values()
            .any(|digest| !additions.objects.contains(digest))
        || additions
            .objects
            .iter()
            .any(|digest| digest.algorithm != "blake3" || digest.validate().is_err())
    {
        jdx_err::bail!("invalid cache export attachment");
    }
    Ok(())
}

fn valid_attachment_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Everything one closure walk reached, and the leaves still to be hashed.
#[derive(Default)]
struct Closure {
    objects: BTreeSet<PathBuf>,
    results: BTreeSet<PathBuf>,
    pending: Vec<PendingObject>,
}

/// A leaf object recorded by the walk and awaiting content verification.
struct PendingObject {
    digest: CacheDigest,
    path: PathBuf,
}

fn strict_closure(store: &Path, actions: &BTreeSet<CacheDigest>) -> Result<Closure> {
    let cas = LocalCas::new(store);
    let action_cache = mbx_cache_core::LocalActionCache::new(store);
    let mut closure = Closure::default();
    let mut directories = BTreeSet::new();
    for action in actions {
        let result = action_cache
            .find(action)?
            .ok_or_else(|| jdx_err::err!("action result is missing for {}", action.hash))?;
        closure.results.insert(action_cache.path_for(action)?);
        extend_result_closure(&cas, &mut closure, &mut directories, &result, true)?;
    }
    Ok(closure)
}

/// Walk one result's dependencies. Export/import validation hashes descriptors;
/// checking an existing result for repair only needs presence and length checks.
fn extend_result_closure(
    cas: &LocalCas,
    closure: &mut Closure,
    directories: &mut BTreeSet<CacheDigest>,
    result: &RemoteActionResult,
    verify_descriptors: bool,
) -> Result<()> {
    let parsed_object = |closure: &mut Closure, digest: &CacheDigest| {
        if verify_descriptors {
            require_parsed_object(cas, closure, digest)
        } else {
            require_object(cas, closure, digest)?;
            cas.path_for(digest)
        }
    };
    require_object(cas, closure, &result.action)?;
    if let Some(metadata) = &result.metadata {
        let path = parsed_object(closure, metadata)?;
        let captured: CapturedOutput =
            serde_json::from_slice(&std::fs::read(path)?).wrap_err("action metadata is invalid")?;
        require_object(cas, closure, &captured.stdout)?;
        require_object(cas, closure, &captured.stderr)?;
    }
    if let Some(root) = &result.output_root {
        let mut nodes = vec![root.clone()];
        while let Some(digest) = nodes.pop() {
            if !directories.insert(digest.clone()) {
                continue;
            }
            let path = parsed_object(closure, &digest)?;
            let directory: CacheDirectory = serde_json::from_slice(&std::fs::read(path)?)
                .wrap_err("output directory is invalid")?;
            for file in directory.files {
                require_object(cas, closure, &file.digest)?;
            }
            for child in directory.directories {
                nodes.push(child.digest);
            }
        }
        if let Some(state) = stored_state_object(cas, root) {
            require_object(cas, closure, &state)?;
        }
    }
    Ok(())
}

/// Verify every recorded leaf's contents, spread across the machine.
///
/// Callers must run this before publishing anything the walk reached: it is
/// the step that proves the bytes match their content-addressed names, and
/// both the exporter and the importer depend on that proof. A closure of a
/// few thousand compiler outputs is several gigabytes read once, and the
/// hash, not the read, is what saturates a core.
fn verify_pending(pending: &mut [PendingObject]) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    // Longest first. Handing out a half-gigabyte rlib last would leave one
    // worker hashing it alone after the others have finished, and the lengths
    // cost nothing: the walk already checked each one against its digest.
    pending.sort_by(|left, right| {
        right
            .digest
            .size
            .cmp(&left.digest.size)
            .then_with(|| left.path.cmp(&right.path))
    });
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(pending.len());
    let next = AtomicUsize::new(0);
    // Report the lowest failing path rather than whichever worker happened to
    // lose the race, so a corrupt closure names the same object every run.
    let failure: Mutex<Option<(PathBuf, jdx_err::Report)>> = Mutex::new(None);
    let pending: &[PendingObject] = pending;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = pending.get(index) else {
                        break;
                    };
                    let error = match entry.digest.matches_file(&entry.path) {
                        Ok(true) => continue,
                        Ok(false) => jdx_err::err!(
                            "local CAS blob failed digest verification: {}",
                            entry.path.display()
                        ),
                        Err(error) => {
                            error.wrap_err(format!("failed to verify {}", entry.path.display()))
                        }
                    };
                    let mut failure = failure.lock().unwrap_or_else(|error| error.into_inner());
                    if failure.as_ref().is_none_or(|(path, _)| entry.path < *path) {
                        *failure = Some((entry.path.clone(), error));
                    }
                }
            });
        }
    });
    match failure
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
    {
        Some((_, error)) => Err(error),
        None => Ok(()),
    }
}

fn merge_imported_manifest(destination: &Path, mut imported: TaskActionManifest) -> Result<()> {
    let identity = imported.task.clone();
    let lock_path = task_manifest_lock_path(destination, &identity);
    std::fs::create_dir_all(lock_path.parent().expect("task manifest lock has a parent"))?;
    let mut lock = mbx_cache_core::open_shared_lock(&lock_path)?;
    lock.lock()?;
    if let Ok(Some(existing)) = read_task_manifest(destination, &identity) {
        let existing_predictions: BTreeMap<_, _> = existing
            .predictions
            .iter()
            .cloned()
            .map(|prediction| (prediction.invocation.clone(), prediction))
            .collect();
        // The bundle determines recency, but a checkout's current value wins
        // when both manifests predict the same invocation.
        let updates = imported
            .predictions
            .into_iter()
            .map(|prediction| {
                existing_predictions
                    .get(&prediction.invocation)
                    .cloned()
                    .unwrap_or(prediction)
            })
            .collect();
        imported.predictions =
            merge_task_action_predictions(existing.predictions, updates, &BTreeSet::new())?;
    }
    write_task_manifest(destination, &imported)
}

/// Record a leaf object, deferring its content hash to `verify_pending`.
///
/// Presence and declared length are settled here, while the walk can still say
/// cheaply which object is wrong. The contents are left for the parallel pass
/// because leaves are where the bytes are: compiler outputs, captured streams,
/// and attachments, none of which steer the walk.
fn require_object(cas: &LocalCas, closure: &mut Closure, digest: &CacheDigest) -> Result<()> {
    let expected = cas.path_for(digest)?;
    if !closure.objects.insert(expected.clone()) {
        return Ok(());
    }
    let metadata = match std::fs::metadata(&expected) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            jdx_err::bail!("cache object is missing for {}", digest.hash)
        }
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", expected.display()));
        }
    };
    if metadata.len() != digest.size {
        jdx_err::bail!(
            "local CAS blob failed digest verification: {}",
            expected.display()
        );
    }
    closure.pending.push(PendingObject {
        digest: digest.clone(),
        path: expected,
    });
    Ok(())
}

/// Verify an object the walk is about to deserialize, and return its path.
///
/// Action metadata and directory nodes decide what the walk visits next, so a
/// forged one steers the walk itself and has to be trusted before `serde_json`
/// sees it. They are canonical JSON and small, so hashing them in line costs
/// little next to the leaves they point at.
fn require_parsed_object(
    cas: &LocalCas,
    closure: &mut Closure,
    digest: &CacheDigest,
) -> Result<PathBuf> {
    let path = cas
        .find(digest)?
        .ok_or_else(|| jdx_err::err!("cache object is missing for {}", digest.hash))?;
    closure.objects.insert(path.clone());
    Ok(path)
}

#[derive(Default)]
struct ManifestPrune {
    removed_manifests: u64,
    removed_bytes: u64,
}

/// Drop prediction manifests, and their locks, for identities no live checkout
/// claims.
///
/// A manifest has one file per task identity and nothing else removes it, so
/// without this the directory only grows: a manifest can reach 15 MiB and every
/// lockfile change mints a new identity. Rooting already ignores manifests of
/// unclaimed identities, so removing one changes no eviction decision; the
/// worst it costs is a cold prefetch the next time that identity is built.
///
/// A file younger than [`TASK_MANIFEST_GRACE`] is kept, and so is any manifest
/// or lock another process holds.
///
/// This is housekeeping beside the size budget, so a failure is logged and the
/// sweep carries on to the eviction that follows it.
fn prune_task_manifests(store: &Path, live: &BTreeSet<String>, dry_run: bool) -> ManifestPrune {
    let mut prune = ManifestPrune::default();
    let root = store.join(TASK_MANIFESTS_DIR);
    let mut removed = BTreeSet::new();
    let manifests = read_dir_or_empty(&root).unwrap_or_else(|error| {
        log::warn!("could not list task manifests: {error}");
        Vec::new()
    });
    for entry in manifests {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(identity) = name
            .strip_suffix(".bin")
            .or_else(|| name.strip_suffix(".json"))
        else {
            continue;
        };
        if !is_task_identity(identity) || live.contains(identity) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || !task_manifest_is_idle(&metadata) {
            continue;
        }
        let lock_path = task_manifest_lock_path(store, identity);
        if dry_run {
            // A real run skips a manifest whose lock is held, so the preview
            // does too. A lock that does not exist yet is free, and probing
            // must not create it.
            if lock_path.exists() && claim_task_manifest_lock(&lock_path).is_none() {
                continue;
            }
            prune.removed_manifests += 1;
            prune.removed_bytes += metadata.len();
            continue;
        }
        // Held across the removal so a build merging into this manifest finishes
        // first, and one that starts afterwards writes a fresh file.
        let Some(guard) = claim_task_manifest_lock(&lock_path) else {
            continue;
        };
        // A merge that finished between the check above and the lock replaced
        // the file with a fresh one, so look again before deleting.
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !metadata.is_file() || !task_manifest_is_idle(&metadata) {
            continue;
        }
        match remove(&entry.path()) {
            Ok(Removal::Removed) => {
                // Its compiler record describes this manifest, so it goes too,
                // under the same lock, once no manifest file remains for it.
                if !task_manifest_exists(store, identity) {
                    if let Ok(record) = mbx_cache_core::compiler_record_path(store, identity) {
                        let _ = std::fs::remove_file(record);
                    }
                    removed.insert(identity.to_string());
                }
                prune.removed_manifests += 1;
                prune.removed_bytes += metadata.len();
            }
            Ok(_) => {}
            Err(error) => log::warn!("could not remove task manifest {name}: {error}"),
        }
        drop(guard);
        if removed.contains(identity) {
            let _ = std::fs::remove_file(&lock_path);
        }
    }

    // A lock outlives its manifest, so the directory holds one per identity
    // that ever built, including ones whose manifest this or an earlier sweep
    // removed. Records go first, since they take those locks too.
    if !dry_run {
        prune_compiler_records(store, live);
        let locks = read_dir_or_empty(&root.join("locks")).unwrap_or_else(|error| {
            log::warn!("could not list task manifest locks: {error}");
            Vec::new()
        });
        for entry in locks {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(identity) = name.strip_suffix(".lock") else {
                continue;
            };
            if !is_task_identity(identity)
                || live.contains(identity)
                || task_manifest_exists(store, identity)
            {
                continue;
            }
            let idle = entry
                .metadata()
                .is_ok_and(|metadata| metadata.is_file() && task_manifest_is_idle(&metadata));
            if idle && let Some(guard) = claim_task_manifest_lock(&entry.path()) {
                drop(guard);
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    prune
}

/// Drop the compiler record of every identity no live checkout claims and no
/// manifest remains for.
///
/// A record says which compilers recorded a manifest's predictions, so it is
/// worth nothing once the manifest is gone. A manifest this sweep removes
/// takes its record with it; this finds the rest. A build writes its record under
/// the manifest's lock after committing the manifest, so the record is looked
/// at again under that lock: one a build has just written, or a manifest it
/// has just committed, keeps it. Records are a few hundred bytes and are not
/// counted in what a sweep frees.
fn prune_compiler_records(store: &Path, live: &BTreeSet<String>) {
    let root = mbx_cache_core::compiler_record_dir(store);
    let records = read_dir_or_empty(&root).unwrap_or_else(|error| {
        log::warn!("could not list compiler records: {error}");
        Vec::new()
    });
    for entry in records {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(identity) = name.strip_suffix(".json") else {
            continue;
        };
        if !is_task_identity(identity)
            || live.contains(identity)
            || task_manifest_exists(store, identity)
        {
            continue;
        }
        let idle = |path: &Path| {
            std::fs::metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && task_manifest_is_idle(&metadata))
        };
        if !idle(&entry.path()) {
            continue;
        }
        let lock_path = task_manifest_lock_path(store, identity);
        let Some(guard) = claim_task_manifest_lock(&lock_path) else {
            continue;
        };
        if idle(&entry.path()) && !task_manifest_exists(store, identity) {
            let _ = std::fs::remove_file(entry.path());
        }
        // The lock stays: a build may already be waiting on it, and one that
        // then made a fresh lock would not exclude it. The lock sweep removes
        // it once it is idle.
        drop(guard);
    }
}

fn task_manifest_is_idle(metadata: &std::fs::Metadata) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > TASK_MANIFEST_GRACE)
}

/// The lock on a task manifest, if nothing else holds it.
fn claim_task_manifest_lock(path: &Path) -> Option<fslock::LockFile> {
    let mut lock = mbx_cache_core::open_shared_lock(path).ok()?;
    lock.try_lock().ok()?.then_some(lock)
}

#[cfg(test)]
fn task_manifest_path(store: &Path, identity: &str) -> PathBuf {
    store
        .join(TASK_MANIFESTS_DIR)
        .join(format!("{identity}.bin"))
}

fn task_manifest_lock_path(store: &Path, identity: &str) -> PathBuf {
    store
        .join(TASK_MANIFESTS_DIR)
        .join("locks")
        .join(format!("{identity}.lock"))
}

fn append_file(builder: &mut tar::Builder<std::fs::File>, root: &Path, path: &Path) -> Result<()> {
    let name = path.strip_prefix(root)?;
    builder.append_path_with_name(path, name)?;
    Ok(())
}

fn append_bytes(
    builder: &mut tar::Builder<std::fs::File>,
    name: &Path,
    bytes: &[u8],
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes)?;
    Ok(())
}

/// Unpack a tar export into an empty staging directory.
fn unpack_archive(archive: &Path, staging: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .wrap_err_with(|| format!("failed to open {}", archive.display()))?;
    let mut bundle = tar::Archive::new(file);
    let mut seen = BTreeSet::new();
    for entry in bundle.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_gnu_sparse() {
            jdx_err::bail!("cache export contains a non-file entry");
        }
        let path = entry.path()?.into_owned();
        validate_archive_path(&path)?;
        if !seen.insert(path.clone()) {
            jdx_err::bail!("cache export contains duplicate entry {}", path.display());
        }
        let destination = staging.join(&path);
        std::fs::create_dir_all(destination.parent().expect("entry has a parent"))?;
        // `unpack` understands GNU sparse maps. A plain stream copy expands
        // holes into physical zeroes, which is both slower and much larger for
        // Rust artifacts containing sparse sections.
        entry.unpack(&destination)?;
    }
    Ok(())
}

/// Check a directory bundle against the policy a tar bundle is held to.
///
/// A tar carries its own entry types, so the importer can refuse a symlink or
/// a device node by reading the header. A directory has to be walked for the
/// same answer, and `DirEntry::metadata` does not follow symlinks, so anything
/// that is not a plain file or a directory is rejected here rather than
/// followed out of the bundle.
fn validate_directory_bundle(root: &Path) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)
            .wrap_err_with(|| format!("failed to read {}", directory.display()))?
        {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let path = entry.path();
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() {
                jdx_err::bail!("cache export contains a non-file entry");
            }
            validate_archive_path(path.strip_prefix(root)?)?;
            reject_linked_file(&metadata, &path)?;
        }
    }
    Ok(())
}

/// Refuse a bundle file that shares its inode with a name outside the bundle.
///
/// Import adopts objects by moving them into the CAS. A second hard link would
/// survive that move and keep write access to a blob the store then treats as
/// verified and immutable, which is a way to change a verified object after it
/// has been checked.
#[cfg(unix)]
fn reject_linked_file(metadata: &std::fs::Metadata, path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    if metadata.nlink() > 1 {
        jdx_err::bail!("cache export contains a hard link at {}", path.display());
    }
    Ok(())
}

/// Windows reports a link count only through `MetadataExt::number_of_links`,
/// which is unstable, so this check cannot be made there without reaching for
/// the platform API directly. The gap is narrow -- it needs an attacker who
/// can already write into the job's filesystem before the import runs -- but
/// it is a gap, and a Windows directory bundle does not get this protection.
#[cfg(not(unix))]
fn reject_linked_file(_metadata: &std::fs::Metadata, _path: &Path) -> Result<()> {
    Ok(())
}

fn validate_archive_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        jdx_err::bail!("cache export contains unsafe path {}", path.display());
    }
    // Compare components rather than a spelling. A tar entry always writes its
    // path with forward slashes, but a directory bundle is walked with the
    // platform's separator, so on Windows a prefix match against "cas/v1/"
    // would reject every file in the bundle.
    let parts = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let expected = match parts.as_slice() {
        [name] => name == EXPORT_MANIFEST,
        [root, version, _rest @ ..] => {
            parts.len() > 2 && (root == "cas" || root == "action-results") && version == "v1"
        }
        [] => false,
    };
    if !expected {
        jdx_err::bail!("cache export contains unexpected path {}", path.display());
    }
    Ok(())
}

/// One checkout's claim on the actions a build identity recorded.
///
/// The target directory is not read back by anything yet; it is recorded
/// because it is the other half of what the shim mapped, and a record that
/// names only half of it would have to be rewritten to answer where the
/// artifacts went.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutRecord {
    version: u8,
    workspace_root: PathBuf,
    target_dir: PathBuf,
    updated_secs: u64,
    /// The checkout's volume, when it is not the one this record is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
}

/// Summarize what the store currently holds.
pub fn stats(store: &Path) -> Result<StoreStats> {
    let objects = walk_files(&store.join(CAS_DIR))?;
    let results = walk_files(&store.join(ACTION_RESULTS_DIR))?;
    let checkouts = scan_checkouts(store)?;
    Ok(StoreStats {
        objects: objects.len() as u64,
        object_bytes: objects.iter().map(|entry| entry.size).sum(),
        action_results: results.len() as u64,
        action_result_bytes: results.iter().map(|entry| entry.size).sum(),
        live_checkouts: checkouts.live_records,
        stale_checkouts: checkouts.stale_records.len() as u64,
    })
}

/// Size the target tree a checkout record names, if it names one.
///
/// A build with no target directory of its own -- one driven by make or CMake,
/// which writes wherever it was told -- records the checkout in that field
/// rather than inventing a directory. Walking it would report the whole source
/// tree, `.git` included, as though it were build output.
fn checkout_target_bytes(sizes: &mut BTreeMap<PathBuf, u64>, record: &CheckoutRecord) -> u64 {
    if record.target_dir == record.workspace_root {
        return 0;
    }
    cached_tree_bytes(sizes, &record.target_dir)
}

/// Attribute cache and target bytes to each recorded workspace.
///
/// Shared objects are counted for every workspace that can reach them. That
/// makes each row answer "how much keeps this workspace warm" without
/// pretending shared storage can be divided exactly between projects.
pub fn projects(store: &Path) -> Result<Vec<ProjectUsage>> {
    project_usage(store, true)
}

/// The reusable cache bytes of each live workspace, as [`projects`] counts
/// them.
///
/// Sizing target directories is most of what [`projects`] costs on a machine
/// with many checkouts, and an estimate of cache sharing never looks at them.
pub fn live_project_cache_bytes(store: &Path) -> Result<Vec<u64>> {
    Ok(project_usage(store, false)?
        .into_iter()
        .filter(|project| project.live)
        .map(|project| project.action_bytes)
        .collect())
}

fn project_usage(store: &Path, size_targets: bool) -> Result<Vec<ProjectUsage>> {
    let mut projects: BTreeMap<PathBuf, (BTreeSet<String>, bool, u64)> = BTreeMap::new();
    let mut target_sizes = BTreeMap::new();
    let root = store.join(CHECKOUTS_DIR);
    for identity_entry in read_dir_or_empty(&root)? {
        let identity = identity_entry.file_name().to_string_lossy().into_owned();
        if !is_task_identity(&identity) || !identity_entry.file_type()?.is_dir() {
            continue;
        }
        for entry in walk_files(&identity_entry.path())? {
            let Some(record) = read_checkout_record(&entry.path) else {
                continue;
            };
            let project = projects.entry(record.workspace_root.clone()).or_default();
            if claim_is_live(store, &record) {
                project.0.insert(identity.clone());
                project.1 = true;
            }
            if size_targets {
                project.2 = project
                    .2
                    .max(checkout_target_bytes(&mut target_sizes, &record));
            }
        }
    }
    let live = projects
        .values()
        .flat_map(|(identities, _, _)| identities.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut reachability = Reachability::new(store);
    resolve_identities(&reachability, &live);
    let mut usages = Vec::new();
    for (workspace_root, (identities, live, target_bytes)) in projects {
        let action_bytes = reachability.bytes(&identities);
        usages.push(ProjectUsage {
            workspace_root,
            identities: identities.len() as u64,
            action_bytes,
            target_bytes,
            live,
        });
    }
    usages.sort_by(|left, right| {
        right
            .action_bytes
            .saturating_add(right.target_bytes)
            .cmp(&left.action_bytes.saturating_add(left.target_bytes))
            .then_with(|| left.workspace_root.cmp(&right.workspace_root))
    });
    Ok(usages)
}

/// Resolve every identity's recorded actions into `reachability`.
///
/// Manifests are the one large input: a busy checkout's runs to tens of
/// megabytes of JSON, and parsing hundreds of them one after another is most
/// of what sizing every workspace costs. Resolving what they reach is mostly
/// cold file reads. Both are spread over a few threads, each taking whole
/// identities from a shared counter.
fn resolve_identities(reachability: &Reachability, identities: &BTreeSet<String>) {
    const MAX_WORKERS: usize = 8;
    let identities = identities.iter().collect::<Vec<_>>();
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(MAX_WORKERS)
        .min(identities.len());
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(identity) = identities.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // One manifest this build cannot read is not worth
                    // abandoning the report over. It reaches nothing, which
                    // can only understate sharing.
                    let actions = task_manifest_actions(&reachability.store, identity)
                        .unwrap_or_else(|error| {
                            log::debug!("could not read the manifest for {identity}: {error}");
                            Vec::new()
                        });
                    reachability.record(identity, &actions);
                }
            });
        }
    });
}

/// The store paths each identity can reach, resolved once for every workspace.
///
/// Workspaces share identities, identities share most of their actions, and
/// actions share output trees. Answering each workspace from scratch reread
/// the same manifests, results, and trees, and stat-ed the same objects, once
/// per workspace, which on a machine with a couple of hundred checkouts was
/// most of the half minute `mbx stats` took. Here every file is read and
/// stat-ed at most once, and a workspace's total is a union of indices already
/// in memory.
///
/// What is reachable is everything the manifests predict, with the
/// action-result records themselves, including the replaced dependency versions
/// that [`rooted_objects`] no longer protects. Every read is as tolerant as it
/// is there.
struct Reachability {
    store: PathBuf,
    cas: LocalCas,
    action_cache: mbx_cache_core::LocalActionCache,
    /// Every indexed path and its size, zero if it no longer exists.
    paths: Mutex<PathIndex>,
    identities: Mutex<HashMap<String, ActionPaths>>,
    actions: Mutex<HashMap<CacheDigest, Arc<[usize]>>>,
    /// Each tree blob's child directories and the paths it names directly.
    directories: Mutex<HashMap<CacheDigest, Option<DirectoryPaths>>>,
    /// The workspace number that last counted each path.
    counted: Vec<usize>,
    workspaces: usize,
}

#[derive(Default)]
struct PathIndex {
    indices: HashMap<PathBuf, usize>,
    sizes: Vec<u64>,
}

/// The paths each of an identity's actions reaches.
type ActionPaths = Arc<[Arc<[usize]>]>;

type DirectoryPaths = (Arc<[CacheDigest]>, Arc<[usize]>);

/// The caches are only guards around maps; a panicked holder leaves them
/// consistent, so poisoning is not worth failing a report over.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Reachability {
    fn new(store: &Path) -> Self {
        Self {
            store: store.to_path_buf(),
            cas: LocalCas::new(store),
            action_cache: mbx_cache_core::LocalActionCache::new(store),
            paths: Mutex::default(),
            identities: Mutex::default(),
            actions: Mutex::default(),
            directories: Mutex::default(),
            counted: Vec::new(),
            workspaces: 0,
        }
    }

    /// Bytes reachable from any of `identities`, each path counted once.
    ///
    /// An identity that was never recorded reaches nothing.
    fn bytes(&mut self, identities: &BTreeSet<String>) -> u64 {
        let reachable = {
            let recorded = locked(&self.identities);
            identities
                .iter()
                .filter_map(|identity| recorded.get(identity).cloned())
                .collect::<Vec<_>>()
        };
        let sizes = std::mem::take(&mut locked(&self.paths).sizes);
        self.workspaces += 1;
        self.counted.resize(sizes.len(), 0);
        let mut bytes = 0_u64;
        for index in reachable
            .iter()
            .flat_map(|actions| actions.iter())
            .flat_map(|paths| paths.iter())
        {
            if self.counted[*index] != self.workspaces {
                self.counted[*index] = self.workspaces;
                bytes = bytes.saturating_add(sizes[*index]);
            }
        }
        locked(&self.paths).sizes = sizes;
        bytes
    }

    /// Resolve what one identity's recorded actions reach.
    ///
    /// Safe to call from several threads. Two threads may resolve the same
    /// action at once; they read the same files and reach the same answer.
    fn record(&self, identity: &str, actions: &[CacheDigest]) {
        let actions = actions
            .iter()
            .map(|action| self.action(action))
            .collect::<Arc<[_]>>();
        locked(&self.identities).insert(identity.to_string(), actions);
    }

    fn action(&self, action: &CacheDigest) -> Arc<[usize]> {
        if let Some(paths) = locked(&self.actions).get(action) {
            return paths.clone();
        }
        let mut paths = Vec::new();
        if let Ok(path) = self.action_cache.path_for(action) {
            paths.push(self.index(path));
        }
        if let Some(result) = read_action_result(&self.store, action) {
            self.push_digest(&mut paths, &result.action);
            if let Some(metadata) = &result.metadata {
                self.push_digest(&mut paths, metadata);
                if let Some(captured) = read_captured_output(&self.cas, metadata) {
                    self.push_digest(&mut paths, &captured.stdout);
                    self.push_digest(&mut paths, &captured.stderr);
                }
            }
            if let Some(output_root) = &result.output_root {
                self.push_digest(&mut paths, output_root);
                let mut pending = vec![output_root.clone()];
                let mut visited = HashSet::new();
                while let Some(digest) = pending.pop() {
                    if !visited.insert(digest.clone()) {
                        continue;
                    }
                    let Some((children, named)) = self.directory(&digest) else {
                        continue;
                    };
                    paths.extend(named.iter().copied());
                    pending.extend(children.iter().cloned());
                }
                if let Some(state) = stored_state_object(&self.cas, output_root) {
                    self.push_digest(&mut paths, &state);
                }
            }
        }
        paths.sort_unstable();
        paths.dedup();
        let paths = Arc::<[usize]>::from(paths);
        locked(&self.actions).insert(action.clone(), paths.clone());
        paths
    }

    /// The child directories of a tree blob and the paths it names directly.
    fn directory(&self, digest: &CacheDigest) -> Option<DirectoryPaths> {
        if let Some(entry) = locked(&self.directories).get(digest) {
            return entry.clone();
        }
        let entry = read_directory(&self.cas, digest).map(|directory| {
            let mut paths = Vec::new();
            for file in &directory.files {
                self.push_digest(&mut paths, &file.digest);
            }
            for child in &directory.directories {
                self.push_digest(&mut paths, &child.digest);
            }
            let children = directory
                .directories
                .into_iter()
                .map(|child| child.digest)
                .collect::<Arc<[_]>>();
            (children, Arc::<[usize]>::from(paths))
        });
        locked(&self.directories).insert(digest.clone(), entry.clone());
        entry
    }

    fn push_digest(&self, paths: &mut Vec<usize>, digest: &CacheDigest) {
        if let Ok(path) = self.cas.path_for(digest) {
            paths.push(self.index(path));
        }
    }

    fn index(&self, path: PathBuf) -> usize {
        if let Some(index) = locked(&self.paths).indices.get(&path) {
            return *index;
        }
        // The stat runs outside the lock. A second thread may stat the same
        // path; whichever registers first wins and both get one index.
        let size = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
        let mut paths = locked(&self.paths);
        if let Some(index) = paths.indices.get(&path) {
            return *index;
        }
        let index = paths.sizes.len();
        paths.sizes.push(size);
        paths.indices.insert(path, index);
        index
    }
}

/// Return the largest blobs and action-result records in descending order.
pub fn largest(store: &Path, limit: usize) -> Result<Vec<LargestEntry>> {
    let mut entries = Vec::new();
    for (kind, root, action_result) in [
        ("object", store.join(CAS_DIR), false),
        ("action result", store.join(ACTION_RESULTS_DIR), true),
    ] {
        entries.extend(
            walk_files(&root)?
                .into_iter()
                .filter(|entry| addressed_digest(store, &entry.path, action_result).is_some())
                .map(|entry| LargestEntry {
                    kind,
                    path: entry.path,
                    bytes: entry.size,
                }),
        );
    }
    entries.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.path.cmp(&right.path))
    });
    entries.truncate(limit);
    Ok(entries)
}

/// Verify every addressable CAS object and action-result record.
pub fn verify(store: &Path) -> Result<VerifyOutcome> {
    let cas = LocalCas::new(store);
    let action_cache = mbx_cache_core::LocalActionCache::new(store);
    // Verification reports the store as it is on disk and removes nothing, so
    // no object is pending removal the way one is mid-sweep.
    let virtually_removed = HashSet::new();
    let mut outcome = VerifyOutcome::default();
    let mut trees = HashMap::new();
    for entry in walk_files(&store.join(CAS_DIR))? {
        let Some(digest) = addressed_digest(store, &entry.path, false) else {
            continue;
        };
        outcome.checked_objects += 1;
        if !matches!(cas.find(&digest), Ok(Some(_))) {
            outcome.problems.push(entry.path);
        }
    }
    for entry in walk_files(&store.join(ACTION_RESULTS_DIR))? {
        let Some(digest) = addressed_digest(store, &entry.path, true) else {
            continue;
        };
        outcome.checked_action_results += 1;
        if !matches!(action_cache.find(&digest), Ok(Some(_)))
            || action_result_is_dangling(&cas, &entry.path, &virtually_removed, true, &mut trees)?
        {
            outcome.problems.push(entry.path);
        }
    }
    outcome.problems.sort();
    Ok(outcome)
}

/// Remove checkout claims belonging to exactly one workspace.
pub fn remove_project(store: &Path, workspace_root: &Path) -> Result<RemoveProjectOutcome> {
    let mut outcome = RemoveProjectOutcome::default();
    for entry in walk_files(&store.join(CHECKOUTS_DIR))? {
        if read_checkout_record(&entry.path)
            .is_some_and(|record| record.workspace_root == workspace_root)
        {
            std::fs::remove_file(&entry.path)?;
            outcome.removed_checkout_records += 1;
            if let Some(parent) = entry.path.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    match std::fs::remove_file(latest_receipt_path(store, workspace_root)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(outcome)
}

/// Record that `workspace_root` built `identity`.
///
/// Identities are shared by every checkout of one dependency graph, so this is
/// what later tells the collector whether anything still needs what a build
/// cached: one file per checkout under the identity it built. Writing a whole
/// file per checkout rather than merging a list into one keeps concurrent
/// builds out of each other's way -- there is nothing to merge, so there is no
/// lock and no lost update.
///
/// A build with no target directory of its own passes `workspace_root` for
/// `target_dir`, which reads as "none" rather than as a tree to measure.
pub fn record_checkout(
    store: &Path,
    identity: &str,
    workspace_root: &Path,
    target_dir: &Path,
) -> Result<()> {
    let record = CheckoutRecord {
        version: CHECKOUT_RECORD_VERSION,
        workspace_root: workspace_root.to_path_buf(),
        target_dir: target_dir.to_path_buf(),
        updated_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default(),
        volume: checkout_volume(store, workspace_root),
    };
    let mut contents = serde_json::to_vec(&record)?;
    contents.push(b'\n');
    // Refreshed by every build and read back only as a last-used stamp, so a
    // power cut costs one build's worth of recency, not a wait on the disk.
    write_advisory(
        &checkout_record_path(store, identity, workspace_root),
        &contents,
    )
}

fn checkout_record_path(store: &Path, identity: &str, workspace_root: &Path) -> PathBuf {
    // The path is hashed rather than escaped: it is only ever compared against
    // the same hash of the same path, and every filesystem in play disagrees
    // about which characters a name may hold.
    let key = CacheDigest::blake3(workspace_root.to_string_lossy().as_bytes()).hash;
    store
        .join(CHECKOUTS_DIR)
        .join(identity)
        .join(format!("{key}.json"))
}

/// Evict objects until the store fits within `max_bytes`.
///
/// Objects no live checkout can reach are evicted first, so deleting a worktree
/// releases what only that worktree needed. Compilations of a registry package
/// version that no live checkout's `Cargo.lock` names count as unreachable too,
/// though a manifest still predicts them. Objects the latest build of a live
/// checkout used, as its build receipt names them, are evicted last of all.
/// Within each class eviction is least-recently-used by access time, falling
/// back to modification time. A build that restores a result sets the access
/// time of the result and every object it names itself, at most once a day,
/// rather than trusting reads to: APFS, `noatime` and large Windows volumes do
/// not refresh it on a read. So the order is right to the day, and an object
/// nothing has restored since it was written ranks by its write. Evicting a
/// live object costs a recompile, never correctness.
pub fn gc(store: &Path, max_bytes: u64) -> Result<GcOutcome> {
    gc_with_mode(
        store,
        max_bytes,
        false,
        HashSet::new(),
        SessionRetention::default(),
    )
}

/// Describe the collection `gc` would perform without changing the store.
pub fn gc_dry_run(store: &Path, max_bytes: u64) -> Result<GcOutcome> {
    gc_with_mode(
        store,
        max_bytes,
        true,
        HashSet::new(),
        SessionRetention::default(),
    )
}

/// Collect with explicit session event retention limits.
pub fn gc_with_sessions(
    store: &Path,
    max_bytes: u64,
    sessions: SessionRetention,
) -> Result<GcOutcome> {
    gc_with_mode(store, max_bytes, false, HashSet::new(), sessions)
}

/// Report collection with explicit session event retention limits.
pub fn gc_dry_run_with_sessions(
    store: &Path,
    max_bytes: u64,
    sessions: SessionRetention,
) -> Result<GcOutcome> {
    gc_with_mode(store, max_bytes, true, HashSet::new(), sessions)
}

/// How long a result recorded for an export group stays through
/// [`gc_for_free_space`] while that group has not exported it.
///
/// A receipt is retired only by the export that consumes it, so a job
/// cancelled before its export leaves receipts nothing will ever retire. The
/// limit is what stops those from holding a persistent machine's disk for
/// good. Six hours is the longest a GitHub-hosted job runs, so a job there
/// always reaches its export inside it.
pub const PENDING_EXPORT_GRACE: Duration = Duration::from_secs(6 * 60 * 60);

/// Locked shared by every build recording for an export group, and
/// exclusively by a free-space sweep while it evicts.
const EXPORT_RUNS_LOCK: &str = "build-receipts/v1/locks/export-runs.lock";

/// Held by a build that records for an export group, from before its first
/// compilation until its receipt is written.
///
/// A build's receipt names its actions only once the command has finished.
/// Until then nothing records which results it has produced or restored, so
/// [`gc_for_free_space`] leaves every object alone while a lease is held.
/// The lock is released when the value is dropped, including when the process
/// exits for any reason, so a build that is killed holds nothing afterwards.
#[derive(Debug)]
pub struct ExportRunLease {
    file: std::fs::File,
    #[cfg(unix)]
    directory: Option<std::fs::File>,
}

impl ExportRunLease {
    fn single(file: std::fs::File) -> Self {
        Self {
            file,
            #[cfg(unix)]
            directory: None,
        }
    }
}

impl Drop for ExportRunLease {
    fn drop(&mut self) {
        // A child forked before this inherits the descriptor until it execs,
        // and a lock on an inherited one would outlive closing this file.
        let _ = self.file.unlock();
        #[cfg(unix)]
        if let Some(directory) = &self.directory {
            let _ = directory.unlock();
        }
    }
}

/// Prepare the regular export lock before a Windows store accumulates bytes.
/// Opening an existing lock for collection then needs no disk allocation.
/// This does not acquire a lease or mark a build as a grouped export.
#[cfg(windows)]
pub fn prepare_export_run_lock(store: &Path) -> std::io::Result<()> {
    open_export_runs_file(&store.join(EXPORT_RUNS_LOCK), true).map(drop)
}

/// Take the lease a build holds while it records for an export group.
///
/// Waits for a free-space sweep that is evicting to finish: a result this
/// build restored a moment after the sweep listed it would otherwise go, and
/// the build's receipt would name a result the store no longer has.
pub fn lease_export_run(store: &Path) -> Result<ExportRunLease> {
    lease_export_run_with(
        store,
        |path| open_export_runs_file(path, true),
        #[cfg(unix)]
        lock_shared_export_directory,
    )
}

fn lease_export_run_with(
    store: &Path,
    open_file: impl FnOnce(&Path) -> std::io::Result<std::fs::File>,
    #[cfg(unix)] open_directory: impl FnOnce(&Path) -> std::io::Result<Option<std::fs::File>>,
) -> Result<ExportRunLease> {
    // Take the directory lease first, before restoring any result or opening
    // the regular lease file. A sweep uses the regular lease on filesystems
    // that cannot lock directories exclusively.
    #[cfg(unix)]
    let directory = open_directory(store).wrap_err_with(|| {
        format!(
            "could not lock the export group directory {}",
            store.display()
        )
    })?;
    let path = store.join(EXPORT_RUNS_LOCK);
    let file = match open_file(&path) {
        Ok(file) => file,
        Err(error) => {
            #[cfg(unix)]
            if matches!(
                error.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            ) && let Some(directory) = directory
                && directory_lease_blocks_sweep(store)
            {
                return Ok(ExportRunLease::single(directory));
            }
            return Err(error).wrap_err_with(|| format!("could not open {}", path.display()));
        }
    };
    file.lock_shared()
        .wrap_err("could not lock the export group lease")?;
    Ok(ExportRunLease {
        file,
        #[cfg(unix)]
        directory,
    })
}

#[cfg(unix)]
fn lock_shared_export_directory(store: &Path) -> std::io::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(store)?;
    let directory = std::fs::File::open(store)?;
    match directory.lock_shared() {
        Ok(()) => Ok(Some(directory)),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn directory_lease_blocks_sweep(store: &Path) -> bool {
    // A shared directory lock alone is insufficient on filesystems where
    // exclusive locks on read-only descriptors are not supported (e.g. NFS).
    // A fresh descriptor must see contention with our existing shared lock.
    std::fs::File::open(store)
        .is_ok_and(|probe| matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

fn open_export_runs_file(path: &Path, create: bool) -> std::io::Result<std::fs::File> {
    if create {
        std::fs::create_dir_all(path.parent().expect("the lease has a parent"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    // Prefer a writable descriptor for NFS's exclusive lock. An existing
    // lock can still be shared by users who cannot write it on local Unix
    // filesystems where read-only descriptors also support exclusive locks.
    // On Windows this file is locked via byte ranges. Never truncate it.
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        reopen_export_runs_read_only(path, || options.open(path))
    }
    #[cfg(not(unix))]
    {
        options.open(path)
    }
}

#[cfg(unix)]
fn reopen_export_runs_read_only(
    path: &Path,
    open_writable: impl FnOnce() -> std::io::Result<std::fs::File>,
) -> std::io::Result<std::fs::File> {
    match open_writable() {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::File::open(path)
        }
        result => result,
    }
}

/// What [`gc_for_free_space`] removed and what it left for a pending export.
#[derive(Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FreeSpaceOutcome {
    pub collected: GcOutcome,
    /// Objects left in place for an export that has not happened yet. Zero
    /// when the store was within `max_bytes` to begin with, since nothing was
    /// weighed.
    pub kept_export_objects: u64,
    pub kept_export_bytes: u64,
    /// Whether they were kept because a build recording for an export group
    /// was running, which keeps every object, rather than because a group
    /// recorded them within [`PENDING_EXPORT_GRACE`].
    pub export_run_active: bool,
    /// Whether the sweep kept objects because it could not probe the lease,
    /// rather than because another process was known to hold it.
    pub export_lock_probe_failed: bool,
    /// Whether the sweep kept every object because a result an export group
    /// recorded within [`PENDING_EXPORT_GRACE`] exists but could not be read,
    /// so the objects it needs could not be told from the rest.
    pub export_result_unreadable: bool,
}

/// Collect to free disk space, not to meet the store's own budget.
///
/// Evicts like [`gc_with_sessions`], except that what a CI job is about to
/// export stays even when `max_bytes` cannot be met without it: every object
/// while a build holds an [`ExportRunLease`], and afterwards the results an
/// export group recorded within [`PENDING_EXPORT_GRACE`]. A budget sweep only
/// ranks those last: there the limit is one the user set for the store. Here
/// the caller is taking space back from a disk, and evicting what a job is
/// about to save costs that job its whole build and fails its export, where
/// any other eviction costs a later build one recompilation.
pub fn gc_for_free_space(
    store: &Path,
    max_bytes: u64,
    sessions: SessionRetention,
) -> Result<FreeSpaceOutcome> {
    collect(
        store,
        max_bytes,
        false,
        HashSet::new(),
        sessions,
        PendingExports::KeepRecent {
            now: SystemTime::now(),
        },
    )
}

/// How a collection treats results an export group has not exported yet.
#[derive(Clone, Copy)]
enum PendingExports {
    /// Evict them after everything else.
    EvictLast,
    /// Leave alone those recorded within [`PENDING_EXPORT_GRACE`] of `now`,
    /// and everything while a build holds an [`ExportRunLease`]; evict older
    /// ones after everything else.
    KeepRecent { now: SystemTime },
}

#[cfg(test)]
type DanglingReadHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static ACTION_RECORD_CLAIMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Runs after collection finds a record dangling and before it claims it.
    static AFTER_DANGLING_READ: std::cell::RefCell<Option<DanglingReadHook>> =
        const { std::cell::RefCell::new(None) };
    /// Replaces [`checkout_reads::LIMIT`] for the thread's collections.
    static CHECKOUT_READ_LIMIT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// `already_removed` names paths an earlier dry-run pass planned to delete;
/// they are treated as gone, so the two plans describe one collection.
fn gc_with_mode(
    store: &Path,
    max_bytes: u64,
    dry_run: bool,
    already_removed: HashSet<PathBuf>,
    sessions: SessionRetention,
) -> Result<GcOutcome> {
    collect(
        store,
        max_bytes,
        dry_run,
        already_removed,
        sessions,
        PendingExports::EvictLast,
    )
    .map(|outcome| outcome.collected)
}

/// Drop the latest-build receipt of each workspace that is definitely gone.
/// Nothing can build there again, so it can never be exported; left alone it
/// gathers one file per disposable worktree path.
///
/// A build that changes nothing leaves its receipt standing but refreshes the
/// file's modification time (see [`record_build_receipt`]), so that time says
/// when the checkout last built. A receipt must be older than
/// [`PENDING_EXPORT_GRACE`] by both it and the receipt's own date, and is read
/// again and the workspace judged again just before it is removed. A path that
/// comes back and builds in the instant between is not protected, and loses
/// only a receipt the next build there writes again. Only regular files named
/// for a workspace are read, and records of another version are not touched.
/// Restored-target records stay as they are: they serve a checkout that may
/// return.
fn prune_workspace_receipts(store: &Path) {
    let Ok(listing) = std::fs::read_dir(store.join(BUILD_RECEIPTS_DIR).join("checkouts")) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let is_live = |receipt: &BuildReceipt| {
        recorded_checkout_is_live(store, &receipt.workspace_root, receipt.volume.as_deref())
    };
    for entry in listing.flatten() {
        let path = entry.path();
        let named_for_a_workspace = path.extension().is_some_and(|kind| kind == "json")
            && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| {
                    stem.len() == workspace_key(Path::new("")).len()
                        && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
        // Not a pipe or a link, which reading would follow or wait on.
        if !named_for_a_workspace || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Some(receipt) = read_build_receipt(&path) else {
            continue;
        };
        let receipt_age = now.saturating_sub(Duration::from_nanos(receipt.completed_nanos));
        // A receipt whose file date cannot be read is left alone.
        let Some(file_age) = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|modified| now.saturating_sub(modified))
        else {
            continue;
        };
        if receipt_age.min(file_age) <= PENDING_EXPORT_GRACE || is_live(&receipt) {
            continue;
        }
        if std::fs::read(&path).is_ok_and(|again| again == bytes) && !is_live(&receipt) {
            let _ = remove(&path);
        }
    }
}

fn collect(
    store: &Path,
    max_bytes: u64,
    dry_run: bool,
    already_removed: HashSet<PathBuf>,
    sessions: SessionRetention,
    pending: PendingExports,
) -> Result<FreeSpaceOutcome> {
    // Taken before the store is listed and held until eviction is over, so a
    // grouped build either is seen here or starts once nothing listed below
    // can still be removed under it.
    let runs = match pending {
        PendingExports::EvictLast => ExportRuns::Ignored,
        PendingExports::KeepRecent { .. } => ExportRuns::probe(store),
    };
    let mut objects = walk_files(&store.join(CAS_DIR))?;
    let mut results = walk_files(&store.join(ACTION_RESULTS_DIR))?;
    objects.retain(|entry| !already_removed.contains(&entry.path));
    results.retain(|entry| !already_removed.contains(&entry.path));
    let mut live_bytes = objects
        .iter()
        .chain(results.iter())
        .map(|entry| entry.size)
        .sum::<u64>();

    let mut outcome = GcOutcome::default();
    let mut kept_export_objects = 0;
    let mut kept_export_bytes = 0;
    let export_run_active = matches!(runs, ExportRuns::Active);
    let export_lock_probe_failed = matches!(runs, ExportRuns::ProbeFailed);
    let mut export_result_unreadable = false;

    // Prune before deciding what is rooted, so a checkout deleted since the
    // last sweep stops protecting its artifacts during this one.
    let checkouts = scan_checkouts(store)?;
    // Before the stale records go, which date the last build of each checkout.
    if !dry_run {
        prune_workspace_receipts(store);
    }
    for path in &checkouts.stale_records {
        if dry_run || matches!(remove(path)?, Removal::Removed) {
            outcome.removed_checkout_records += 1;
        }
        // The identity directory is left behind empty otherwise. It may hold
        // other checkouts, in which case this fails and that is the answer.
        if !dry_run && let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }

    let manifests = prune_task_manifests(store, &checkouts.live_identities, dry_run);
    outcome.removed_task_manifests += manifests.removed_manifests;
    outcome.removed_bytes += manifests.removed_bytes;

    let mut virtually_removed = already_removed;
    if live_bytes > max_bytes && (export_run_active || export_lock_probe_failed) {
        // No receipt names what a running build has produced or restored so
        // far. If one runs or we cannot rule one out, keep all objects.
        kept_export_objects = objects.len() as u64;
        kept_export_bytes = objects.iter().map(|entry| entry.size).sum();
    } else if live_bytes > max_bytes {
        // Reachability costs a read per action result and per output tree, so
        // it is computed only when something is actually about to be evicted.
        // Under budget a sweep stays a directory walk and nothing more.
        let locked = LockedPackages::read(&checkouts.live_claims);
        let latest_actions = latest_build_actions(store, &checkouts.live_claims, &locked);
        let latest = rooted_action_objects(store, latest_actions.iter().cloned());
        let mut rooted =
            rooted_objects(store, &checkouts.live_identities, &locked, &latest_actions)?;
        rooted.extend(latest.iter().cloned());
        // A grouped CI export deliberately retains the exact actions from
        // every command in the job. Later commands can replace the current
        // task-manifest prediction for the same invocation, but the earlier
        // receipt still has to remain exportable until the post-job step runs.
        // Receipt bookkeeping is not part of the cache budget, so consult it
        // only when a sweep is already necessary and root its object closure.
        let (recent, mut older) = match pending {
            PendingExports::EvictLast => (BTreeSet::new(), grouped_receipt_actions(store)?),
            PendingExports::KeepRecent { now } => grouped_receipt_actions_by_age(store, now)?,
        };
        older.retain(|action| !recent.contains(action));
        rooted.extend(rooted_action_objects(store, older));
        // Rooting only ranks an object last, and a sweep that has to free
        // more than everything else holds would still take it. The closures
        // a group recorded recently are not candidates at all.
        if !recent.is_empty() {
            let mut unreadable = None;
            let held = root_action_objects(store, recent, |action, error| {
                unreadable.get_or_insert((action.hash.clone(), error));
            });
            if let Some((action, error)) = unreadable {
                // The record is there but this read failed: on Windows a
                // build repairing or republishing it holds a mandatory lock.
                // Its closure is unknown, so skipping it would leave objects
                // the export needs among the candidates. Nothing goes in this
                // pass; the next one reads the record again.
                log::warn!(
                    "could not read the result of action {action}, which an export group recorded: {error}; keeping every shared cache object in this sweep"
                );
                export_result_unreadable = true;
                kept_export_objects = objects.len() as u64;
                kept_export_bytes = objects.iter().map(|entry| entry.size).sum();
                objects.clear();
            } else {
                objects.retain(|entry| {
                    let keep = held.contains(&entry.path);
                    if keep {
                        kept_export_objects += 1;
                        kept_export_bytes += entry.size;
                    }
                    !keep
                });
            }
        }
        // `false` sorts first, so unrooted objects go before rooted ones,
        // rooted ones before those a live checkout's latest build used, and
        // each class goes oldest-first. The last class does not rest on
        // access times: a build that re-stores an object another build wrote,
        // a use within a day of the last recorded one, and a cache restored
        // from an archive all leave the time where it was. A store with no
        // records at all roots nothing and this is exactly the LRU it was
        // before.
        objects.sort_by_cached_key(|entry| {
            (
                rooted.contains(&entry.path),
                latest.contains(&entry.path),
                entry.used,
            )
        });
        let evicted = evict_objects(&objects, &rooted, live_bytes, max_bytes, |path| {
            if dry_run {
                virtually_removed.insert(path.to_path_buf());
                Ok(Removal::Removed)
            } else {
                remove(path)
            }
        })?;
        live_bytes = evicted.remaining_bytes;
        outcome.removed_objects += evicted.removed_objects;
        outcome.removed_bytes += evicted.removed_bytes;
    }
    drop(runs);

    // An action result whose objects are gone can only produce a miss, so drop
    // it rather than leave the index pointing at nothing. This runs whether or
    // not this call evicted anything, since another process may have, and a
    // store that is over budget on results alone still needs the sweep.
    //
    // Walking each result's output tree costs a read per tree blob and a stat
    // per file, so it is done only when this sweep evicted something. That is
    // the moment a tree can have lost a file while its own object survived.
    //
    // Only this call's own evictions count, in a dry run too: objects a stale
    // pass planned to drop are accounted for by that pass, and a real run has
    // already deleted them, so neither makes this sweep walk trees.
    let walk_trees = outcome.removed_objects > 0;
    let cas = LocalCas::new(store);
    let mut trees = HashMap::new();
    for entry in &results {
        match action_result_is_dangling(
            &cas,
            &entry.path,
            &virtually_removed,
            walk_trees,
            &mut trees,
        ) {
            Ok(false) => continue,
            Ok(true) => {}
            // Windows readers can encounter another repair's mandatory lock.
            Err(error)
                if error
                    .chain()
                    .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
                    .any(held_by_another_process) =>
            {
                log::debug!(
                    "could not inspect {} for eviction: {error}",
                    entry.path.display()
                );
                continue;
            }
            Err(error) => return Err(error),
        }
        let removal = if dry_run {
            Removal::Removed
        } else {
            #[cfg(test)]
            AFTER_DANGLING_READ.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(&entry.path);
                }
            });
            #[cfg(test)]
            ACTION_RECORD_CLAIMS.with(|count| count.set(count.get() + 1));
            match ActionSlot::try_claim(&entry.path) {
                Err(error) if held_by_another_process(&error) => {
                    log::debug!(
                        "could not claim {} for eviction: {error}",
                        entry.path.display()
                    );
                    Removal::Blocked
                }
                Err(error) => return Err(error.into()),
                Ok(None) => Removal::Blocked,
                Ok(Some(slot)) => match slot.read()? {
                    None => Removal::Missing,
                    Some(bytes) => {
                        // A repair may have restored a missing blob since the filter
                        // ran, so do not reuse its cached tree verdicts.
                        if !action_result_bytes_are_dangling(
                            &cas,
                            &bytes,
                            &virtually_removed,
                            walk_trees,
                            &mut HashMap::new(),
                        )? {
                            continue;
                        }
                        match slot.remove() {
                            Ok(true) => Removal::Removed,
                            Ok(false) => Removal::Missing,
                            // Open files may prevent deletion on Windows, just
                            // as they do in the other eviction paths.
                            Err(error) if held_by_another_process(&error) => {
                                log::debug!("could not evict {}: {error}", entry.path.display());
                                Removal::Blocked
                            }
                            Err(error) => {
                                return Err(error).wrap_err_with(|| {
                                    format!("failed to evict {}", entry.path.display())
                                });
                            }
                        }
                    }
                },
            }
        };
        match removal {
            Removal::Removed => {
                live_bytes = live_bytes.saturating_sub(entry.size);
                outcome.removed_action_results += 1;
                outcome.removed_bytes += entry.size;
            }
            Removal::Missing => live_bytes = live_bytes.saturating_sub(entry.size),
            Removal::Blocked => {}
        }
    }

    let sessions = prune_sessions(store, dry_run, sessions)?;
    outcome.removed_session_streams += sessions.removed_streams;
    outcome.removed_bytes += sessions.removed_bytes;
    prune_import_staging(store, dry_run);
    outcome.removed_bytes = outcome
        .removed_bytes
        .saturating_add(prune_remote_staging(store, dry_run));

    outcome.remaining_bytes = live_bytes;
    Ok(FreeSpaceOutcome {
        collected: outcome,
        kept_export_objects,
        kept_export_bytes,
        export_run_active: export_run_active && kept_export_objects > 0,
        export_lock_probe_failed: export_lock_probe_failed && kept_export_objects > 0,
        export_result_unreadable,
    })
}

/// Whether a build recording for an export group is running, as a
/// free-space sweep found it.
enum ExportRuns {
    /// This collection does not ask.
    Ignored,
    /// None is. Builds that start wait for this to be dropped.
    Idle { _lease: ExportRunLease },
    /// Another process holds the lease.
    Active,
    /// The lease could not be checked. Leave objects alone conservatively.
    ProbeFailed,
}

#[cfg(unix)]
fn exclusive_directory_lock_unsupported(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    // On Linux NFS, flock is emulated with POSIX locks, which require a
    // writable descriptor for an exclusive lock. A directory cannot be
    // opened writable. Only classify EBADF from the exclusive lock itself.
    #[cfg(target_os = "linux")]
    if error.raw_os_error() == Some(libc::EBADF) {
        return true;
    }
    false
}

#[cfg(unix)]
enum ExportDirectory {
    Idle(std::fs::File),
    Active,
    Unsupported,
}

impl ExportRuns {
    fn probe(store: &Path) -> Self {
        #[cfg(unix)]
        {
            Self::probe_with_directory(store, Self::try_directory)
        }
        #[cfg(not(unix))]
        {
            Self::probe_file(&store.join(EXPORT_RUNS_LOCK))
        }
    }

    #[cfg(unix)]
    fn probe_with_directory(
        store: &Path,
        try_directory: impl FnOnce(&Path) -> std::io::Result<ExportDirectory>,
    ) -> Self {
        let path = store.join(EXPORT_RUNS_LOCK);
        // Even after the regular file appears, a build that started when the
        // store was full may hold only the directory lease. Keep both locks
        // when available so builders on either path wait until eviction ends.
        let directory = match try_directory(store) {
            Ok(ExportDirectory::Idle(directory)) => directory,
            Ok(ExportDirectory::Active) => return Self::Active,
            Ok(ExportDirectory::Unsupported) => return Self::probe_file(&path),
            Err(error) => return Self::probe_failed(store, error),
        };
        match open_export_runs_file(&path, false) {
            Ok(file) => match Self::try_file_lock(file, &path) {
                Self::Idle { mut _lease } => {
                    _lease.directory = Some(directory);
                    Self::Idle { _lease }
                }
                outcome => {
                    let _ = directory.unlock();
                    outcome
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Idle {
                _lease: ExportRunLease::single(directory),
            },
            Err(error) => {
                let _ = directory.unlock();
                Self::probe_failed(&path, error)
            }
        }
    }

    #[cfg(unix)]
    fn try_directory(store: &Path) -> std::io::Result<ExportDirectory> {
        use std::fs::TryLockError;
        let directory = std::fs::File::open(store)?;
        // Use a directory for eviction only if a writer can also lock it.
        // Do not upgrade an open lock: release the probe and acquire anew.
        match directory.try_lock_shared() {
            Ok(()) => directory.unlock()?,
            Err(TryLockError::WouldBlock) => return Ok(ExportDirectory::Active),
            Err(TryLockError::Error(error)) if error.kind() == std::io::ErrorKind::Unsupported => {
                return Ok(ExportDirectory::Unsupported);
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        match directory.try_lock() {
            Ok(()) => Ok(ExportDirectory::Idle(directory)),
            Err(TryLockError::WouldBlock) => Ok(ExportDirectory::Active),
            Err(TryLockError::Error(error)) if exclusive_directory_lock_unsupported(&error) => {
                Ok(ExportDirectory::Unsupported)
            }
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    fn probe_file(path: &Path) -> Self {
        match open_export_runs_file(path, true) {
            Ok(file) => Self::try_file_lock(file, path),
            Err(error) => Self::probe_failed(path, error),
        }
    }

    fn try_file_lock(file: std::fs::File, path: &Path) -> Self {
        match file.try_lock() {
            Ok(()) => Self::Idle {
                _lease: ExportRunLease::single(file),
            },
            Err(std::fs::TryLockError::WouldBlock) => Self::Active,
            Err(std::fs::TryLockError::Error(error)) => Self::probe_failed(path, error),
        }
    }

    fn probe_failed(path: &Path, error: std::io::Error) -> Self {
        #[cfg(windows)]
        if matches!(
            error.kind(),
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
        ) {
            log::warn!(
                "could not check the export group lease at {}: {error}; free some space before retrying low-disk collection",
                path.display()
            );
            return Self::ProbeFailed;
        }
        log::warn!(
            "could not check the export group lease at {}: {error}",
            path.display()
        );
        Self::ProbeFailed
    }
}

/// Drop cached compilations for Rust compiler versions that have gone unused.
///
/// A new compiler never reuses what an older one cached, so after an upgrade
/// the old version's results only occupy disk. Each action result is
/// attributed to the compiler version recorded in its action descriptor. A
/// version counts as in use while any of its results was used within
/// `max_age`; the rest are removed together with the objects only they
/// reach. The most recently used version is always kept, so a store that has
/// sat idle for longer than `max_age` is not emptied wholesale.
///
/// Results that cannot be attributed (other languages' actions, unreadable
/// descriptors) are never touched. Use is read from the result file's access
/// time where the filesystem records it, else its modification time.
pub fn gc_stale_compilers(store: &Path, max_age: Duration, dry_run: bool) -> Result<GcOutcome> {
    gc_compilers(
        store,
        &CompilerSelection {
            max_age: Some(max_age),
            release: None,
        },
        dry_run,
    )
}

/// Which compiler versions' cached results a pass removes.
#[derive(Debug, Clone, Default)]
pub struct CompilerSelection {
    /// Remove versions unused for this long, always keeping the newest.
    pub max_age: Option<Duration>,
    /// Remove every result of this compiler, however recently it was used.
    ///
    /// Matches the release a compiler reports, such as `1.97.1` or
    /// `1.99.0-nightly`, or the whole version line, such as
    /// `1.99.0-nightly (abc123def 2026-09-01)`, which tells two nightlies of
    /// one release apart. Unlike `max_age`, nothing is exempt: naming the
    /// newest version removes it.
    pub release: Option<String>,
}

/// Drop cached compilations for the compilers `selection` names.
///
/// See [`gc_stale_compilers`] for how results are attributed and which are
/// never touched.
pub fn gc_compilers(
    store: &Path,
    selection: &CompilerSelection,
    dry_run: bool,
) -> Result<GcOutcome> {
    stale_compilers_pass(store, selection, dry_run).map(|(outcome, _)| outcome)
}

/// Describe what `gc_stale_compilers` followed by `gc_dry_run` would remove,
/// counting nothing twice and measuring the budget after the stale pass.
pub fn gc_dry_run_after_stale(
    store: &Path,
    max_bytes: u64,
    max_age: Duration,
) -> Result<GcOutcome> {
    gc_dry_run_after_compilers(
        store,
        max_bytes,
        &CompilerSelection {
            max_age: Some(max_age),
            release: None,
        },
    )
}

/// Describe what `gc_compilers` followed by `gc_dry_run` would remove,
/// counting nothing twice and measuring the budget after the compiler pass.
pub fn gc_dry_run_after_compilers(
    store: &Path,
    max_bytes: u64,
    selection: &CompilerSelection,
) -> Result<GcOutcome> {
    gc_dry_run_after_compilers_with_sessions(
        store,
        max_bytes,
        selection,
        SessionRetention::default(),
    )
}

/// Report compiler and budget collection with explicit session event retention limits.
pub fn gc_dry_run_after_compilers_with_sessions(
    store: &Path,
    max_bytes: u64,
    selection: &CompilerSelection,
    sessions: SessionRetention,
) -> Result<GcOutcome> {
    let (mut stale, planned) = stale_compilers_pass(store, selection, true)?;
    let budget = gc_with_mode(store, max_bytes, true, planned, sessions)?;
    stale.removed_objects += budget.removed_objects;
    stale.removed_action_results += budget.removed_action_results;
    stale.removed_checkout_records += budget.removed_checkout_records;
    stale.removed_task_manifests += budget.removed_task_manifests;
    stale.removed_session_streams += budget.removed_session_streams;
    stale.removed_bytes += budget.removed_bytes;
    stale.remaining_bytes = budget.remaining_bytes;
    Ok(stale)
}

/// The paths a pass removed, or in a dry run would remove.
fn stale_compilers_pass(
    store: &Path,
    selection: &CompilerSelection,
    dry_run: bool,
) -> Result<(GcOutcome, HashSet<PathBuf>)> {
    struct Attributed {
        entry: Entry,
        action: CacheDigest,
    }

    let cas = LocalCas::new(store);
    let mut by_version: BTreeMap<String, Vec<Attributed>> = BTreeMap::new();
    let mut unattributed = Vec::new();
    for entry in walk_files(&store.join(ACTION_RESULTS_DIR))? {
        let result = mbx_cache_core::read_untouched(&entry.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RemoteActionResult>(&bytes).ok());
        let Some(result) = result else {
            continue;
        };
        match rustc_version_of(&cas, &result.action) {
            Some(version) => by_version.entry(version).or_default().push(Attributed {
                entry,
                action: result.action,
            }),
            None => unattributed.push(result.action),
        }
    }

    let last_used = |results: &[Attributed]| results.iter().map(|r| r.entry.used).max();
    let newest = by_version
        .iter()
        .max_by_key(|(_, results)| last_used(results))
        .map(|(version, _)| version.clone());
    let cutoff = selection.max_age.map(|max_age| {
        SystemTime::now()
            .checked_sub(max_age)
            .unwrap_or(SystemTime::UNIX_EPOCH)
    });
    let mut outcome = GcOutcome::default();
    let mut stale = Vec::new();
    let mut kept_actions = unattributed;
    for (version, results) in by_version {
        let idle = cutoff
            .zip(last_used(&results))
            .is_some_and(|(cutoff, used)| used < cutoff)
            && Some(&version) != newest.as_ref();
        let named = selection
            .release
            .as_deref()
            .is_some_and(|release| names_compiler(release, &version));
        if idle || named {
            stale.extend(results);
        } else {
            kept_actions.extend(results.into_iter().map(|r| r.action));
        }
    }
    // A grouped CI export deliberately retains its actions until the post-job
    // step runs, whatever compiler made them. Those are never stale.
    let pending = grouped_receipt_actions(store)?;
    let (pinned, stale): (Vec<_>, Vec<_>) =
        stale.into_iter().partition(|r| pending.contains(&r.action));
    kept_actions.extend(pinned.into_iter().map(|r| r.action));
    let mut planned = HashSet::new();
    if stale.is_empty() {
        return Ok((outcome, planned));
    }

    let doomed = rooted_action_objects(store, stale.iter().map(|r| r.action.clone()));
    let kept = rooted_action_objects(store, kept_actions);
    for result in &stale {
        if dry_run || matches!(remove(&result.entry.path)?, Removal::Removed) {
            outcome.removed_action_results += 1;
            outcome.removed_bytes += result.entry.size;
            planned.insert(result.entry.path.clone());
        }
    }
    for path in doomed.difference(&kept) {
        let Ok(metadata) = std::fs::metadata(path) else {
            continue;
        };
        if dry_run || matches!(remove(path)?, Removal::Removed) {
            outcome.removed_objects += 1;
            outcome.removed_bytes += metadata.len();
            planned.insert(path.clone());
        }
    }
    Ok((outcome, planned))
}

/// Whether `wanted` names the compiler a descriptor recorded as `version`.
///
/// `version` is the identity's `rustc ...` line followed by `; `-joined build
/// details. `wanted` matches the release (the first word after `rustc`) or the
/// whole first line, with or without the `rustc ` prefix.
fn names_compiler(wanted: &str, version: &str) -> bool {
    let wanted = wanted.trim();
    let wanted = wanted.strip_prefix("rustc ").unwrap_or(wanted);
    if wanted.is_empty() {
        return false;
    }
    let line = version.split(';').next().unwrap_or(version).trim();
    let line = line.strip_prefix("rustc ").unwrap_or(line);
    line == wanted || line.split_whitespace().next() == Some(wanted)
}

/// The compiler version a rustc action descriptor was keyed under.
fn rustc_version_of(cas: &LocalCas, action: &CacheDigest) -> Option<String> {
    let bytes = mbx_cache_core::read_untouched(&cas.path_for(action).ok()?).ok()?;
    let descriptor: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if descriptor.get("kind")?.as_str()? != "rustc" {
        return None;
    }
    Some(
        descriptor
            .pointer("/compiler/rustc_version")?
            .as_str()?
            .to_owned(),
    )
}

/// Discard import staging trees that a killed process left behind.
///
/// A finished import removes its own tree, and a failed one unwinds through
/// `TempDir`, so only a kill leaks. What leaks is the whole expanded export,
/// and it sits outside `cas/v1` and `action-results/v1`, so the sweep's own
/// accounting cannot see it and nothing else would ever reclaim it.
///
/// Age is what makes this safe to do without a lock: a concurrent import
/// holds no claim this could consult, and one that has been extracting for a
/// day has worse problems than a stale directory. Failures are logged rather
/// than returned, because losing a staging tree must not fail a sweep.
fn prune_import_staging(store: &Path, dry_run: bool) {
    if dry_run {
        return;
    }
    let root = store.join(IMPORT_STAGING_DIR);
    let Ok(entries) = read_dir_or_empty(&root) else {
        return;
    };
    for entry in entries {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let abandoned = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= IMPORT_STAGING_RETENTION);
        if !abandoned {
            continue;
        }
        let path = entry.path();
        if !metadata.is_dir() {
            // A claim whose tree is already gone: reclaim it so claims cannot
            // pile up one per import that was killed after its tree went.
            if path
                .extension()
                .is_some_and(|extension| extension == "lock")
                && !claimed_staging_path(&path).exists()
            {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        // Age alone would be a guess. An import that outlives the retention
        // window -- a very large bundle on slow storage -- still holds its
        // lock, and taking its tree out from under it would fail a running
        // restore. A lock nobody holds is one the kernel released for a
        // process that is gone.
        let lock_path = import_staging_lock_path(&path);
        let Ok(mut lock) = mbx_cache_core::open_shared_lock(&lock_path) else {
            continue;
        };
        if !matches!(lock.try_lock(), Ok(true)) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&path) {
            log::debug!(
                "could not remove abandoned import staging {}: {error}",
                path.display()
            );
            continue;
        }
        drop(lock);
        let _ = std::fs::remove_file(&lock_path);
    }
}

/// Reclaim temporary remote downloads left by interrupted builds. Downloads
/// have no cross-process claim, so require a full day without writes to either
/// the entry or any of its members.
fn prune_remote_staging(store: &Path, dry_run: bool) -> u64 {
    let root = store.join(REMOTE_STAGING_DIR);
    if !std::fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
        return 0;
    }
    let Some(cutoff) = SystemTime::now().checked_sub(REMOTE_STAGING_RETENTION) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed_bytes = 0_u64;
    for entry in entries.flatten() {
        if !entry.file_name().as_encoded_bytes().starts_with(b".tmp") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.modified().is_ok_and(|modified| modified <= cutoff) {
            continue;
        }
        let path = entry.path();
        let bytes = if metadata.is_file() {
            metadata.len()
        } else if metadata.is_dir() {
            let Some(bytes) = stale_remote_pack_bytes(&path, cutoff) else {
                continue;
            };
            bytes
        } else {
            continue;
        };
        if !dry_run {
            let result = if metadata.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = result {
                log::debug!(
                    "could not remove abandoned remote staging {}: {error}",
                    path.display()
                );
                continue;
            }
        }
        removed_bytes = removed_bytes.saturating_add(bytes);
    }
    removed_bytes
}

fn stale_remote_pack_bytes(path: &Path, cutoff: SystemTime) -> Option<u64> {
    let mut bytes = 0_u64;
    for member in std::fs::read_dir(path).ok()? {
        let member = member.ok()?;
        let metadata = member.metadata().ok()?;
        if !metadata.is_file()
            || !member
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            || metadata.modified().ok()? > cutoff
        {
            return None;
        }
        bytes = bytes.saturating_add(metadata.len());
    }
    Some(bytes)
}

/// The staging tree a claim describes.
fn claimed_staging_path(lock: &Path) -> PathBuf {
    lock.with_extension("")
}

/// Where the liveness lock for one staging tree lives.
///
/// A sibling of the tree rather than a file inside it, so that removing the
/// tree does not remove the lock the remover is holding.
fn import_staging_lock_path(staging: &Path) -> PathBuf {
    let mut name = staging.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// One import's claim on its staging tree, released when the import ends.
///
/// The lock file is removed with the claim. `TempDir` takes the tree itself,
/// and a claim left behind would otherwise outlive every tree it described:
/// the sweep walks directories, so nothing would ever collect it.
struct StagingClaim {
    lock: Option<fslock::LockFile>,
    path: PathBuf,
}

impl Drop for StagingClaim {
    fn drop(&mut self) {
        // Release before unlinking, so a sweep that already opened this file
        // sees an unlocked claim rather than waiting on one that is going away.
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Claim a staging tree for the lifetime of one import.
fn lock_import_staging(staging: &Path) -> Result<StagingClaim> {
    let path = import_staging_lock_path(staging);
    let mut lock = mbx_cache_core::open_shared_lock(&path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    lock.lock()?;
    Ok(StagingClaim {
        lock: Some(lock),
        path,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SessionPrune {
    removed_streams: u64,
    removed_bytes: u64,
}

fn prune_sessions(
    store: &Path,
    dry_run: bool,
    retention: SessionRetention,
) -> Result<SessionPrune> {
    let mut prune = SessionPrune::default();
    let ids = events::session_ids(store);
    let surplus = retention
        .max_sessions
        .map_or(0, |limit| ids.len().saturating_sub(limit));
    for (index, id) in ids.iter().enumerate() {
        let paths = events::session_paths(store, id);
        let metadata = match std::fs::metadata(&paths.events) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let stale = metadata
            .modified()
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| retention.max_age.is_some_and(|limit| age > limit));
        if index >= surplus && !stale {
            continue;
        }
        if events::session_is_live(store, id) {
            continue;
        }
        if dry_run {
            prune.removed_streams += 1;
            prune.removed_bytes += metadata.len();
            continue;
        }
        if matches!(remove(&paths.events)?, Removal::Removed) {
            prune.removed_streams += 1;
            prune.removed_bytes += metadata.len();
            let _ = std::fs::remove_file(&paths.lock);
        }
    }
    if !dry_run {
        for lock in events::orphaned_locks(store) {
            let _ = std::fs::remove_file(lock);
        }
    }
    Ok(prune)
}

/// Sweep the store if `interval` has passed since the last attempt.
///
/// This convenience API claims the interval before running GC, so an
/// interrupted attempt waits a full interval. The CLI uses its collector lock
/// and [`record_sweep`] after completion instead: collectors killed when a
/// sandboxed build exits must leave the next build free to retry.
pub fn sweep_if_due(store: &Path, max_bytes: u64, interval: Duration) -> Result<Option<GcOutcome>> {
    if !claim_sweep(store, interval)? {
        return Ok(None);
    }
    gc(store, max_bytes).map(Some)
}

/// Claim a due sweep before doing work, including interrupted attempts.
///
/// Callers that hold a collector lock and need to retry killed collectors can
/// instead check [`sweep_is_due`] under that lock and [`record_sweep`] afterwards.
///
/// The sweep lock serializes claims, so updating the existing marker in place
/// is enough. In particular, it does not need a temporary file and rename:
/// claiming a sweep must still work when the disk has no room for one.
pub fn claim_sweep(store: &Path, interval: Duration) -> Result<bool> {
    let lock_path = store.join(SWEEP_LOCK);
    std::fs::create_dir_all(lock_path.parent().expect("sweep lock has a parent"))?;
    let mut lock = mbx_cache_core::open_shared_lock(&lock_path)?;
    lock.lock()?;

    let stamp = store.join(SWEEP_STAMP);
    if sweep_stamp_is_fresh(&stamp, interval) {
        return Ok(false);
    }
    record_sweep(store)?;
    Ok(true)
}

/// Record a finished sweep at the current time.
///
/// The caller must serialize collectors and re-check [`sweep_is_due`] under
/// its lock. Update the marker in place, without truncation or a temporary
/// file, so an existing marker can still be refreshed on a full disk.
pub fn record_sweep(store: &Path) -> Result<()> {
    let path = store.join(SWEEP_STAMP);
    std::fs::create_dir_all(path.parent().expect("the sweep stamp has a parent"))?;
    let stamp = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    stamp.set_modified(SystemTime::now())?;
    Ok(())
}

/// Whether the interval since the last recorded sweep has passed.
///
/// A read of the stamp, no lock and no write: this answers a build that only
/// wants to know whether to start a collector, and may be answered yes to two
/// builds at once. A collector must re-check this under its collector lock
/// and record completion with [`record_sweep`] before releasing the lock.
pub fn sweep_is_due(store: &Path, interval: Duration) -> bool {
    !sweep_stamp_is_fresh(&store.join(SWEEP_STAMP), interval)
}

fn sweep_stamp_is_fresh(stamp: &Path, interval: Duration) -> bool {
    std::fs::metadata(stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|since| since < interval)
}

/// What the checkout registry says about the identities in this store.
struct CheckoutScan {
    live_identities: BTreeSet<String>,
    /// Each live claim's identity and workspace root.
    live_claims: Vec<(String, PathBuf)>,
    live_records: u64,
    stale_records: Vec<PathBuf>,
}

fn scan_checkouts(store: &Path) -> Result<CheckoutScan> {
    let root = store.join(CHECKOUTS_DIR);
    let mut scan = CheckoutScan {
        live_identities: BTreeSet::new(),
        live_claims: Vec::new(),
        live_records: 0,
        stale_records: Vec::new(),
    };
    let listing = match std::fs::read_dir(&root) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", root.display()));
        }
    };
    for entry in listing {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Anything that is not a directory named for an identity was not written
        // by mbx. Both halves matter: `walk_files` tolerates only a missing
        // directory, so a plain file whose name happens to look like an identity
        // would fail the whole scan -- and that scan runs inside every sweep,
        // including the automatic one after a build.
        if !is_task_identity(&name) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        for record in walk_files(&entry.path())? {
            match read_checkout_record(&record.path) {
                Some(checkout) if claim_is_live(store, &checkout) => {
                    scan.live_identities.insert(name.clone());
                    scan.live_records += 1;
                    scan.live_claims
                        .push((name.clone(), checkout.workspace_root));
                }
                Some(_) => scan.stale_records.push(record.path),
                // A record this build cannot read claims nothing, but it is not
                // evidence the checkout is gone either, so leave it alone.
                None => {}
            }
        }
    }
    Ok(scan)
}

fn read_checkout_record(path: &Path) -> Option<CheckoutRecord> {
    let bytes = std::fs::read(path).ok()?;
    let record = serde_json::from_slice::<CheckoutRecord>(&bytes).ok()?;
    (record.version == CHECKOUT_RECORD_VERSION).then_some(record)
}

/// Actions whose successful grouped export has not retired its receipts yet.
fn grouped_receipt_actions(store: &Path) -> Result<BTreeSet<CacheDigest>> {
    let root = store.join(BUILD_RECEIPTS_DIR).join("groups");
    Ok(walk_files(&root)?
        .into_iter()
        .filter_map(|entry| read_build_receipt(&entry.path))
        .flat_map(|receipt| receipt.predictions.into_iter())
        .map(|prediction| prediction.action)
        .collect())
}

/// The same actions, split into those of receipts completed within
/// [`PENDING_EXPORT_GRACE`] of `now` and those of older receipts.
///
/// A receipt dated further than that into the future is old as well: its age
/// cannot be told, and a clock that was wrong once must not hold its results
/// for as long as it was wrong by.
fn grouped_receipt_actions_by_age(
    store: &Path,
    now: SystemTime,
) -> Result<(BTreeSet<CacheDigest>, BTreeSet<CacheDigest>)> {
    let now = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let root = store.join(BUILD_RECEIPTS_DIR).join("groups");
    let mut recent = BTreeSet::new();
    let mut older = BTreeSet::new();
    for receipt in walk_files(&root)?
        .into_iter()
        .filter_map(|entry| read_build_receipt(&entry.path))
    {
        let age = now.abs_diff(u128::from(receipt.completed_nanos));
        let actions = if age <= PENDING_EXPORT_GRACE.as_nanos() {
            &mut recent
        } else {
            &mut older
        };
        actions.extend(
            receipt
                .predictions
                .into_iter()
                .map(|prediction| prediction.action),
        );
    }
    Ok((recent, older))
}

/// Whether a recorded claim still speaks for a checkout that is using this
/// store.
fn claim_is_live(store: &Path, record: &CheckoutRecord) -> bool {
    recorded_checkout_is_live(store, &record.workspace_root, record.volume.as_deref())
        && !claim_has_expired(record)
}

fn claim_has_expired(record: &CheckoutRecord) -> bool {
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    now.as_secs()
        .saturating_sub(record.updated_secs)
        .gt(&CHECKOUT_RETENTION.as_secs())
}

/// Whether the checkout a record names is still on disk, for a record that
/// does not say which volume the checkout was on.
///
/// Prefer [`recorded_checkout_is_live`] when the record may name one. This
/// takes the checkout to have been on the volume of `store`.
pub fn checkout_is_live_on(store: &Path, workspace_root: &Path) -> bool {
    recorded_checkout_is_live(store, workspace_root, None)
}

/// The volume each recorded checkout was on, or nothing for one on the volume
/// of `store`.
///
/// Different commands leave a checkout several records. The newest one says
/// where it was last.
pub fn checkout_volumes(store: &Path) -> BTreeMap<PathBuf, Option<String>> {
    let Ok(entries) = walk_files(&store.join(CHECKOUTS_DIR)) else {
        return BTreeMap::new();
    };
    let mut records = entries
        .into_iter()
        .filter_map(|entry| read_checkout_record(&entry.path))
        .collect::<Vec<_>>();
    records.sort_by(|a, b| (a.updated_secs, &a.volume).cmp(&(b.updated_secs, &b.volume)));
    records
        .into_iter()
        .map(|record| (record.workspace_root, record.volume))
        .collect()
}

/// Whether a checkout is still on disk, corroborating absence through its
/// immediate parent.
///
/// Prefer [`checkout_is_live_on`] when an existing store or managed-target
/// root is available to distinguish deletion from an unavailable filesystem.
pub fn checkout_is_live(workspace_root: &Path) -> bool {
    let Some(parent) = workspace_root.parent() else {
        return true;
    };
    checkout_is_live_on(parent, workspace_root)
}

/// Whether two existing paths sit on the same filesystem, so a rename can
/// carry a directory from one to the other.
///
/// A path that cannot be inspected answers `false`: a move that cannot be
/// checked is not one to attempt.
pub fn same_filesystem_paths(a: &Path, b: &Path) -> bool {
    let (Ok(a_metadata), Ok(b_metadata)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    same_filesystem(a, &a_metadata, b, &b_metadata)
}

#[cfg(unix)]
fn same_filesystem(
    _a_path: &Path,
    a: &std::fs::Metadata,
    _b_path: &Path,
    b: &std::fs::Metadata,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    a.dev() == b.dev()
}

#[cfg(windows)]
fn same_filesystem(
    a_path: &Path,
    _a: &std::fs::Metadata,
    b_path: &Path,
    _b: &std::fs::Metadata,
) -> bool {
    windows_volume_name(a_path).is_some_and(|volume| windows_volume_name(b_path) == Some(volume))
}

#[cfg(windows)]
fn windows_volume_name(path: &Path) -> Option<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };

    let path = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // Both APIs document MAX_PATH-sized output buffers for volume paths and
    // names. Failure is uncertainty, which deliberately keeps the checkout
    // live.
    let mut mount = vec![0_u16; 261];
    // SAFETY: `path` is nul-terminated and `mount` is writable for the stated
    // number of UTF-16 code units.
    if unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return None;
    }
    let mut volume = vec![0_u16; 261];
    // SAFETY: the successful call above left `mount` nul-terminated, and
    // `volume` is writable for the stated number of UTF-16 code units.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(mount.as_ptr(), volume.as_mut_ptr(), volume.len() as u32)
    } == 0
    {
        return None;
    }
    volume.truncate(volume.iter().position(|unit| *unit == 0)?);
    Some(volume)
}

#[cfg(not(any(unix, windows)))]
fn same_filesystem(
    _a_path: &Path,
    _a: &std::fs::Metadata,
    _b_path: &Path,
    _b: &std::fs::Metadata,
) -> bool {
    false
}

/// The actions the most recent build of each live checkout completed, as its
/// receipt names them, less any a lockfile has since moved past.
///
/// A receipt names hits and fresh compilations alike, so it says what that
/// build used whether or not restoring anything recorded the use. A build
/// that compiled nothing leaves the receipt before it standing, which still
/// names what the checkout's target holds.
fn latest_build_actions(
    store: &Path,
    claims: &[(String, PathBuf)],
    locked: &LockedPackages,
) -> BTreeSet<CacheDigest> {
    let workspaces = claims
        .iter()
        .map(|(_, workspace_root)| workspace_root)
        .collect::<BTreeSet<_>>();
    let mut actions = BTreeSet::new();
    for workspace_root in workspaces {
        let Some(receipt) = read_build_receipt(&latest_receipt_path(store, workspace_root))
            .filter(|receipt| receipt.workspace_root == *workspace_root)
        else {
            continue;
        };
        for prediction in receipt.predictions {
            if !locked.supersedes(&receipt.identity, &prediction) {
                actions.insert(prediction.action);
            }
        }
    }
    actions
}

/// CAS paths reachable from the builds that live checkouts still depend on.
///
/// Recursing into output trees is the point: the descriptor blobs are tiny and
/// the leaf artifacts are where the bytes are, so rooting that stopped at the
/// top level would protect nothing worth protecting. Every read here is
/// tolerant -- a blob that has already been evicted, or that no longer parses,
/// simply roots less, and rooting less can only mean collecting sooner.
///
/// A prediction for a registry version no live lockfile names roots nothing,
/// though a live manifest still holds it.
///
/// Actions in `already` are skipped: the caller roots their closures itself.
fn rooted_objects(
    store: &Path,
    identities: &BTreeSet<String>,
    locked: &LockedPackages,
    already: &BTreeSet<CacheDigest>,
) -> Result<HashSet<PathBuf>> {
    let mut actions = BTreeSet::new();
    for identity in identities {
        // One manifest this build cannot read is not worth abandoning a sweep
        // over. It roots nothing, which can only mean collecting sooner.
        let predictions = match task_manifest_predictions(store, identity) {
            Ok(predictions) => predictions,
            Err(error) => {
                log::debug!("could not read the manifest for {identity}: {error}");
                continue;
            }
        };
        for prediction in predictions {
            // Identities share most of their actions; one already rooted
            // need not have its payload read again.
            if !actions.contains(&prediction.action)
                && !already.contains(&prediction.action)
                && !locked.supersedes(identity, &prediction)
            {
                actions.insert(prediction.action);
            }
        }
    }
    Ok(rooted_action_objects(store, actions))
}

/// The predictions in an identity's manifest. A missing or invalid manifest
/// holds none, as for [`task_manifest_actions`].
fn task_manifest_predictions(store: &Path, identity: &str) -> Result<Vec<ActionPrediction>> {
    Ok(read_task_manifest(store, identity)
        .ok()
        .flatten()
        .map(|manifest| manifest.predictions)
        .unwrap_or_default())
}

/// Return every local CAS path needed to restore the supplied actions.
fn rooted_action_objects(
    store: &Path,
    actions: impl IntoIterator<Item = CacheDigest>,
) -> HashSet<PathBuf> {
    // Rooting only ranks objects, so an action whose record cannot be read
    // roots nothing, the same as one whose record is gone.
    root_action_objects(store, actions, |_, _| {})
}

/// [`rooted_action_objects`], telling `unreadable` of each action whose
/// record exists but could not be read.
///
/// Such an action contributes nothing to the returned set though its objects
/// may well be in the store, so a caller that must not evict them cannot
/// treat the set as complete.
fn root_action_objects(
    store: &Path,
    actions: impl IntoIterator<Item = CacheDigest>,
    mut unreadable: impl FnMut(&CacheDigest, std::io::Error),
) -> HashSet<PathBuf> {
    let cas = LocalCas::new(store);
    let mut rooted = HashSet::new();
    let mut visited = BTreeSet::new();
    for action in actions {
        let result = match try_read_action_result(store, &action) {
            Ok(Some(result)) => result,
            Ok(None) => continue,
            Err(error) => {
                unreadable(&action, error);
                continue;
            }
        };
        root_digest(&cas, &mut rooted, &result.action);
        if let Some(metadata) = &result.metadata {
            root_digest(&cas, &mut rooted, metadata);
            // The metadata blob is a descriptor too: it names the captured
            // stdout and stderr, and a restore reads both. Stopping at the
            // descriptor would leave the diagnostics of every action
            // unrooted -- including the one empty blob that every silent
            // compilation shares, which is enough on its own to turn a
            // rooted hit back into a miss.
            if let Some(captured) = read_captured_output(&cas, metadata) {
                root_digest(&cas, &mut rooted, &captured.stdout);
                root_digest(&cas, &mut rooted, &captured.stderr);
            }
        }
        if let Some(output_root) = &result.output_root {
            root_digest(&cas, &mut rooted, output_root);
            root_tree(&cas, output_root, &mut rooted, &mut visited);
            if let Some(state) = stored_state_object(&cas, output_root) {
                root_digest(&cas, &mut rooted, &state);
            }
        }
    }
    rooted
}

fn read_action_result(store: &Path, action: &CacheDigest) -> Option<RemoteActionResult> {
    try_read_action_result(store, action).ok().flatten()
}

/// The stored result of `action`: `None` when the store holds no usable
/// record for it, and an error when a record is there but reading it failed.
///
/// A record that does not parse counts as absent. The cache rejects it on
/// read, so nothing can restore or export it.
fn try_read_action_result(
    store: &Path,
    action: &CacheDigest,
) -> std::io::Result<Option<RemoteActionResult>> {
    let Ok(path) = mbx_cache_core::LocalActionCache::new(store).path_for(action) else {
        return Ok(None);
    };
    match mbx_cache_core::read_untouched(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn root_tree(
    cas: &LocalCas,
    output_root: &CacheDigest,
    rooted: &mut HashSet<PathBuf>,
    visited: &mut BTreeSet<CacheDigest>,
) {
    let mut pending = vec![output_root.clone()];
    while let Some(digest) = pending.pop() {
        if !visited.insert(digest.clone()) {
            continue;
        }
        let Some(directory) = read_directory(cas, &digest) else {
            continue;
        };
        for file in &directory.files {
            root_digest(cas, rooted, &file.digest);
        }
        for child in &directory.directories {
            root_digest(cas, rooted, &child.digest);
            pending.push(child.digest.clone());
        }
    }
}

fn read_captured_output(cas: &LocalCas, digest: &CacheDigest) -> Option<CapturedOutput> {
    let bytes = std::fs::read(cas.path_for(digest).ok()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The packed incremental state that belongs with a result whose output tree
/// is rooted at `output_root`, when this store holds it.
///
/// Every walk of what a result reaches -- export and import, the per-workspace
/// size index, and the roots that protect live checkouts from collection --
/// adds this object and nothing else beyond the tree. No tree names it, so a
/// store without it still holds a complete result; the walks skip it then.
fn stored_state_object(cas: &LocalCas, output_root: &CacheDigest) -> Option<CacheDigest> {
    let root = read_directory(cas, output_root)?;
    let state = mbx_cache_core::incremental_state_object(&root, |digest| {
        std::fs::read(cas.path_for(digest).ok()?).ok()
    })?;
    let length = std::fs::metadata(cas.path_for(&state).ok()?).ok()?.len();
    (length == state.size).then_some(state)
}

fn read_directory(cas: &LocalCas, digest: &CacheDigest) -> Option<CacheDirectory> {
    let bytes = std::fs::read(cas.path_for(digest).ok()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn root_digest(cas: &LocalCas, rooted: &mut HashSet<PathBuf>, digest: &CacheDigest) {
    if let Ok(path) = cas.path_for(digest) {
        rooted.insert(path);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Removal {
    Removed,
    Missing,
    Blocked,
}

fn remove(path: &Path) -> Result<Removal> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(Removal::Removed),
        // A concurrent build may have evicted or replaced it already.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Removal::Missing),
        // Windows refuses to unlink a file another process holds open, which is
        // what a concurrent build reading this blob looks like. Skipping it
        // leaves the store over budget until the next sweep; failing would
        // abandon the sweep and leave it over budget for longer.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            log::debug!("could not evict {}: {error}", path.display());
            Ok(Removal::Blocked)
        }
        Err(error) => Err(error).wrap_err_with(|| format!("failed to evict {}", path.display())),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ObjectEvictions {
    removed_objects: u64,
    removed_bytes: u64,
    remaining_bytes: u64,
}

/// Evict sorted objects without crossing the checkout-protection boundary
/// when an unrooted object cannot be removed.
fn evict_objects(
    objects: &[Entry],
    rooted: &HashSet<PathBuf>,
    mut live_bytes: u64,
    max_bytes: u64,
    mut remove_file: impl FnMut(&Path) -> Result<Removal>,
) -> Result<ObjectEvictions> {
    let mut outcome = ObjectEvictions::default();
    let mut blocked_unrooted = false;
    for entry in objects {
        if live_bytes <= max_bytes {
            break;
        }
        let is_rooted = rooted.contains(&entry.path);
        if is_rooted && blocked_unrooted {
            // A locked unrooted blob is temporarily part of the irreducible
            // store. Deleting a live checkout's artifacts in its place would
            // invert the protection ordering this collector promises.
            break;
        }
        match remove_file(&entry.path)? {
            Removal::Removed => {
                live_bytes = live_bytes.saturating_sub(entry.size);
                outcome.removed_objects += 1;
                outcome.removed_bytes += entry.size;
            }
            Removal::Missing => live_bytes = live_bytes.saturating_sub(entry.size),
            Removal::Blocked if !is_rooted => blocked_unrooted = true,
            Removal::Blocked => {}
        }
    }
    outcome.remaining_bytes = live_bytes;
    Ok(outcome)
}

/// Whether an action result references an object the store no longer has.
///
/// The digests checked here are exactly the ones `LocalActionCache::store`
/// requires. If the sweep checked fewer, eviction could leave an entry that
/// cannot be republished -- `store` would reject the identical result for a
/// missing blob while the index still claimed to hold it.
///
/// Presence is all that is checked, not content. Verifying would re-hash a
/// large fraction of the store on every sweep, which a chore could afford and
/// an automatic sweep cannot; it would also refresh the access time of every
/// descriptor blob while leaving the artifacts alone, biasing the very
/// ordering this module depends on. A blob that is present but corrupt now
/// keeps its result and turns into a miss on restore, and both CAS write paths
/// republish over a corrupt blob rather than trusting it.
///
/// With `walk_tree`, every directory and file the output tree lists is checked
/// too. Eviction removes individual objects, so it can take a file out of a tree
/// whose own object survives; the result would then stay listed and fail its
/// next restore with a missing blob until a rebuild replaced it. Without it
/// only the top-level objects are checked, which keeps a sweep that evicted
/// nothing to a directory walk and one read per result.
fn action_result_is_dangling(
    cas: &LocalCas,
    path: &Path,
    virtually_removed: &HashSet<PathBuf>,
    walk_tree: bool,
    trees: &mut HashMap<CacheDigest, bool>,
) -> Result<bool> {
    let bytes = match mbx_cache_core::read_untouched(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
        }
    };
    action_result_bytes_are_dangling(cas, &bytes, virtually_removed, walk_tree, trees)
}

/// Whether an I/O error means another process holds the file.
///
/// Windows reports a read of a range another process has locked as
/// ERROR_LOCK_VIOLATION (33), and an open the other handle's sharing mode
/// refuses as ERROR_SHARING_VIOLATION (32); neither maps to a portable error
/// kind. Elsewhere this is a permission error.
fn held_by_another_process(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || (cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)))
}

fn action_result_bytes_are_dangling(
    cas: &LocalCas,
    bytes: &[u8],
    virtually_removed: &HashSet<PathBuf>,
    walk_tree: bool,
    trees: &mut HashMap<CacheDigest, bool>,
) -> Result<bool> {
    // An unparseable result is already useless; the cache rejects it on read.
    let Ok(result) = serde_json::from_slice::<RemoteActionResult>(bytes) else {
        return Ok(false);
    };
    let missing = |digest: &CacheDigest| match cas.path_for(digest) {
        // A path that cannot be inspected is not known to be gone.
        Ok(path) => virtually_removed.contains(&path) || matches!(path.try_exists(), Ok(false)),
        // A digest the CAS cannot even address is not one it can hold.
        Err(_) => true,
    };
    for digest in [
        Some(&result.action),
        result.metadata.as_ref(),
        result.output_root.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if missing(digest) {
            return Ok(true);
        }
    }
    if walk_tree && let Some(output_root) = &result.output_root {
        return Ok(!tree_is_complete(cas, output_root, &missing, trees));
    }
    Ok(false)
}

/// Whether every file and directory under `digest` is present, remembering the
/// verdict in `trees` so a subtree shared by many results is read once per sweep.
fn tree_is_complete(
    cas: &LocalCas,
    digest: &CacheDigest,
    missing: &impl Fn(&CacheDigest) -> bool,
    trees: &mut HashMap<CacheDigest, bool>,
) -> bool {
    if let Some(&complete) = trees.get(digest) {
        return complete;
    }
    // Content addressing rules out cycles; this only keeps a malformed tree
    // from recursing forever.
    trees.insert(digest.clone(), true);
    // Present but unreadable is left to the restore, as for any blob.
    let complete = read_directory(cas, digest).is_none_or(|directory| {
        directory.files.iter().all(|file| !missing(&file.digest))
            && directory.directories.iter().all(|child| {
                !missing(&child.digest) && tree_is_complete(cas, &child.digest, missing, trees)
            })
    });
    trees.insert(digest.clone(), complete);
    complete
}

struct Entry {
    path: PathBuf,
    size: u64,
    used: SystemTime,
}

fn walk_files(root: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let listing = match std::fs::read_dir(&directory) {
            Ok(listing) => listing,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to read {}", directory.display()));
            }
        };
        for entry in listing {
            let entry = entry?;
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                // A concurrent build may be publishing into the store.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                let used = metadata
                    .accessed()
                    .or_else(|_| metadata.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                entries.push(Entry {
                    path: entry.path(),
                    size: metadata.len(),
                    used,
                });
            }
        }
    }
    Ok(entries)
}

fn read_dir_or_empty(root: &Path) -> Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(root) {
        Ok(entries) => entries
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(Into::into),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to read {}", root.display())),
    }
}

fn digest_from_path(path: &Path, action_result: bool) -> Option<CacheDigest> {
    let name = path.file_name()?.to_str()?;
    let name = if action_result {
        name.strip_suffix(".json")?
    } else {
        name
    };
    let (hash, size) = name.rsplit_once('-')?;
    let algorithm = path.parent()?.parent()?.file_name()?.to_str()?.to_string();
    let digest = CacheDigest {
        algorithm,
        hash: hash.to_string(),
        size: size.parse().ok()?,
    };
    digest.validate().ok()?;
    Some(digest)
}

fn addressed_digest(store: &Path, path: &Path, action_result: bool) -> Option<CacheDigest> {
    let digest = digest_from_path(path, action_result)?;
    let canonical = if action_result {
        mbx_cache_core::LocalActionCache::new(store)
            .path_for(&digest)
            .ok()?
    } else {
        LocalCas::new(store).path_for(&digest).ok()?
    };
    (canonical == path).then_some(digest)
}

fn cached_tree_bytes(cache: &mut BTreeMap<PathBuf, u64>, root: &Path) -> u64 {
    *cache
        .entry(root.to_path_buf())
        .or_insert_with(|| tree_bytes(root))
}

fn tree_bytes(root: &Path) -> u64 {
    let Ok(root_metadata) = std::fs::metadata(root) else {
        return 0;
    };
    if root_metadata.is_file() {
        return root_metadata.len();
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut bytes = 0_u64;
    let mut pending = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    while let Some(path) = pending.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        } else if metadata.is_dir()
            && let Ok(entries) = std::fs::read_dir(path)
        {
            pending.extend(
                entries
                    .filter_map(std::result::Result::ok)
                    .map(|entry| entry.path()),
            );
        }
    }
    bytes
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

/// [`write_atomic`] without the sync: for records every build rewrites and
/// that a torn or missing file only makes one build older.
fn write_advisory(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| jdx_err::err!("path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    let mut temporary = mbx_cache_core::shared_tempfile_builder()
        .prefix(".mbx-")
        .tempfile_in(parent)?;
    use std::io::Write as _;
    temporary.write_all(contents)?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .wrap_err_with(|| format!("failed atomic write: {}", path.display()))?;
    Ok(())
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| jdx_err::err!("path has no parent: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    let mut temporary = mbx_cache_core::shared_tempfile_builder()
        .prefix(".mbx-")
        .tempfile_in(parent)?;
    use std::io::Write as _;
    temporary.write_all(contents)?;
    temporary.as_file_mut().sync_all()?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .wrap_err_with(|| format!("failed atomic write: {}", path.display()))?;
    Ok(())
}
