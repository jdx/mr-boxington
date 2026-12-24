//! Packed incremental state: one unit's newest finished rustc session as a
//! zstd-compressed tar stream, carried inside a cached result so that a build
//! that misses at the same checkout path can start from it.
//!
//! rustc does not treat a finished session as immutable: a new session
//! hard-links the previous one's files and can rewrite some in place. So a
//! unit is packed under its session's lock, and unpacked into independent
//! files, never into a unit that already holds a finished session.
//!
//! A packed unit holds a manifest, then the session and its lock file, laid
//! out as in the checkout:
//!
//! ```text
//! manifest.json
//! blake3/<unit>/<crate>-<id>/s-<time>-<random>.lock
//! blake3/<unit>/<crate>-<id>/s-<time>-<random>-<hash>/<file>
//! complete.json
//! ```
//!
//! The manifest is also stored on its own in the result's output tree, as the
//! state record, with the digest of the packed state added. A build reads it
//! to tell whether the state is any use to it before fetching the packed
//! state, which no tree names.
//!
//! The zstd frame carries a content checksum, so damage anywhere, including
//! inside a file's data, is found when unpacking reaches the end of the
//! stream. A unit whose crate, session or file names fall outside the
//! portable set (ASCII letters, digits, `-`, `_` and `.`) is not packed.
//!
//! Unpacking first writes the whole unit into one private staging directory,
//! `blake3/archive.import-<pid>-<random>`, on the same file system as the
//! units. A guard owns that directory and removes it when unpacking ends,
//! however it ends. It holds `import.lock` inside it for its whole life, so a
//! later unpack, or collection, can tell what a killed one left from one
//! still running and remove it. The name holds a dot, so it is never taken
//! for a unit.
//!
//! Nothing outside the staging directory changes until the whole stream has
//! been read, its checksum verified and the unit found complete. Then the
//! unit is published: it is skipped if it holds a finished session by then,
//! the unit and crate directories are created without following links, the
//! session's lock is created and taken as rustc does (skipping the unit if a
//! compiler holds it), the staged session is renamed to its finished name,
//! the unit's use stamp is written and the lock released. So packed state
//! that is damaged, truncated or malformed changes nothing in the checkout.

use super::{
    COPY_STATE_EPOCH, IMPORT_STAGING_LOCK, IMPORT_STAGING_PREFIX, SESSION_START_GRACE_SECS,
    STATE_GENERATION, UNITS_DIR, finished_sessions, holds_finished_session, is_unfinished_session,
    nested_entries, session_lock_name, use_stamp_path, write_stamp,
};
use crate::retired;
use eyre::{Context, Result, bail, eyre};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What the manifest's `format` field names, telling an incremental archive
/// apart from any other tar file.
const FORMAT: &str = "mbx-incremental-archive";
/// The archive layout version this mbx writes and reads. State of any other
/// version, older or newer, is state this mbx cannot use, the same as state
/// that names units differently: never read with this version's rules.
pub(crate) const FORMAT_VERSION: u32 = 1;
const MANIFEST: &str = "manifest.json";
/// The last entry, holding the number of units archived. A tar stream cut
/// short at an entry boundary reads as a shorter, valid archive; the trailer
/// is how an import tells it was not.
const TRAILER: &str = "complete.json";
const MANIFEST_MAX_BYTES: u64 = 64 * 1024;
const COMPRESSION_LEVEL: i32 = 3;
/// What unpacking one unit may read, so that packed state that is damaged
/// or hostile cannot fill the disk or run on without end. Exceeding one is
/// treated as damage. Each is far above real state: the largest unit
/// measured held 469 MB of files, and a whole workspace about 3,300.
const UNPACK_LIMITS: Limits = Limits {
    // About nine times the largest unit measured.
    bytes: 4 << 30,
    // About thirty times a whole workspace's files.
    entries: 100_000,
    // Writers pad a tar stream to a record, 10 KiB by default for GNU tar.
    trailing_bytes: 1 << 20,
    // The above, plus up to 4 KiB of headers and long names an entry.
    stream_bytes: (4 << 30) + 100_000 * 4096 + (1 << 20) + 2 * MANIFEST_MAX_BYTES,
};
const MAX_COMPRESSION_THREADS: usize = 8;

/// Bounds on what unpacking reads; see [`UNPACK_LIMITS`].
#[derive(Clone, Copy)]
struct Limits {
    /// The combined size of the unit's entries.
    bytes: u64,
    /// The number of the unit's entries.
    entries: u64,
    /// Zeros after the end of the tar stream.
    trailing_bytes: u64,
    /// The whole decompressed stream. The tar reader holds a long name or
    /// extended header in memory whole before the entry it names is seen,
    /// so this bounds what the other limits cannot.
    stream_bytes: u64,
}

/// A reader that fails once more than `left` bytes would be read from it.
struct Bounded<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            // At the bound: only the end of the stream is still acceptable.
            let mut probe = [0_u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(std::io::Error::other(
                    "it holds more than the most packed state is allowed to",
                )),
            };
        }
        let most = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.inner.read(&mut buffer[..most])?;
        self.left -= read as u64;
        Ok(read)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    format: String,
    version: u32,
    /// The checkout the state was compiled in. rustc's state, and mbx's unit
    /// names, only match a build at the same path.
    workspace_root: PathBuf,
    /// Whether rustc recorded a virtual working directory in the state
    /// (`-Zremap-cwd-prefix`), which lets a checkout at another path use it.
    /// See the `shared_incremental_any_path` setting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cwd_remapped: bool,
    mbx_version: String,
    /// What names units on disk; see [`STATE_GENERATION`].
    state_generation: String,
    /// The incremental root's state epoch; see [`COPY_STATE_EPOCH`].
    state_epoch: u64,
    /// The versions of the rustc invocation descriptor a unit's name is a
    /// digest of. A build under other versions names every unit differently.
    action_schema: u8,
    rustc_adapter: u8,
    /// The packed state the record names, in the store's digest form. Only
    /// the state record carries one; it is null when the result has no packed
    /// state, and inside the packed stream.
    #[serde(default)]
    packed_state: Option<mbx_cache_core::CacheDigest>,
}

