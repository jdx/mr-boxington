use crate::{CacheDigest, RemoteActionResult, canonical_json};
use jdx_err::{Result, bail};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Why [`LocalActionCache::store`] refuses to replace an intact result.
pub const ACTION_CONFLICT_MESSAGE: &str = "local action key already has a different result";

/// What a store refused for want of space reports, so a caller can tell a
/// deliberate skip from a failure. [`StoreSpaceRefused`] carries the details.
pub const STORE_SPACE_REFUSED_MESSAGE: &str =
    "not stored: the cache disk is below its free-space reserve";

/// The free space a [`LocalCas`] leaves alone on its disk.
///
/// A write that would need its own bytes -- a copy or a streamed object -- is
/// refused when it would leave less than `bytes` free. So is a clone of
/// anything but a compiler output stored on Unix by
/// [`LocalCas::store_compiler_output`]: the staging file or download a clone
/// shares blocks with is deleted once it is stored, which leaves the clone
/// holding all of them. A hard link, or a clone of such an output, which stays
/// where the compiler wrote it, costs no space of its own and is never
/// refused. `probe` answers how many bytes an unprivileged process may still
/// write on the filesystem holding a path; `None`, when it cannot say, lets the
/// write through.
#[derive(Clone)]
pub struct SpaceReserve {
    bytes: u64,
    probe: std::sync::Arc<FreeSpaceProbe>,
}

/// Bytes an unprivileged process may still write where a path lives.
type FreeSpaceProbe = dyn Fn(&Path) -> Option<u64> + Send + Sync;

impl SpaceReserve {
    /// Keep `bytes` free, as measured by `probe`.
    pub fn new(bytes: u64, probe: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static) -> Self {
        Self {
            bytes,
            probe: std::sync::Arc::new(probe),
        }
    }

    /// The bytes kept free.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Refuse `size` more bytes in `directory` of the store at `store`.
    fn check(&self, store: &Path, directory: &Path, size: u64) -> Result<()> {
        let Some(available) = (self.probe)(directory) else {
            return Ok(());
        };
        if available.saturating_sub(size) >= self.bytes {
            return Ok(());
        }
        Err(jdx_err::Report::new(StoreSpaceRefused {
            directory: store.to_path_buf(),
            available,
            size,
            reserve: self.bytes,
        }))
    }
}

impl std::fmt::Debug for SpaceReserve {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SpaceReserve")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

/// A store write refused because it would have eaten into the reserve.
///
/// Displays as [`STORE_SPACE_REFUSED_MESSAGE`] so the refusal is recognisable
/// once it has crossed the agent's wire as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSpaceRefused {
    /// The store the write was bound for.
    pub directory: PathBuf,
    /// The bytes free there when it was refused.
    pub available: u64,
    /// The size of the refused object.
    pub size: u64,
    /// The reserve it would have eaten into.
    pub reserve: u64,
}

impl std::fmt::Display for StoreSpaceRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(STORE_SPACE_REFUSED_MESSAGE)
    }
}

impl std::error::Error for StoreSpaceRefused {}

/// How long a recorded use of a store file stands before another use writes
/// it again: the granularity `relatime` gives, and far finer than any
/// eviction decision needs.
pub const USE_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// Record that a build used the store file at `path` at `now`.
///
/// Eviction ranks store files by access time, and a read cannot be trusted to
/// keep it. APFS refreshes it only while it is older than the modification
/// time, which a file written once and never again does not stay; Windows
/// volumes over 128 GB and `noatime` mounts do not track it at all.
///
/// So the access time is written here, at most once per [`USE_REFRESH`], and
/// the modification time is left alone: it is what a remembered blob is
/// checked against, and what tells a rewrite apart from a use.
pub fn record_file_use(path: &Path, now: SystemTime) -> std::io::Result<()> {
    let accessed = fs::metadata(path)?.accessed().ok();
    if let (Some(accessed), Some(stale)) = (accessed, now.checked_sub(USE_REFRESH))
        && accessed > stale
    {
        return Ok(());
    }
    open_for_times(path)?.set_times(fs::FileTimes::new().set_accessed(now))
}

/// [`record_file_use`], for a use whose failure costs eviction order and
/// nothing else.
fn record_use_or_log(path: &Path, now: SystemTime) {
    if let Err(error) = record_file_use(path, now) {
        log::debug!("use of {} was not recorded: {error}", path.display());
    }
}

/// Read a store file without advancing the access time that records its use.
///
/// Where reads refresh access times -- `relatime`, NTFS with last-access
/// updates on -- a lookup or a maintenance pass would otherwise count as a
/// use: a result record would look used without its objects being recorded,
/// and an idle compiler version would never age out. On Linux the file is
/// opened with `O_NOATIME`, which leaves the time alone without touching it
/// afterwards, so a concurrent hit is never overwritten. Elsewhere, or when
/// the kernel refuses the flag for a file the caller does not own, a time the
/// read moved is put back; that can lose a hit that lands inside the read.
pub fn read_untouched(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Ok(mut file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOATIME)
            .open(path)
        {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    let before = fs::metadata(path)?.accessed().ok();
    let bytes = fs::read(path)?;
    if let Some(before) = before
        && fs::metadata(path)
            .and_then(|metadata| metadata.accessed())
            .is_ok_and(|after| after != before)
    {
        let _ = open_for_times(path)
            .and_then(|file| file.set_times(fs::FileTimes::new().set_accessed(before)));
    }
    Ok(bytes)
}

/// Open `path` only as far as setting its times needs.
///
/// The owner may set the times of a file it cannot write, so a read-only
/// descriptor is enough, and it works on a read-only blob.
#[cfg(not(windows))]
fn open_for_times(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

/// Windows needs the attribute-writing right, which the read-only attribute
/// does not withhold, rather than the write access that it does. Sharing
/// everything keeps a concurrent restore, or an eviction, from failing on it.
#[cfg(windows)]
fn open_for_times(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
    };
    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
}

/// The captured compiler output an action's metadata names, whatever the
/// adapter that wrote it.
#[derive(serde::Deserialize)]
pub struct CapturedOutput {
    /// The compiler's standard output.
    pub stdout: CacheDigest,
    /// The compiler's standard error.
    pub stderr: CacheDigest,
}

/// A validated, content-addressed store on the local filesystem.
#[derive(Debug, Clone)]
pub struct LocalCas {
    root: PathBuf,
    reserve: Option<SpaceReserve>,
}

/// A local index from action digests to their referenced cache objects.
#[derive(Debug, Clone)]
pub struct LocalActionCache {
    root: PathBuf,
    cas: LocalCas,
}

/// The result of publishing an action with first-writer semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionStoreOutcome {
    /// Published a new result or repaired an invalid existing result.
    Stored,
    /// The same result was already present.
    Unchanged,
    /// An intact, restorable, different result was already present and was kept.
    KeptExisting,
}

