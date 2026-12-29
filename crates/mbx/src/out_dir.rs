//! A stable `OUT_DIR` for compilations that read build-script output.
//!
//! Cargo hands rustc an `OUT_DIR` under the checkout's target directory, and a
//! crate that includes generated sources reads the value through `env!`. That
//! puts the checkout's path into the artifact whenever the crate keeps the
//! value, and into the action key either way, so the crate compiles again in
//! every new checkout even though its generated sources are byte for byte the
//! same.
//!
//! Nothing available to the shim can prove an artifact ignores the path, so
//! the key must not pretend it does. What the shim can do is give every
//! checkout the *same* path: the generated tree is copied under the cache into
//! a directory named for a digest of its contents, and rustc is run with that
//! directory as `OUT_DIR`. Two checkouts whose build scripts produced the same
//! bytes then hand rustc the same string, and whatever the crate derives from
//! it -- a constant, a length, a hash -- agrees by construction. A tree that
//! differs, because the script wrote the checkout's path into it, gets a
//! different digest and a different key, which is the miss it deserves.
//!
//! The copy is only made for a crate whose own sources mention `OUT_DIR`. The
//! test is deliberately cheap and one-sided: a crate that mentions it without
//! reading it costs one copy and nothing else, since the key never sees an
//! environment value the compilation did not read; a crate that reads it
//! through a source the scan cannot see keeps today's checkout-specific key,
//! which is sound.

use crate::retired::{self, RetiredTree};
use jdx_err::{Context, Result};
use mbx_cache_core::CacheDigest;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// Where the session tells the shim to keep stable trees.
pub(crate) const ROOT_ENV: &str = "MBX_OUT_DIR_ROOT";

/// The cache-relative home of stable trees.
pub(crate) const ROOT: &str = "out-dirs/v1";

/// The placeholder a stable tree normalizes to in keys and predictions. Named
/// for the variable rather than the digest, so a prediction recorded in one
/// checkout resolves against another checkout's tree, whose digest is what the
/// key then compares.
pub(crate) const PLACEHOLDER: &str = "out_dir";

/// The placeholder for the directory holding every stable tree, which a
/// compilation keeping incremental state is remapped by. rustc discards its
/// state when a `--remap-path-prefix` changes, and a tree's own path changes
/// with every byte the build script writes.
pub(crate) const ROOT_PLACEHOLDER: &str = "out_dirs";

/// How often a use is stamped. The marker is what collection ages, and a
/// crate compiled in an edit loop would otherwise rewrite it every build.
const USE_STAMP_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Files scanned for a mention before the scan gives up and leaves the key
/// checkout-specific.
const SCAN_FILE_LIMIT: usize = 10_000;

/// Marks a tree still being copied into place.
const STAGING_PREFIX: &str = ".tmp-";

/// How long a staging directory may exist before a sweep assumes the process
/// copying into it died.
const STAGING_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Serializes taking a lease on a tree with collecting it, so a collector that
/// found no lease held cannot lose to a compilation that takes one a moment
/// later. Held only for the moment of the check, never across the compile.
const REGISTRAR: &str = ".registrar.lock";

struct Lease {
    path: PathBuf,
    lock: fslock::LockFile,
}

/// Leases held by this process, keyed by tree's lease directory. The shim is
/// one compilation, and rustc reads the tree until it exits. Keyed so
/// a second request for the same tree finds the lease already held rather
/// than blocking on its own lock, which is what a second file lock on a path
/// this process already holds would do.
static LEASES: Mutex<std::collections::BTreeMap<PathBuf, Lease>> =
    Mutex::new(std::collections::BTreeMap::new());

/// The `OUT_DIR` Cargo gave this process, once it has been replaced, so a
/// compilation that ends up bypassing the cache can be handed back the tree
/// the shim is not going to keep a lease on.
static ORIGINAL: Mutex<Option<std::ffi::OsString>> = Mutex::new(None);

/// Give this compilation a stable `OUT_DIR`, when it has one to read.
///
/// On success the process environment carries the stable path, which is what
/// every later step reads: the key, the remapping, the compiler itself. A
/// problem copying the tree is reported and leaves the checkout's own value in
/// place, which is the behavior without this at all.
pub(crate) fn stabilize_for(source: &Path) -> Option<PathBuf> {
    if !crate::session::share_out_dir_requested() {
        return None;
    }
    let real = PathBuf::from(std::env::var_os("OUT_DIR")?);
    if !real.is_absolute() || !real.is_dir() {
        return None;
    }
    let root = PathBuf::from(std::env::var_os(ROOT_ENV)?);
    if !root.is_absolute() || real.starts_with(&root) {
        return None;
    }
    let sources = source.parent()?;
    if !sources_mention_out_dir(sources) {
        return None;
    }
    match stabilize(&real, &root) {
        Ok(Some(stable)) => {
            // Single-threaded here, ahead of any thread the shim starts, and
            // rustc inherits what is set by the time it is spawned.
            *ORIGINAL.lock().unwrap() = Some(real.into_os_string());
            unsafe { std::env::set_var("OUT_DIR", &stable) };
            Some(stable)
        }
        Ok(None) => None,
        Err(error) => {
            crate::session::report_shim_warning(&format!(
                "OUT_DIR was not made stable for this compilation: {error:#}"
            ));
            None
        }
    }
}