/// The fields every format version keeps, read before the rest so that a
/// manifest of another version is told apart by its version rather than by a
/// parse error.
#[derive(Deserialize)]
struct ManifestHeader {
    format: String,
    version: u32,
    #[serde(default)]
    mbx_version: String,
}

impl Manifest {
    fn current(workspace_root: &Path, cwd_remapped: bool) -> Self {
        Self {
            format: FORMAT.into(),
            version: FORMAT_VERSION,
            workspace_root: workspace_root.to_path_buf(),
            cwd_remapped,
            mbx_version: env!("CARGO_PKG_VERSION").into(),
            // An mbx too old to know `cwd_remapped` reads this as state of another
            // generation and leaves it alone.
            state_generation: if cwd_remapped {
                format!("{STATE_GENERATION}{CWD_REMAP_SUFFIX}")
            } else {
                STATE_GENERATION.into()
            },
            state_epoch: COPY_STATE_EPOCH,
            action_schema: mbx_cache_rustc::ACTION_SCHEMA_VERSION,
            rustc_adapter: mbx_cache_rustc::ADAPTER_VERSION,
            packed_state: None,
        }
    }

    /// Whether the state this manifest describes fits a build of this mbx at
    /// `workspace_root`, one that remaps the working directory if
    /// `cwd_remapped`.
    fn fit(&self, workspace_root: &Path, cwd_remapped: bool) -> Fit {
        // Remapped state records no real path, so only state compiled without
        // the flag is tied to the checkout that packed it.
        let anywhere = self.cwd_remapped && cwd_remapped;
        if !anywhere && self.workspace_root != workspace_root && self.cwd_remapped == cwd_remapped {
            Fit::OtherWorkspace {
                packed_at: self.workspace_root.clone(),
            }
        } else if !self.names_units_as_this_version() {
            Fit::OtherStateFormat {
                mbx_version: self.mbx_version.clone(),
            }
        } else if self.cwd_remapped != cwd_remapped {
            Fit::OtherRemap
        } else {
            Fit::Usable
        }
    }

    /// Whether a build by this mbx gives units the names this archive holds.
    fn names_units_as_this_version(&self) -> bool {
        let current = Self::current(&self.workspace_root, self.cwd_remapped);
        self.state_generation == current.state_generation
            && self.state_epoch == current.state_epoch
            && self.action_schema == current.action_schema
            && self.rustc_adapter == current.rustc_adapter
    }
}

/// Appended to the state generation, in action keys and in manifests, for
/// state compiled with its working directory remapped.
pub(crate) const CWD_REMAP_SUFFIX: &str = "+cwd-remap";

/// Whether described state is any use to a build of this mbx at a checkout.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fit {
    Usable,
    /// Compiled at another checkout path, whose state rustc cannot reuse
    /// here.
    OtherWorkspace {
        packed_at: PathBuf,
    },
    /// Packed by an mbx that names units differently, or in another format
    /// version, so this build cannot use it.
    OtherStateFormat {
        mbx_version: String,
    },
    /// Compiled with the working directory remapped for a build that does not
    /// remap it, or the reverse. rustc would discard it.
    OtherRemap,
}

/// What unpacking a unit did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unpacked {
    /// The unit's session is in place, with this many bytes of files.
    Restored { bytes: u64 },
    /// The unit was left as it was, because it gained a finished session
    /// meanwhile or a compiler was using it.
    Kept,
    /// The state does not fit this build; nothing was written.
    Unfit(Fit),
}

#[derive(Serialize, Deserialize)]
struct Trailer {
    units: u64,
}

/// One unit's newest finished session, ready to archive.
struct ExportUnit {
    name: String,
    krate: String,
    session: String,
    lock: String,
    /// Each file's path inside the session, `/`-separated, and on disk.
    files: Vec<(String, PathBuf)>,
}

/// The state record stored in a result's output tree: the manifest that
/// starts the packed stream, naming the packed state, or none, so a build can
/// check the state's fit before it fetches it.
pub(crate) fn describe(
    workspace_root: &Path,
    cwd_remapped: bool,
    packed_state: Option<&mbx_cache_core::CacheDigest>,
) -> Result<Vec<u8>> {
    let manifest = Manifest {
        packed_state: packed_state.cloned(),
        ..Manifest::current(workspace_root, cwd_remapped)
    };
    Ok(serde_json::to_vec_pretty(&manifest)?)
}

/// What a state record says about the state it names.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Description {
    /// Whether the state fits a build of this mbx at the checkout asked about.
    pub(crate) fit: Fit,
    /// The packed state, if the record names one.
    pub(crate) packed_state: Option<mbx_cache_core::CacheDigest>,
}

/// Read a state record against a build of this mbx at `workspace_root`. An
/// error means the record is damaged or not a state record at all; one of
/// another format version is [`Fit::OtherStateFormat`].
pub(crate) fn check_description(
    description: &[u8],
    workspace_root: &Path,
    cwd_remapped: bool,
) -> Result<Description> {
    let manifest = match parse_manifest(description, Path::new("the state record"))? {
        Ok(manifest) => manifest,
        Err(fit) => {
            return Ok(Description {
                fit,
                packed_state: None,
            });
        }
    };
    Ok(Description {
        fit: manifest.fit(workspace_root, cwd_remapped),
        packed_state: manifest.packed_state,
    })
}

