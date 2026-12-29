use super::prefetch::recorded_compiler_duration;
use super::{MAX_TASK_ACTION_PREDICTIONS, MAX_TASK_MANIFEST_BYTES, TASK_ACTION_MANIFEST_VERSION};
use crate::{
    ActionPrediction, CacheDigest, DigestAlgorithm, MAX_ACTION_PREDICTION_PAYLOAD,
    TaskActionManifest, canonical_json,
};
use jdx_err::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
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

/// Magic header for the local binary task manifest format.
const TASK_MANIFEST_BIN_MAGIC: &[u8; 4] = b"MBXM";
/// Version of the local binary task manifest container format.
const TASK_MANIFEST_BIN_VERSION: u8 = 1;
/// Header layout: 4-byte magic + 1-byte bin version + 1-byte schema version
/// + 32-byte task identity + 4-byte prediction count.
const TASK_MANIFEST_BIN_HEADER_BYTES: usize = 4 + 1 + 1 + 32 + 4;
/// Trailing BLAKE3 checksum of all preceding bytes.
const TASK_MANIFEST_BIN_CHECKSUM_BYTES: usize = 32;
/// Minimum bytes occupied by one encoded prediction (two digests + u16 adapter
/// length + u32 payload length).
const TASK_MANIFEST_BIN_MIN_PREDICTION_BYTES: usize = (1 + 32 + 8) * 2 + 2 + 4;
const DIGEST_ALG_BLAKE3: u8 = 0;
const DIGEST_ALG_SHA256: u8 = 1;

fn decode_hex_32(hex_str: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut out)
        .map_err(|_| jdx_err::err!("invalid 32-byte hex hash"))?;
    Ok(out)
}

fn encode_digest_bin(buf: &mut Vec<u8>, digest: &CacheDigest) -> Result<()> {
    let alg = match digest.algorithm.as_str() {
        "blake3" => DIGEST_ALG_BLAKE3,
        "sha256" => DIGEST_ALG_SHA256,
        _ => bail!("unsupported digest algorithm in task manifest"),
    };
    let hash = decode_hex_32(&digest.hash)?;
    buf.push(alg);
    buf.extend_from_slice(&hash);
    buf.extend_from_slice(&digest.size.to_le_bytes());
    Ok(())
}

/// Encode a task action manifest into the compact local binary format.
///
/// The binary format avoids outer JSON escaping/unescaping of prediction
/// payloads and appends a BLAKE3 integrity checksum so local loads do not need
/// to re-parse every prediction's JSON payload.
pub fn encode_task_manifest_bin(manifest: &TaskActionManifest) -> Result<Vec<u8>> {
    if manifest.version != TASK_ACTION_MANIFEST_VERSION {
        bail!("unsupported task action manifest version");
    }
    validate_task_identity(&manifest.task)?;
    if manifest.predictions.len() > MAX_TASK_ACTION_PREDICTIONS {
        bail!("task action manifest exceeds prediction limit");
    }
    let task_bytes = decode_hex_32(&manifest.task)?;
    let count: u32 = manifest
        .predictions
        .len()
        .try_into()
        .map_err(|_| jdx_err::err!("task action manifest prediction count overflow"))?;
    let total_bytes = TASK_MANIFEST_BIN_HEADER_BYTES
        + manifest
            .predictions
            .iter()
            .map(|prediction| {
                TASK_MANIFEST_BIN_MIN_PREDICTION_BYTES
                    + prediction.adapter.len()
                    + prediction.payload.len()
            })
            .sum::<usize>()
        + TASK_MANIFEST_BIN_CHECKSUM_BYTES;
    let mut buf = Vec::with_capacity(total_bytes);
    buf.extend_from_slice(TASK_MANIFEST_BIN_MAGIC);
    buf.push(TASK_MANIFEST_BIN_VERSION);
    buf.push(manifest.version);
    buf.extend_from_slice(&task_bytes);
    buf.extend_from_slice(&count.to_le_bytes());
    for prediction in &manifest.predictions {
        encode_digest_bin(&mut buf, &prediction.invocation)?;
        encode_digest_bin(&mut buf, &prediction.action)?;
        let adapter_len: u16 =
            prediction.adapter.len().try_into().map_err(|_| {
                jdx_err::err!("prediction adapter name exceeds binary length limit")
            })?;
        buf.extend_from_slice(&adapter_len.to_le_bytes());
        buf.extend_from_slice(prediction.adapter.as_bytes());
        let payload_len: u32 = prediction
            .payload
            .len()
            .try_into()
            .map_err(|_| jdx_err::err!("prediction payload exceeds binary length limit"))?;
        buf.extend_from_slice(&payload_len.to_le_bytes());
        buf.extend_from_slice(prediction.payload.as_bytes());
    }
    let checksum = blake3::hash(&buf);
    buf.extend_from_slice(checksum.as_bytes());
    Ok(buf)
}

