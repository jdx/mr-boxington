//! The file-digest ledger a checkout carries from one session to the next.
//!
//! Within a session the cache agent remembers the digest of every file a shim
//! hashed, keyed by the strongest stable identity its filesystem supplies, so
//! a dependency rlib is read once however many crates link it. The
//! agent exits with the build, and without this file the next session would
//! start from nothing: the crate being edited would read every one of its
//! unchanged dependencies again before it could look anything up, a gigabyte
//! of rlibs for a large binary. Persisting the ledger beside the checkout's
//! other private state makes that first lookup as cheap as the second.
//!
//! Every entry is still checked against the disk before it answers, so a
//! stale file here costs one hash and nothing else; the ledger is a shortcut,
//! never a dependency, and every failure in this module degrades to an empty
//! one.

use eyre::{Context, Result};
use mbx_cache_core::{
    CacheDigest, FileDigestScope, FileIdentity, FileObjectIdentity, RecordedFileDigest,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LEDGER_FILE: &str = "file-digests.bin";
const LEGACY_LEDGER_FILE: &str = "file-digests.json";

const LEDGER_MAGIC: [u8; 4] = *b"MBXL";
/// Version 4 drops ledgers written before digests recorded within a timestamp
/// tick of the file's last write were withheld: those could hold a digest for
/// bytes a later same-tick write replaced.
const LEGACY_JSON_LEDGER_VERSION: u8 = 4;
/// Version 5 encodes the ledger in a compact binary format (`file-digests.bin`).
const LEGACY_BINARY_LEDGER_VERSION: u8 = 5;
/// Version 6 embeds a 16-byte host boot tag in the header so persisted CAS
/// blob entries are atomically bound to the boot that verified them.
/// Version 5 binary ledgers and version 4 JSON ledgers (`file-digests.json`)
/// are still read as fallbacks (without a boot tag) and migrate on next save.
const LEDGER_VERSION: u8 = 6;

const HEADER_LEN: usize = 12 + 16;
const MIN_RECORD_BYTES: usize = 1 + 4 + 8 + 12 + 8;

#[cfg(unix)]
const NATIVE_PATH_ENCODING: u8 = 1;
#[cfg(windows)]
const NATIVE_PATH_ENCODING: u8 = 2;
#[cfg(not(any(unix, windows)))]
const NATIVE_PATH_ENCODING: u8 = 3;

const FLAG_SCOPE_CC_INPUT: u8 = 1 << 0;
const FLAG_HAS_CHANGED: u8 = 1 << 1;
const FLAG_HAS_OBJECT: u8 = 1 << 2;
const FLAG_MODIFIED_BEFORE_EPOCH: u8 = 1 << 3;
const FLAG_DIGEST_SIZE_DIFFERS: u8 = 1 << 4;
const FLAG_ALGO_MASK: u8 = 0b11 << 5;
const FLAG_ALGO_BLAKE3: u8 = 0b00 << 5;
const FLAG_ALGO_SHA256: u8 = 0b01 << 5;
const FLAG_ALGO_OTHER: u8 = 0b10 << 5;
const FLAG_RESERVED: u8 = 1 << 7;

/// Entries kept on disk. Far above what a workspace and its dependency
/// graph name, and a bound on a checkout that keeps renaming its outputs.
const MAX_PERSISTED_ENTRIES: usize = 256 * 1024;

/// Above this many entries, a save checks each one's file still exists and
/// drops the ones whose file is gone. Below it the check is skipped: it costs
/// a stat per entry on every build, and an entry for a vanished file is only
/// dead weight, never a wrong answer, since the identity it answers under
/// can no longer match anything. A checkout that keeps renaming its outputs
/// therefore grows to this size once, is swept back down, and repeats.
const SWEEP_ABOVE_ENTRIES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct LegacyLedger {
    version: u8,
    entries: Vec<LegacyLedgerEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct LegacyLedgerEntry {
    scope: FileDigestScope,
    file: FileIdentity,
    digest: CacheDigest,
}

impl LegacyLedgerEntry {
    fn into_record(self) -> (FileDigestScope, RecordedFileDigest) {
        (
            self.scope,
            RecordedFileDigest {
                file: self.file,
                digest: self.digest,
            },
        )
    }
}

/// Where a checkout's ledger lives, inside its private state directory.
pub(crate) fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(LEDGER_FILE)
}

fn legacy_path(state_dir: &Path) -> PathBuf {
    state_dir.join(LEGACY_LEDGER_FILE)
}

/// What the ledger file looked like at one moment: enough to tell whether
/// another session has written it since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// The ledger file's current stamp, or nothing where there is no file.
pub(crate) fn stamp(state_dir: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path(state_dir)).ok()?;
    Some(Stamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// The entries an earlier session left in `state_dir`, or nothing.
///
/// A ledger this version cannot read is no ledger: the cost is rehashing what
/// one session would have hashed anyway.
pub(crate) fn load(state_dir: &Path) -> Vec<(FileDigestScope, RecordedFileDigest)> {
    read_entries_for_boot(state_dir, None).unwrap_or_default()
}

/// Load the ledger for a build session, discarding persisted CAS blob entries
/// whenever the snapshot's embedded host boot tag does not match the current
/// boot (or is unavailable).
///
/// Local CAS blobs are published by rename without `fsync`, so a power-loss
/// crash could leave an unsynced blob damaged while preserving its size,
/// inode, and timestamps. Any crash changes the host boot ID, so binding the
/// boot tag atomically in the ledger header and dropping persisted CAS entries
/// across boots ensures damaged blobs are re-verified in full while still
/// avoiding re-hashing unchanged CAS blobs within the same boot.
pub(crate) fn load_for_boot(
    state_dir: &Path,
    cas_dir: &Path,
) -> Vec<(FileDigestScope, RecordedFileDigest)> {
    read_entries_for_boot(state_dir, Some(cas_dir)).unwrap_or_default()
}

fn current_boot_tag() -> Option<[u8; 16]> {
    #[cfg(target_os = "linux")]
    {
        static BOOT_TAG: std::sync::OnceLock<Option<[u8; 16]>> = std::sync::OnceLock::new();
        *BOOT_TAG.get_or_init(|| {
            let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
            let trimmed = id.trim();
            if trimmed.is_empty() {
                return None;
            }
            let digest = blake3::hash(trimmed.as_bytes());
            let mut tag = [0u8; 16];
            tag.copy_from_slice(&digest.as_bytes()[..16]);
            (tag != [0u8; 16]).then_some(tag)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Leave `entries` in `state_dir` for the next session.
///
/// Merged with whatever is there now rather than replacing it: two sessions
/// in one checkout can run at once, and the one to finish second would
/// otherwise discard everything the first learned. Where both have an entry
/// for a path this session's wins, which is safe either way because an entry
/// answers only while its identity still matches the file. Entries whose file
/// is gone are dropped here, once per session, so a checkout that keeps
/// rebuilding its outputs under new names does not carry every old name
/// forever.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn save(
    state_dir: &Path,
    entries: Vec<(FileDigestScope, RecordedFileDigest)>,
    loaded: Option<Stamp>,
) -> Result<usize> {
    save_sweeping_above_for_boot(state_dir, None, entries, loaded, SWEEP_ABOVE_ENTRIES)
}

/// Like [`save`], dropping any old-boot CAS entries when merging with a
/// concurrent ledger snapshot so stale CAS rows are never re-stamped under
/// the current boot tag.
pub(crate) fn save_for_boot(
    state_dir: &Path,
    cas_dir: &Path,
    entries: Vec<(FileDigestScope, RecordedFileDigest)>,
    loaded: Option<Stamp>,
) -> Result<usize> {
    save_sweeping_above_for_boot(
        state_dir,
        Some(cas_dir),
        entries,
        loaded,
        SWEEP_ABOVE_ENTRIES,
    )
}

#[cfg(test)]
fn save_sweeping_above(
    state_dir: &Path,
    entries: Vec<(FileDigestScope, RecordedFileDigest)>,
    loaded: Option<Stamp>,
    sweep_above: usize,
) -> Result<usize> {
    save_sweeping_above_for_boot(state_dir, None, entries, loaded, sweep_above)
}

fn save_sweeping_above_for_boot(
    state_dir: &Path,
    cas_dir: Option<&Path>,
    entries: Vec<(FileDigestScope, RecordedFileDigest)>,
    loaded: Option<Stamp>,
    sweep_above: usize,
) -> Result<usize> {
    let path = path(state_dir);
    // A session that seeded itself from this file, and finds it as it left
    // it, already holds everything in it: the merge is for the session that
    // was not alone.
    let unchanged = loaded.is_some() && loaded == stamp(state_dir);
    let merged: Vec<(FileDigestScope, RecordedFileDigest)> = if unchanged {
        // The agent's ledger is already keyed by scope and path, so there is
        // nothing to merge and no map to build.
        entries
    } else {
        let mut merged: BTreeMap<(FileDigestScope, PathBuf), RecordedFileDigest> =
            read_entries_for_boot(state_dir, cas_dir)
                .unwrap_or_default()
                .into_iter()
                .map(|(scope, record)| ((scope, record.file.path.clone()), record))
                .collect();
        for (scope, record) in entries {
            merged.insert((scope, record.file.path.clone()), record);
        }
        merged
            .into_iter()
            .map(|((scope, _), record)| (scope, record))
            .collect()
    };
    let sweep = merged.len() > sweep_above;
    let mut entries = merged
        .into_iter()
        .filter(|(_, record)| !sweep || record.file.path.is_file())
        .collect::<Vec<_>>();
    if entries.len() > MAX_PERSISTED_ENTRIES {
        // Nothing here says which entries matter more, so the newest write is
        // simply the one that has to fit: keep what sorts last, which for
        // outputs in one target directory is the most recently named.
        entries.sort_by(|(a_scope, a), (b_scope, b)| {
            a_scope
                .cmp(b_scope)
                .then_with(|| a.file.path.cmp(&b.file.path))
        });
        entries.drain(..entries.len() - MAX_PERSISTED_ENTRIES);
    }
    let count = entries.len();
    let bytes = encode_binary(&entries, current_boot_tag())?;
    crate::util::write_advisory(&path, &bytes)
        .wrap_err_with(|| format!("failed to write the file-digest ledger {}", path.display()))?;
    Ok(count)
}

fn read_entries_for_boot(
    state_dir: &Path,
    cas_dir: Option<&Path>,
) -> Option<Vec<(FileDigestScope, RecordedFileDigest)>> {
    let (boot_tag, mut entries) = match std::fs::read(path(state_dir)) {
        Ok(bytes) => decode_binary(&bytes)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            (None, read_legacy_json(&legacy_path(state_dir))?)
        }
        Err(_) => return None,
    };
    if let Some(cas_dir) = cas_dir {
        let boot_matches = boot_tag.is_some() && boot_tag == current_boot_tag();
        if !boot_matches {
            entries.retain(|(_, record)| !record.file.path.starts_with(cas_dir));
        }
    }
    Some(entries)
}

fn read_legacy_json(path: &Path) -> Option<Vec<(FileDigestScope, RecordedFileDigest)>> {
    let bytes = std::fs::read(path).ok()?;
    let ledger = serde_json::from_slice::<LegacyLedger>(&bytes).ok()?;
    (ledger.version == LEGACY_JSON_LEDGER_VERSION).then(|| {
        ledger
            .entries
            .into_iter()
            .map(LegacyLedgerEntry::into_record)
            .collect()
    })
}

fn encode_binary(
    entries: &[(FileDigestScope, RecordedFileDigest)],
    boot_tag: Option<[u8; 16]>,
) -> Result<Vec<u8>> {
    let count = u32::try_from(entries.len()).wrap_err("ledger entry count exceeds u32")?;
    let mut out = Vec::with_capacity(HEADER_LEN + entries.len().saturating_mul(240));
    out.extend_from_slice(&LEDGER_MAGIC);
    out.push(LEDGER_VERSION);
    out.push(NATIVE_PATH_ENCODING);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&boot_tag.unwrap_or([0u8; 16]));

    for (scope, record) in entries {
        let mut flags = 0u8;
        if *scope == FileDigestScope::CcInput {
            flags |= FLAG_SCOPE_CC_INPUT;
        }
        if record.file.changed.is_some() {
            flags |= FLAG_HAS_CHANGED;
        }
        if record.file.object.is_some() {
            flags |= FLAG_HAS_OBJECT;
        }
        let (mod_secs, mod_nanos) = match record.file.modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => (duration.as_secs(), duration.subsec_nanos()),
            Err(error) => {
                flags |= FLAG_MODIFIED_BEFORE_EPOCH;
                let duration = error.duration();
                (duration.as_secs(), duration.subsec_nanos())
            }
        };
        if record.digest.size != record.file.len {
            flags |= FLAG_DIGEST_SIZE_DIFFERS;
        }

        let raw_hash = match record.digest.algorithm.as_str() {
            "blake3" => decode_hex_32(&record.digest.hash).map(|raw| (FLAG_ALGO_BLAKE3, raw)),
            "sha256" => decode_hex_32(&record.digest.hash).map(|raw| (FLAG_ALGO_SHA256, raw)),
            _ => None,
        };
        if let Some((algo_flag, _)) = raw_hash {
            flags |= algo_flag;
        } else {
            flags |= FLAG_ALGO_OTHER;
        }

        out.push(flags);
        encode_path(&record.file.path, &mut out)?;
        out.extend_from_slice(&record.file.len.to_le_bytes());
        out.extend_from_slice(&mod_secs.to_le_bytes());
        out.extend_from_slice(&mod_nanos.to_le_bytes());

        if let Some((c0, c1)) = record.file.changed {
            out.extend_from_slice(&c0.to_le_bytes());
            out.extend_from_slice(&c1.to_le_bytes());
        }
        if let Some(object) = &record.file.object {
            out.extend_from_slice(&object.device_major.to_le_bytes());
            out.extend_from_slice(&object.device_minor.to_le_bytes());
            out.extend_from_slice(&object.mount_id.to_le_bytes());
            out.extend_from_slice(&object.inode.to_le_bytes());
        }

        if let Some((_, raw)) = raw_hash {
            out.extend_from_slice(&raw);
        } else {
            encode_bytes(record.digest.algorithm.as_bytes(), &mut out)?;
            encode_bytes(record.digest.hash.as_bytes(), &mut out)?;
        }
        if record.digest.size != record.file.len {
            out.extend_from_slice(&record.digest.size.to_le_bytes());
        }
    }

    Ok(out)
}

type DecodedLedger = (Option<[u8; 16]>, Vec<(FileDigestScope, RecordedFileDigest)>);

fn decode_binary(bytes: &[u8]) -> Option<DecodedLedger> {
    let mut reader = Reader::new(bytes);
    if reader.take_array::<4>()? != LEDGER_MAGIC {
        return None;
    }
    let version = reader.read_u8()?;
    if version != LEDGER_VERSION && version != LEGACY_BINARY_LEDGER_VERSION {
        return None;
    }
    let path_encoding = reader.read_u8()?;
    if path_encoding != NATIVE_PATH_ENCODING {
        return None;
    }
    if reader.take_array::<2>()? != [0, 0] {
        return None;
    }

    let count = reader.read_u32()? as usize;
    let boot_tag = if version == LEDGER_VERSION {
        let tag = reader.take_array::<16>()?;
        (tag != [0u8; 16]).then_some(tag)
    } else {
        None
    };
    if count > MAX_PERSISTED_ENTRIES || count > reader.remaining() / MIN_RECORD_BYTES {
        return None;
    }

    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let flags = reader.read_u8()?;
        if flags & FLAG_RESERVED != 0 {
            return None;
        }
        let scope = if flags & FLAG_SCOPE_CC_INPUT != 0 {
            FileDigestScope::CcInput
        } else {
            FileDigestScope::Content
        };

        let path = decode_path(&mut reader)?;
        let len = reader.read_u64()?;
        let mod_secs = reader.read_u64()?;
        let mod_nanos = reader.read_u32()?;
        if mod_nanos >= 1_000_000_000 {
            return None;
        }
        let duration = Duration::new(mod_secs, mod_nanos);
        let modified = if flags & FLAG_MODIFIED_BEFORE_EPOCH != 0 {
            UNIX_EPOCH.checked_sub(duration)?
        } else {
            UNIX_EPOCH.checked_add(duration)?
        };

        let changed = if flags & FLAG_HAS_CHANGED != 0 {
            Some((reader.read_i64()?, reader.read_i64()?))
        } else {
            None
        };
        let object = if flags & FLAG_HAS_OBJECT != 0 {
            Some(FileObjectIdentity {
                device_major: reader.read_u32()?,
                device_minor: reader.read_u32()?,
                mount_id: reader.read_u64()?,
                inode: reader.read_u64()?,
            })
        } else {
            None
        };

        let (algorithm, hash) = match flags & FLAG_ALGO_MASK {
            FLAG_ALGO_BLAKE3 => {
                let raw = reader.take_array::<32>()?;
                ("blake3".to_owned(), encode_hex_32(&raw))
            }
            FLAG_ALGO_SHA256 => {
                let raw = reader.take_array::<32>()?;
                ("sha256".to_owned(), encode_hex_32(&raw))
            }
            FLAG_ALGO_OTHER => {
                let algo_len = reader.read_u32()? as usize;
                let algo_bytes = reader.take(algo_len)?;
                let algorithm = std::str::from_utf8(algo_bytes).ok()?.to_owned();
                let hash_len = reader.read_u32()? as usize;
                let hash_bytes = reader.take(hash_len)?;
                let hash = std::str::from_utf8(hash_bytes).ok()?.to_owned();
                (algorithm, hash)
            }
            _ => return None,
        };
        let size = if flags & FLAG_DIGEST_SIZE_DIFFERS != 0 {
            reader.read_u64()?
        } else {
            len
        };

        entries.push((
            scope,
            RecordedFileDigest {
                file: FileIdentity {
                    path,
                    len,
                    modified,
                    changed,
                    object,
                },
                digest: CacheDigest {
                    algorithm,
                    hash,
                    size,
                },
            },
        ));
    }

    reader.is_empty().then_some((boot_tag, entries))
}

fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let len = u32::try_from(bytes.len()).wrap_err("ledger field exceeds u32 length")?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_path(path: &Path, out: &mut Vec<u8>) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        encode_bytes(path.as_os_str().as_bytes(), out)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        let byte_len = units
            .len()
            .checked_mul(2)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| eyre::eyre!("ledger path exceeds u32 byte length"))?;
        out.extend_from_slice(&byte_len.to_le_bytes());
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let text = path
            .to_str()
            .ok_or_else(|| eyre::eyre!("non-UTF-8 path in ledger"))?;
        encode_bytes(text.as_bytes(), out)
    }
}