/// Pack the newest finished session of the unit at `unit_dir` into `file`,
/// returning the packed files' combined size before compression.
///
/// `None` when the unit holds no finished session, or a compiler is using it.
pub(crate) fn pack_unit(
    unit_dir: &Path,
    workspace_root: &Path,
    cwd_remapped: bool,
    file: &mut std::fs::File,
) -> Result<Option<u64>> {
    let name = unit_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_unit_name(name))
        .ok_or_else(|| eyre!("{} is not a unit directory", unit_dir.display()))?;
    if unit_dir.parent().and_then(Path::file_name) != Some(UNITS_DIR.as_ref()) {
        bail!("{} is not a unit directory", unit_dir.display());
    }
    let Some((session, lock_path)) = finished_sessions(unit_dir).pop() else {
        return Ok(None);
    };
    #[cfg(test)]
    BEFORE_LOCK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(&session);
        }
    });
    // Held while the session is listed and its files read, as rustc holds it
    // while it uses the session, so the copy is of one session and not of one
    // being rewritten or removed. The lock file is opened, never created: a
    // session rustc removed meanwhile takes its lock file with it, and
    // recreating that would leave a lock no session owns.
    let lock = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("could not open {}", lock_path.display()));
        }
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(error).wrap_err_with(|| format!("could not lock {}", lock_path.display()));
        }
    }
    // Removed between being chosen and being locked: no state to attach.
    if !is_real_directory(&session) {
        return Ok(None);
    }
    let unit = match export_unit(name.to_string(), &session, &lock_path) {
        Ok(Some(unit)) => unit,
        Ok(None) => return Ok(None),
        Err(LeftOut::Name(reason) | LeftOut::Other(reason)) => bail!(reason),
    };
    let raw_bytes = write_archive(
        file,
        &Manifest::current(workspace_root, cwd_remapped),
        std::slice::from_ref(&unit),
    )?;
    drop(lock);
    Ok(Some(raw_bytes))
}

/// Marks a unit whose newest session was compiled with its working directory
/// remapped, so another checkout can start from it.
const REMAPPED_MARKER: &str = "cwd-remapped";

/// Record whether the session this compilation left in `unit_dir` fits any
/// checkout.
pub(crate) fn mark_remapped(unit_dir: &Path, remapped: bool) {
    let marker = unit_dir.join(REMAPPED_MARKER);
    if remapped {
        let _ = std::fs::write(marker, b"");
    } else {
        let _ = std::fs::remove_file(marker);
    }
}

/// Copy into `unit_dir` the newest remapped session that another checkout
/// holds for the same unit, returning the copied bytes.
///
/// The checkouts are the siblings of this one under the incremental root. The
/// donor's session lock is held while it is read, so a session rustc is using
/// or removing is skipped. The build must hold its lease on this checkout, as
/// for [`unpack_unit`].
pub(crate) fn seed_unit(unit_dir: &Path) -> Result<Option<u64>> {
    let not_a_unit = || eyre!("{} is not a unit directory", unit_dir.display());
    let name = unit_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_unit_name(name))
        .ok_or_else(not_a_unit)?;
    let units_dir = unit_dir.parent().ok_or_else(not_a_unit)?;
    let checkout = units_dir.parent().ok_or_else(not_a_unit)?;
    let root = checkout.parent().ok_or_else(not_a_unit)?;
    let mut donors: Vec<_> = std::fs::read_dir(root)?
        .flatten()
        .filter(|entry| Some(entry.file_name().as_os_str()) != checkout.file_name())
        .map(|entry| entry.path().join(UNITS_DIR).join(name))
        .filter(|donor| donor.join(REMAPPED_MARKER).is_file())
        .filter_map(|donor| {
            let (session, lock) = finished_sessions(&donor).pop()?;
            let modified = session.metadata().and_then(|data| data.modified()).ok()?;
            Some((modified, session, lock))
        })
        .collect();
    donors.sort();
    while let Some((_, session, lock_path)) = donors.pop() {
        match seed_from(units_dir, name, &session, &lock_path) {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => {}
            // Another donor may still do.
            Err(error) => log::debug!(
                "incremental state was not copied from {}: {error:#}",
                session.display()
            ),
        }
    }
    Ok(None)
}

/// Copy one donor session into the unit `name` under `units_dir`.
fn seed_from(
    units_dir: &Path,
    name: &str,
    session: &Path,
    lock_path: &Path,
) -> Result<Option<u64>> {
    // Opened, never created: see [`pack_unit`].
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)?;
    if lock.try_lock().is_err() || !is_real_directory(session) {
        return Ok(None);
    }
    let unit = match export_unit(name.to_string(), session, lock_path) {
        Ok(Some(unit)) => unit,
        Ok(None) => return Ok(None),
        Err(LeftOut::Name(reason) | LeftOut::Other(reason)) => bail!(reason),
    };
    let stem = session_stem(&unit.session).ok_or_else(|| eyre!("not a finished session"))?;
    let staging = StagingDir::create(units_dir)?;
    let staged = staging
        .path
        .join(name)
        .join(&unit.krate)
        .join(&unit.session);
    std::fs::create_dir_all(&staged)?;
    let mut bytes = 0u64;
    for (relative, source) in &unit.files {
        let destination = relative
            .split('/')
            .fold(staged.clone(), |path, part| path.join(part));
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A clone or a copy, never a link: rustc may rewrite either side.
        mbx_cache_core::clone_or_copy(source, &destination)
            .wrap_err_with(|| format!("could not copy {}", source.display()))?;
        bytes = bytes.saturating_add(std::fs::metadata(&destination)?.len());
    }
    drop(lock);
    let published = publish_staged(units_dir, &staging, name, &unit.krate, &stem, &unit.session)?;
    Ok(published.then_some(bytes))
}

