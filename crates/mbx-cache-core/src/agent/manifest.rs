use super::prefetch::recorded_compiler_duration;
use super::{MAX_TASK_ACTION_PREDICTIONS, MAX_TASK_MANIFEST_BYTES, TASK_ACTION_MANIFEST_VERSION};
use crate::{ActionPrediction, CacheDigest, TaskActionManifest, canonical_json};
use eyre::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Whether `task` is a well-formed task action identity.
///
/// Identities name files and directories in the store, so anything that reads
/// the store back has to be able to tell an identity from whatever else a user
/// left lying there.
pub fn is_task_identity(task: &str) -> bool {
    task.len() == 64
        && task
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn validate_task_identity(task: &str) -> Result<()> {
    if !is_task_identity(task) {
        bail!("invalid task action identity");
    }
    Ok(())
}

/// The generation of prediction payloads this client publishes to a remote.
///
/// A remote namespace can be shared by clients of different releases, and a
/// released reader refuses each prediction payload whose shape it does not
/// know, warning once per compilation. A client therefore never writes a
/// payload an older release cannot read into the manifest that release reads.
/// Each generation has its own remote manifest per task: the first is
/// addressed by the task identity itself, as every release before this one
/// does, and each later one by [`generation_task_identity`]. A client
/// publishes only to its own generation and reads the older ones too, so it
/// still starts from what older clients recorded.
///
/// Bump this whenever an adapter starts writing a payload that the readers of
/// the current generation would refuse, such as a new field in a record they
/// parse strictly.
pub const TASK_MANIFEST_GENERATION: u32 = 2;

/// The identity under which a generation's remote manifest for `task` lives.
///
/// Generation 1 is the task identity unchanged, so it stays where releases
/// that predate generations read and write it. A later generation is the
/// BLAKE3 hash of the canonical JSON of
/// `{"generation":<generation>,"kind":"task_action_manifest_generation","task":<task>}`,
/// which is again a task identity, so a server stores it like any other
/// manifest.
pub fn generation_task_identity(task: &str, generation: u32) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Generation<'a> {
        generation: u32,
        kind: &'static str,
        task: &'a str,
    }
    validate_task_identity(task)?;
    if generation <= 1 {
        return Ok(task.to_owned());
    }
    let identity = canonical_json(&Generation {
        generation,
        kind: "task_action_manifest_generation",
        task,
    })?;
    Ok(CacheDigest::blake3(&identity).hash)
}

/// Where a store keeps its task prediction manifests.
pub(super) fn task_manifest_dir(store: &Path) -> PathBuf {
    store.join("task-manifests").join("v1")
}

/// The action digests a task's prediction manifest recorded.
///
/// Read straight off disk rather than through an agent, because a collector
/// needs the action set of tasks no session is running. A manifest that is
/// missing or no longer parseable yields no actions rather than an error: this
/// is a prediction index, so the worst a thin answer costs is a cold prefetch,
/// or an object collected earlier than it deserved.
pub fn task_manifest_actions(store: &Path, task: &str) -> Result<Vec<CacheDigest>> {
    validate_task_identity(task)?;
    let path = task_manifest_dir(store).join(format!("{task}.json"));
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
        }
    };
    let Ok(manifest) = serde_json::from_slice::<TaskActionManifest>(&bytes) else {
        return Ok(Vec::new());
    };
    if validate_task_manifest(&manifest, task).is_err() {
        return Ok(Vec::new());
    }
    Ok(manifest
        .predictions
        .into_iter()
        .map(|prediction| prediction.action)
        .collect())
}

/// Room for the manifest's version, task identity, and braces around its predictions.
const TASK_MANIFEST_OVERHEAD_BYTES: usize = 256;

pub(super) fn validate_task_manifest(manifest: &TaskActionManifest, task: &str) -> Result<()> {
    if manifest.task == task && manifest.validate() {
        Ok(())
    } else {
        bail!("invalid task action manifest")
    }
}