/// Decode and verify a local binary task action manifest for `task`.
pub fn decode_task_manifest_bin(task: &str, bytes: &[u8]) -> Result<TaskActionManifest> {
    validate_task_identity(task)?;
    if bytes.len() < TASK_MANIFEST_BIN_HEADER_BYTES + TASK_MANIFEST_BIN_CHECKSUM_BYTES {
        bail!("truncated binary task action manifest");
    }
    let (body, checksum) = bytes.split_at(bytes.len() - TASK_MANIFEST_BIN_CHECKSUM_BYTES);
    if &body[0..4] != TASK_MANIFEST_BIN_MAGIC {
        bail!("invalid binary task action manifest magic");
    }
    if body[4] != TASK_MANIFEST_BIN_VERSION {
        bail!("unsupported binary task action manifest format version");
    }
    if blake3::hash(body).as_bytes() != checksum {
        bail!("binary task action manifest checksum mismatch");
    }
    let version = body[5];
    if version != TASK_ACTION_MANIFEST_VERSION {
        bail!("invalid task action manifest version");
    }
    let decoded_task = hex::encode(&body[6..38]);
    if decoded_task != task {
        bail!("binary task action manifest task identity mismatch");
    }
    let count = u32::from_le_bytes(body[38..42].try_into().unwrap()) as usize;
    let remaining = body.len() - TASK_MANIFEST_BIN_HEADER_BYTES;
    if count > MAX_TASK_ACTION_PREDICTIONS
        || count.saturating_mul(TASK_MANIFEST_BIN_MIN_PREDICTION_BYTES) > remaining
    {
        bail!("invalid binary task action manifest prediction count");
    }

    let mut cursor = TASK_MANIFEST_BIN_HEADER_BYTES;
    let take = |cursor: &mut usize, len: usize| -> Result<&[u8]> {
        let end = cursor
            .checked_add(len)
            .ok_or_else(|| jdx_err::err!("binary task action manifest offset overflow"))?;
        let slice = body
            .get(*cursor..end)
            .ok_or_else(|| jdx_err::err!("truncated binary task action manifest"))?;
        *cursor = end;
        Ok(slice)
    };

    let decode_blake3_digest = |cursor: &mut usize| -> Result<(CacheDigest, [u8; 32])> {
        let alg = take(cursor, 1)?[0];
        if alg != DIGEST_ALG_BLAKE3 {
            bail!("invalid digest algorithm in binary task action manifest");
        }
        let hash_bytes: [u8; 32] = take(cursor, 32)?.try_into().unwrap();
        let size = u64::from_le_bytes(take(cursor, 8)?.try_into().unwrap());
        Ok((
            CacheDigest {
                algorithm: DigestAlgorithm::Blake3.as_str().to_owned(),
                hash: hex::encode(hash_bytes),
                size,
            },
            hash_bytes,
        ))
    };

    let mut predictions = Vec::with_capacity(count);
    let mut seen_invocations = HashSet::with_capacity(count);
    for _ in 0..count {
        let (invocation, invocation_hash) = decode_blake3_digest(&mut cursor)?;
        if !seen_invocations.insert((invocation_hash, invocation.size)) {
            bail!("duplicate invocation in binary task action manifest");
        }
        let (action, _) = decode_blake3_digest(&mut cursor)?;
        let adapter_len = u16::from_le_bytes(take(&mut cursor, 2)?.try_into().unwrap()) as usize;
        let adapter_bytes = take(&mut cursor, adapter_len)?;
        let adapter = std::str::from_utf8(adapter_bytes)
            .map_err(|_| jdx_err::err!("invalid UTF-8 adapter in binary task action manifest"))?;
        if adapter.is_empty()
            || !adapter
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            bail!("invalid adapter name in binary task action manifest");
        }
        let payload_len = u32::from_le_bytes(take(&mut cursor, 4)?.try_into().unwrap()) as usize;
        if payload_len > MAX_ACTION_PREDICTION_PAYLOAD {
            bail!("prediction payload exceeds limit in binary task action manifest");
        }
        let payload_bytes = take(&mut cursor, payload_len)?;
        let payload = std::str::from_utf8(payload_bytes)
            .map_err(|_| jdx_err::err!("invalid UTF-8 payload in binary task action manifest"))?;
        predictions.push(ActionPrediction {
            invocation,
            action,
            adapter: adapter.to_owned(),
            payload: payload.to_owned(),
        });
    }
    if cursor != body.len() {
        bail!("trailing bytes in binary task action manifest");
    }
    Ok(TaskActionManifest {
        version,
        task: decoded_task,
        predictions,
    })
}