/// Unpack `packed`, the state of the unit at `unit_dir` compiling the crate
/// `crate_name`, into place.
///
/// The build must hold its lease on the checkout, so that collection leaves
/// the unit alone. Publishing takes rustc's own session lock and skips a unit
/// that holds a finished session, so a compiler of another build that uses
/// the unit meanwhile wins.
pub(crate) fn unpack_unit(
    unit_dir: &Path,
    crate_name: &str,
    workspace_root: &Path,
    cwd_remapped: bool,
    packed: &Path,
) -> Result<Unpacked> {
    unpack_unit_within(
        unit_dir,
        crate_name,
        workspace_root,
        cwd_remapped,
        packed,
        UNPACK_LIMITS,
    )
}

fn unpack_unit_within(
    unit_dir: &Path,
    crate_name: &str,
    workspace_root: &Path,
    cwd_remapped: bool,
    packed: &Path,
    limits: Limits,
) -> Result<Unpacked> {
    let name = unit_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_unit_name(name))
        .ok_or_else(|| eyre!("{} is not a unit directory", unit_dir.display()))?;
    let units_dir = unit_dir
        .parent()
        .filter(|parent| parent.file_name() == Some(UNITS_DIR.as_ref()))
        .ok_or_else(|| eyre!("{} is not a unit directory", unit_dir.display()))?;
    let file = std::fs::File::open(packed)
        .wrap_err_with(|| format!("could not open {}", packed.display()))?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .wrap_err_with(|| format!("could not read {}", packed.display()))?;
    let mut tar = tar::Archive::new(Bounded {
        inner: decoder,
        left: limits.stream_bytes,
    });
    let mut entries = tar
        .entries()
        .map_err(|error| not_an_archive(packed, &error))?;
    let manifest = match read_manifest(&mut entries, packed)? {
        Ok(manifest) => manifest,
        Err(fit) => return Ok(Unpacked::Unfit(fit)),
    };
    let fit = manifest.fit(workspace_root, cwd_remapped);
    if fit != Fit::Usable {
        return Ok(Unpacked::Unfit(fit));
    }
    let staging = StagingDir::create(units_dir)?;
    let mut import = Import {
        archive: packed.to_path_buf(),
        units_dir: units_dir.to_path_buf(),
        expected_unit: name.to_string(),
        crate_name: crate_name.to_string(),
        limits,
        entries_read: 0,
        bytes_read: 0,
        staging,
        units: BTreeMap::new(),
        trailer: None,
    };
    for entry in entries {
        let entry = entry.map_err(|error| damaged(packed, &error))?;
        import.entry(entry)?;
    }
    import.read_to_end(tar.into_inner())?;
    #[cfg(test)]
    BEFORE_PUBLISH.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(&import.staging.path);
        }
    });
    import.finish()
}

/// A test's action on staged state, given its staging directory.
#[cfg(test)]
type StagedHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Runs on the unpacking thread once the whole unit is staged and before
    /// it is published, so a test can act in between.
    static BEFORE_PUBLISH: std::cell::RefCell<Option<StagedHook>> =
        const { std::cell::RefCell::new(None) };
    /// Runs on the packing thread with the session chosen, before its lock
    /// is taken, so a test can act in between.
    static BEFORE_LOCK: std::cell::RefCell<Option<StagedHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Why a unit was left out of an export.
enum LeftOut {
    /// A name in it is not portable; these are counted.
    Name(String),
    Other(String),
}

impl From<&str> for LeftOut {
    fn from(reason: &str) -> Self {
        Self::Other(reason.into())
    }
}