impl LocalCas {
    /// Create a local content-addressed store beneath `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            reserve: None,
        }
    }

    /// Refuse writes that need space of their own once the disk is down to
    /// `reserve`; see [`SpaceReserve`].
    #[must_use]
    pub fn with_space_reserve(mut self, reserve: SpaceReserve) -> Self {
        self.reserve = Some(reserve);
        self
    }

    fn check_reserve(&self, directory: &Path, size: u64) -> Result<()> {
        match &self.reserve {
            Some(reserve) => reserve.check(&self.root, directory, size),
            None => Ok(()),
        }
    }

    /// Return the root shared by this store and its action-result index.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve the storage path for a validated digest.
    pub fn path_for(&self, digest: &CacheDigest) -> Result<PathBuf> {
        digest.validate()?;
        Ok(self
            .root
            .join("cas/v1")
            .join(&digest.algorithm)
            .join(&digest.hash[..2])
            .join(format!("{}-{}", digest.hash, digest.size)))
    }

    /// Record that a build used the object `digest` names at `now`; see
    /// [`record_file_use`]. A use that cannot be recorded is logged and
    /// otherwise ignored.
    pub fn record_use(&self, digest: &CacheDigest, now: SystemTime) {
        if let Ok(path) = self.path_for(digest) {
            record_use_or_log(&path, now);
        }
    }

    /// Find and verify a stored object.
    pub fn find(&self, digest: &CacheDigest) -> Result<Option<PathBuf>> {
        let path = self.path_for(digest)?;
        if !path.exists() {
            return Ok(None);
        }
        if !digest.matches_file(&path)? {
            bail!(
                "local CAS blob failed digest verification: {}",
                path.display()
            );
        }
        Ok(Some(path))
    }

    /// Atomically store bytes after verifying their declared digest.
    pub fn store_bytes(&self, digest: &CacheDigest, bytes: &[u8]) -> Result<PathBuf> {
        if !digest.matches_bytes(bytes)? {
            bail!("bytes do not match the declared CAS digest");
        }
        self.store_with(digest, |temporary| {
            temporary.write_all(bytes)?;
            Ok(())
        })
    }

    /// Atomically store a file after verifying its declared digest.
    pub fn store_file(&self, digest: &CacheDigest, source: &Path) -> Result<PathBuf> {
        self.store_file_inner(digest, source, true)
    }

    /// Store a file whose digest was already verified by this crate.
    pub(crate) fn store_verified_file(
        &self,
        digest: &CacheDigest,
        source: &Path,
    ) -> Result<PathBuf> {
        self.store_file_inner(digest, source, false)
    }

    /// Move an already-verified temporary file into the CAS when possible.
    ///
    /// Remote downloads are staged beneath the cache root, so the usual path
    /// is an atomic same-filesystem rename. If a caller supplies a path on a
    /// different filesystem, fall back to the copy-based store operation.
    pub fn adopt_verified_file(&self, digest: &CacheDigest, source: &Path) -> Result<PathBuf> {
        if fs::metadata(source)?.len() != digest.size {
            bail!("staged blob size does not match the declared CAS digest");
        }
        let destination = self.path_for(digest)?;
        match self.find(digest) {
            Ok(Some(existing)) => return Ok(existing),
            // Preserve the established repair path for a poisoned destination;
            // replacing it portably needs the copy-based temporary file flow.
            Err(_) => return self.store_file_inner(digest, source, false),
            Ok(None) => {}
        }
        fs::create_dir_all(destination.parent().expect("CAS path has a parent"))?;
        make_owner_writable(source)?;
        match fs::rename(source, &destination) {
            Ok(()) => Ok(destination),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => self
                .find(digest)?
                .ok_or_else(|| jdx_err::err!("concurrent CAS write did not publish a valid blob")),
            Err(_) => self.store_file_inner(digest, source, false),
        }
    }

    fn store_file_inner(
        &self,
        digest: &CacheDigest,
        source: &Path,
        verify: bool,
    ) -> Result<PathBuf> {
        self.store_file_placed(digest, source, verify, false, &Placement::REAL)
    }

    /// Store a compiler output, linking the store object to it where the
    /// filesystem cannot clone.
    ///
    /// The fallbacks run clone, hard link, copy. Linking makes `source`
    /// read-only, because the store object and the output become one file and
    /// a store object must not change; a restore that later meets that file
    /// unlinks it before the compiler writes again, as it does for an output
    /// it linked itself. A source that cannot be linked safely -- it already
    /// has other names, is not owned by this user, carries set-id bits, or
    /// sits on another filesystem -- is copied as [`store_file`] would, and so
    /// is one on Windows. Only call this for a file nothing else writes in
    /// place: a compiler's final output, not a staging file or a file mbx
    /// rewrites later.
    ///
    /// [`store_file`]: Self::store_file
    pub fn store_compiler_output(&self, digest: &CacheDigest, source: &Path) -> Result<PathBuf> {
        self.store_file_placed(digest, source, true, true, &Placement::REAL)
    }

    fn store_file_placed(
        &self,
        digest: &CacheDigest,
        source: &Path,
        verify: bool,
        link: bool,
        placement: &Placement<'_>,
    ) -> Result<PathBuf> {
        let destination = self.path_for(digest)?;
        // A blob that fails verification cannot be restored from, and nothing
        // else repairs it: readers treat it as a miss, so without republishing
        // over it the digest stays poisoned until eviction happens to reclaim
        // it. `LocalActionCache::store` already recovers this way one layer up.
        let replace_invalid = match self.find(digest) {
            Ok(Some(existing)) => return Ok(existing),
            Ok(None) => false,
            Err(_) => true,
        };
        // On Unix the source is hashed, not the copy, and the copy is only
        // trusted if the source looks the same after both as before either. A
        // compiler output was written moments ago, so its pages are hot; the
        // reflinked copy is a fresh inode whose pages are not, and hashing it
        // instead read every published byte back from disk. A source
        // rewritten in that interval shows in its change time, which nothing
        // in user space can set back, and is refused, so what lands under the
        // digest is what was hashed. Windows reports no change time and lets a
        // writer restore the modification time, so there the copy itself is
        // hashed, as it always was.
        let hash_source = verify && cfg!(unix);
        // Linking leans on the same change-time argument, so it is only
        // attempted where that argument holds.
        let link = link && hash_source;
        let parent = destination.parent().expect("CAS path has a parent");
        fs::create_dir_all(parent)?;
        // A clone shares the source's blocks only for as long as the source
        // keeps them. A compiler output that may be linked stays in the target
        // directory and is never rewritten in place, so its clone, like its
        // link, takes no space of its own. Anything else -- a staging file, a
        // packed archive, a download -- is deleted once it is stored, and its
        // clone is then left holding every byte, so it is held to the reserve
        // before it is cloned, as a copy is.
        let reserved = !link;
        if reserved {
            self.check_reserve(parent, digest.size)?;
        }
        let staging = tempfile::tempdir_in(parent)?;
        let temporary = staging.path().join("blob");
        let mut before = hash_source.then(|| fs::metadata(source)).transpose()?;
        let mut sealed = None;
        if (placement.clone)(source, &temporary)? {
            if hash_source && !digest.matches_file(source)? {
                bail!("staged blob does not match the declared CAS digest");
            }
        } else {
            if link
                && let Some((linked, source)) = link_source(source, &temporary, digest, placement)?
            {
                before = Some(linked);
                sealed = Some(source);
            }
            if sealed.is_none() {
                // A copy needs space of its own, whatever it copies.
                if !reserved {
                    self.check_reserve(parent, digest.size)?;
                }
                if hash_source {
                    // Read again: a refused link may have changed the mode
                    // and put it back, which moved the change time.
                    before = Some(fs::metadata(source)?);
                    if !digest.matches_file(source)? {
                        bail!("staged blob does not match the declared CAS digest");
                    }
                }
                // `fs::copy` truncates whatever a failed clone left behind.
                fs::copy(source, &temporary)?;
            }
        }
        let temporary = tempfile::TempPath::try_from_path(temporary)?;
        if let Some(before) = &before
            && (!same_identity(before, &fs::metadata(source)?)
                || sealed.is_some() && !same_identity(before, &fs::metadata(&temporary)?))
        {
            bail!("source changed while it was being stored in the CAS");
        }
        if sealed.is_none() {
            // A linked object stays read-only: it is the output too, and the
            // mode is the mode of every name the file has.
            make_owner_writable(&temporary)?;
        }
        if verify && !hash_source && !digest.matches_file(&temporary)? {
            bail!("staged blob does not match the declared CAS digest");
        }
        // Not fsynced: every read verifies the digest, so a blob torn by a
        // crash is detected and treated as absent rather than trusted.
        if fs::metadata(&temporary)?.len() != digest.size {
            bail!("staged blob size does not match the declared CAS digest");
        }
        if replace_invalid {
            temporary
                .persist(&destination)
                .map_err(|error| error.error)?;
            if let Some(sealed) = sealed {
                sealed.keep();
            }
            return Ok(destination);
        }
        match temporary.persist_noclobber(&destination) {
            Ok(()) => {
                if let Some(sealed) = sealed {
                    sealed.keep();
                }
                Ok(destination)
            }
            // A concurrent store won, so this output stays a file of its own
            // and gets its mode back when `sealed` drops.
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => self
                .find(digest)?
                .ok_or_else(|| jdx_err::err!("concurrent CAS write did not publish a valid blob")),
            Err(error) => Err(error.error.into()),
        }
    }

    fn store_with(
        &self,
        digest: &CacheDigest,
        write: impl FnOnce(&mut tempfile::NamedTempFile) -> Result<()>,
    ) -> Result<PathBuf> {
        let destination = self.path_for(digest)?;
        // See `store_file_inner` for why an invalid blob is replaced.
        let replace_invalid = match self.find(digest) {
            Ok(Some(existing)) => return Ok(existing),
            Ok(None) => false,
            Err(_) => true,
        };
        let parent = destination.parent().expect("CAS path has a parent");
        fs::create_dir_all(parent)?;
        self.check_reserve(parent, digest.size)?;
        let mut temporary = crate::shared_tempfile_builder().tempfile_in(parent)?;
        write(&mut temporary)?;
        temporary.flush()?;
        if !digest.matches_file(temporary.path())? {
            bail!("staged blob does not match the declared CAS digest");
        }
        if replace_invalid {
            temporary
                .persist(&destination)
                .map_err(|error| error.error)?;
            return Ok(destination);
        }
        match temporary.persist_noclobber(&destination) {
            Ok(_) => Ok(destination),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => self
                .find(digest)?
                .ok_or_else(|| jdx_err::err!("concurrent CAS write did not publish a valid blob")),
            Err(error) => Err(error.error.into()),
        }
    }
}