pub(super) fn task_manifest_bin_path_in_dir(dir: &Path, task: &str) -> PathBuf {
    dir.join(format!("{task}.bin"))
}

pub(super) fn task_manifest_json_path_in_dir(dir: &Path, task: &str) -> PathBuf {
    dir.join(format!("{task}.json"))
}

/// Whether a local task manifest file (`.bin` or legacy `.json`) exists for `task`.
pub fn task_manifest_exists(store: &Path, task: &str) -> bool {
    let dir = task_manifest_dir(store);
    task_manifest_bin_path_in_dir(&dir, task).exists()
        || task_manifest_json_path_in_dir(&dir, task).exists()
}

pub(super) fn read_task_manifest_in_dir(
    dir: &Path,
    task: &str,
) -> Result<Option<TaskActionManifest>> {
    validate_task_identity(task)?;
    let bin_path = task_manifest_bin_path_in_dir(dir, task);
    let json_path = task_manifest_json_path_in_dir(dir, task);
    match fs::read(&bin_path) {
        Ok(bytes) => match decode_task_manifest_bin(task, &bytes) {
            Ok(manifest) => return Ok(Some(manifest)),
            Err(bin_error) => {
                // Fall back to a valid legacy JSON manifest if one sits beside
                // a corrupt binary file; otherwise surface the binary error.
                if let Ok(json_bytes) = fs::read(&json_path)
                    && let Ok(manifest) = serde_json::from_slice::<TaskActionManifest>(&json_bytes)
                    && validate_task_manifest(&manifest, task).is_ok()
                {
                    return Ok(Some(manifest));
                }
                return Err(bin_error);
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", bin_path.display()));
        }
    }
    match fs::read(&json_path) {
        Ok(bytes) => {
            let manifest: TaskActionManifest = serde_json::from_slice(&bytes)?;
            validate_task_manifest(&manifest, task)?;
            Ok(Some(manifest))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).wrap_err_with(|| format!("failed to read {}", json_path.display()))
        }
    }
}

/// Read a local task manifest from `store`, preferring the binary format and
/// falling back to legacy JSON.
pub fn read_task_manifest(store: &Path, task: &str) -> Result<Option<TaskActionManifest>> {
    read_task_manifest_in_dir(&task_manifest_dir(store), task)
}