fn export_unit(
    name: String,
    session: &Path,
    lock: &Path,
) -> std::result::Result<Option<ExportUnit>, LeftOut> {
    if !std::fs::symlink_metadata(lock).is_ok_and(|metadata| metadata.is_file()) {
        return Err(LeftOut::Other(format!("{} is missing", lock.display())));
    }
    let text = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .ok_or_else(|| LeftOut::Name(format!("{} is not named in UTF-8", path.display())))
    };
    let krate = text(session.parent().ok_or("a session has no crate directory")?)?;
    let session_name = text(session)?;
    let lock_name = text(lock)?;
    if !valid_crate_name(&krate) || session_stem(&session_name).is_none() {
        return Err(LeftOut::Name(format!(
            "{} is not named as rustc names it",
            session.display()
        )));
    }
    let mut files = Vec::new();
    let mut pending = vec![(session.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        let listing = std::fs::read_dir(&directory).map_err(|error| {
            LeftOut::Other(format!("could not list {}: {error}", directory.display()))
        })?;
        for entry in listing {
            let entry = entry.map_err(|error| LeftOut::Other(error.to_string()))?;
            let name = text(&entry.path())?;
            if !valid_component(&name) {
                return Err(LeftOut::Name(format!(
                    "{} has an unsupported name",
                    entry.path().display()
                )));
            }
            let relative = format!("{prefix}{name}");
            let kind = entry
                .file_type()
                .map_err(|error| LeftOut::Other(error.to_string()))?;
            if kind.is_dir() {
                pending.push((entry.path(), format!("{relative}/")));
            } else if kind.is_file() {
                files.push((relative, entry.path()));
            } else {
                return Err(LeftOut::Other(format!(
                    "{} is neither a file nor a directory",
                    entry.path().display()
                )));
            }
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    files.sort();
    Ok(Some(ExportUnit {
        name,
        krate,
        session: session_name,
        lock: lock_name,
        files,
    }))
}

/// Write the manifest and `units` as a zstd-compressed tar stream, returning
/// the archived files' combined size.
fn write_archive(
    file: &mut std::fs::File,
    manifest: &Manifest,
    units: &[ExportUnit],
) -> Result<u64> {
    let mut encoder = zstd::stream::write::Encoder::new(file, COMPRESSION_LEVEL)?;
    // A content checksum at the end of the frame lets an import find damage
    // inside a file's data, which the tar and zstd structure alone would not
    // show. zstd's multithreaded encoder writes it too.
    encoder.include_checksum(true)?;
    let threads = std::thread::available_parallelism()
        .map_or(1, |threads| threads.get())
        .min(MAX_COMPRESSION_THREADS);
    if threads > 1
        && let Err(error) = encoder.multithread(threads as u32)
    {
        log::debug!("compressing the incremental archive on one thread: {error}");
    }
    let mut builder = tar::Builder::new(encoder);
    let manifest = serde_json::to_vec_pretty(manifest)?;
    append_file(
        &mut builder,
        MANIFEST,
        manifest.len() as u64,
        manifest.as_slice(),
    )?;
    let mut raw_bytes = 0u64;
    for unit in units {
        let prefix = format!("{UNITS_DIR}/{}/{}", unit.name, unit.krate);
        // rustc's lock files hold nothing; their presence is what matters.
        append_file(
            &mut builder,
            &format!("{prefix}/{}", unit.lock),
            0,
            std::io::empty(),
        )?;
        for (relative, path) in &unit.files {
            let file = std::fs::File::open(path)
                .wrap_err_with(|| format!("could not read {}", path.display()))?;
            let size = file.metadata()?.len();
            append_file(
                &mut builder,
                &format!("{prefix}/{}/{relative}", unit.session),
                size,
                file,
            )
            .wrap_err_with(|| format!("could not archive {}", path.display()))?;
            raw_bytes = raw_bytes.saturating_add(size);
        }
    }
    let trailer = serde_json::to_vec(&Trailer {
        units: units.len() as u64,
    })?;
    append_file(
        &mut builder,
        TRAILER,
        trailer.len() as u64,
        trailer.as_slice(),
    )?;
    builder.into_inner()?.finish()?;
    Ok(raw_bytes)
}

fn append_file<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    size: u64,
    data: impl Read,
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(size);
    header.set_mode(0o644);
    header.set_mtime(0);
    builder.append_data(&mut header, path, data.take(size))?;
    Ok(())
}

fn not_an_archive(archive: &Path, error: &dyn std::fmt::Display) -> eyre::Report {
    eyre!(
        "{} is not packed mbx incremental state ({error})",
        archive.display()
    )
}

fn damaged(archive: &Path, error: &dyn std::fmt::Display) -> eyre::Report {
    eyre!(
        "{} is damaged or truncated ({error}); nothing was unpacked from it",
        archive.display()
    )
}

/// The manifest, or why state of another format version does not fit.
type ParsedManifest = std::result::Result<Manifest, Fit>;

fn read_manifest<R: Read>(
    entries: &mut tar::Entries<'_, R>,
    archive: &Path,
) -> Result<ParsedManifest> {
    let mut first = entries
        .next()
        .ok_or_else(|| not_an_archive(archive, &"it is empty"))?
        .map_err(|error| not_an_archive(archive, &error))?;
    if first.path_bytes().as_ref() != MANIFEST.as_bytes()
        || !first.header().entry_type().is_file()
        || first.size() > MANIFEST_MAX_BYTES
    {
        return Err(not_an_archive(
            archive,
            &"it does not start with a manifest",
        ));
    }
    let mut bytes = Vec::new();
    first
        .read_to_end(&mut bytes)
        .map_err(|error| damaged(archive, &error))?;
    parse_manifest(&bytes, archive)
}

fn parse_manifest(bytes: &[u8], archive: &Path) -> Result<ParsedManifest> {
    if bytes.len() as u64 > MANIFEST_MAX_BYTES {
        return Err(not_an_archive(archive, &"its manifest is too large"));
    }
    let header: ManifestHeader =
        serde_json::from_slice(bytes).map_err(|error| not_an_archive(archive, &error))?;
    if header.format != FORMAT {
        return Err(not_an_archive(
            archive,
            &"its manifest names another format",
        ));
    }
    if header.version != FORMAT_VERSION {
        return Ok(Err(Fit::OtherStateFormat {
            mbx_version: header.mbx_version,
        }));
    }
    serde_json::from_slice(bytes)
        .map(Ok)
        .map_err(|error| damaged(archive, &format!("its manifest is malformed: {error}")))
}

/// Where an archive entry belongs: `blake3/<unit>/<crate>/` and then a lock
/// file, a session directory, or a file or directory in a session.
#[derive(Debug, PartialEq, Eq)]
struct Shape {
    unit: String,
    krate: String,
    /// `s-<time>-<random>`, shared by a session and its lock file.
    stem: String,
    item: Item,
}

#[derive(Debug, PartialEq, Eq)]
enum Item {
    Lock,
    /// A session's finished name, and the path below it, if any.
    Session(String, Vec<String>),
}

/// Parse an entry's raw path, `/`-separated whatever the platform, accepting
/// only the shape an export writes.
fn parse_shape(path: &[u8], directory: bool) -> std::result::Result<Shape, &'static str> {
    let path = std::str::from_utf8(path).map_err(|_| "its path is not UTF-8")?;
    // A directory entry may end in `/`.
    let path = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    let components = path.split('/').collect::<Vec<_>>();
    if components
        .iter()
        .any(|component| !valid_component(component))
    {
        return Err("its path is not a plain relative path");
    }
    let [units, unit, krate, name, rest @ ..] = components.as_slice() else {
        return Err("it is not inside a unit's crate directory");
    };
    if *units != UNITS_DIR || !valid_unit_name(unit) || !valid_crate_name(krate) {
        return Err("it is not inside a unit's crate directory");
    }
    let (stem, item) = if let Some(stem) = name.strip_suffix(".lock") {
        if directory || !rest.is_empty() || !valid_stem(stem) {
            return Err("it is not a session lock file");
        }
        (stem.to_string(), Item::Lock)
    } else {
        let stem = session_stem(name).ok_or("it is not a finished rustc session")?;
        if rest.is_empty() && !directory {
            return Err("a session is a directory");
        }
        (
            stem,
            Item::Session(
                name.to_string(),
                rest.iter().map(|part| part.to_string()).collect(),
            ),
        )
    };
    Ok(Shape {
        unit: unit.to_string(),
        krate: krate.to_string(),
        stem,
        item,
    })
}