/// Refresh preferred values at the back of the durable LRU, then retire the
/// oldest unprotected history needed to keep the manifest bounded.
///
/// One run's values enter the LRU together, so a later run that has to retire
/// part of them takes them from the front of this run's block. They are placed
/// least valuable first rather than in invocation order, so an overflow costs
/// the compilations that are cheapest to lose, not an arbitrary subset.
pub(super) fn update_task_predictions(
    predictions: Vec<ActionPrediction>,
    updates: &BTreeMap<CacheDigest, ActionPrediction>,
    protected: &BTreeSet<CacheDigest>,
) -> Result<Vec<ActionPrediction>> {
    let updates = retirement_order(updates.values().cloned().collect())?;
    update_task_predictions_in_order(predictions, updates, protected)
}

/// Order one run's predictions so that the first to be retired are those
/// that save the least compiler time for the manifest bytes they occupy.
///
/// A prediction's value is the compiler time its recorded run took, which is
/// what a hit through it saves, and its cost is its share of the byte budget. A
/// C-compile prediction, which lists every header it read, takes about as much
/// room as a large crate's and saves a fraction of the time; a small crate
/// takes almost none. Predictions that record no compiler time, such as build
/// scripts, are kept longest: they are few, and a hit on one can spare a
/// whole tree of compilations behind it. Equal value retires the larger
/// prediction first, then follows invocation order so the result is stable.
pub(super) fn retirement_order(
    predictions: Vec<ActionPrediction>,
) -> Result<Vec<ActionPrediction>> {
    let mut ranked = predictions
        .into_iter()
        .map(|prediction| {
            let bytes = serialized_prediction_bytes(&prediction)? as u128;
            let duration = recorded_compiler_duration(&prediction).map(u128::from);
            Ok((duration, bytes, prediction))
        })
        .collect::<Result<Vec<_>>>()?;
    ranked.sort_by(
        |(left_ns, left_bytes, left), (right_ns, right_bytes, right)| {
            let value = match (left_ns, right_ns) {
                (Some(left_ns), Some(right_ns)) => {
                    (left_ns * right_bytes).cmp(&(right_ns * left_bytes))
                }
                (left_ns, right_ns) => left_ns.is_none().cmp(&right_ns.is_none()),
            };
            value
                .then_with(|| right_bytes.cmp(left_bytes))
                .then_with(|| left.invocation.cmp(&right.invocation))
        },
    );
    Ok(ranked
        .into_iter()
        .map(|(_, _, prediction)| prediction)
        .collect())
}

/// What one prediction adds to a serialized manifest, separator included.
fn serialized_prediction_bytes(prediction: &ActionPrediction) -> Result<usize> {
    Ok(canonical_json(prediction)?.len() + 1)
}

/// Whether a manifest holding `predictions` is close enough to
/// [`MAX_TASK_MANIFEST_BYTES`] that the next run to record something will
/// retire part of it.
pub(super) fn near_task_manifest_byte_budget<'a>(
    predictions: impl Iterator<Item = &'a ActionPrediction> + Clone,
) -> bool {
    let threshold = MAX_TASK_MANIFEST_BYTES - MAX_TASK_MANIFEST_BYTES / 16;
    // Escaping at most doubles a payload, which is JSON text and so holds no
    // raw control character other than whitespace, and the digests and field
    // names around it take a few hundred bytes. That bound settles most
    // manifests without serializing anything.
    let upper_bound: usize = TASK_MANIFEST_OVERHEAD_BYTES
        + predictions
            .clone()
            .map(|prediction| 2 * prediction.payload.len() + prediction.adapter.len() + 512)
            .sum::<usize>();
    if upper_bound < threshold {
        return false;
    }
    TASK_MANIFEST_OVERHEAD_BYTES
        + predictions
            .map(|prediction| serialized_prediction_bytes(prediction).unwrap_or(0))
            .sum::<usize>()
        >= threshold
}