/// What a source file holds when the crate might assemble a file by a path that
/// stays the same when the file changes.
///
/// rustc does not track a file an assembler `.incbin` reads. Reached through
/// `OUT_DIR`, its path holds the tree's digest, so a new file is a new path.
/// Cargo's own `OUT_DIR` has one path for both, and incremental state that
/// outlives the change would reuse the object made from the old file.
///
/// Code can put such a path together from pieces, so a crate that holds
/// assembly counts whatever paths it names, unless
/// [`crate::assembly::reads_no_file`] can tell that none of it reads a file.
/// Assembly a dependency's macro brings in is not seen here; the path given to
/// it is looked for instead.
pub(crate) struct UntrackedAssembly {
    /// How the build-script unit `OUT_DIR` belongs to is named.
    unit: Vec<String>,
    /// Where the stable trees are, which [`Self::possible`] looks at itself.
    trees: PathBuf,
}

fn holds_any<'a>(bytes: &[u8], mut texts: impl Iterator<Item = impl AsRef<[u8]> + 'a>) -> bool {
    texts.any(|text| memchr::memmem::find(bytes, text.as_ref()).is_some())
}

impl UntrackedAssembly {
    /// What to look for in the crate given the tree `stable`, or `None` when
    /// there is no telling.
    pub(crate) fn new(stable: &Path) -> Option<Self> {
        let original = ORIGINAL.lock().unwrap().clone()?;
        Self::from_out_dir(Path::new(&original), stable)
    }

    /// Of `out_dir` only the build-script unit's own directory is looked for
    /// (`<package>-<hash>`, or `<hash>` from Cargo 1.100), so a path that was
    /// canonicalized, escaped, or written with other separators is found too.
    fn from_out_dir(out_dir: &Path, stable: &Path) -> Option<Self> {
        let name = |path: &Path| Some(path.parent()?.file_name()?.to_str()?.to_owned());
        let mut unit = vec![name(out_dir)?];
        unit.extend(
            crate::util::short_spelling(out_dir)
                .as_deref()
                .and_then(name),
        );
        Some(Self {
            unit,
            trees: stable.parent()?.to_path_buf(),
        })
    }

    /// Whether the crate whose root is `source` may assemble such a file, as
    /// far as can be told before it compiles: by the environment, the generated
    /// files in `stable`, the Rust files beside `source`, and the files `listed`
    /// in the dep-info of its last compilation.
    ///
    /// The last covers what is compiled from anywhere else, and is not there
    /// the first time, so [`Self::in_files`] has to be asked again afterwards.
    pub(crate) fn possible(&self, source: &Path, stable: &Path, listed: &[PathBuf]) -> bool {
        self.possible_with(
            source,
            stable,
            listed,
            std::env::vars_os().filter(|(name, _)| name != "OUT_DIR"),
        )
    }

    fn possible_with(
        &self,
        source: &Path,
        stable: &Path,
        listed: &[PathBuf],
        mut environment: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    ) -> bool {
        environment.any(|(_, value)| holds_any(value.as_encoded_bytes(), self.unit.iter()))
            // Compiled files are passed over: their debug info often names the
            // directory they were built in, and neither rustc nor the
            // assembler reads a path out of one.
            || crate::target_seed::any_source(stable, |file| self.file_counts(file))
            || source.parent().is_none_or(|sources| {
                // What the scan cannot read, or gives up on, is not clean.
                any_rust_source(sources, true, |contents| {
                    holds_any(contents, self.unit.iter())
                        || (crate::assembly::may_assemble(contents)
                            && !crate::assembly::reads_no_file(contents))
                })
            })
            || self.in_files(listed)
    }

    /// Whether one of `files`, which rustc read, may be how the crate assembles
    /// such a file. One that is gone is not part of the crate any more, and a
    /// stable tree is not looked at again.
    pub(crate) fn in_files(&self, files: &[PathBuf]) -> bool {
        files
            .iter()
            .filter(|file| !file.starts_with(&self.trees) && file.exists())
            .any(|file| self.file_counts(file))
    }

    /// Whether `file` names the build-script unit, or holds assembly that may
    /// read a file.
    fn file_counts(&self, file: &Path) -> bool {
        use crate::target_seed::source_may_hold;
        if source_may_hold(file, &self.unit) {
            return true;
        }
        if !source_may_hold(file, &["asm".to_owned()]) {
            return false;
        }
        // One too large to split into tokens is only searched, a piece at a time.
        let large = std::fs::metadata(file).map_or(true, |metadata| {
            metadata.len() > crate::assembly::SOURCE_LIMIT
        });
        if large {
            return std::fs::File::open(file)
                .and_then(crate::assembly::may_assemble_in)
                .unwrap_or(true);
        }
        std::fs::read(file).map_or(true, |contents| {
            crate::assembly::may_assemble(&contents) && !crate::assembly::reads_no_file(&contents)
        })
    }
}

/// Which of `files`, that a crate is compiled from, names a directive that may
/// make it assemble a file that rustc does not know about. Neither incremental
/// state nor the cache would notice a change to such a file.
///
/// The assembly and the directive can be in different files, as with
/// `global_asm!(include_str!("start.s"))`. What a dependency's macro assembles
/// is in none of them.
pub(crate) fn untracked_assembly<'a>(
    files: impl Iterator<Item = &'a Path> + Clone,
) -> Option<&'a Path> {
    let find = |matches: fn(&[u8]) -> bool| {
        files.clone().find(|file| {
            crate::target_seed::may_be_source(file)
                && std::fs::read(file).is_ok_and(|contents| matches(&contents))
        })
    };
    // Few crates name a directive at all, and splitting into tokens is slow.
    let named = find(crate::assembly::names_a_file_directive)?;
    find(crate::assembly::assembles).map(|_| named)
}

/// Whether [`untracked_assembly`] finds any.
pub(crate) fn assembles_an_untracked_file(files: &[PathBuf]) -> bool {
    untracked_assembly(files.iter().map(PathBuf::as_path)).is_some()
}