/// A finished session's stem, `s-<time>-<random>`, from its name
/// `s-<time>-<random>-<hash>`.
fn session_stem(name: &str) -> Option<String> {
    if !name.starts_with("s-") || is_unfinished_session(name.as_ref()) {
        return None;
    }
    let lock = session_lock_name(name.as_ref())?.into_string().ok()?;
    let stem = lock.strip_suffix(".lock")?;
    (valid_stem(stem) && name.len() > stem.len() + 1).then(|| stem.to_string())
}

fn valid_stem(stem: &str) -> bool {
    let mut parts = stem.split('-');
    parts.next() == Some("s")
        && parts.next().is_some_and(|time| !time.is_empty())
        && parts.next().is_some_and(|random| !random.is_empty())
        && parts.next().is_none()
}

/// Unit directories are named by the start of a digest.
fn valid_unit_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// rustc names a crate's directory `<crate>-<id>`.
fn valid_crate_name(name: &str) -> bool {
    valid_component(name) && !name.contains('.')
}

/// Whether `directory` is the incremental directory rustc gives the crate
/// `crate_name`: `<crate>-<id>`, the id in base 36, and on a recent nightly a
/// further `-<name>` after it (`<crate>-<id>-main`).
fn crate_directory_of(directory: &str, crate_name: &str) -> bool {
    let Some(rest) = directory
        .strip_prefix(crate_name)
        .and_then(|rest| rest.strip_prefix('-'))
    else {
        return false;
    };
    let mut parts = rest.split('-');
    let plain =
        |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric());
    parts.next().is_some_and(plain) && parts.next().is_none_or(plain) && parts.next().is_none()
}