pub(super) fn write_task_manifest_in_dir(dir: &Path, manifest: &TaskActionManifest) -> Result<()> {
    let bytes = encode_task_manifest_bin(manifest)?;
    fs::create_dir_all(dir)?;
    let mut temporary = crate::shared_tempfile_builder().tempfile_in(dir)?;
    temporary.as_file_mut().write_all(&bytes)?;
    temporary.as_file_mut().sync_all()?;
    temporary
        .persist(task_manifest_bin_path_in_dir(dir, &manifest.task))
        .map_err(|error| error.error)?;
    match fs::remove_file(task_manifest_json_path_in_dir(dir, &manifest.task)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
    Ok(())
}

/// Write a local task manifest to `store` in the binary format, removing any
/// superseded legacy `.json` file.
pub fn write_task_manifest(store: &Path, manifest: &TaskActionManifest) -> Result<()> {
    write_task_manifest_in_dir(&task_manifest_dir(store), manifest)
}

fn read_task_manifest_lenient_in_dir(dir: &Path, task: &str) -> Result<Option<TaskActionManifest>> {
    validate_task_identity(task)?;
    let bin_path = task_manifest_bin_path_in_dir(dir, task);
    match fs::read(&bin_path) {
        Ok(bytes) => {
            if let Ok(manifest) = decode_task_manifest_bin(task, &bytes) {
                return Ok(Some(manifest));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", bin_path.display()));
        }
    }
    let json_path = task_manifest_json_path_in_dir(dir, task);
    let bytes = match fs::read(&json_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", json_path.display()));
        }
    };
    let Ok(manifest) = serde_json::from_slice::<TaskActionManifest>(&bytes) else {
        return Ok(None);
    };
    if validate_task_manifest(&manifest, task).is_err() {
        return Ok(None);
    }
    Ok(Some(manifest))
}

/// The action digests a task's prediction manifest recorded.
///
/// Read straight off disk rather than through an agent, because a collector
/// needs the action set of tasks no session is running. A manifest that is
/// missing or no longer parseable yields no actions rather than an error: this
/// is a prediction index, so the worst a thin answer costs is a cold prefetch,
/// or an object collected earlier than it deserved.
pub fn task_manifest_actions(store: &Path, task: &str) -> Result<Vec<CacheDigest>> {
    let Some(manifest) = read_task_manifest_lenient_in_dir(&task_manifest_dir(store), task)? else {
        return Ok(Vec::new());
    };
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
/// `MAX_TASK_MANIFEST_BYTES`, returns an error.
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

/// Whether writing `merged` over `published` would tell a reader anything new.
///
/// Order does not count, and neither does a different measurement of compile
/// time: every build of the same source measures its own.
pub(super) fn adds_task_predictions(
    published: &TaskActionManifest,
    merged: &TaskActionManifest,
) -> bool {
    let published: BTreeMap<_, _> = published
        .predictions
        .iter()
        .map(|prediction| (&prediction.invocation, prediction))
        .collect();
    merged.predictions.iter().any(|prediction| {
        published.get(&prediction.invocation).is_none_or(|known| {
            known.action != prediction.action
                || known.adapter != prediction.adapter
                || (known.payload != prediction.payload
                    && !same_apart_from_measurements(&known.payload, &prediction.payload))
        })
    })
}

/// Compare two JSON object payloads with each measured compile time reduced to
/// whether there is one, so that gaining a first measurement still counts as
/// news. Anything that is not a JSON object only matches byte for byte.
fn same_apart_from_measurements(known: &str, new: &str) -> bool {
    let fields = |payload: &str| {
        let mut fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(payload).ok()?;
        for key in ["compiler_duration_ns", "compiler_cpu_ns"] {
            if let Some(value) = fields.get_mut(key) {
                *value = serde_json::Value::Bool(value.as_u64() != Some(0));
            }
        }
        Some(fields)
    };
    matches!((fields(known), fields(new)), (Some(known), Some(new)) if known == new)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn sample_prediction(seed: &str, adapter: &str, payload: &str) -> ActionPrediction {
        ActionPrediction {
            invocation: CacheDigest::blake3(format!("inv-{seed}").as_bytes()),
            action: CacheDigest::blake3(format!("act-{seed}").as_bytes()),
            adapter: adapter.to_owned(),
            payload: payload.to_owned(),
        }
    }

    fn sample_manifest(task: &str) -> TaskActionManifest {
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.to_owned(),
            predictions: vec![
                sample_prediction(
                    "1",
                    "rustc",
                    r#"{"crate_name":"demo","args":["--edition=2024","\"quoted\""]}"#,
                ),
                sample_prediction("2", "cc-path-binding-v4", r#"{"headers":["a.h","b.h"]}"#),
                sample_prediction("3", "build-script", r#"{"out_dir":"target/build"}"#),
            ],
        }
    }

    #[test]
    fn only_new_information_is_worth_a_manifest_write() {
        let task = "e".repeat(64);
        let published = TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![
                sample_prediction(
                    "1",
                    "rustc",
                    r#"{"compiler_cpu_ns":0,"compiler_duration_ns":5}"#,
                ),
                sample_prediction("2", "other", "not JSON"),
            ],
        };
        let adds = |edit: &dyn Fn(&mut Vec<ActionPrediction>)| {
            let mut merged = published.clone();
            edit(&mut merged.predictions);
            adds_task_predictions(&published, &merged)
        };
        let payload = |index: usize, payload: &'static str| {
            move |predictions: &mut Vec<ActionPrediction>| {
                predictions[index].payload = payload.into();
            }
        };

        assert!(!adds(&|predictions| predictions.reverse()));
        assert!(!adds(&|predictions| predictions.truncate(1)));
        assert!(!adds(&payload(
            0,
            r#"{"compiler_cpu_ns":0,"compiler_duration_ns":9}"#
        )));
        // A first measurement and a new field are both news.
        assert!(adds(&payload(
            0,
            r#"{"compiler_cpu_ns":3,"compiler_duration_ns":5}"#
        )));
        assert!(adds(&payload(
            0,
            r#"{"compiler_cpu_ns":0,"compiler_duration_ns":5,"prefetch_group":"a"}"#
        )));
        assert!(adds(&payload(1, "still not JSON")));
        assert!(adds(&|predictions| {
            predictions[0].action = CacheDigest::blake3(b"another action");
        }));
        assert!(adds(&|predictions| {
            predictions.push(sample_prediction("3", "rustc", "{}"));
        }));
    }

    #[test]
    fn binary_manifest_round_trips_identically() {
        let task = "a".repeat(64);
        let manifest = sample_manifest(&task);
        let encoded = encode_task_manifest_bin(&manifest).unwrap();
        let decoded = decode_task_manifest_bin(&task, &encoded).unwrap();
        assert_eq!(decoded, manifest);
    }

    #[test]
    fn binary_manifest_rejects_corruption_and_truncation() {
        let task = "b".repeat(64);
        let manifest = sample_manifest(&task);
        let encoded = encode_task_manifest_bin(&manifest).unwrap();

        // Truncated at various points
        for cut in [0, 4, 41, 42, encoded.len() / 2, encoded.len() - 1] {
            assert!(
                decode_task_manifest_bin(&task, &encoded[..cut]).is_err(),
                "expected error for truncation at {cut}"
            );
        }

        // Single bit flip in body
        let mut flipped_body = encoded.clone();
        flipped_body[50] ^= 0x01;
        assert!(decode_task_manifest_bin(&task, &flipped_body).is_err());

        // Single bit flip in checksum
        let mut flipped_checksum = encoded.clone();
        let last = flipped_checksum.len() - 1;
        flipped_checksum[last] ^= 0x80;
        assert!(decode_task_manifest_bin(&task, &flipped_checksum).is_err());

        // Wrong magic
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(decode_task_manifest_bin(&task, &bad_magic).is_err());

        // Wrong task identity
        let other_task = "c".repeat(64);
        assert!(decode_task_manifest_bin(&other_task, &encoded).is_err());

        // Trailing bytes (even with recomputed checksum)
        let body_len = encoded.len() - TASK_MANIFEST_BIN_CHECKSUM_BYTES;
        let mut with_trailing = encoded[..body_len].to_vec();
        with_trailing.push(0x42);
        let checksum = blake3::hash(&with_trailing);
        with_trailing.extend_from_slice(checksum.as_bytes());
        assert!(decode_task_manifest_bin(&task, &with_trailing).is_err());

        // Duplicate invocation
        let dup = sample_prediction("dup", "rustc", "{}");
        let dup_manifest = TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![dup.clone(), dup],
        };
        let dup_encoded = encode_task_manifest_bin(&dup_manifest).unwrap();
        assert!(decode_task_manifest_bin(&task, &dup_encoded).is_err());
    }

    #[test]
    fn store_reads_legacy_json_and_upgrades_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let task = "d".repeat(64);
        let manifest = sample_manifest(&task);
        let manifest_dir = task_manifest_dir(dir.path());
        fs::create_dir_all(&manifest_dir).unwrap();
        let json_path = task_manifest_json_path_in_dir(&manifest_dir, &task);
        let bin_path = task_manifest_bin_path_in_dir(&manifest_dir, &task);
        fs::write(&json_path, canonical_json(&manifest).unwrap()).unwrap();

        // Transparently reads legacy JSON when .bin is absent
        assert!(task_manifest_exists(dir.path(), &task));
        assert_eq!(
            read_task_manifest(dir.path(), &task).unwrap(),
            Some(manifest.clone())
        );
        assert_eq!(
            task_manifest_actions(dir.path(), &task).unwrap(),
            manifest
                .predictions
                .iter()
                .map(|p| p.action.clone())
                .collect::<Vec<_>>()
        );

        // Writing writes .bin and removes legacy .json
        write_task_manifest(dir.path(), &manifest).unwrap();
        assert!(bin_path.is_file());
        assert!(!json_path.exists());
        assert_eq!(
            read_task_manifest(dir.path(), &task).unwrap(),
            Some(manifest)
        );
    }

    #[test]
    fn corrupt_bin_falls_back_to_valid_legacy_json_or_errors() {
        let dir = tempfile::tempdir().unwrap();
        let task = "e".repeat(64);
        let manifest = sample_manifest(&task);
        let manifest_dir = task_manifest_dir(dir.path());
        fs::create_dir_all(&manifest_dir).unwrap();
        let json_path = task_manifest_json_path_in_dir(&manifest_dir, &task);
        let bin_path = task_manifest_bin_path_in_dir(&manifest_dir, &task);

        // Corrupt .bin with valid .json alongside falls back to .json
        fs::write(&bin_path, b"corrupt binary").unwrap();
        fs::write(&json_path, canonical_json(&manifest).unwrap()).unwrap();
        assert_eq!(
            read_task_manifest(dir.path(), &task).unwrap(),
            Some(manifest.clone())
        );
        assert_eq!(
            task_manifest_actions(dir.path(), &task).unwrap().len(),
            manifest.predictions.len()
        );

        // Corrupt .bin alone errors on strict read and yields empty on lenient actions read
        fs::remove_file(&json_path).unwrap();
        assert!(read_task_manifest(dir.path(), &task).is_err());
        assert!(task_manifest_actions(dir.path(), &task).unwrap().is_empty());
    }

    #[test]
    #[ignore = "local real-manifest benchmark; set MBX_BENCH_MANIFEST to a .json manifest path"]
    fn benchmark_real_manifest_json_vs_bin() {
        let source = std::env::var("MBX_BENCH_MANIFEST")
            .expect("set MBX_BENCH_MANIFEST to a real task-manifest .json path");
        let source_path = PathBuf::from(&source);
        let task = source_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("manifest filename must be <task>.json")
            .to_owned();
        let raw_json = fs::read(&source_path).expect("failed to read source manifest");

        let dir = tempfile::tempdir().unwrap();
        let json_store = dir.path().join("json-store");
        let bin_store = dir.path().join("bin-store");
        let json_dir = task_manifest_dir(&json_store);
        fs::create_dir_all(&json_dir).unwrap();
        fs::write(task_manifest_json_path_in_dir(&json_dir, &task), &raw_json).unwrap();

        let iterations = 10usize;
        let mut json_load_times = Vec::with_capacity(iterations);
        let mut parsed = None;
        for _ in 0..iterations {
            let start = Instant::now();
            let manifest = read_task_manifest(&json_store, &task).unwrap().unwrap();
            json_load_times.push(start.elapsed());
            parsed = Some(manifest);
        }
        let manifest = parsed.unwrap();

        let mut json_save_times = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = Instant::now();
            let bytes = canonical_json(&manifest).unwrap();
            let mut tmp = crate::shared_tempfile_builder()
                .tempfile_in(&json_dir)
                .unwrap();
            tmp.as_file_mut().write_all(&bytes).unwrap();
            tmp.as_file_mut().sync_all().unwrap();
            tmp.persist(task_manifest_json_path_in_dir(&json_dir, &task))
                .unwrap();
            json_save_times.push(start.elapsed());
        }

        let mut bin_save_times = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = Instant::now();
            write_task_manifest(&bin_store, &manifest).unwrap();
            bin_save_times.push(start.elapsed());
        }
        let bin_bytes = fs::metadata(task_manifest_bin_path_in_dir(
            &task_manifest_dir(&bin_store),
            &task,
        ))
        .unwrap()
        .len();

        let mut bin_load_times = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = Instant::now();
            let loaded = read_task_manifest(&bin_store, &task).unwrap().unwrap();
            bin_load_times.push(start.elapsed());
            assert_eq!(loaded.predictions.len(), manifest.predictions.len());
        }
        let loaded = read_task_manifest(&bin_store, &task).unwrap().unwrap();
        assert_eq!(loaded, manifest);

        json_load_times.sort_unstable();
        json_save_times.sort_unstable();
        bin_load_times.sort_unstable();
        bin_save_times.sort_unstable();
        let mid = iterations / 2;
        eprintln!(
            "predictions: {}\n\
             json size:   {} bytes\n\
             bin size:    {} bytes\n\
             json load:   {:?} (median of {iterations})\n\
             bin load:    {:?} (median of {iterations})\n\
             json save:   {:?} (median of {iterations})\n\
             bin save:    {:?} (median of {iterations})",
            manifest.predictions.len(),
            raw_json.len(),
            bin_bytes,
            json_load_times[mid],
            bin_load_times[mid],
            json_save_times[mid],
            bin_save_times[mid],
        );
    }
}