/// [`assembles_an_untracked_file`] of the Rust files beside `source`, for a
/// crate that no dep-info lists the files of. A file that assembles and reads
/// text from another counts, since nothing here says what that text holds.
pub(crate) fn may_assemble_an_untracked_file(source: &Path) -> bool {
    source.parent().is_some_and(|sources| {
        any_rust_source(sources, false, |contents| {
            memchr::memmem::find(contents, b"include_str").is_some()
                && crate::assembly::assembles(contents)
        }) || (any_rust_source(sources, false, crate::assembly::names_a_file_directive)
            && any_rust_source(sources, false, crate::assembly::assembles))
    })
}

/// Hand a compilation that bypasses the cache the `OUT_DIR` Cargo gave it.
///
/// A bypassed compilation may replace this process with rustc, and a lease
/// lives only as long as the process holding it, so the compiler must not be
/// left reading a tree nothing protects. Cargo's own tree is the checkout's
/// and needs no lease. The leases go with the value: nothing this process
/// will run reads the stable tree any more.
pub(crate) fn restore() {
    let Some(original) = ORIGINAL.lock().unwrap().take() else {
        return;
    };
    unsafe { std::env::set_var("OUT_DIR", original) };
    LEASES.lock().unwrap().clear();
}

/// Compiler output as the person running Cargo should see it.
///
/// rustc reads the stable copy of `OUT_DIR`, so its paths name that copy. The
/// copy is an implementation detail, and tools such as trybuild match the
/// `target/.../out` path Cargo gave the build script, so on the way out the
/// copy's path becomes Cargo's. What the cache stores is untouched.
pub(crate) fn for_display(bytes: &[u8]) -> Vec<u8> {
    let original = ORIGINAL.lock().unwrap().clone();
    let (Some(original), Some(stable)) = (original, std::env::var_os("OUT_DIR")) else {
        return bytes.to_vec();
    };
    match (stable.to_str(), original.to_str()) {
        (Some(stable), Some(original)) => swap_stable(bytes, stable, original, cfg!(windows)),
        _ => bytes.to_vec(),
    }
}

/// [`swap_paths`] for the native spelling of `stable`, and on Windows for its
/// forward-slash spelling, which a restored hit can carry. Elsewhere a
/// backslash is an ordinary filename character, not a separator.
fn swap_stable(bytes: &[u8], stable: &str, original: &str, windows: bool) -> Vec<u8> {
    let text = swap_paths(bytes, stable, original);
    if windows {
        swap_paths(&text, &stable.replace('\\', "/"), original)
    } else {
        text
    }
}

/// Replace `from` with `to` in `bytes`, escaping both as JSON strings on the
/// lines that are JSON, where a backslash or quote in a path would otherwise
/// leave the line unparseable.
fn swap_paths(bytes: &[u8], from: &str, to: &str) -> Vec<u8> {
    let mut text = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let (from, to) = if line.trim_ascii_start().first() == Some(&b'{') {
            (
                crate::materialize::json_escaped(from),
                crate::materialize::json_escaped(to),
            )
        } else {
            (from.to_owned(), to.to_owned())
        };
        text.extend(crate::materialize::replace_bytes(
            line,
            from.as_bytes(),
            to.as_bytes(),
        ));
    }
    text
}

/// Whether any Rust source below `directory` mentions `OUT_DIR`.
pub(crate) fn sources_mention_out_dir(directory: &Path) -> bool {
    any_rust_source(directory, false, |contents| {
        memchr::memmem::find(contents, b"OUT_DIR").is_some()
    })
}