/// Append ordered task prediction updates and keep the manifest bounded.
///
/// `predictions` and `updates` are ordered from oldest to newest. An update
/// replaces any existing prediction for the same invocation and keeps the
/// update's position in the supplied order. If `updates` repeats an invocation,
/// its last value and position win. Invocations in `protected` are not retired;
/// protecting more entries than the manifest limit, or than fit in
/// [`MAX_TASK_MANIFEST_BYTES`], returns an error.
pub fn update_task_predictions_in_order(
    predictions: Vec<ActionPrediction>,
    mut updates: Vec<ActionPrediction>,
    protected: &BTreeSet<CacheDigest>,
) -> Result<Vec<ActionPrediction>> {
    if protected.len() > MAX_TASK_ACTION_PREDICTIONS {
        bail!("this task run contains too many action predictions");
    }
    let mut update_invocations = BTreeSet::new();
    updates = updates
        .into_iter()
        .rev()
        .filter(|prediction| update_invocations.insert(prediction.invocation.clone()))
        .collect();
    updates.reverse();
    let mut predictions: Vec<_> = predictions
        .into_iter()
        .filter(|prediction| !update_invocations.contains(&prediction.invocation))
        .collect();
    predictions.extend(updates);
    let mut excess = predictions
        .len()
        .saturating_sub(MAX_TASK_ACTION_PREDICTIONS);
    let mut kept = Vec::with_capacity(predictions.len() - excess);
    for prediction in predictions {
        if excess > 0 && !protected.contains(&prediction.invocation) {
            excess -= 1;
        } else {
            kept.push(prediction);
        }
    }
    // The count bound alone does not bound the serialized size, because a
    // payload is adapter-defined. The remote reader refuses anything over its
    // own byte limit, so retire the oldest unprotected entries until what is
    // published fits.
    let sizes = kept
        .iter()
        .map(serialized_prediction_bytes)
        .collect::<Result<Vec<_>>>()?;
    let mut total: usize = TASK_MANIFEST_OVERHEAD_BYTES + sizes.iter().sum::<usize>();
    if total > MAX_TASK_MANIFEST_BYTES {
        let mut retained = Vec::with_capacity(kept.len());
        for (prediction, size) in kept.into_iter().zip(sizes) {
            if total > MAX_TASK_MANIFEST_BYTES && !protected.contains(&prediction.invocation) {
                total -= size;
            } else {
                retained.push(prediction);
            }
        }
        if total > MAX_TASK_MANIFEST_BYTES {
            bail!("this task run contains too many action predictions");
        }
        kept = retained;
    }
    Ok(kept)
}

/// Merge two manifest snapshots through the same bounded durable-LRU rule.
///
/// `required` values from the update side win over the base. `fallbacks` win
/// only when the base has no newer value for the invocation. Other overlap is
/// inherited from the base, while update-only history remains eligible for
/// pruning before either kind of preferred value.
pub(super) fn merge_task_manifests(
    task: &str,
    base: TaskActionManifest,
    update: TaskActionManifest,
    required: &BTreeSet<CacheDigest>,
    fallbacks: &BTreeSet<CacheDigest>,
) -> Result<TaskActionManifest> {
    validate_task_manifest(&base, task)?;
    validate_task_manifest(&update, task)?;
    let base_predictions: BTreeMap<_, _> = base
        .predictions
        .iter()
        .map(|prediction| (&prediction.invocation, prediction))
        .collect();
    let updates: Vec<_> = update
        .predictions
        .iter()
        .filter(|prediction| {
            required.contains(&prediction.invocation)
                || (fallbacks.contains(&prediction.invocation)
                    && base_predictions
                        .get(&prediction.invocation)
                        .is_none_or(|base| *base == *prediction))
        })
        .cloned()
        .collect();
    let protected = required
        .iter()
        .cloned()
        .chain(
            updates
                .iter()
                .map(|prediction| prediction.invocation.clone()),
        )
        .collect();
    let mut predictions: Vec<_> = update
        .predictions
        .into_iter()
        .filter(|prediction| !base_predictions.contains_key(&prediction.invocation))
        .collect();
    predictions.extend(base.predictions);
    let predictions = update_task_predictions_in_order(predictions, updates, &protected)?;
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.to_owned(),
        predictions,
    };
    validate_task_manifest(&manifest, task)?;
    Ok(manifest)
}