fn decode_path(reader: &mut Reader<'_>) -> Option<PathBuf> {
    let byte_len = reader.read_u32()? as usize;
    let raw = reader.take(byte_len)?;
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(raw)))
    }
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let (pairs, remainder) = raw.as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        Some(PathBuf::from(OsString::from_wide(&units)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Some(PathBuf::from(std::str::from_utf8(raw).ok()?))
    }
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 64];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    std::str::from_utf8(&out)
        .expect("hex bytes are always valid ASCII")
        .to_owned()
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn remaining(&self) -> usize {
        self.bytes.len()
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < len {
            return None;
        }
        let (head, tail) = self.bytes.split_at(len);
        self.bytes = tail;
        Some(head)
    }

    fn take_array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn read_u8(&mut self) -> Option<u8> {
        Some(self.take_array::<1>()?[0])
    }

    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take_array::<4>()?))
    }

    fn read_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take_array::<8>()?))
    }

    fn read_i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take_array::<8>()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mbx_cache_core::{CacheDigest, FileIdentity, FileObjectIdentity};

    fn record(path: &Path) -> RecordedFileDigest {
        let metadata = std::fs::metadata(path).unwrap();
        RecordedFileDigest {
            file: FileIdentity::describe(path, &metadata).unwrap(),
            digest: CacheDigest::blake3_file(path).unwrap(),
        }
    }

    #[test]
    fn a_saved_ledger_loads_back_without_entries_for_vanished_files() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let kept = files.path().join("libkept.rlib");
        let gone = files.path().join("libgone.rlib");
        std::fs::write(&kept, b"kept").unwrap();
        std::fs::write(&gone, b"gone").unwrap();
        let entries = vec![
            (FileDigestScope::Content, record(&kept)),
            (FileDigestScope::CcInput, record(&gone)),
        ];
        std::fs::remove_file(&gone).unwrap();

        assert_eq!(
            save_sweeping_above(state.path(), entries.clone(), None, 0).unwrap(),
            1
        );
        assert_eq!(load(state.path()), vec![entries[0].clone()]);
    }

    #[test]
    fn saving_merges_with_what_another_session_left() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let theirs = files.path().join("libtheirs.rlib");
        let shared = files.path().join("libshared.rlib");
        std::fs::write(&theirs, b"theirs").unwrap();
        std::fs::write(&shared, b"shared").unwrap();
        let stale_shared = RecordedFileDigest {
            digest: CacheDigest::blake3(b"an older shared"),
            ..record(&shared)
        };
        save(
            state.path(),
            vec![
                (FileDigestScope::Content, record(&theirs)),
                (FileDigestScope::Content, stale_shared),
            ],
            None,
        )
        .unwrap();

        let ours = record(&shared);
        assert_eq!(
            save(
                state.path(),
                vec![(FileDigestScope::Content, ours.clone())],
                None
            )
            .unwrap(),
            2
        );
        let loaded = load(state.path());
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains(&(FileDigestScope::Content, record(&theirs))));
        assert!(loaded.contains(&(FileDigestScope::Content, ours)));
    }

    #[test]
    fn saving_a_loaded_ledger_keeps_another_sessions_new_entries() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let first = files.path().join("libfirst.rlib");
        let second = files.path().join("libsecond.rlib");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let first = (FileDigestScope::Content, record(&first));
        let second = (FileDigestScope::Content, record(&second));
        save(state.path(), vec![first.clone()], None).unwrap();
        let entries = load(state.path());
        let loaded = stamp(state.path());
        assert!(loaded.is_some());

        save(state.path(), vec![second.clone()], None).unwrap();
        // The added entry changes length even within a filesystem timestamp tick.
        assert_ne!(loaded, stamp(state.path()));
        assert_eq!(save(state.path(), entries, loaded).unwrap(), 2);
        let merged = load(state.path());
        assert!(merged.contains(&first));
        assert!(merged.contains(&second));
    }

    #[test]
    fn an_unreadable_or_foreign_ledger_is_an_empty_one() {
        let state = tempfile::tempdir().unwrap();
        assert!(load(state.path()).is_empty());

        // Garbage bytes in binary ledger
        std::fs::write(path(state.path()), b"not binary ledger").unwrap();
        assert!(load(state.path()).is_empty());

        // Wrong version in binary ledger
        let mut wrong_ver = encode_binary(&[], None).unwrap();
        wrong_ver[4] = 99;
        std::fs::write(path(state.path()), &wrong_ver).unwrap();
        assert!(load(state.path()).is_empty());

        // Wrong path encoding in binary ledger
        let mut wrong_enc = encode_binary(&[], None).unwrap();
        wrong_enc[5] = 0;
        std::fs::write(path(state.path()), &wrong_enc).unwrap();
        assert!(load(state.path()).is_empty());

        // Claimed huge entry count in tiny file (must not OOM)
        let mut huge_count = encode_binary(&[], None).unwrap();
        huge_count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(path(state.path()), &huge_count).unwrap();
        assert!(load(state.path()).is_empty());

        // Trailing garbage bytes after a valid ledger
        let mut trailing = encode_binary(&[], None).unwrap();
        trailing.push(0x42);
        std::fs::write(path(state.path()), &trailing).unwrap();
        assert!(load(state.path()).is_empty());

        // Foreign JSON versions when binary file is absent
        std::fs::remove_file(path(state.path())).unwrap();
        std::fs::write(legacy_path(state.path()), b"not json").unwrap();
        assert!(load(state.path()).is_empty());
        std::fs::write(legacy_path(state.path()), br#"{"version":2,"entries":[]}"#).unwrap();
        assert!(load(state.path()).is_empty());
        std::fs::write(legacy_path(state.path()), br#"{"version":99,"entries":[]}"#).unwrap();
        assert!(load(state.path()).is_empty());
    }

    #[test]
    fn truncated_binary_ledger_degrades_to_empty() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let file = files.path().join("libtrunc.rlib");
        std::fs::write(&file, b"truncation test").unwrap();
        let entry = (FileDigestScope::Content, record(&file));
        let encoded = encode_binary(&[entry], None).unwrap();

        for cut in 0..encoded.len() {
            std::fs::write(path(state.path()), &encoded[..cut]).unwrap();
            assert!(
                load(state.path()).is_empty(),
                "expected empty ledger when truncated to {cut} of {} bytes",
                encoded.len()
            );
        }
    }

    #[test]
    fn binary_round_trip_preserves_all_variants() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let normal = files.path().join("libnormal.rlib");
        std::fs::write(&normal, b"normal content").unwrap();

        let pre_epoch = RecordedFileDigest {
            file: FileIdentity {
                path: files.path().join("pre-epoch.c"),
                len: 42,
                modified: UNIX_EPOCH - Duration::new(123, 456_789),
                changed: None,
                object: None,
            },
            digest: CacheDigest {
                algorithm: "sha256".to_owned(),
                hash: "0123456789abcdef".repeat(4),
                size: 99,
            },
        };
        let custom_algo = RecordedFileDigest {
            file: FileIdentity {
                path: files.path().join("custom.o"),
                len: 10,
                modified: UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
                changed: Some((-10, 500)),
                object: Some(FileObjectIdentity {
                    device_major: 1,
                    device_minor: 2,
                    mount_id: 3,
                    inode: 4,
                }),
            },
            digest: CacheDigest {
                algorithm: "custom-hash".to_owned(),
                hash: "ABCDEF".to_owned(),
                size: 10,
            },
        };

        let entries = vec![
            (FileDigestScope::Content, record(&normal)),
            (FileDigestScope::CcInput, pre_epoch),
            (FileDigestScope::Content, custom_algo),
        ];

        assert_eq!(save(state.path(), entries.clone(), None).unwrap(), 3);
        assert!(path(state.path()).is_file());
        let loaded = load(state.path());
        assert_eq!(loaded.len(), entries.len());
        for entry in &entries {
            assert!(loaded.contains(entry));
        }
    }

    #[test]
    fn legacy_json_ledger_loads_and_migrates_to_binary_on_save() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let old_file = files.path().join("liblegacy.rlib");
        let new_file = files.path().join("libnew.rlib");
        std::fs::write(&old_file, b"legacy").unwrap();
        std::fs::write(&new_file, b"new").unwrap();
        let old_record = record(&old_file);
        let new_record = record(&new_file);

        let legacy = LegacyLedger {
            version: LEGACY_JSON_LEDGER_VERSION,
            entries: vec![LegacyLedgerEntry {
                scope: FileDigestScope::Content,
                file: old_record.file.clone(),
                digest: old_record.digest.clone(),
            }],
        };
        std::fs::write(
            legacy_path(state.path()),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();

        // No binary file yet: load falls back to legacy JSON.
        assert!(!path(state.path()).exists());
        assert_eq!(
            load(state.path()),
            vec![(FileDigestScope::Content, old_record.clone())]
        );

        // Saving merges with legacy JSON and writes the binary ledger.
        assert_eq!(
            save(
                state.path(),
                vec![(FileDigestScope::CcInput, new_record.clone())],
                None
            )
            .unwrap(),
            2
        );
        assert!(path(state.path()).is_file());
        let loaded = load(state.path());
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains(&(FileDigestScope::Content, old_record)));
        assert!(loaded.contains(&(FileDigestScope::CcInput, new_record)));

        // Once the binary ledger exists, corrupting it does not fall back to stale JSON.
        std::fs::write(path(state.path()), b"corrupt").unwrap();
        assert!(load(state.path()).is_empty());
    }

    #[test]
    fn an_nfs_object_identity_survives_a_session_boundary() {
        let state = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let file = files.path().join("libnfs.rlib");
        std::fs::write(&file, b"nfs dependency").unwrap();
        let mut record = record(&file);
        record.file.changed = None;
        record.file.object = Some(FileObjectIdentity {
            device_major: 0,
            device_minor: 51,
            mount_id: 12,
            inode: 9001,
        });

        save(
            state.path(),
            vec![(FileDigestScope::Content, record.clone())],
            None,
        )
        .unwrap();

        assert_eq!(load(state.path()), vec![(FileDigestScope::Content, record)]);
    }
}