/// How a store puts a source's bytes at its temporary path. Tests replace the
/// filesystem calls to reach the fallbacks on any filesystem. Storing by link
/// is Unix-only, so only Unix has the linking calls.
struct Placement<'a> {
    /// Clone, answering `false` when a different fallback should be tried.
    clone: &'a dyn Fn(&Path, &Path) -> std::io::Result<bool>,
    /// Give the source a second name.
    #[cfg(unix)]
    hard_link: &'a dyn Fn(&Path, &Path) -> std::io::Result<()>,
    /// Called with the linked file once it has been hashed.
    #[cfg(unix)]
    hashed: &'a dyn Fn(&Path),
}

impl Placement<'static> {
    const REAL: Self = Self {
        clone: &crate::shared_file::try_clone,
        #[cfg(unix)]
        hard_link: &|from, to| fs::hard_link(from, to),
        #[cfg(unix)]
        hashed: &|_| {},
    };
}

/// A source linked into the store, made read-only to do it. Unless the link
/// is published, dropping this gives the source its mode back.
#[cfg_attr(not(unix), allow(dead_code))]
struct SealedSource {
    #[cfg(unix)]
    file: fs::File,
    #[cfg(unix)]
    mode: u32,
    kept: bool,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl SealedSource {
    /// The link is published: the source keeps the store object's mode.
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for SealedSource {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.kept {
            use std::os::unix::fs::PermissionsExt as _;
            if let Err(error) = self
                .file
                .set_permissions(fs::Permissions::from_mode(self.mode))
            {
                log::debug!("could not give an unstored output its mode back: {error}");
            }
        }
    }
}

/// Link `source` at `temporary`, so the store object and the output share one
/// file, and hash it. `None` means it could not be linked safely and nothing
/// is left changed; the caller copies instead. On success the metadata is the
/// file's after it was sealed and linked, which the caller checks again once
/// the hash is done.
///
/// The sequence is what makes the bytes under the digest the bytes hashed:
///
/// 1. Open the source and refuse anything but a plain regular file with one
///    name, owned by this user and without set-id bits; a file that already
///    has another name may be written through it.
/// 2. Clear its write bits through the open handle, under the lock restores
///    take before they relabel a store object. Writes need a writable
///    descriptor, and opening one is now refused to everyone but root, and to
///    the owner only until they chmod it back.
/// 3. Link it at a temporary path in a private directory, and check the link
///    reached the inode that was opened, not a file renamed over the source
///    path in between.
/// 4. Read its metadata. Making it read-only and linking it both moved the
///    change time, so that is the reading the caller compares against.
/// 5. Hash it through the private link.
/// 6. (Caller) Read the metadata again through both names. A write since
///    step 4 moved the change time, which user space cannot set back, so an
///    unchanged reading means nothing was written while it was hashed.
///
/// What this cannot close: a writer that opened the file for writing before
/// step 2 keeps that descriptor and can still write through it once the hash
/// is done, and the owner can make the file writable again and write it. A
/// compiler has closed its outputs by the time it exits, and mbx's own code
/// never writes a read-only output in place: a restore or a real compile
/// unlinks a read-only output first. Such a later write lands in the store
/// object too, where a full read (`find`) rejects it and replaces it, but a
/// lookup that trusts the object's remembered length and modification time
/// would serve it until it is next read in full, as it would for any process
/// that rewrites a store object directly.
#[cfg(unix)]
fn link_source(
    source: &Path,
    temporary: &Path,
    digest: &CacheDigest,
    placement: &Placement<'_>,
) -> Result<Option<(fs::Metadata, SealedSource)>> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let refused = |error: std::io::Error| {
        log::debug!(
            "{} is copied into the store, not linked: {error}",
            source.display()
        );
        Ok(None)
    };
    let file = match fs::File::open(source) {
        Ok(file) => file,
        Err(error) => return refused(error),
    };
    let opened = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => return refused(error),
    };
    // SAFETY: `geteuid` reads the process's credentials and cannot fail.
    if !sealable(&opened, unsafe { libc::geteuid() }) {
        return Ok(None);
    }
    // The lock restores take before they relabel a store object, so the mode
    // this sets is never decided against a stale reading. Nothing can be
    // restoring this file yet; the lock keeps the rule uniform rather than
    // closing a race.
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let mode = opened.mode() & 0o7777;
    if let Err(error) = file.set_permissions(fs::Permissions::from_mode(mode & !0o222)) {
        // A filesystem without modes.
        return refused(error);
    }
    let sealed = SealedSource {
        file,
        mode,
        kept: false,
    };
    // A failed clone can leave a partial file where the link goes.
    match fs::remove_file(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return refused(error),
    }
    if let Err(error) = (placement.hard_link)(source, temporary) {
        // Another filesystem, too many links, or no links at all.
        return refused(error);
    }
    let (linked, current) = match (fs::symlink_metadata(temporary), sealed.file.metadata()) {
        (Ok(linked), Ok(current)) => (linked, current),
        (Err(error), _) | (_, Err(error)) => {
            let _ = fs::remove_file(temporary);
            return refused(error);
        }
    };
    if linked.dev() != current.dev() || linked.ino() != current.ino() {
        let _ = fs::remove_file(temporary);
        return Ok(None);
    }
    match digest.matches_file(temporary) {
        Ok(true) => {
            (placement.hashed)(temporary);
            Ok(Some((current, sealed)))
        }
        Ok(false) => {
            let _ = fs::remove_file(temporary);
            bail!("staged blob does not match the declared CAS digest")
        }
        Err(error) => {
            let _ = fs::remove_file(temporary);
            log::debug!(
                "{} is copied into the store, not linked: {error:#}",
                source.display()
            );
            Ok(None)
        }
    }
}

/// Whether a file may become a store object by link: a plain regular file
/// with one name, without set-id bits, owned by `user`. Ownership is asked
/// outright, not left to `chmod` failing: as root that succeeds on anyone's
/// file, and the file's owner could then make the store object writable
/// again.
#[cfg(unix)]
fn sealable(metadata: &fs::Metadata, user: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    metadata.is_file()
        && metadata.nlink() == 1
        && metadata.mode() & 0o7000 == 0
        && metadata.uid() == user
}

#[cfg(not(unix))]
fn link_source(
    _source: &Path,
    _temporary: &Path,
    _digest: &CacheDigest,
    _placement: &Placement<'_>,
) -> Result<Option<(fs::Metadata, SealedSource)>> {
    Ok(None)
}

/// Whether two views of a file could describe the same unmodified bytes.
///
/// Length and modification time are what a rewrite through any path changes,
/// and the change time is what a writer cannot set back. Only Unix reports
/// one, which is why the store trusts this check only there.
fn same_identity(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && same_inode_and_change_time(before, after)
}