/// Whether `matches` accepts any Rust source below `directory`, or `unknown`
/// for one that cannot be read and for more files than the scan looks at.
///
/// Hidden directories, `target`, and `node_modules` are skipped: none of them
/// hold a crate's own sources, and a workspace root package would otherwise
/// walk the whole checkout.
fn any_rust_source(directory: &Path, unknown: bool, matches: impl Fn(&[u8]) -> bool) -> bool {
    let mut pending = vec![directory.to_path_buf()];
    let mut scanned = 0;
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            if unknown {
                return true;
            }
            continue;
        };
        for entry in entries {
            let Ok((entry, kind)) = entry.and_then(|entry| {
                let kind = entry.file_type()?;
                Ok((entry, kind))
            }) else {
                if unknown {
                    return true;
                }
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                if !name.starts_with('.') && name != "target" && name != "node_modules" {
                    pending.push(entry.path());
                }
            } else if kind.is_file() && name.ends_with(".rs") {
                scanned += 1;
                if scanned > SCAN_FILE_LIMIT {
                    return unknown;
                }
                if std::fs::read(entry.path()).map_or(unknown, |contents| matches(&contents)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Copy `real` under `root` into a directory named for its contents, and
/// return that directory. `None` when the tree has something a copy could not
/// reproduce faithfully, such as a symlink.
pub(crate) fn stabilize(real: &Path, root: &Path) -> Result<Option<PathBuf>> {
    let mut manifest = Vec::new();
    let mut files = Vec::new();
    let mut directories = Vec::new();
    if !describe_tree(
        real,
        Path::new(""),
        &mut manifest,
        &mut files,
        &mut directories,
    )? {
        return Ok(None);
    }
    let digest = CacheDigest::blake3(&manifest).hash;
    let stable = root.join(&digest);
    // The lease comes first, so a collector that finds the tree unused has
    // already removed it or cannot: whichever way, what is looked at next is
    // a tree this process is guaranteed to keep until it exits.
    lease(root, &digest)?;
    // One publisher per tree at a time, and nobody reuses a tree until its
    // publication is complete: the existence check and the copy sit under
    // the same lock, so a second process either finds the finished,
    // protected tree or waits for it.
    let published = (|| -> Result<bool> {
        let mut publishing = mbx_cache_core::open_shared_lock(&publish_lock_path(root, &digest))?;
        publishing.lock()?;
        match std::fs::symlink_metadata(&stable) {
            Ok(metadata) if !metadata.is_dir() => Ok(false),
            Ok(_) => {
                // Never repair in place: another compiler may hold a lease on
                // this exact path. A damaged tree stays for collection.
                let valid = validate_tree(&stable, real, &manifest).unwrap_or(false);
                if valid {
                    withdraw_access(real, &stable, &files, &directories);
                }
                Ok(valid)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                materialize(real, root, &stable, &manifest, &files, &directories)?;
                Ok(true)
            }
            Err(error) => Err(error.into()),
        }
    })();
    if !matches!(published, Ok(true)) {
        // This compilation will use Cargo's tree. Other readers keep their
        // own leases; neither failure nor fallback touches the shared tree.
        release(root, &digest);
        return published.map(|_| None);
    }
    stamp_use(root, &digest);
    Ok(Some(stable))
}

/// Kept beside the tree so generated file names have no reserved entries.
fn identity_path(tree: &Path) -> PathBuf {
    tree.with_extension("identity")
}

/// The manifest retains the existing key format (paths, types, executable
/// bits and content digests); lengths are recorded separately in walk order.
fn identity(manifest: &[u8], root: &Path, files: &[(PathBuf, bool)]) -> Result<Vec<u8>> {
    let sizes = files
        .iter()
        .map(|(path, _)| std::fs::symlink_metadata(root.join(path)).map(|m| m.len()))
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok(serde_json::to_vec(&(
        std::str::from_utf8(manifest)?,
        sizes,
    ))?)
}

/// Hash every file, including same-size edits, and enumerate the entire tree
/// so extra entries cannot silently change generated code's behavior.
fn validate_tree(stable: &Path, real: &Path, expected: &[u8]) -> Result<bool> {
    use std::io::Read as _;
    // JSON escapes take at most six bytes per manifest byte. Each manifest
    // entry can add at most one u64 length (20 digits plus a comma).
    let max_record = expected
        .len()
        .saturating_mul(6)
        .saturating_add(
            expected
                .iter()
                .filter(|byte| **byte == b'\n')
                .count()
                .saturating_mul(21),
        )
        .saturating_add(8);
    let record = identity_path(stable);
    match std::fs::symlink_metadata(&record) {
        Ok(metadata) if !metadata.is_file() || metadata.len() > max_record as u64 => {
            return Ok(false);
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let recorded = match open_identity(&record) {
        Ok(file) => {
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() > max_record as u64 {
                return Ok(false);
            }
            // Bound the read as well as the stat: a regular file can grow
            // between the two, and its own length must not size an allocation.
            let mut recorded = Vec::new();
            file.take((max_record as u64).saturating_add(1))
                .read_to_end(&mut recorded)?;
            if recorded.len() > max_record {
                return Ok(false);
            }
            Some(recorded)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut manifest = Vec::new();
    let mut files = Vec::new();
    if std::fs::symlink_metadata(stable)?.file_type().is_symlink()
        || !same_layout(real, stable)?
        || !describe_tree(
            stable,
            Path::new(""),
            &mut manifest,
            &mut files,
            &mut Vec::new(),
        )?
        || manifest != expected
    {
        return Ok(false);
    }
    let actual = identity(&manifest, stable, &files)?;
    if let Some(recorded) = recorded {
        return Ok(actual == recorded);
    }
    // Adopt a legacy tree only after checking every byte against the real
    // output's manifest. Only the sidecar changes, under the publish lock;
    // compilers already reading the tree keep the same paths and contents.
    write_identity(stable, &actual)?;
    Ok(true)
}

/// Metadata mismatches must not make us hash arbitrarily large damaged files.
/// Compare against Cargo's tree, which was already hashed for `expected`.
fn same_layout(real: &Path, stable: &Path) -> std::io::Result<bool> {
    fn entries(path: &Path, limit: usize) -> std::io::Result<Vec<std::fs::DirEntry>> {
        let mut entries = std::fs::read_dir(path)?
            .take(limit)
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        Ok(entries)
    }
    let expected = entries(real, usize::MAX)?;
    // One extra entry suffices to reject an arbitrarily wide damaged tree.
    let actual = entries(stable, expected.len().saturating_add(1))?;
    if expected.len() != actual.len() {
        return Ok(false);
    }
    for (expected, actual) in expected.iter().zip(&actual) {
        if expected.file_name() != actual.file_name() {
            return Ok(false);
        }
        let left = std::fs::symlink_metadata(expected.path())?;
        let right = std::fs::symlink_metadata(actual.path())?;
        if left.file_type() != right.file_type() {
            return Ok(false);
        }
        if left.is_dir() {
            if !same_layout(&expected.path(), &actual.path())? {
                return Ok(false);
            }
        } else if left.len() != right.len() || is_executable(&left) != is_executable(&right) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn open_identity(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // The entry can change after lstat. Opening a FIFO must not wait for
        // a writer; validate the opened handle's type before reading it.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(path)
}

fn write_identity(stable: &Path, identity: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut record =
        mbx_cache_core::shared_tempfile_builder().tempfile_in(stable.parent().unwrap())?;
    record.write_all(identity)?;
    record.persist(identity_path(stable))?;
    Ok(())
}

fn publish_lock_path(root: &Path, digest: &str) -> PathBuf {
    root.join(format!("{digest}.publish.lock"))
}

/// Give up this process's lease on a tree and take its file with it.
fn release(root: &Path, digest: &str) {
    let leases = leases_dir(root, digest);
    if let Some(lease) = LEASES.lock().unwrap().remove(&leases) {
        drop(lease.lock);
        let _ = std::fs::remove_file(&lease.path);
        let _ = std::fs::remove_dir(&leases);
    }
}

fn leases_dir(root: &Path, digest: &str) -> PathBuf {
    root.join(format!("{digest}.leases"))
}

fn registrar(root: &Path) -> Result<fslock::LockFile> {
    std::fs::create_dir_all(root)?;
    let mut lock = mbx_cache_core::open_shared_lock(&root.join(REGISTRAR))?;
    lock.lock()?;
    Ok(lock)
}

/// Keep a tree from being collected while this process compiles against it.
///
/// One lock file per process, held until it exits, so a collector can tell a
/// live compilation from the debris of one that died: a lease it can take is
/// nobody's.
fn lease(root: &Path, digest: &str) -> Result<()> {
    let leases = leases_dir(root, digest);
    let mut held = LEASES.lock().unwrap();
    if held.contains_key(&leases) {
        return Ok(());
    }
    let _registrar = registrar(root)?;
    std::fs::create_dir_all(&leases)?;
    // A PID alone repeats across namespaces; an existing lease must never
    // make a compiler wait while holding the registrar.
    let path = leases.join(format!(
        "{}-{}.lease",
        std::process::id(),
        crate::util::random_string(12)
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut lock = mbx_cache_core::open_shared_lock(&path)?;
    if !lock.try_lock()? {
        jdx_err::bail!("the OUT_DIR lease {} is already held", path.display());
    }
    held.insert(leases, Lease { path, lock });
    Ok(())
}

/// Whether a compilation holds a lease on the tree. Called under the
/// registrar, so the answer holds until it is released. Lease files nobody
/// holds are removed along the way when `prune` is set.
fn leased(root: &Path, digest: &str, prune: bool) -> std::io::Result<bool> {
    let leases = leases_dir(root, digest);
    let entries = match std::fs::read_dir(&leases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let mut lock = mbx_cache_core::open_shared_lock(&entry.path())?;
        if !lock.try_lock()? {
            return Ok(true);
        }
        drop(lock);
        if prune {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(false)
}

/// Describe a tree in an order and form that two copies of the same bytes
/// share: relative paths with `/` separators, the executable bit, and each
/// file's content digest. Returns `false` for a tree that cannot be copied.
fn describe_tree(
    root: &Path,
    relative: &Path,
    manifest: &mut Vec<u8>,
    files: &mut Vec<(PathBuf, bool)>,
    directories: &mut Vec<PathBuf>,
) -> Result<bool> {
    let directory = root.join(relative);
    let mut entries = std::fs::read_dir(&directory)
        .wrap_err_with(|| format!("failed to read {}", directory.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Ok(false);
        };
        // A backslash is a legal byte in a Unix file name and the separator
        // on Windows; a name carrying one would spell the same as a nested
        // path. Such a tree keeps Cargo's `OUT_DIR`, as does one with a
        // newline, the record separator, in a name.
        if name.contains('\\') || name.contains('\n') {
            return Ok(false);
        }
        let path = relative.join(name);
        let spelled = path.to_string_lossy().replace('\\', "/");
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            return Ok(false);
        } else if metadata.is_dir() {
            manifest.extend_from_slice(b"d ");
            manifest.extend_from_slice(format!("{}:", spelled.len()).as_bytes());
            manifest.extend_from_slice(spelled.as_bytes());
            manifest.push(b'\n');
            directories.push(path.clone());
            if !describe_tree(root, &path, manifest, files, directories)? {
                return Ok(false);
            }
        } else if metadata.is_file() {
            let executable = is_executable(&metadata);
            let digest = CacheDigest::blake3_file(&entry.path())?;
            manifest.extend_from_slice(if executable { b"x " } else { b"f " });
            manifest.extend_from_slice(digest.hash.as_bytes());
            manifest.push(b' ');
            // Length-prefixed, so no spelling of one name can read as another
            // name plus a separator.
            manifest.extend_from_slice(format!("{}:", spelled.len()).as_bytes());
            manifest.extend_from_slice(spelled.as_bytes());
            manifest.push(b'\n');
            files.push((path, executable));
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copy the tree into place through a staging directory renamed at the end,
/// so a reader never sees a partial tree under the final name. Two shims
/// copying the same tree at once both finish; whichever renames second finds
/// the name taken and discards its own copy.
fn materialize(
    real: &Path,
    root: &Path,
    stable: &Path,
    manifest: &[u8],
    files: &[(PathBuf, bool)],
    directories: &[PathBuf],
) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let name = stable
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staging = root.join(format!("{STAGING_PREFIX}{name}-{}", std::process::id()));
    let _ = remove_tree(&staging);
    create_private_directory(&staging)?;
    let copied = (|| -> Result<()> {
        for directory in directories {
            std::fs::create_dir_all(staging.join(directory))?;
        }
        for (file, _) in files {
            let source = real.join(file);
            let destination = staging.join(file);
            mbx_cache_core::clone_or_copy(&source, &destination)
                .wrap_err_with(|| format!("failed to copy {}", source.display()))?;
            // Cargo compares every file in a unit's dep-info with the time it
            // started the unit, and this copy is made after that, while rustc
            // runs. Keeping the build script's time keeps the next build from
            // taking the copy for a changed input and compiling the unit again.
            // Through a read-only handle, since a build script may have made
            // the file read-only and the copy keeps its mode.
            let modified = std::fs::metadata(&source)?.modified()?;
            crate::materialize::set_modified(&destination, modified)?;
            // Read-only: the tree is shared by every checkout whose generated
            // sources match, and a write through one compilation would leave
            // it disagreeing with its own name. A compilation that writes into
            // `OUT_DIR` fails loudly here rather than corrupting the others.
            make_read_only(&destination, &source)?;
        }
        // The directories too, or a file could be unlinked and replaced
        // through its writable parent. Deepest last, so the walk above them
        // could still create them.
        for directory in directories.iter().rev() {
            make_directory_read_only(&staging.join(directory), &real.join(directory))?;
        }
        Ok(())
    })();
    if let Err(error) = copied {
        let _ = remove_tree(&staging);
        return Err(error);
    }
    // The copy is what carries the name, so it is the copy that is checked
    // against it. Cargo runs the build script to completion before rustc, so
    // the source tree does not move under the shim in practice; if something
    // does move it, the digest would name bytes nobody copied, and the copy
    // is discarded rather than published under that name.
    let mut copied_manifest = Vec::new();
    let described = describe_tree(
        &staging,
        Path::new(""),
        &mut copied_manifest,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    if !matches!(described, Ok(true)) || copied_manifest != manifest {
        let _ = remove_tree(&staging);
        jdx_err::bail!("the build-script output changed while it was being copied");
    }
    // Publish the identity atomically before exposing the tree. Readers use
    // the publication lock; a crash here leaves an unused sidecar, never a
    // tree that can be mistaken for a validated publication.
    let recorded =
        identity(manifest, &staging, files).and_then(|record| write_identity(stable, &record));
    if let Err(error) = recorded {
        let _ = remove_tree(&staging);
        return Err(error);
    }
    match std::fs::rename(&staging, stable) {
        // The top directory last, and after the move: macOS will not rename
        // a directory it cannot write, since the move rewrites its parent
        // entry.
        // A tree that could not be protected is not left standing: the next
        // process would take it for a finished one.
        Ok(()) => match make_directory_read_only(stable, real) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = remove_tree(stable);
                Err(error).wrap_err_with(|| format!("failed to protect {}", stable.display()))
            }
        },
        Err(_) if stable.is_dir() => {
            let _ = remove_tree(&staging);
            Ok(())
        }
        Err(error) => {
            let _ = remove_tree(&staging);
            Err(error).wrap_err_with(|| format!("failed to place {}", stable.display()))
        }
    }
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// A directory only this user can enter, until its contents have the
/// permissions they are to keep.
fn create_private_directory(path: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Take away access to a shared tree that this checkout's own output does not
/// give, as where an earlier mbx made every copy readable by everyone.
///
/// Best effort: what another user of a shared cache made is theirs to protect.
/// This applies even while another account compiles against the tree. That
/// compilation can fail, and its next build uses Cargo's own `OUT_DIR`.
#[cfg(unix)]
fn withdraw_access(real: &Path, stable: &Path, files: &[(PathBuf, bool)], directories: &[PathBuf]) {
    use std::os::unix::fs::PermissionsExt as _;
    let paths = std::iter::once(Path::new(""))
        .chain(directories.iter().map(PathBuf::as_path))
        .chain(files.iter().map(|(path, _)| path.as_path()));
    for path in paths {
        let shared = stable.join(path);
        let result = (|| {
            // One handle to look and to change, so whatever is at this path
            // can only lose access.
            let entry = open_entry(&shared)?;
            let given = entry.metadata()?.permissions().mode() & 0o777;
            let own = std::fs::File::open(real.join(path))?;
            // Only the owner's bits are kept regardless: this user has to read
            // the tree.
            let kept = given & (access_for_others(&entry, &own)? | 0o700);
            if kept != given {
                entry.set_permissions(std::fs::Permissions::from_mode(kept))?;
            }
            Ok::<_, std::io::Error>(())
        })();
        if let Err(error) = result {
            log::debug!("{} keeps its permissions: {error}", shared.display());
        }
    }
}

#[cfg(not(unix))]
fn withdraw_access(_: &Path, _: &Path, _: &[(PathBuf, bool)], _: &[PathBuf]) {}

/// Open a file or directory of a shared tree to change its permissions. Another
/// user of a shared cache may be able to replace it, so neither a symlink nor a
/// pipe is followed or waited for.
#[cfg(unix)]
fn open_entry(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

/// The group and other permissions a copy can have without letting in anyone
/// its source keeps out.
///
/// A copy takes the cache directory's group where that is setgid, and always
/// on macOS. The source's group permissions are not meant for that group, whose
/// members may be in either class of the source: they get what both allow. So
/// do the users that an access control list on the copy names, since its group
/// permissions are the most that any of them can have.
///
/// Those of a source with such a list do not say what its group can do, so its
/// copy is for this user alone.
#[cfg(unix)]
fn access_for_others(copy: &std::fs::File, source: &std::fs::File) -> std::io::Result<u32> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    if has_access_list(source)? {
        return Ok(0);
    }
    let metadata = source.metadata()?;
    let mode = metadata.permissions().mode() & 0o077;
    if copy.metadata()?.gid() == metadata.gid() && !has_access_list(copy)? {
        return Ok(mode);
    }
    let both = (mode >> 3) & mode;
    Ok(both << 3 | both)
}

/// Whether a file has a POSIX access control list beyond its mode. Files
/// inherit one from a directory that has a default list.
#[cfg(target_os = "linux")]
fn has_access_list(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open, the name is NUL-terminated, and a size
    // of zero asks for the length without writing to the buffer.
    let length = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"system.posix_acl_access".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if length >= 0 {
        return Ok(length > 0);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        // No list, or a filesystem or kernel without them.
        Some(libc::ENODATA | libc::EOPNOTSUPP | libc::ENOSYS) => Ok(false),
        _ => Err(error),
    }
}

/// The lists of other systems are separate from the mode, and not looked at.
#[cfg(all(unix, not(target_os = "linux")))]
fn has_access_list(_: &std::fs::File) -> std::io::Result<bool> {
    Ok(false)
}

/// Make a copy read-only, for the users who can read what it is a copy of.
#[cfg(unix)]
fn make_read_only(path: &Path, source: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let source = std::fs::File::open(source)?;
    // The executable bit is part of the tree's name, so the owner's stands for
    // any that the source has.
    let owner = if is_executable(&source.metadata()?) {
        0o500
    } else {
        0o400
    };
    let copy = open_entry(path)?;
    let mode = access_for_others(&copy, &source)? & 0o055 | owner;
    copy.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn make_read_only(path: &Path, _source: &Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(path, permissions)
}

#[cfg(unix)]
fn make_directory_read_only(path: &Path, source: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let copy = open_entry(path)?;
    let mode = access_for_others(&copy, &std::fs::File::open(source)?)? & 0o055 | 0o500;
    copy.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Windows has no directory permission that stops entries being replaced,
/// only the file attribute, which the files already carry.
#[cfg(not(unix))]
fn make_directory_read_only(_path: &Path, _source: &Path) -> std::io::Result<()> {
    Ok(())
}

fn marker_path(root: &Path, digest: &str) -> PathBuf {
    root.join(format!("{digest}.used"))
}

/// Note that a tree was used, at most once an hour.
fn stamp_use(root: &Path, digest: &str) {
    let marker = marker_path(root, digest);
    let fresh = std::fs::metadata(&marker)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|since| since < USE_STAMP_INTERVAL);
    if !fresh {
        // The time is set rather than left to the write: Windows does not
        // move a file's time for a write of nothing.
        let _ =
            std::fs::File::create(&marker).and_then(|file| file.set_modified(SystemTime::now()));
    }
}

/// What a collection of stable trees removed and left.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PruneOutcome {
    pub removed_directories: u64,
    pub removed_bytes: u64,
    pub remaining_directories: u64,
    pub remaining_bytes: u64,
}

/// Remove trees nothing has used for `max_age`, the least recently used of
/// the rest until they fit `max_bytes`, and staging directories left by a
/// copy that never finished.
///
/// A removed tree costs at most a rebuild: the next compilation that needs it
/// finds the path in its dep-info missing, Cargo runs rustc again, and the
/// shim copies the tree back before looking the compilation up. Nothing is
/// keyed to the tree's presence, only to its contents.
pub(crate) fn collect(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
) -> Result<PruneOutcome> {
    collect_with(root, max_bytes, max_age, dry_run, retired::sweep, || {})
}

fn collect_with(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    sweep_retired: impl FnOnce(&Path) -> retired::SweepOutcome,
    mut on_retired: impl FnMut(),
) -> Result<PruneOutcome> {
    let mut outcome = PruneOutcome::default();
    if !dry_run {
        let swept = sweep_retired(root);
        outcome.removed_directories += swept.removed as u64;
        outcome.removed_bytes += swept.bytes;
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(outcome),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", root.display()));
        }
    };
    let now = SystemTime::now();
    // Trees by age, oldest first, so what the budget evicts is what was used
    // least recently.
    let mut trees: Vec<(String, PathBuf, u64, Option<Duration>)> = Vec::new();
    let mut lease_dirs = Vec::new();
    let mut identities = std::collections::BTreeMap::new();
    let mut staging_bytes = 0_u64;
    for entry in entries {
        // An entry that cannot be read is still on the disk. It is kept and
        // counted, not skipped, so a budget sized from this walk sees it.
        let Ok(entry) = entry else {
            outcome.remaining_directories += 1;
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if retired::is_retired_name(&entry.file_name()) {
            let bytes = tree_bytes(&path);
            if dry_run && (max_bytes.is_some() || max_age.is_some()) {
                outcome.removed_directories += 1;
                outcome.removed_bytes = outcome.removed_bytes.saturating_add(bytes);
            } else {
                staging_bytes = staging_bytes.saturating_add(bytes);
            }
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(kind) => kind.is_dir(),
            Err(_) => {
                outcome.remaining_directories += 1;
                outcome.remaining_bytes = outcome.remaining_bytes.saturating_add(tree_bytes(&path));
                continue;
            }
        };
        if !is_dir {
            if let Some(digest) = name
                .strip_suffix(".identity")
                .filter(|name| is_digest_name(name))
            {
                identities.insert(
                    digest.to_owned(),
                    std::fs::symlink_metadata(&path).map_or(0, |metadata| metadata.len()),
                );
            }
            continue;
        }
        if name.starts_with(STAGING_PREFIX) {
            let abandoned = age_of(&path, now).is_some_and(|age| age > STAGING_MAX_AGE);
            if abandoned && !dry_run {
                let _ = remove_tree(&path);
            }
            // What is still on the disk counts toward the budget, so a
            // discarded tree whose deletion failed is not forgotten.
            // A dry run projecting a sweep leaves out an abandoned one, which
            // the sweep deletes; a measurement (no limits) counts what is
            // on the disk.
            let projecting = dry_run && (max_bytes.is_some() || max_age.is_some());
            if !(abandoned && projecting) && path.exists() {
                staging_bytes = staging_bytes.saturating_add(tree_bytes(&path));
            }
            continue;
        }
        if let Some(digest) = name.strip_suffix(".leases") {
            if is_digest_name(digest) {
                lease_dirs.push(digest.to_owned());
            }
            continue;
        }
        if !is_digest_name(&name) {
            continue;
        }
        let age = age_of(&marker_path(root, &name), now).or_else(|| age_of(&path, now));
        trees.push((name, path, 0, age));
    }
    trees.sort_by_key(|tree| std::cmp::Reverse(tree.3));
    let mut remaining_bytes = identities
        .values()
        .fold(staging_bytes, |bytes, size| bytes.saturating_add(*size));
    for tree in &mut trees {
        let contents = tree_bytes(&tree.1);
        tree.2 = contents.saturating_add(identities.remove(&tree.0).unwrap_or(0));
        remaining_bytes = remaining_bytes.saturating_add(contents);
    }
    // A failed publication or an older collector can leave only a record,
    // without a lease directory. Count and collect it independently. Taking
    // the registrar prevents a publisher from acquiring its lease between
    // the absence check and deletion; an active publisher keeps its record.
    for (digest, bytes) in identities {
        if dry_run && max_bytes.is_none() && max_age.is_none() {
            continue;
        }
        let _registrar = registrar(root)?;
        if root.join(&digest).exists() || leased(root, &digest, !dry_run).unwrap_or(true) {
            continue;
        }
        let projecting = dry_run && (max_bytes.is_some() || max_age.is_some());
        if projecting
            || (!dry_run && std::fs::remove_file(identity_path(&root.join(&digest))).is_ok())
        {
            remaining_bytes = remaining_bytes.saturating_sub(bytes);
            outcome.removed_bytes = outcome.removed_bytes.saturating_add(bytes);
        }
    }
    let mut kept = trees.len() as u64;
    for (name, path, bytes, age) in &trees {
        let expired = max_age.is_some_and(|max_age| age.is_some_and(|age| age > max_age));
        let over_budget = max_bytes.is_some_and(|max_bytes| remaining_bytes > max_bytes);
        if !expired && !over_budget {
            continue;
        }
        // Keep the registrar through the lease check and rename, so a
        // compilation finds either a complete tree or a missing name.
        // Delete the detached tree after releasing it. A tree whose leases
        // cannot be read is treated as leased. A dry run asks the same
        // question, so what it projects is what a sweep would do.
        let _registrar = registrar(root)?;
        if leased(root, name, !dry_run).unwrap_or(true) {
            continue;
        }
        let mut leftover = 0_u64;
        let tree = if !dry_run {
            let tree = match RetiredTree::retire(path) {
                Ok(tree) => tree,
                Err(error) => {
                    log::warn!(
                        "could not retire the generated source tree {}: {error}",
                        path.display()
                    );
                    continue;
                }
            };
            let _ = std::fs::remove_file(marker_path(root, name));
            let identity = identity_path(path);
            if std::fs::remove_file(&identity).is_err() {
                // Measure before releasing the registrar: a new publisher
                // may write a different record once the tree is detached.
                leftover = std::fs::metadata(identity).map_or(0, |metadata| metadata.len());
            }
            let _ = std::fs::remove_dir_all(leases_dir(root, name));
            let _ = std::fs::remove_file(publish_lock_path(root, name));
            tree
        } else {
            None
        };
        drop(_registrar);
        if let Some(tree) = tree {
            on_retired();
            let path = tree.path().to_path_buf();
            if let Err(error) = tree.remove() {
                log::warn!(
                    "could not remove retired generated sources {}: {error}",
                    path.display()
                );
                leftover = leftover.saturating_add(tree_bytes(&path));
            }
        }
        kept -= 1;
        // Bytes of a discarded tree whose deletion failed are still on disk.
        remaining_bytes = remaining_bytes.saturating_sub(bytes.saturating_sub(leftover));
        outcome.removed_directories += 1;
        outcome.removed_bytes = outcome
            .removed_bytes
            .saturating_add(bytes.saturating_sub(leftover));
    }
    outcome.remaining_directories += kept;
    outcome.remaining_bytes = outcome.remaining_bytes.saturating_add(remaining_bytes);
    // Leases of a tree that was never published, or is gone: a copy that
    // failed after its lease was taken, or a process that died between the
    // two. Nobody holds them, so nobody is waiting on the tree.
    if !dry_run {
        for digest in lease_dirs {
            if root.join(&digest).is_dir() {
                continue;
            }
            let _registrar = registrar(root)?;
            // A publisher may have completed and exited after the check
            // above. Recheck under the registrar before removing its locks.
            // Identity deletion belongs to the earlier, byte-accounted sweep.
            if !root.join(&digest).is_dir() && !leased(root, &digest, true).unwrap_or(true) {
                let _ = std::fs::remove_dir_all(leases_dir(root, &digest));
                let _ = std::fs::remove_file(publish_lock_path(root, &digest));
            }
        }
    }
    Ok(outcome)
}

/// Bytes and count of stable trees, for reports and budgets.
///
/// `None` when the root cannot be listed: no walk can measure what it cannot
/// read, and a caller sizing a budget must know it is missing a number rather
/// than be handed a zero.
pub(crate) fn stats(root: &Path) -> Option<PruneOutcome> {
    collect(root, None, None, true).ok()
}

fn is_digest_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn age_of(path: &Path, now: SystemTime) -> Option<Duration> {
    let modified = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()?;
    now.duration_since(modified).ok()
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    retired::remove_tree(path)
}

fn tree_bytes(directory: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                total += metadata.len();
            }
        }
    }
    total
}

/// Let go of every lease this process holds under `root`, as the exit of the
/// compilations that took them would. Only tests need this: a shim is one
/// compilation, and its leases end with it.
#[cfg(test)]
fn release_all_under(root: &Path) {
    LEASES
        .lock()
        .unwrap()
        .retain(|path, _| !path.starts_with(root));
}

#[cfg(test)]
#[path = "out_dir_tests.rs"]
mod tests;