/// A name every supported file system stores as written: the characters rustc
/// uses for incremental state, no leading or trailing dot, and no Windows
/// device name.
fn valid_component(name: &str) -> bool {
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let device = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !device
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

struct Import {
    archive: PathBuf,
    units_dir: PathBuf,
    /// The one unit the stream may hold.
    expected_unit: String,
    /// The crate that unit compiles; rustc names its directory
    /// `<crate>-<id>`.
    crate_name: String,
    limits: Limits,
    /// The unit's entries, and their combined size, so far.
    entries_read: u64,
    bytes_read: u64,
    staging: StagingDir,
    units: BTreeMap<String, UnitImport>,
    /// The unit count the trailer gave, once read.
    trailer: Option<u64>,
}

/// What the archive holds for one unit, as read so far.
struct UnitImport {
    krate: String,
    stem: String,
    session: Option<String>,
    lock_seen: bool,
    files: u64,
    bytes: u64,
    /// Whether its files are written to the staging directory. A unit that
    /// already held a finished session when the import first saw it is only
    /// checked, never written.
    staged: bool,
}

impl Import {
    fn entry<R: Read>(&mut self, mut entry: tar::Entry<'_, R>) -> Result<()> {
        let kind = entry.header().entry_type();
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if self.trailer.is_some() {
            bail!(
                "{} holds {path:?} after its end; nothing was unpacked",
                self.archive.display()
            );
        }
        if path == TRAILER && kind.is_file() && entry.size() <= MANIFEST_MAX_BYTES {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|error| damaged(&self.archive, &error))?;
            let trailer: Trailer = serde_json::from_slice(&bytes).map_err(|error| {
                damaged(&self.archive, &format!("its end is malformed: {error}"))
            })?;
            self.trailer = Some(trailer.units);
            return Ok(());
        }
        // Counted from the header, before anything is read or written. The
        // manifest and the trailer have their own, smaller bound.
        self.entries_read += 1;
        self.bytes_read = self.bytes_read.saturating_add(entry.size());
        if self.entries_read > self.limits.entries {
            return Err(damaged(
                &self.archive,
                &format!("it holds more than {} entries", self.limits.entries),
            ));
        }
        if self.bytes_read > self.limits.bytes {
            return Err(damaged(
                &self.archive,
                &format!("it holds more than {} bytes", self.limits.bytes),
            ));
        }
        if !kind.is_file() && !kind.is_dir() {
            bail!(
                "{} holds {path:?}, a {kind:?} entry; packed state holds only files and directories, so nothing was unpacked",
                self.archive.display()
            );
        }
        let shape = parse_shape(&entry.path_bytes(), kind.is_dir()).map_err(|reason| {
            eyre!(
                "{} holds {path:?}, which is not incremental state: {reason}; nothing was unpacked",
                self.archive.display()
            )
        })?;
        if shape.unit != self.expected_unit {
            bail!(
                "{} holds state for unit {}, not {}; nothing was unpacked",
                self.archive.display(),
                shape.unit,
                self.expected_unit
            );
        }
        if !crate_directory_of(&shape.krate, &self.crate_name) {
            bail!(
                "{} holds state for crate directory {}, not one of crate {}; nothing was unpacked",
                self.archive.display(),
                shape.krate,
                self.crate_name
            );
        }
        let size = entry.size();
        let archive_path = &self.archive;
        let archive = archive_path.display().to_string();
        let units_dir = &self.units_dir;
        let unit = self
            .units
            .entry(shape.unit.clone())
            .or_insert_with(|| UnitImport {
                krate: shape.krate.clone(),
                stem: shape.stem.clone(),
                session: None,
                lock_seen: false,
                files: 0,
                bytes: 0,
                staged: !holds_finished_session(&units_dir.join(&shape.unit)),
            });
        if unit.krate != shape.krate || unit.stem != shape.stem {
            bail!(
                "{archive} holds more than one session for unit {}; nothing was unpacked",
                shape.unit
            );
        }
        match shape.item {
            Item::Lock => {
                if kind.is_dir() || size != 0 || unit.lock_seen {
                    bail!("{archive} holds an unexpected lock file {path:?}; nothing was unpacked");
                }
                unit.lock_seen = true;
            }
            Item::Session(session, rest) => {
                if unit.session.get_or_insert_with(|| session.clone()) != &session {
                    bail!(
                        "{archive} holds more than one session for unit {}; nothing was unpacked",
                        shape.unit
                    );
                }
                if kind.is_file() {
                    unit.files += 1;
                    unit.bytes = unit.bytes.saturating_add(size);
                }
                if !unit.staged {
                    // Read past, so that the checksum still covers it.
                    return Ok(());
                }
                let destination = rest.iter().fold(
                    self.staging
                        .path
                        .join(&shape.unit)
                        .join(&shape.krate)
                        .join(&session),
                    |path, part| path.join(part),
                );
                if kind.is_dir() {
                    std::fs::create_dir_all(&destination)
                        .wrap_err_with(|| format!("could not create {}", destination.display()))?;
                } else {
                    if let Some(parent) = destination.parent() {
                        std::fs::create_dir_all(parent)
                            .wrap_err_with(|| format!("could not create {}", parent.display()))?;
                    }
                    // A new, independent file: never a link to anything else.
                    // It is the only file the import holds open while it
                    // reads, whatever the archive's size.
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&destination)
                        .wrap_err_with(|| {
                            format!(
                                "could not create {} (does {archive} list it twice?)",
                                destination.display()
                            )
                        })?;
                    let copied = std::io::copy(&mut entry, &mut file)
                        .map_err(|error| damaged(archive_path, &error))?;
                    if copied != size {
                        return Err(damaged(archive_path, &"a file ends early"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Read what follows the tar stream's end, so that zstd reaches the end of
    /// its frame and verifies the checksum, if the archive has one.
    ///
    /// A tar stream ends with zero blocks; writers add two or pad to a record
    /// size, and the tar reader consumes only the first. So what is left may
    /// be any number of whole 512-byte blocks of zeros, and nothing else.
    fn read_to_end(&self, mut stream: impl Read) -> Result<()> {
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut total = 0_u64;
        loop {
            let read = match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(damaged(&self.archive, &error)),
            };
            if buffer[..read].iter().any(|&byte| byte != 0) {
                return Err(damaged(&self.archive, &"it holds data after its end"));
            }
            total += read as u64;
            if total > self.limits.trailing_bytes {
                return Err(damaged(
                    &self.archive,
                    &format!(
                        "it holds more than {} bytes after its end",
                        self.limits.trailing_bytes
                    ),
                ));
            }
        }
        if !total.is_multiple_of(512) {
            return Err(damaged(&self.archive, &"its end is not a whole tar block"));
        }
        Ok(())
    }

    /// Publish the staged unit, once the whole stream is known to be
    /// complete.
    fn finish(self) -> Result<Unpacked> {
        if self.trailer != Some(self.units.len() as u64) {
            return Err(damaged(&self.archive, &"it ends before its last unit"));
        }
        let Some((name, unit)) = self.units.iter().next() else {
            bail!("{} holds no incremental state", self.archive.display());
        };
        if unit.session.is_none() || !unit.lock_seen || unit.files == 0 {
            bail!(
                "{} holds an incomplete session for unit {name}; nothing was unpacked",
                self.archive.display()
            );
        }
        let published = unit.staged
            && publish_staged(
                &self.units_dir,
                &self.staging,
                name,
                &unit.krate,
                &unit.stem,
                unit.session.as_deref().expect("checked above"),
            )
            .map_err(|error| {
                eyre!(
                    "could not restore unit {name} from {}: {error:#}",
                    self.archive.display()
                )
            })?;
        Ok(if published {
            Unpacked::Restored { bytes: unit.bytes }
        } else {
            Unpacked::Kept
        })
    }
}

/// Move one staged unit's session into the checkout, as rustc leaves a
/// session it finished. Returns whether it was published; a unit that
/// another build gave state meanwhile, that a compiler is using, or whose
/// directories are not real directories is skipped.
fn publish_staged(
    units_dir: &Path,
    staging: &StagingDir,
    name: &str,
    krate: &str,
    stem: &str,
    session_name: &str,
) -> Result<bool> {
    let unit_dir = units_dir.join(name);
    if holds_finished_session(&unit_dir) {
        return Ok(false);
    }
    let mut placement = Placement::default();
    let crate_dir = unit_dir.join(krate);
    for directory in [&unit_dir, &crate_dir] {
        match ensure_directory(directory)? {
            Directory::Created => placement.created.push(directory.clone()),
            Directory::Existing => {}
            Directory::NotReal => {
                log::warn!(
                    "incremental state for unit {name} was not restored: {} is not a directory, and nothing is written through a link",
                    directory.display()
                );
                return Ok(false);
            }
        }
    }
    let lock_path = crate_dir.join(format!("{stem}.lock"));
    match std::fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            log::warn!(
                "incremental state for unit {name} was not restored: {} is not a file",
                lock_path.display()
            );
            return Ok(false);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            placement.lock_path = Some(lock_path.clone());
        }
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("could not read {}", lock_path.display()));
        }
    }
    // rustc creates a session's lock file and then locks it, as here. A
    // lock held elsewhere means a compiler is using that session, and the
    // lock file is then its own.
    let mut lock = fslock::LockFile::open(&lock_path)
        .wrap_err_with(|| format!("could not create {}", lock_path.display()))?;
    if !lock
        .try_lock()
        .wrap_err_with(|| format!("could not lock {}", lock_path.display()))?
    {
        placement.lock_path = None;
        return Ok(false);
    }
    placement.lock = Some(lock);
    let session = crate_dir.join(session_name);
    // A compiler that finished a session meanwhile wins.
    //
    // This check and the rename below are not atomic. A compiler that
    // starts after the check and finishes before the rename gives the
    // unit a second finished session under its own lock, beside this
    // one. rustc then starts from whichever it finds newest and removes
    // the other. The window is left open: rustc takes no lock that covers
    // a whole crate directory, so there is nothing to hold across it.
    if std::fs::symlink_metadata(&session).is_ok() || holds_finished_session(&unit_dir) {
        return Ok(false);
    }
    let staged = staging.path.join(name).join(krate).join(session_name);
    std::fs::rename(&staged, &session).wrap_err_with(|| {
        format!(
            "could not rename {} to {}",
            staged.display(),
            session.display()
        )
    })?;
    placement.published = true;
    // Restored state is in use, not abandoned, as far as collection is
    // concerned.
    write_stamp(&use_stamp_path(&unit_dir), b"", SystemTime::now());
    Ok(true)
}

/// What publishing one unit created, undone unless it was published.
#[derive(Default)]
struct Placement {
    /// Directories this import created, outermost first.
    created: Vec<PathBuf>,
    /// The lock file this import created.
    lock_path: Option<PathBuf>,
    lock: Option<fslock::LockFile>,
    published: bool,
}

impl Drop for Placement {
    fn drop(&mut self) {
        // Unlocked before removal: Windows cannot remove an open file.
        drop(self.lock.take());
        if self.published {
            return;
        }
        if let Some(lock) = &self.lock_path {
            let _ = std::fs::remove_file(lock);
        }
        for directory in self.created.iter().rev() {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

/// The import's private staging directory, removed when the import ends.
struct StagingDir {
    path: PathBuf,
    /// Held for the import's life, so that another import or collection
    /// can tell this directory from one a killed import left.
    lock: Option<fslock::LockFile>,
    /// The units directory, if this import created it.
    created_units_dir: Option<PathBuf>,
}

impl StagingDir {
    fn create(units_dir: &Path) -> Result<Self> {
        let created_units_dir = match ensure_directory(units_dir)? {
            Directory::Created => Some(units_dir.to_path_buf()),
            Directory::Existing => None,
            Directory::NotReal => bail!(
                "{} is not a directory; incremental state is never written through a link, so nothing was unpacked",
                units_dir.display()
            ),
        };
        remove_dead_staging(units_dir);
        let path = units_dir.join(format!(
            "{IMPORT_STAGING_PREFIX}{}-{}",
            std::process::id(),
            crate::util::random_string(12)
        ));
        let mut staging = Self {
            path,
            lock: None,
            created_units_dir,
        };
        std::fs::create_dir(&staging.path)
            .wrap_err_with(|| format!("could not create {}", staging.path.display()))?;
        let lock_path = staging.path.join(IMPORT_STAGING_LOCK);
        let mut lock = fslock::LockFile::open(&lock_path)
            .wrap_err_with(|| format!("could not create {}", lock_path.display()))?;
        if !lock
            .try_lock()
            .wrap_err_with(|| format!("could not lock {}", lock_path.display()))?
        {
            bail!("{} is locked by another process", lock_path.display());
        }
        staging.lock = Some(lock);
        Ok(staging)
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        // Unlocked before removal: Windows cannot remove an open file.
        drop(self.lock.take());
        if let Err(error) = retired::remove_tree(&self.path) {
            log::warn!(
                "could not remove the import staging directory {}: {error}",
                self.path.display()
            );
        }
        if let Some(units_dir) = &self.created_units_dir {
            // Only if empty: an import that restored nothing leaves the
            // checkout as it found it.
            let _ = std::fs::remove_dir(units_dir);
        }
    }
}

/// Whether `name` is an import's staging directory.
pub(super) fn is_import_staging(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(IMPORT_STAGING_PREFIX))
}

/// Remove every staging directory a killed import left in `units_dir`: one
/// whose lock no process holds.
fn remove_dead_staging(units_dir: &Path) {
    let now = SystemTime::now();
    for entry in nested_entries(units_dir) {
        if !is_import_staging(&entry.file_name())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        // An import creates its directory before it holds the lock inside.
        // Do not win that race against another crate's import that is just
        // starting: a directory this young may be about to be locked, and a
        // killed import's is removed by a later import or by collection.
        let settled = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age.as_secs() > SESSION_START_GRACE_SECS)
            });
        if !settled {
            continue;
        }
        let path = entry.path();
        let lock_path = path.join(IMPORT_STAGING_LOCK);
        let lock = if std::fs::symlink_metadata(&lock_path).is_ok_and(|metadata| metadata.is_file())
        {
            let held = fslock::LockFile::open(&lock_path).and_then(|mut lock| {
                let free = lock.try_lock()?;
                Ok((free, lock))
            });
            match held {
                Ok((true, lock)) => Some(lock),
                Ok((false, _)) => continue,
                Err(error) => {
                    log::debug!("could not inspect {}: {error}", lock_path.display());
                    continue;
                }
            }
        } else {
            None
        };
        // Unlocked before removal: Windows cannot remove an open file.
        drop(lock);
        if let Err(error) = retired::remove_tree(&path) {
            log::warn!(
                "could not remove what an interrupted import left in {}: {error}",
                path.display()
            );
        }
    }
}

enum Directory {
    Created,
    Existing,
    /// Something other than a real directory, such as a link, is there.
    NotReal,
}

/// Create a directory without following a link at its path.
fn ensure_directory(path: &Path) -> Result<Directory> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(Directory::Created),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(if is_real_directory(path) {
                Directory::Existing
            } else {
                Directory::NotReal
            })
        }
        Err(error) => Err(error).wrap_err_with(|| format!("could not create {}", path.display())),
    }
}

/// Whether `path` itself is a directory: not a link to one, nor, on Windows,
/// a junction or another reparse point.
fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        #[cfg(windows)]
        let reparse = {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        };
        #[cfg(not(windows))]
        let reparse = false;
        metadata.is_dir() && !reparse
    })
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;