#[cfg(unix)]
fn same_inode_and_change_time(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

#[cfg(not(unix))]
fn same_inode_and_change_time(_before: &fs::Metadata, _after: &fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn make_owner_writable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

// The lint warns that this makes a Unix file world-writable. Windows has no
// such mode: it clears only the read-only attribute.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn make_owner_writable(path: &Path) -> Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

impl LocalActionCache {
    /// Create an action-result index beneath `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            cas: LocalCas::new(root.clone()),
            root,
        }
    }

    /// Resolve the storage path for an action digest.
    pub fn path_for(&self, action: &CacheDigest) -> Result<PathBuf> {
        action.validate()?;
        if action.algorithm != "blake3" {
            bail!("local action keys must use blake3");
        }
        Ok(self
            .root
            .join("action-results/v1")
            .join(&action.algorithm)
            .join(&action.hash[..2])
            .join(format!("{}-{}.json", action.hash, action.size)))
    }

    /// Find and strictly validate a canonical action result.
    pub fn find(&self, action: &CacheDigest) -> Result<Option<RemoteActionResult>> {
        let path = self.path_for(action)?;
        if !path.exists() {
            return Ok(None);
        }
        // Untouched, because the record's access time stands for the use of
        // everything it names and only `record_use` may move it.
        let bytes = read_untouched(&path)?;
        Ok(Some(Self::parse_record(&bytes, action)?))
    }

    fn parse_record(bytes: &[u8], action: &CacheDigest) -> Result<RemoteActionResult> {
        let result: RemoteActionResult = serde_json::from_slice(bytes)?;
        if result.version != 1 || result.action != *action || canonical_json(&result)? != bytes {
            bail!("local action result is invalid");
        }
        Ok(result)
    }

    /// Whether the objects `result` names that this index can see are all
    /// present and verified: its metadata, its output directory and the files
    /// that directory lists.
    fn is_intact(&self, result: &RemoteActionResult) -> bool {
        let present = |digest: &CacheDigest| matches!(self.cas.find(digest), Ok(Some(_)));
        present(&result.action)
            && result.metadata.as_ref().is_none_or(present)
            && result.output_root.as_ref().is_none_or(|root| {
                self.directory_is_intact(root, &mut std::collections::BTreeSet::new())
            })
    }

    /// Whether `digest` names a directory object whose files and nested
    /// directories are all present and verified.
    fn directory_is_intact(
        &self,
        digest: &CacheDigest,
        seen: &mut std::collections::BTreeSet<CacheDigest>,
    ) -> bool {
        if !seen.insert(digest.clone()) {
            return true;
        }
        let Ok(Some(path)) = self.cas.find(digest) else {
            return false;
        };
        let Ok(bytes) = fs::read(path) else {
            return false;
        };
        let Ok(directory) = serde_json::from_slice::<crate::CacheDirectory>(&bytes) else {
            return false;
        };
        directory
            .files
            .iter()
            .all(|file| matches!(self.cas.find(&file.digest), Ok(Some(_))))
            && directory
                .directories
                .iter()
                .all(|child| self.directory_is_intact(&child.digest, seen))
    }

    /// Record that a build used `result`: its record, and every object it
    /// names that this index can see.
    ///
    /// The record's access time stands for its whole closure, so a hit on a
    /// result used within [`USE_REFRESH`] costs one stat and walks nothing.
    /// It is written last, after the objects, so an interrupted walk is
    /// retried by the next hit, and mbx reads records with
    /// [`read_untouched`] so a lookup does not move it first.
    ///
    /// Nothing is verified or hashed. A file that cannot be recorded --
    /// evicted meanwhile, or in a store owned by someone else -- costs
    /// eviction order, never a build, so it is skipped.
    pub fn record_use(&self, result: &RemoteActionResult, now: SystemTime) {
        let Ok(record) = self.path_for(&result.action) else {
            return;
        };
        let recorded = now.checked_sub(USE_REFRESH).is_some_and(|stale| {
            fs::metadata(&record)
                .and_then(|metadata| metadata.accessed())
                .is_ok_and(|accessed| accessed > stale)
        });
        if !recorded {
            self.record_closure_use(&record, result, now);
        }
    }

    /// [`Self::record_use`] for a result this index stored just now, such as
    /// the one a remote hit was served. Its record looks recently used
    /// because it was just written, but objects already in the store may
    /// not have been used in a long time, so the whole closure is recorded.
    pub fn record_use_of_stored(&self, result: &RemoteActionResult, now: SystemTime) {
        if let Ok(record) = self.path_for(&result.action) {
            self.record_closure_use(&record, result, now);
        }
    }

    fn record_closure_use(&self, record: &Path, result: &RemoteActionResult, now: SystemTime) {
        for digest in self.named_objects(result) {
            self.cas.record_use(&digest, now);
        }
        // Unthrottled: a record written just now already has a recent access
        // time, and leaving it there would walk again on every hit.
        if let Err(error) = open_for_times(record)
            .and_then(|file| file.set_times(fs::FileTimes::new().set_accessed(now)))
        {
            log::debug!("use of {} was not recorded: {error}", record.display());
        }
    }

    /// Every store object `result` names: the action, its metadata and the
    /// compiler output that names, and each directory and file under its
    /// output root.
    ///
    /// Nothing is verified. An object that is missing or does not parse names
    /// nothing further, so the walk yields what it can reach.
    pub(crate) fn named_objects(&self, result: &RemoteActionResult) -> Vec<CacheDigest> {
        self.walk_named_objects(result).0
    }

    /// Every store object `result` names, or nothing when its metadata or one
    /// of its directories cannot be read here, which may name more.
    pub(crate) fn all_named_objects(
        &self,
        result: &RemoteActionResult,
    ) -> Option<Vec<CacheDigest>> {
        let (objects, complete) = self.walk_named_objects(result);
        complete.then_some(objects)
    }

    /// The objects a walk of `result` reaches, and whether it read everything
    /// that could name another.
    fn walk_named_objects(&self, result: &RemoteActionResult) -> (Vec<CacheDigest>, bool) {
        let mut complete = true;
        let read = |digest: &CacheDigest| {
            self.cas
                .path_for(digest)
                .ok()
                .and_then(|path| fs::read(path).ok())
        };
        let mut objects = vec![result.action.clone()];
        if let Some(metadata) = &result.metadata {
            objects.push(metadata.clone());
            // Every adapter's metadata names the compiler output a hit
            // replays, and eviction would otherwise take the empty blob that
            // all silent compilations share for the oldest object in the store.
            if let Some(captured) = read(metadata)
                .and_then(|bytes| serde_json::from_slice::<CapturedOutput>(&bytes).ok())
            {
                objects.push(captured.stdout);
                objects.push(captured.stderr);
            } else {
                complete = false;
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut pending: Vec<CacheDigest> = result.output_root.iter().cloned().collect();
        while let Some(digest) = pending.pop() {
            if !seen.insert(digest.clone()) {
                continue;
            }
            objects.push(digest.clone());
            let Some(directory) = read(&digest)
                .and_then(|bytes| serde_json::from_slice::<crate::CacheDirectory>(&bytes).ok())
            else {
                complete = false;
                continue;
            };
            objects.extend(directory.files.into_iter().map(|file| file.digest));
            pending.extend(directory.directories.into_iter().map(|child| child.digest));
        }
        (objects, complete)
    }

    /// Atomically publish an action result after validating all referenced objects.
    pub fn store(&self, result: &RemoteActionResult) -> Result<PathBuf> {
        self.store_inner(result, false, &|_| true)?;
        self.path_for(&result.action)
    }

    /// Publish a result unless an intact existing result is also restorable.
    /// The caller checks any dependencies this index does not understand.
    /// Invalid or unrestorable existing records are repaired as in [`Self::store`].
    pub fn store_unless_restorable(
        &self,
        result: &RemoteActionResult,
        is_restorable: impl Fn(&RemoteActionResult) -> bool,
    ) -> Result<ActionStoreOutcome> {
        self.store_inner(result, true, &is_restorable)
    }

    fn store_inner(
        &self,
        result: &RemoteActionResult,
        keep_existing: bool,
        is_restorable: &impl Fn(&RemoteActionResult) -> bool,
    ) -> Result<ActionStoreOutcome> {
        if result.version != 1 {
            bail!("unsupported local action result version");
        }
        for digest in [
            Some(&result.action),
            result.metadata.as_ref(),
            result.output_root.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if self.cas.find(digest)?.is_none() {
                bail!("cannot publish an action result with a missing blob");
            }
        }
        let destination = self.path_for(&result.action)?;
        let parent = destination
            .parent()
            .expect("action-result path has a parent");
        fs::create_dir_all(parent)?;
        // These outcomes do not mutate the record and need no slot lock.
        let decide = |existing: &RemoteActionResult| -> Result<Option<ActionStoreOutcome>> {
            if existing == result {
                return Ok(Some(ActionStoreOutcome::Unchanged));
            }
            // A different intact record keeps the first-writer rule unless
            // the caller establishes that it cannot be restored.
            if self.is_intact(existing) {
                if !keep_existing {
                    bail!("{ACTION_CONFLICT_MESSAGE}");
                }
                if is_restorable(existing) {
                    return Ok(Some(ActionStoreOutcome::KeptExisting));
                }
            }
            Ok(None)
        };
        let mut pending = None;
        for _ in 0..8 {
            if let Ok(Some(existing)) = self.find(&result.action)
                && let Some(outcome) = decide(&existing)?
            {
                return Ok(outcome);
            }
            let slot = crate::ActionSlot::claim(&destination)?;
            // A writer may have repaired the record since our lock-free read.
            if let Some(bytes) = slot.read()?
                && let Ok(existing) = Self::parse_record(&bytes, &result.action)
                && let Some(outcome) = decide(&existing)?
            {
                return Ok(outcome);
            }
            let temporary = if let Some(temporary) = pending.take() {
                temporary
            } else {
                let mut temporary = crate::shared_tempfile_builder().tempfile_in(parent)?;
                temporary.write_all(&canonical_json(result)?)?;
                temporary.flush()?;
                temporary
            };
            if slot.is_vacant() {
                match slot.publish(temporary)? {
                    crate::action_slot::Publish::Stored => return Ok(ActionStoreOutcome::Stored),
                    crate::action_slot::Publish::Taken(temporary) => pending = Some(temporary),
                }
            } else {
                slot.replace(temporary)?;
                return Ok(ActionStoreOutcome::Stored);
            }
        }
        bail!("action record kept changing while publishing")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn concurrent_repair_keeps_the_winning_record() {
        use crate::action_slot::tests::Holder;
        use std::sync::mpsc;
        use std::time::Duration;
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let metadata = CacheDigest::blake3(b"metadata");
        cas.store_bytes(&metadata, b"metadata").unwrap();
        let first = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: None,
        };
        let second = RemoteActionResult {
            metadata: Some(metadata),
            ..first.clone()
        };
        let path = actions.path_for(&action).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"damaged").unwrap();
        let replacement = directory.path().join("replacement");
        fs::write(&replacement, canonical_json(&first).unwrap()).unwrap();
        let mut holder = Holder::start(&path, &replacement);
        let writer = actions.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            crate::action_slot::tests::observe_claims(move || {
                let _ = started_tx.send(());
            });
            done_tx
                .send(writer.store_unless_restorable(&second, |_| true))
                .unwrap();
        });
        started_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("writer must open the incumbent for its repair claim");
        // A bounded receive checks that repair respects the other process's lock.
        // The replacement and release themselves are ordered by pipe messages.
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_secs(1)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "repair completed while another process held the damaged incumbent"
        );
        holder.command("replace");
        holder.expect("replaced");
        holder.command("release");
        holder.expect("released");
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(20))
                .unwrap()
                .unwrap(),
            ActionStoreOutcome::KeptExisting
        );
        thread.join().unwrap();
        assert_eq!(actions.find(&action).unwrap(), Some(first));
    }

    // An artificial holder makes even intact reads fail on Windows, where
    // record locks are mandatory. Production callers never claim intact records.
    #[cfg(unix)]
    #[test]
    fn intact_stores_do_not_claim_the_record() {
        use crate::action_slot::tests::Holder;
        use std::sync::mpsc;
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let metadata = CacheDigest::blake3(b"metadata");
        cas.store_bytes(&metadata, b"metadata").unwrap();
        let first = RemoteActionResult {
            version: 1,
            action,
            metadata: None,
            output_root: None,
        };
        let path = actions.store(&first).unwrap();
        let mut holder = Holder::start(&path, &path);
        let (done_tx, done_rx) = mpsc::channel();
        let expected = path.clone();
        let thread = std::thread::spawn(move || {
            crate::action_slot::tests::observe_claims(|| panic!("intact store claimed a slot"));
            assert_eq!(actions.store(&first).unwrap(), expected);
            assert_eq!(
                actions.store_unless_restorable(&first, |_| true).unwrap(),
                ActionStoreOutcome::Unchanged
            );
            let second = RemoteActionResult {
                metadata: Some(metadata),
                ..first
            };
            assert_eq!(
                actions.store_unless_restorable(&second, |_| true).unwrap(),
                ActionStoreOutcome::KeptExisting
            );
            assert!(actions.store(&second).is_err());
            done_tx.send(()).unwrap();
        });
        done_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        holder.command("release");
        holder.expect("released");
        thread.join().unwrap();
    }

    #[test]
    fn stores_and_validates_blobs_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let digest = CacheDigest::blake3(b"cached object");

        let path = cas.store_bytes(&digest, b"cached object").unwrap();
        assert_eq!(cas.find(&digest).unwrap(), Some(path.clone()));
        assert_eq!(fs::read(&path).unwrap(), b"cached object");
        assert_eq!(cas.store_bytes(&digest, b"cached object").unwrap(), path);
        assert!(cas.store_bytes(&digest, b"other object").is_err());
    }

    #[test]
    fn stored_files_are_independent_from_the_source() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = directory.path().join("source");
        fs::write(&source, b"cached object").unwrap();
        let digest = CacheDigest::blake3(b"cached object");

        let stored = cas.store_file(&digest, &source).unwrap();
        fs::write(source, b"other object!").unwrap();

        assert_eq!(fs::read(stored).unwrap(), b"cached object");
        assert!(cas.find(&digest).unwrap().is_some());
    }

    #[test]
    fn adopts_verified_files_without_leaving_the_staging_copy() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let staging = directory.path().join("remote");
        fs::create_dir(&staging).unwrap();
        let source = staging.join("blob");
        fs::write(&source, b"cached object").unwrap();
        let digest = CacheDigest::blake3(b"cached object");

        let stored = cas.adopt_verified_file(&digest, &source).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(&stored).unwrap(), b"cached object");
        assert_eq!(cas.find(&digest).unwrap(), Some(stored));
    }

    #[test]
    fn rejects_files_with_the_wrong_digest() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = directory.path().join("source");
        fs::write(&source, b"other object").unwrap();
        let digest = CacheDigest::blake3(b"cached object");

        assert!(cas.store_file(&digest, &source).is_err());
        assert!(!cas.path_for(&digest).unwrap().exists());
    }

    #[test]
    fn a_stored_file_is_hashed_from_the_source_and_matches_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = directory.path().join("source");
        let bytes = vec![7u8; 3 * 1024 * 1024];
        fs::write(&source, &bytes).unwrap();
        let digest = CacheDigest::blake3(&bytes);

        let stored = cas.store_file(&digest, &source).unwrap();

        assert_eq!(fs::read(&stored).unwrap(), bytes);
        assert!(digest.matches_file(&stored).unwrap());
        assert_eq!(cas.find(&digest).unwrap(), Some(stored));
    }

    #[test]
    fn a_source_that_changed_is_not_the_same_identity() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        fs::write(&source, b"cached object").unwrap();
        let before = fs::metadata(&source).unwrap();
        assert!(same_identity(&before, &fs::metadata(&source).unwrap()));

        fs::write(&source, b"other object!").unwrap();
        // Windows only lets a handle opened for writing change the times.
        let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        drop(file);
        assert!(!same_identity(&before, &fs::metadata(&source).unwrap()));
    }

    #[test]
    fn stores_read_only_source_files() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = directory.path().join("source");
        fs::write(&source, b"cached object").unwrap();
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).unwrap();
        let digest = CacheDigest::blake3(b"cached object");

        let stored = cas.store_file(&digest, &source).unwrap();

        assert_eq!(fs::read(stored).unwrap(), b"cached object");
        assert!(fs::metadata(&source).unwrap().permissions().readonly());
        make_owner_writable(&source).unwrap();
    }

    /// Placement on a filesystem that cannot clone, linking for real.
    #[cfg(unix)]
    const NO_CLONE: Placement<'static> = Placement {
        clone: &|_, _| Ok(false),
        ..Placement::REAL
    };

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    fn inode_of(path: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    }

    #[cfg(unix)]
    fn compiler_output(directory: &Path, bytes: &[u8], mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let source = directory.join("libexample.rlib");
        fs::write(&source, bytes).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
        source
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_output_is_the_store_object_and_read_only() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o755);
        let digest = CacheDigest::blake3(b"compiled");

        let stored = cas
            .store_file_placed(&digest, &source, true, true, &NO_CLONE)
            .unwrap();

        assert_eq!(inode_of(&stored), inode_of(&source));
        // Write bits gone, readership and the executable bit kept: the mode a
        // restore by link would ask of this object.
        assert_eq!(mode_of(&source), 0o555);
        assert_eq!(cas.find(&digest).unwrap(), Some(stored.clone()));
        assert_eq!(fs::read(&stored).unwrap(), b"compiled");
        // The private staging directory is gone; only the object remains.
        let entries: Vec<_> = fs::read_dir(stored.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
    }

    #[cfg(unix)]
    #[test]
    fn only_this_users_plain_single_name_file_is_linked() {
        use std::os::unix::fs::MetadataExt as _;
        let directory = tempfile::tempdir().unwrap();
        let source = compiler_output(directory.path(), b"compiled", 0o755);
        let metadata = fs::metadata(&source).unwrap();
        let owner = metadata.uid();

        assert!(sealable(&metadata, owner));
        // Root can chmod anyone's file, so the owner is compared, not inferred
        // from the chmod working.
        assert!(!sealable(&metadata, owner.wrapping_add(1)));
        assert!(!sealable(&fs::metadata(directory.path()).unwrap(), owner));

        fs::hard_link(&source, directory.path().join("second-name")).unwrap();
        assert!(!sealable(&fs::metadata(&source).unwrap(), owner));
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_link_falls_back_to_a_copy_and_leaves_the_output_alone() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        let digest = CacheDigest::blake3(b"compiled");
        let cross_device = Placement {
            hard_link: &|_, _| Err(std::io::Error::from_raw_os_error(18)), // EXDEV
            ..NO_CLONE
        };

        let stored = cas
            .store_file_placed(&digest, &source, true, true, &cross_device)
            .unwrap();

        assert_ne!(inode_of(&stored), inode_of(&source));
        assert_eq!(mode_of(&source), 0o644);
        assert_eq!(fs::read(&stored).unwrap(), b"compiled");
    }

    #[cfg(unix)]
    #[test]
    fn an_output_with_another_name_is_copied() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        fs::hard_link(&source, directory.path().join("uplifted")).unwrap();
        let digest = CacheDigest::blake3(b"compiled");

        let stored = cas
            .store_file_placed(&digest, &source, true, true, &NO_CLONE)
            .unwrap();

        assert_ne!(inode_of(&stored), inode_of(&source));
        assert_eq!(mode_of(&source), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn linking_off_copies_as_before() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        let digest = CacheDigest::blake3(b"compiled");

        let stored = cas
            .store_file_placed(&digest, &source, true, false, &NO_CLONE)
            .unwrap();

        assert_ne!(inode_of(&stored), inode_of(&source));
        assert_eq!(mode_of(&source), 0o644);
        // A copied object stays owner-writable, as it always was.
        assert_ne!(mode_of(&stored) & 0o200, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_clone_is_preferred_to_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        let digest = CacheDigest::blake3(b"compiled");
        let clones = Placement {
            clone: &|from, to| fs::copy(from, to).map(|_| true),
            hard_link: &|_, _| panic!("a cloneable output must not be linked"),
            ..Placement::REAL
        };

        let stored = cas
            .store_file_placed(&digest, &source, true, true, &clones)
            .unwrap();

        assert_ne!(inode_of(&stored), inode_of(&source));
        assert_eq!(mode_of(&source), 0o644);
    }

    /// The owner can make a sealed output writable again; a rewrite that
    /// lands between the seal and the hash is caught by the hash, and the
    /// output gets its mode back.
    #[cfg(unix)]
    #[test]
    fn an_output_rewritten_while_it_is_linked_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        let digest = CacheDigest::blake3(b"compiled");
        let rewriting = Placement {
            hard_link: &|from, to| {
                fs::hard_link(from, to)?;
                fs::set_permissions(from, fs::Permissions::from_mode(0o644))?;
                fs::write(from, b"tampered")?;
                fs::set_permissions(from, fs::Permissions::from_mode(0o444))
            },
            ..NO_CLONE
        };

        let error = cas
            .store_file_placed(&digest, &source, true, true, &rewriting)
            .unwrap_err();

        assert!(error.to_string().contains("does not match"), "{error:#}");
        assert_eq!(cas.find(&digest).unwrap(), None);
        assert_eq!(mode_of(&source), 0o644);
        assert_eq!(
            std::os::unix::fs::MetadataExt::nlink(&fs::metadata(&source).unwrap()),
            1
        );
    }

    /// Anything that moves the change time once the link is hashed -- here
    /// the owner relabelling it, which leaves length and modification time
    /// alone -- is refused rather than trusted.
    #[cfg(unix)]
    #[test]
    fn an_output_touched_after_it_was_hashed_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        let digest = CacheDigest::blake3(b"compiled");
        let touching = Placement {
            hashed: &|linked| {
                std::thread::sleep(Duration::from_millis(20));
                fs::set_permissions(linked, fs::Permissions::from_mode(0o444)).unwrap();
            },
            ..NO_CLONE
        };

        let error = cas
            .store_file_placed(&digest, &source, true, true, &touching)
            .unwrap_err();

        assert!(error.to_string().contains("source changed"), "{error:#}");
        assert_eq!(cas.find(&digest).unwrap(), None);
        assert_eq!(mode_of(&source), 0o644);
    }

    #[test]
    fn rejects_corrupt_existing_blobs() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let digest = CacheDigest::blake3(b"cached object");
        let path = cas.store_bytes(&digest, b"cached object").unwrap();
        fs::write(path, b"corrupt").unwrap();

        assert!(cas.find(&digest).is_err());
    }

    #[test]
    fn republishes_over_a_corrupt_blob() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let digest = CacheDigest::blake3(b"cached object");
        let path = cas.store_bytes(&digest, b"cached object").unwrap();
        fs::write(&path, b"corrupt").unwrap();

        assert_eq!(cas.store_bytes(&digest, b"cached object").unwrap(), path);
        assert_eq!(fs::read(&path).unwrap(), b"cached object");
        assert_eq!(cas.find(&digest).unwrap(), Some(path));
    }

    #[test]
    fn republishes_a_file_over_a_corrupt_blob() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"));
        let source = directory.path().join("source");
        fs::write(&source, b"cached object").unwrap();
        let digest = CacheDigest::blake3(b"cached object");
        let path = cas.store_file(&digest, &source).unwrap();
        fs::write(&path, b"corrupt").unwrap();

        assert_eq!(cas.store_file(&digest, &source).unwrap(), path);
        assert_eq!(fs::read(&path).unwrap(), b"cached object");
        assert_eq!(cas.find(&digest).unwrap(), Some(path));
    }

    #[test]
    fn publishes_action_results_after_referenced_blobs() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        let metadata = CacheDigest::blake3(b"metadata");
        let output_root = CacheDigest::blake3(b"directory");
        let result = RemoteActionResult {
            action: action.clone(),
            metadata: Some(metadata.clone()),
            output_root: Some(output_root.clone()),
            version: 1,
        };

        assert!(actions.store(&result).is_err());
        assert!(actions.store_unless_restorable(&result, |_| true).is_err());
        cas.store_bytes(&action, b"action").unwrap();
        cas.store_bytes(&metadata, b"metadata").unwrap();
        cas.store_bytes(&output_root, b"directory").unwrap();
        actions.store(&result).unwrap();
        assert_eq!(actions.find(&action).unwrap(), Some(result));
    }

    #[test]
    fn atomically_replaces_a_corrupt_action_result() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        let result = RemoteActionResult {
            action: action.clone(),
            metadata: None,
            output_root: None,
            version: 1,
        };
        cas.store_bytes(&action, b"action").unwrap();
        let path = actions.path_for(&action).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"truncated").unwrap();

        assert!(actions.find(&action).is_err());
        assert_eq!(actions.store(&result).unwrap(), path);
        assert_eq!(actions.find(&action).unwrap(), Some(result));
    }

    #[test]
    fn keeps_only_existing_results_accepted_by_the_restore_predicate() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let metadata = CacheDigest::blake3(b"metadata");
        cas.store_bytes(&metadata, b"metadata").unwrap();
        let first = RemoteActionResult {
            action: action.clone(),
            metadata: None,
            output_root: None,
            version: 1,
        };
        let second = RemoteActionResult {
            metadata: Some(metadata),
            ..first.clone()
        };
        actions.store(&first).unwrap();
        assert_eq!(
            actions
                .store_unless_restorable(&second, |existing| {
                    assert_eq!(existing, &first);
                    true
                })
                .unwrap(),
            ActionStoreOutcome::KeptExisting
        );
        assert_eq!(actions.find(&action).unwrap(), Some(first.clone()));
        assert_eq!(
            actions
                .store_unless_restorable(&second, |existing| {
                    assert_eq!(existing, &first);
                    false
                })
                .unwrap(),
            ActionStoreOutcome::Stored
        );
        assert_eq!(actions.find(&action).unwrap(), Some(second));
    }

    #[test]
    fn replaces_a_conflicting_result_when_its_metadata_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let metadata = CacheDigest::blake3(b"old metadata");
        let metadata_path = cas.store_bytes(&metadata, b"old metadata").unwrap();
        let first = RemoteActionResult {
            action: action.clone(),
            metadata: Some(metadata),
            output_root: None,
            version: 1,
        };
        let metadata = CacheDigest::blake3(b"new metadata");
        cas.store_bytes(&metadata, b"new metadata").unwrap();
        let second = RemoteActionResult {
            metadata: Some(metadata),
            ..first.clone()
        };
        actions.store(&first).unwrap();
        assert_eq!(
            actions.store_unless_restorable(&second, |_| true).unwrap(),
            ActionStoreOutcome::KeptExisting
        );

        fs::remove_file(metadata_path).unwrap();
        assert_eq!(
            actions.store_unless_restorable(&second, |_| true).unwrap(),
            ActionStoreOutcome::Stored
        );
        assert_eq!(actions.find(&action).unwrap(), Some(second));
    }

    #[test]
    fn keeps_a_different_result_until_its_objects_are_gone() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let publish = |name: &[u8], contents: &[u8]| {
            let file = CacheDigest::blake3(contents);
            cas.store_bytes(&file, contents).unwrap();
            let listing = canonical_json(&crate::CacheDirectory {
                directories: Vec::new(),
                files: vec![crate::CacheFileNode {
                    digest: file.clone(),
                    executable: false,
                    mode: 0o644,
                    name: String::from_utf8(name.to_vec()).unwrap(),
                }],
                symlinks: Vec::new(),
                version: 1,
            })
            .unwrap();
            let output_root = CacheDigest::blake3(&listing);
            let metadata = CacheDigest::blake3(name);
            cas.store_bytes(&output_root, &listing).unwrap();
            cas.store_bytes(&metadata, name).unwrap();
            (
                file,
                RemoteActionResult {
                    action: action.clone(),
                    metadata: Some(metadata),
                    output_root: Some(output_root),
                    version: 1,
                },
            )
        };
        let (file, first) = publish(b"libx.rlib", b"built in checkout a");
        let (_, second) = publish(b"libx.rlib", b"built in checkout bb");

        assert_eq!(
            actions.store_unless_restorable(&first, |_| true).unwrap(),
            ActionStoreOutcome::Stored
        );
        assert_eq!(
            actions.store_unless_restorable(&first, |_| true).unwrap(),
            ActionStoreOutcome::Unchanged
        );
        assert_eq!(
            actions.store_unless_restorable(&second, |_| true).unwrap(),
            ActionStoreOutcome::KeptExisting
        );
        let error = actions.store(&second).unwrap_err();
        assert_eq!(error.to_string(), ACTION_CONFLICT_MESSAGE);
        assert_eq!(actions.find(&action).unwrap(), Some(first));

        fs::remove_file(cas.path_for(&file).unwrap()).unwrap();
        assert_eq!(
            actions.store_unless_restorable(&second, |_| true).unwrap(),
            ActionStoreOutcome::Stored
        );
        assert_eq!(actions.find(&action).unwrap(), Some(second.clone()));

        fs::write(actions.path_for(&action).unwrap(), b"truncated").unwrap();
        assert_eq!(
            actions.store_unless_restorable(&second, |_| true).unwrap(),
            ActionStoreOutcome::Stored
        );
        assert_eq!(actions.find(&action).unwrap(), Some(second));
    }

    /// A whole second, so filesystems that keep coarser times still compare
    /// equal to what was written.
    pub(crate) fn whole_second_now() -> SystemTime {
        let since_epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        SystemTime::UNIX_EPOCH + Duration::from_secs(since_epoch.as_secs())
    }

    /// Set both times of `path` to `by` before [`whole_second_now`].
    pub(crate) fn backdate(path: &Path, by: Duration) -> SystemTime {
        let then = whole_second_now() - by;
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(then).set_modified(then))
            .unwrap();
        then
    }

    #[test]
    fn a_stale_use_is_recorded_without_touching_the_modification_time() {
        let directory = tempfile::tempdir().unwrap();
        let blob = directory.path().join("blob");
        fs::write(&blob, b"object").unwrap();
        let written = backdate(&blob, 3 * USE_REFRESH);
        let now = whole_second_now();

        record_file_use(&blob, now).unwrap();

        let metadata = fs::metadata(&blob).unwrap();
        assert_eq!(metadata.accessed().unwrap(), now);
        assert_eq!(metadata.modified().unwrap(), written);
    }

    #[test]
    fn a_use_recorded_within_the_refresh_window_is_not_written_again() {
        let directory = tempfile::tempdir().unwrap();
        let blob = directory.path().join("blob");
        fs::write(&blob, b"object").unwrap();
        let recent = backdate(&blob, USE_REFRESH / 2);

        record_file_use(&blob, whole_second_now()).unwrap();

        assert_eq!(fs::metadata(&blob).unwrap().accessed().unwrap(), recent);
    }

    #[test]
    fn a_read_only_blob_still_records_its_use() {
        let directory = tempfile::tempdir().unwrap();
        let blob = directory.path().join("blob");
        fs::write(&blob, b"object").unwrap();
        let written = backdate(&blob, 3 * USE_REFRESH);
        let mut permissions = fs::metadata(&blob).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&blob, permissions).unwrap();
        let now = whole_second_now();

        let recorded = record_file_use(&blob, now);

        let metadata = fs::metadata(&blob).unwrap();
        // Restored before asserting: Windows will not delete a read-only file,
        // and the temporary directory would be left behind.
        #[cfg(windows)]
        make_owner_writable(&blob).unwrap();
        recorded.unwrap();
        assert_eq!(metadata.accessed().unwrap(), now);
        assert_eq!(metadata.modified().unwrap(), written);
        assert!(metadata.permissions().readonly());
    }

    #[test]
    fn a_missing_file_reports_that_its_use_was_not_recorded() {
        let directory = tempfile::tempdir().unwrap();

        let recorded = record_file_use(&directory.path().join("evicted"), whole_second_now());

        assert_eq!(recorded.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_result_whose_objects_went_missing_records_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let result = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: None,
        };
        actions.store(&result).unwrap();
        let missing = CacheDigest::blake3(b"evicted");
        let record = actions.path_for(&action).unwrap();
        let blob = cas.path_for(&action).unwrap();
        backdate(&record, 3 * USE_REFRESH);
        backdate(&blob, 3 * USE_REFRESH);
        let now = whole_second_now();

        actions.record_use(
            &RemoteActionResult {
                metadata: Some(missing.clone()),
                output_root: Some(missing),
                ..result
            },
            now,
        );

        assert_eq!(fs::metadata(&record).unwrap().accessed().unwrap(), now);
        assert_eq!(fs::metadata(&blob).unwrap().accessed().unwrap(), now);
    }

    #[test]
    fn a_result_used_within_the_refresh_window_walks_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let result = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: None,
        };
        actions.store(&result).unwrap();
        let record = actions.path_for(&action).unwrap();
        let blob = cas.path_for(&action).unwrap();
        let recent = backdate(&record, USE_REFRESH / 2);
        let old = backdate(&blob, 3 * USE_REFRESH);

        actions.record_use(&result, whole_second_now());

        assert_eq!(fs::metadata(&record).unwrap().accessed().unwrap(), recent);
        assert_eq!(fs::metadata(&blob).unwrap().accessed().unwrap(), old);
    }

    #[test]
    fn a_result_stored_just_now_still_records_the_older_objects_it_names() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let actions = LocalActionCache::new(directory.path());
        let action = CacheDigest::blake3(b"action");
        cas.store_bytes(&action, b"action").unwrap();
        let blob = cas.path_for(&action).unwrap();
        // Stored the way a remote hit stores the result it was served, just
        // before recording its use: the record looks recently used.
        let result = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: None,
        };
        actions.store(&result).unwrap();
        // Aged after the store, which reads it to validate the result and,
        // where reads refresh access times, would count as a use.
        backdate(&blob, 3 * USE_REFRESH);
        let now = whole_second_now() + Duration::from_secs(1);

        actions.record_use_of_stored(&result, now);

        assert_eq!(fs::metadata(&blob).unwrap().accessed().unwrap(), now);
        let record = fs::metadata(actions.path_for(&action).unwrap()).unwrap();
        assert_eq!(record.accessed().unwrap(), now);
    }

    #[test]
    fn reading_untouched_leaves_an_access_time_that_reads_would_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join("record.json");
        fs::write(&record, b"{}").unwrap();
        // Older than the modification time, which APFS, `relatime` and NTFS
        // with last-access updates on all refresh on a plain read.
        let accessed = whole_second_now() - 3 * USE_REFRESH;
        fs::File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_accessed(accessed)
                    .set_modified(whole_second_now() - USE_REFRESH),
            )
            .unwrap();

        assert_eq!(read_untouched(&record).unwrap(), b"{}");

        assert_eq!(fs::metadata(&record).unwrap().accessed().unwrap(), accessed);
    }

    /// A reserve over a disk said to have `available` bytes free.
    fn reserve_with(bytes: u64, available: Option<u64>) -> SpaceReserve {
        SpaceReserve::new(bytes, move |_| available)
    }

    #[test]
    fn a_copy_that_would_eat_into_the_reserve_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(1_000, Some(1_005)));
        let source = directory.path().join("source");
        fs::write(&source, b"0123456789").unwrap();
        let digest = CacheDigest::blake3(b"0123456789");

        let error = cas.store_file(&digest, &source).unwrap_err();

        let refused = error.downcast_ref::<StoreSpaceRefused>().unwrap();
        assert_eq!(
            (refused.available, refused.size, refused.reserve),
            (1_005, 10, 1_000)
        );
        assert_eq!(refused.directory, directory.path().join("cache"));
        assert_eq!(error.to_string(), STORE_SPACE_REFUSED_MESSAGE);
        assert_eq!(cas.find(&digest).unwrap(), None);
        // Nothing was left behind in the object's directory.
        let parent = cas.path_for(&digest).unwrap();
        let parent = parent.parent().unwrap();
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
        // Streamed objects are held to the same reserve.
        let error = cas.store_bytes(&digest, b"0123456789").unwrap_err();
        assert!(error.downcast_ref::<StoreSpaceRefused>().is_some());
    }

    #[test]
    fn a_copy_that_leaves_the_reserve_is_stored() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(1_000, Some(1_010)));
        let digest = CacheDigest::blake3(b"0123456789");

        let stored = cas.store_bytes(&digest, b"0123456789").unwrap();

        assert_eq!(fs::read(stored).unwrap(), b"0123456789");
    }

    #[test]
    fn a_disk_that_cannot_be_measured_is_not_held_to_the_reserve() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(u64::MAX, None));
        let digest = CacheDigest::blake3(b"0123456789");

        assert!(cas.store_bytes(&digest, b"0123456789").is_ok());
    }

    #[test]
    fn an_object_already_stored_is_found_on_a_full_disk() {
        let directory = tempfile::tempdir().unwrap();
        let digest = CacheDigest::blake3(b"0123456789");
        let stored = LocalCas::new(directory.path().join("cache"))
            .store_bytes(&digest, b"0123456789")
            .unwrap();
        let full = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(u64::MAX, Some(0)));

        assert_eq!(full.store_bytes(&digest, b"0123456789").unwrap(), stored);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_clone_is_stored_on_a_full_disk() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(u64::MAX, Some(0)));
        let digest = CacheDigest::blake3(b"compiled");

        let linked = compiler_output(directory.path(), b"compiled", 0o644);
        let stored = cas
            .store_file_placed(&digest, &linked, true, true, &NO_CLONE)
            .unwrap();
        assert_eq!(inode_of(&stored), inode_of(&linked));

        let other = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(other.path().join("cache"))
            .with_space_reserve(reserve_with(u64::MAX, Some(0)));
        let cloned = compiler_output(other.path(), b"compiled", 0o644);
        let clones = Placement {
            clone: &|from, to| fs::copy(from, to).map(|_| true),
            ..Placement::REAL
        };
        let stored = cas
            .store_file_placed(&digest, &cloned, true, true, &clones)
            .unwrap();
        assert_eq!(fs::read(stored).unwrap(), b"compiled");
    }

    /// On a filesystem that clones (APFS, Btrfs), a clone of a staging file is
    /// left holding every byte once the staging file is deleted, so it is
    /// held to the reserve as a copy is, and nothing is left behind.
    #[test]
    fn a_clone_of_anything_but_a_compiler_output_is_held_to_the_reserve() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(1_000, Some(1_005)));
        let source = directory.path().join("staged");
        fs::write(&source, b"0123456789").unwrap();
        let digest = CacheDigest::blake3(b"0123456789");
        // Windows has no linking hooks for the update to fill in.
        #[cfg_attr(not(unix), allow(clippy::needless_update))]
        let clones = Placement {
            clone: &|from, to| fs::copy(from, to).map(|_| true),
            ..Placement::REAL
        };

        let error = cas
            .store_file_placed(&digest, &source, true, false, &clones)
            .unwrap_err();

        assert!(error.downcast_ref::<StoreSpaceRefused>().is_some());
        assert_eq!(cas.find(&digest).unwrap(), None);
        let parent = cas.path_for(&digest).unwrap();
        assert_eq!(fs::read_dir(parent.parent().unwrap()).unwrap().count(), 0);
        // With room, the same clone is stored.
        let roomy = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(1_000, Some(1_010)));
        let stored = roomy
            .store_file_placed(&digest, &source, true, false, &clones)
            .unwrap();
        assert_eq!(fs::read(stored).unwrap(), b"0123456789");
    }

    /// A link that falls back to a copy is a copy, and is held to the reserve;
    /// the output keeps its mode.
    #[cfg(unix)]
    #[test]
    fn a_refused_link_is_held_to_the_reserve() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path().join("cache"))
            .with_space_reserve(reserve_with(u64::MAX, Some(0)));
        let source = compiler_output(directory.path(), b"compiled", 0o644);
        fs::hard_link(&source, directory.path().join("uplifted")).unwrap();
        let digest = CacheDigest::blake3(b"compiled");

        let error = cas
            .store_file_placed(&digest, &source, true, true, &NO_CLONE)
            .unwrap_err();

        assert!(error.downcast_ref::<StoreSpaceRefused>().is_some());
        assert_eq!(mode_of(&source), 0o644);
        assert_eq!(cas.find(&digest).unwrap(), None);
    }
}
