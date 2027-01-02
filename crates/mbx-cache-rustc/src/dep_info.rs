use super::{
    ActionContext, ActionInput, Argument, BypassReason, MAX_NATIVE_INPUT_BYTES,
    MAX_PREDICTED_INPUTS, PathMapping, RustcInvocation, normalize_components,
};
#[cfg(test)]
use mbx_cache_core::CacheDigest;
use mbx_cache_core::{
    FileDigestCache, FileDigestResolution, FileDigestScope, FileIdentity, FileSnapshot,
    RecordedFileDigest, digest_file, digest_file_validated,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A side-effect-minimized rustc invocation that emits only dependency data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepInfoCommand {
    arguments: Vec<OsString>,
    output: PathBuf,
}

impl DepInfoCommand {
    /// Arguments for the real compiler, excluding the compiler executable.
    pub fn arguments(&self) -> &[OsString] {
        &self.arguments
    }

    /// Exact file the compiler must populate with dep-info.
    pub fn output(&self) -> &Path {
        &self.output
    }
}

/// The source and environment inputs reported by rustc's dep-info output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustcDepInfo {
    /// Source paths listed in the first dep-info dependency rule.
    pub files: Vec<PathBuf>,
    /// Environment inputs recorded by rustc `# env-dep:` lines.
    pub environment: BTreeMap<String, Option<String>>,
}

impl RustcDepInfo {
    /// Read and parse a dep-info file, treating missing or non-UTF-8 output as
    /// an explicit cache bypass.
    pub fn read(path: &Path) -> Result<Self, BypassReason> {
        let contents =
            std::fs::read_to_string(path).map_err(|error| BypassReason::DepInfoRead {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        Self::parse(&contents)
    }

    /// Parse rustc's Makefile-style dep-info format.
    ///
    /// This intentionally follows Cargo's parser contract: the first target
    /// rule contains all source dependencies, spaces are escaped with a
    /// trailing backslash on each token fragment, and `# env-dep:` records
    /// contain the environment observed by `env!` and `option_env!`.
    pub fn parse(contents: &str) -> Result<Self, BypassReason> {
        let mut files = BTreeSet::new();
        let mut environment = BTreeMap::new();
        let mut found_dependencies = false;

        for line in contents.lines() {
            if let Some(record) = line.strip_prefix("# env-dep:") {
                let (name, value) = record
                    .split_once('=')
                    .map_or((record, None), |(name, value)| (name, Some(value)));
                let name = unescape_environment(name)?;
                if name.is_empty() {
                    return Err(BypassReason::MalformedDepInfo(
                        "environment input has an empty name".into(),
                    ));
                }
                let value = value.map(unescape_environment).transpose()?;
                if environment
                    .insert(name.clone(), value.clone())
                    .is_some_and(|previous| previous != value)
                {
                    return Err(BypassReason::ConflictingEnvironment(name));
                }
                continue;
            }

            let Some(separator) = line.find(": ") else {
                continue;
            };
            if found_dependencies {
                continue;
            }
            found_dependencies = true;
            let mut fragments = line[separator + 2..].split_whitespace();
            while let Some(fragment) = fragments.next() {
                let mut file = fragment.to_string();
                while file.ends_with('\\') {
                    file.pop();
                    let continuation = fragments.next().ok_or_else(|| {
                        BypassReason::MalformedDepInfo(
                            "dependency path ends with an unterminated escape".into(),
                        )
                    })?;
                    file.push(' ');
                    file.push_str(continuation);
                }
                if file.is_empty() {
                    return Err(BypassReason::MalformedDepInfo(
                        "dependency path is empty".into(),
                    ));
                }
                files.insert(PathBuf::from(file));
            }
        }

        if !found_dependencies {
            return Err(BypassReason::MalformedDepInfo(
                "dependency rule is missing".into(),
            ));
        }
        if files.is_empty() {
            return Err(BypassReason::MalformedDepInfo(
                "dependency rule contains no inputs".into(),
            ));
        }
        Ok(Self {
            files: files.into_iter().collect(),
            environment,
        })
    }
}

/// A complete, content-addressed compiler input manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredInputs {
    pub(super) working_dir: PathBuf,
    /// Content-addressed compiler input files.
    pub inputs: Vec<ActionInput>,
    /// Environment inputs captured from dep-info.
    pub environment: BTreeMap<String, Option<String>>,
    /// What each input looked like on disk when its digest was established,
    /// index-aligned with `inputs`; `None` where the filesystem gave nothing to
    /// compare against later. Lets `verify` confirm an input by stat instead of
    /// by reading it again.
    identities: Vec<Option<FileIdentity>>,
    /// Inputs that entered only because they sit in a native search directory,
    /// not because dep-info or the invocation named them. They belong in a
    /// shared action key, but they are not the crate's own sources.
    native_only: BTreeSet<PathBuf>,
    /// What collecting native inputs traversed. Its timestamps guard changes
    /// made during compilation that leave only old files behind.
    native_walk: NativeWalk,
}

/// The directories, traversed symlink aliases, and skipped files a native
/// search scan depended on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct NativeWalk {
    /// Symlink paths traversed when resolving native file symlinks.
    aliases: BTreeSet<PathBuf>,
    /// Every directory listed or traversed, under the name it was searched by.
    /// An entry renamed into or removed from one changes its modification time,
    /// which nothing about the entries found afterwards need show.
    directories: BTreeSet<PathBuf>,
    /// Regular files excluded from the key based on their contents at scan time.
    skipped: BTreeSet<PathBuf>,
}

impl NativeWalk {
    pub(super) fn extend(&mut self, other: Self) {
        self.aliases.extend(other.aliases);
        self.directories.extend(other.directories);
        self.skipped.extend(other.skipped);
    }

    fn verify_not_modified_since(&self, started_at: SystemTime) -> Result<(), BypassReason> {
        let aliases = self
            .aliases
            .iter()
            .map(|path| (path, std::fs::symlink_metadata(path)));
        let directories = self
            .directories
            .iter()
            .chain(&self.skipped)
            .map(|path| (path, std::fs::metadata(path)));
        for (path, metadata) in aliases.chain(directories) {
            let modified = metadata
                .and_then(|metadata| metadata.modified())
                .map_err(|error| BypassReason::InputRead {
                    path: path.clone(),
                    message: error.to_string(),
                })?;
            if modified >= started_at {
                return Err(BypassReason::InputModifiedDuringCompilation(path.clone()));
            }
        }
        Ok(())
    }
}

/// Physical file identity used to deduplicate native search byte budgets
/// across versioned symlinks, hardlinks, and overlapping `-L native=` paths.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum NativeFileKey {
    #[cfg(unix)]
    Inode {
        dev: u64,
        ino: u64,
    },
    CanonicalPath(PathBuf),
}

#[cfg(unix)]
fn native_file_key(
    metadata: &std::fs::Metadata,
    canonical_path: impl FnOnce() -> PathBuf,
) -> NativeFileKey {
    use std::os::unix::fs::MetadataExt;
    let ino = metadata.ino();
    if ino != 0 {
        NativeFileKey::Inode {
            dev: metadata.dev(),
            ino,
        }
    } else {
        NativeFileKey::CanonicalPath(canonical_path())
    }
}

#[cfg(not(unix))]
fn native_file_key(
    _metadata: &std::fs::Metadata,
    canonical_path: impl FnOnce() -> PathBuf,
) -> NativeFileKey {
    NativeFileKey::CanonicalPath(canonical_path())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ObjectDigestKey {
    object: mbx_cache_core::FileObjectIdentity,
    len: u64,
    modified: SystemTime,
    changed: Option<(i64, i64)>,
}

impl ObjectDigestKey {
    fn from_identity(identity: &FileIdentity) -> Option<Self> {
        let object = identity.object.as_ref()?;
        if object.inode == 0 {
            return None;
        }
        Some(Self {
            object: object.clone(),
            len: identity.len,
            modified: identity.modified,
            changed: identity.changed,
        })
    }
}

#[derive(Clone, Copy)]
enum DigestQuerySlot {
    None,
    Direct(usize),
    AliasOf(usize),
}

impl DiscoveredInputs {
    #[cfg(test)]
    pub(crate) fn from_paths(
        working_dir: &Path,
        paths: BTreeSet<PathBuf>,
        environment: BTreeMap<String, Option<String>>,
        digests: &dyn FileDigestCache,
    ) -> Result<Self, BypassReason> {
        Self::from_paths_with_metadata(
            working_dir,
            paths,
            environment,
            digests,
            &mut BTreeMap::new(),
        )
    }

    pub(crate) fn from_paths_with_metadata(
        working_dir: &Path,
        paths: BTreeSet<PathBuf>,
        environment: BTreeMap<String, Option<String>>,
        digests: &dyn FileDigestCache,
        prefetched_metadata: &mut BTreeMap<PathBuf, std::fs::Metadata>,
    ) -> Result<Self, BypassReason> {
        if !working_dir.is_absolute() {
            return Err(BypassReason::RelativeWorkingDirectory(
                working_dir.to_path_buf(),
            ));
        }
        let working_dir = normalize_components(working_dir);
        // Stat everything first: the identities drive one batched ledger
        // lookup, so an upstream rlib the session already hashed -- once, when
        // it was materialized or published -- is not read again by every crate
        // that links it. A file the filesystem reports no modification time
        // for gets no identity and is simply hashed.
        let mut identified = Vec::with_capacity(paths.len());
        for path in paths {
            let metadata = match prefetched_metadata.remove(&path) {
                Some(metadata) => metadata,
                None => std::fs::metadata(&path).map_err(|error| BypassReason::InputRead {
                    path: path.clone(),
                    message: error.to_string(),
                })?,
            };
            if !metadata.is_file() {
                return Err(BypassReason::InputRead {
                    path,
                    message: "input is not a regular file".into(),
                });
            }
            let identity = FileIdentity::for_digest_cache(&path, &metadata).map_err(|error| {
                BypassReason::InputRead {
                    path: path.clone(),
                    message: error.to_string(),
                }
            })?;
            identified.push((path, identity));
        }
        // Deduplicate queries by physical file object identity before calling
        // `digests.resolve`, so versioned symlinks and hardlinks pointing at
        // the same file are resolved and hashed once rather than once per alias.
        let mut key_to_query = BTreeMap::<ObjectDigestKey, usize>::new();
        let mut queries = Vec::with_capacity(identified.len());
        let mut slots = Vec::with_capacity(identified.len());
        for (_, identity) in &identified {
            match identity {
                None => slots.push(DigestQuerySlot::None),
                Some(identity) => {
                    if let Some(key) = ObjectDigestKey::from_identity(identity) {
                        if let Some(&query_index) = key_to_query.get(&key) {
                            slots.push(DigestQuerySlot::AliasOf(query_index));
                        } else {
                            let query_index = queries.len();
                            queries.push(identity.clone());
                            key_to_query.insert(key, query_index);
                            slots.push(DigestQuerySlot::Direct(query_index));
                        }
                    } else {
                        let query_index = queries.len();
                        queries.push(identity.clone());
                        slots.push(DigestQuerySlot::Direct(query_index));
                    }
                }
            }
        }
        let recorded = digests.resolve(FileDigestScope::Content, &queries);
        let mut resolved_digests: Vec<Option<mbx_cache_core::CacheDigest>> =
            vec![None; queries.len()];
        let mut inputs = Vec::with_capacity(identified.len());
        let mut identities = Vec::with_capacity(identified.len());
        let mut fresh = Vec::new();
        for ((path, identity), slot) in identified.into_iter().zip(slots) {
            let cached = match slot {
                DigestQuerySlot::Direct(query_index) => match recorded.get(query_index) {
                    Some(FileDigestResolution::Digest(digest))
                        if identity.as_ref().is_some_and(|identity| {
                            identity.len == digest.size
                                && identity.still_describes().unwrap_or(false)
                        }) =>
                    {
                        resolved_digests[query_index] = Some(digest.clone());
                        Some(digest.clone())
                    }
                    _ => None,
                },
                DigestQuerySlot::AliasOf(query_index) => {
                    resolved_digests[query_index].as_ref().and_then(|digest| {
                        let identity = identity.as_ref()?;
                        (identity.len == digest.size && identity.still_describes().unwrap_or(false))
                            .then(|| digest.clone())
                    })
                }
                DigestQuerySlot::None => None,
            };
            let digest = if let Some(digest) = cached {
                identities.push(identity);
                digest
            } else {
                let observed =
                    digest_file_validated(FileDigestScope::Content, &path).map_err(|error| {
                        BypassReason::InputRead {
                            path: path.clone(),
                            message: error.to_string(),
                        }
                    })?;
                let (digest, observed_identity) = if let Some(observed) = observed {
                    let digest = observed.resolution.into_digest().ok_or_else(|| {
                        BypassReason::InputRead {
                            path: path.clone(),
                            message: "content digest resolution returned no digest".into(),
                        }
                    })?;
                    if let Some(file) = observed.cache_identity.clone()
                        && file.len == digest.size
                    {
                        if let DigestQuerySlot::Direct(query_index) = slot
                            && identity
                                .as_ref()
                                .and_then(ObjectDigestKey::from_identity)
                                .is_some_and(|expected| {
                                    ObjectDigestKey::from_identity(&file).as_ref()
                                        == Some(&expected)
                                })
                        {
                            resolved_digests[query_index] = Some(digest.clone());
                        }
                        fresh.push(RecordedFileDigest {
                            file,
                            digest: digest.clone(),
                        });
                    }
                    (digest, observed.cache_identity)
                } else {
                    let digest = digest_file(FileDigestScope::Content, &path)
                        .and_then(|resolution| {
                            resolution.into_digest().ok_or_else(|| {
                                std::io::Error::other(
                                    "content digest resolution returned no digest",
                                )
                            })
                        })
                        .map_err(|error| BypassReason::InputRead {
                            path: path.clone(),
                            message: error.to_string(),
                        })?;
                    (digest, None)
                };
                identities.push(observed_identity);
                digest
            };
            inputs.push(ActionInput { path, digest });
        }
        if !fresh.is_empty() {
            digests.record(FileDigestScope::Content, fresh);
        }
        Ok(Self {
            working_dir,
            inputs,
            environment,
            identities,
            native_only: BTreeSet::new(),
            native_walk: NativeWalk::default(),
        })
    }

    /// Mark inputs that were found only by scanning native search directories.
    pub(crate) fn with_native_only(mut self, native_only: BTreeSet<PathBuf>) -> Self {
        self.native_only = native_only;
        self
    }

    pub(super) fn with_native_walk(mut self, walk: NativeWalk) -> Self {
        self.native_walk = walk;
        self
    }

    /// Whether `path` is an input only because a native search directory holds it.
    pub fn is_native_only(&self, path: &Path) -> bool {
        self.native_only.contains(path)
    }

    /// Reject inputs whose modification time overlaps the compiler invocation.
    ///
    /// Input contents are first hashed after rustc reports their paths. This
    /// timestamp barrier prevents a post-compile write from being mistaken for
    /// the contents that produced the artifact. `verify` closes the remaining
    /// race after hashing.
    pub fn verify_not_modified_since(&self, started_at: SystemTime) -> Result<(), BypassReason> {
        self.verify_not_modified_since_with_snapshots(started_at, &BTreeMap::new())
    }

    /// Reject inputs that changed from snapshots captured before rustc ran,
    /// falling back to the wall-clock barrier for inputs only dep-info named.
    ///
    /// A snapshot may use metadata or content depending on what its filesystem
    /// can compare reliably. Metadata snapshots need a change token: without
    /// one a same-length rewrite can restore its mtime.
    pub fn verify_not_modified_since_with_snapshots(
        &self,
        started_at: SystemTime,
        before: &BTreeMap<PathBuf, FileSnapshot>,
    ) -> Result<(), BypassReason> {
        self.verify_snapshots(Some(started_at), before)
    }

    /// Like [`Self::verify_not_modified_since_with_snapshots`], but judging
    /// only the inputs that have a snapshot. Use it when the compiler may
    /// legitimately write other inputs, such as generated files, while it runs.
    pub fn verify_snapshots_unchanged(
        &self,
        before: &BTreeMap<PathBuf, FileSnapshot>,
    ) -> Result<(), BypassReason> {
        self.verify_snapshots(None, before)
    }

    fn verify_snapshots(
        &self,
        started_at: Option<SystemTime>,
        before: &BTreeMap<PathBuf, FileSnapshot>,
    ) -> Result<(), BypassReason> {
        // A metadata-only change keeps the result, so it must not hide a
        // content change to a later input.
        let mut metadata_changed = None;
        for input in &self.inputs {
            if let Some(previous) = before.get(&input.path)
                && previous.proves_content_change()
            {
                let metadata =
                    std::fs::metadata(&input.path).map_err(|error| BypassReason::InputRead {
                        path: input.path.clone(),
                        message: error.to_string(),
                    })?;
                let identity = FileIdentity::for_digest_cache(&input.path, &metadata)
                    .map_err(|error| BypassReason::InputRead {
                        path: input.path.clone(),
                        message: error.to_string(),
                    })?
                    .or_else(|| FileIdentity::describe(&input.path, &metadata));
                if previous.matches(identity.as_ref(), &input.digest)
                    || previous.matches_replacement(identity.as_ref(), &input.digest, &metadata)
                {
                    continue;
                }
                if previous.differs_only_in_change_token(identity.as_ref()) {
                    metadata_changed.get_or_insert_with(|| input.path.clone());
                    continue;
                }
                return Err(BypassReason::InputModifiedDuringCompilation(
                    input.path.clone(),
                ));
            }
            let Some(started_at) = started_at else {
                continue;
            };
            let metadata =
                std::fs::metadata(&input.path).map_err(|error| BypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                })?;
            let modified = metadata
                .modified()
                .map_err(|error| BypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                })?;
            if modified >= started_at {
                return Err(BypassReason::InputModifiedDuringCompilation(
                    input.path.clone(),
                ));
            }
        }
        // After the inputs: a directory has no snapshot, so reporting it first
        // would hide a change to a file that does, and the compiler's result
        // would be kept when it should be discarded.
        if let Some(started_at) = started_at {
            self.native_walk.verify_not_modified_since(started_at)?;
        }
        metadata_changed.map_or(Ok(()), |path| {
            Err(BypassReason::InputMetadataChangedDuringCompilation(path))
        })
    }

    /// Compatibility form for callers that captured metadata identities.
    pub fn verify_not_modified_since_with_identities(
        &self,
        started_at: SystemTime,
        before: &BTreeMap<PathBuf, FileIdentity>,
    ) -> Result<(), BypassReason> {
        let snapshots = before
            .iter()
            .map(|(path, identity)| (path.clone(), identity.clone().into()))
            .collect();
        self.verify_not_modified_since_with_snapshots(started_at, &snapshots)
    }

    /// Rehash every discovered file after compilation and before publication.
    /// This closes the discovery/compile race by degrading changed inputs to a
    /// cache miss rather than storing outputs beneath a stale action key.
    pub fn verify(&self) -> Result<(), BypassReason> {
        for (index, input) in self.inputs.iter().enumerate() {
            let read_error = |error: std::io::Error| BypassReason::InputRead {
                path: input.path.clone(),
                message: error.to_string(),
            };
            // An input still wearing the identity discovery recorded -- length,
            // modification time, and change time -- is confirmed by that stat
            // alone. The change time is what makes this as good as reading: it
            // cannot be set from user space, so a rewrite that puts the old
            // modification time back still shows, where a platform that reports
            // none would let a same-length rewrite inside one timestamp tick
            // through. Such an identity is not trusted here, and neither is an
            // input that had none. Reading everything again cost as much as
            // keying the compilation did: a large binary's dependency rlibs, a
            // gigabyte of them, read twice for every edit.
            if let Some(Some(identity)) = self.identities.get(index)
                && identity.can_skip_content_verification()
                && identity.still_describes().map_err(read_error)?
            {
                continue;
            }
            let matches = input.digest.matches_file(&input.path).map_err(|error| {
                BypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                }
            })?;
            if !matches {
                return Err(BypassReason::InputChanged(input.path.clone()));
            }
        }
        Ok(())
    }

    /// Merge the manifest into an action context after verifying that both use
    /// the same compiler working directory.
    pub fn apply_to(self, context: &mut ActionContext) -> Result<(), BypassReason> {
        if normalize_components(&context.working_dir) != self.working_dir {
            return Err(BypassReason::DiscoveryWorkingDirectory);
        }
        for (name, value) in &self.environment {
            if context
                .environment
                .get(name)
                .is_some_and(|previous| previous != value)
            {
                return Err(BypassReason::ConflictingEnvironment(name.clone()));
            }
        }
        context.environment.extend(self.environment);
        context.inputs.extend(self.inputs);
        Ok(())
    }
}

enum Discovery<'a> {
    Action(&'a [PathMapping]),
    Sources,
    Churn,
}

impl RustcInvocation {
    /// Replace the original output flags with a single explicit dep-info file.
    pub fn dep_info_command(&self, output: &Path) -> Result<DepInfoCommand, BypassReason> {
        if !output.is_absolute() {
            return Err(BypassReason::RelativeDepInfoPath(output.to_path_buf()));
        }
        let output_text = output
            .to_str()
            .ok_or_else(|| BypassReason::NonUtf8Path(output.to_path_buf()))?;
        if output_text.contains(',') {
            return Err(BypassReason::UnsafeDepInfoPath(output.to_path_buf()));
        }

        let mut arguments = Vec::new();
        for argument in &self.arguments {
            match argument {
                Argument::Emit(_) => {}
                Argument::Path { flag, .. } if flag == "--out-dir" || flag == "-o" => {}
                argument => arguments.push(render_argument(argument)?),
            }
        }
        arguments.push(format!("--emit=dep-info={output_text}").into());
        arguments.push(self.source.clone().into_os_string());
        Ok(DepInfoCommand {
            arguments,
            output: output.to_path_buf(),
        })
    }

    /// Hash dep-info sources plus every direct compiler input already modeled
    /// by the invocation (`--extern` artifacts and custom target specs).
    pub fn discover_inputs(
        &self,
        dep_info: &RustcDepInfo,
        working_dir: &Path,
    ) -> Result<DiscoveredInputs, BypassReason> {
        self.discover_inputs_with_mappings(
            dep_info,
            working_dir,
            &[],
            &mbx_cache_core::NoFileDigestCache,
        )
    }

    /// Hash dep-info sources plus modeled compiler inputs, allowing native
    /// search directories beneath the working directory or a mapped root.
    ///
    /// `digests` may answer for files the session already read in full;
    /// pass [`mbx_cache_core::NoFileDigestCache`] to hash everything.
    pub fn discover_inputs_with_mappings(
        &self,
        dep_info: &RustcDepInfo,
        working_dir: &Path,
        path_mappings: &[PathMapping],
        digests: &dyn FileDigestCache,
    ) -> Result<DiscoveredInputs, BypassReason> {
        self.discover(
            dep_info,
            working_dir,
            Discovery::Action(path_mappings),
            digests,
        )
    }

    /// Hash dep-info sources and modeled compiler inputs, leaving native search
    /// directories out.
    ///
    /// The result cannot key a shared action: the linker may read libraries it
    /// does not list. It is enough to tell whether a crate's own sources changed,
    /// which is all that private incremental state needs, so it works for a
    /// compilation whose search paths [`Self::discover_inputs_with_mappings`]
    /// refuses.
    pub fn discover_source_inputs(
        &self,
        dep_info: &RustcDepInfo,
        working_dir: &Path,
        digests: &dyn FileDigestCache,
    ) -> Result<DiscoveredInputs, BypassReason> {
        self.discover(dep_info, working_dir, Discovery::Sources, digests)
    }

    /// Only for private edit planning. These inputs omit linked artifacts and
    /// cannot be used to verify a compilation or key a shared action.
    pub fn discover_churn_inputs(
        &self,
        dep_info: &RustcDepInfo,
        working_dir: &Path,
        digests: &dyn FileDigestCache,
    ) -> Result<DiscoveredInputs, BypassReason> {
        self.discover(dep_info, working_dir, Discovery::Churn, digests)
    }

    fn discover(
        &self,
        dep_info: &RustcDepInfo,
        working_dir: &Path,
        discovery: Discovery<'_>,
        digests: &dyn FileDigestCache,
    ) -> Result<DiscoveredInputs, BypassReason> {
        if !working_dir.is_absolute() {
            return Err(BypassReason::RelativeWorkingDirectory(
                working_dir.to_path_buf(),
            ));
        }
        let working_dir = normalize_components(working_dir);
        let absolute = |path: &PathBuf| {
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                working_dir.join(path)
            };
            normalize_components(&absolute)
        };
        // What dep-info names is the crate's own. A required input also covers
        // the crate root, `--extern` artifacts and target specifications, so it
        // is a source unless a native search directory holds it: there it is a
        // library resolved from that directory, which belongs in a shared key
        // but is no more a source than the directory around it.
        let sources = dep_info.files.iter().map(absolute).collect::<BTreeSet<_>>();
        let mut paths = sources.clone();
        paths.extend(self.required_inputs.iter().map(absolute));
        let admitted_roots = match discovery {
            Discovery::Action(mappings) => Some(native_input_roots(&working_dir, mappings)),
            _ => None,
        };
        let mut native_bytes = 0_u64;
        let mut counted = BTreeSet::new();
        let mut native_walk = NativeWalk::default();
        let mut seen_directories = BTreeSet::new();
        let mut prefetched_metadata = BTreeMap::new();
        for argument in &self.arguments {
            if let Some(roots) = &admitted_roots
                && let Argument::SearchPath { kind, path } = argument
                && super::searches_native(kind)
            {
                let directory = normalize_components(&if path.is_absolute() {
                    path.clone()
                } else {
                    working_dir.join(path)
                });
                if !seen_directories.insert(directory.clone()) {
                    continue;
                }
                native_walk.extend(collect_native_directory(
                    &directory,
                    roots,
                    &mut paths,
                    &mut native_bytes,
                    &mut counted,
                    &mut prefetched_metadata,
                )?);
            }
        }
        let native_directories = self
            .arguments
            .iter()
            .filter_map(|argument| match argument {
                Argument::SearchPath { kind, path } if super::searches_native(kind) => {
                    Some(absolute(path))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let native_only: BTreeSet<_> = paths
            .difference(&sources)
            .filter(|path| {
                native_directories
                    .iter()
                    .any(|root| path.parent() == Some(root.as_path()))
            })
            .cloned()
            .collect();
        if matches!(discovery, Discovery::Churn) {
            let linked = self.linked_artifacts(&working_dir);
            paths.retain(|path| !linked.contains(path.as_path()) && !native_only.contains(path));
        }
        Ok(DiscoveredInputs::from_paths_with_metadata(
            &working_dir,
            paths,
            dep_info.environment.clone(),
            digests,
            &mut prefetched_metadata,
        )?
        .with_native_only(native_only)
        .with_native_walk(native_walk))
    }
}

/// Return normalized roots whose native search directories can be tracked.
pub(super) fn native_input_roots(
    working_dir: &Path,
    path_mappings: &[PathMapping],
) -> Vec<PathBuf> {
    std::iter::once(working_dir)
        .chain(path_mappings.iter().map(|mapping| mapping.root.as_path()))
        .map(normalize_components)
        .collect()
}

/// Add direct regular files (and symlinks to regular files within the
/// directory tree) in an admitted native search directory, enforcing the
/// prediction input count and the caller's cumulative native byte budget.
///
/// Neither `rustc` nor the linker searches subdirectories of `-L native=`, so
/// subdirectories and directory symlinks are ignored. `counted` holds the
/// physical file identities already charged to the byte budget, so versioned
/// `.so` symlinks, hardlinks, and overlapping `-L native=` entries charge each
/// physical file once while still recording every entry name in `paths`.
pub(super) fn collect_native_directory(
    directory: &Path,
    admitted_roots: &[PathBuf],
    paths: &mut BTreeSet<PathBuf>,
    native_bytes: &mut u64,
    counted: &mut BTreeSet<NativeFileKey>,
    prefetched_metadata: &mut BTreeMap<PathBuf, std::fs::Metadata>,
) -> Result<NativeWalk, BypassReason> {
    let directory = normalize_components(directory);
    if !admitted_roots
        .iter()
        .any(|root| directory.starts_with(root))
    {
        return Err(BypassReason::UnsupportedSearchPath("native".into()));
    }

    let canonical_root = match directory.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NativeWalk::default());
        }
        Err(error) => {
            return Err(BypassReason::InputRead {
                path: directory,
                message: error.to_string(),
            });
        }
    };
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(NativeWalk::default());
        }
        Err(error) => {
            return Err(BypassReason::InputRead {
                path: directory,
                message: error.to_string(),
            });
        }
    };
    let mut walk = NativeWalk::default();
    walk.directories.insert(directory.clone());
    for entry in entries {
        let entry = entry.map_err(|error| BypassReason::InputRead {
            path: directory.clone(),
            message: error.to_string(),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| BypassReason::InputRead {
            path: path.clone(),
            message: error.to_string(),
        })?;
        if file_type.is_dir() || is_linker_irrelevant_file(&path) {
            continue;
        }
        if file_type.is_file() && is_cmake_build_file(&path) {
            walk.skipped.insert(path);
            continue;
        }
        if file_type.is_file() || file_type.is_symlink() {
            // Homebrew and conda/pixi expose versionless/versioned shared
            // libraries as symlinks. Hash their referents under each searched
            // entry name so retargeting or removing a symlink invalidates the
            // key, while ignoring directory symlinks (even those pointing
            // outside the searched directory) since linkers never descend into
            // subdirectories of `-L native=`.
            let resolved_path = if file_type.is_symlink() {
                let resolved = path
                    .canonicalize()
                    .map_err(|error| BypassReason::InputRead {
                        path: path.clone(),
                        message: error.to_string(),
                    })?;
                if resolved.is_dir() {
                    continue;
                }
                if !resolved.starts_with(&canonical_root) || !resolved.is_file() {
                    return Err(BypassReason::UnsupportedSearchPath("native".into()));
                }
                record_symlink_chain(&path, &directory, &canonical_root, &mut walk)?;
                Some(resolved)
            } else {
                None
            };
            let metadata = std::fs::metadata(&path).map_err(|error| BypassReason::InputRead {
                path: path.clone(),
                message: error.to_string(),
            })?;
            let len = metadata.len();
            if is_untrackable_native_library(&path, resolved_path.as_deref(), len)? {
                return Err(BypassReason::UnsupportedSearchPath("native".into()));
            }
            let key = native_file_key(&metadata, || {
                resolved_path.unwrap_or_else(|| canonical_root.join(entry.file_name()))
            });
            paths.insert(path.clone());
            prefetched_metadata.entry(path).or_insert(metadata);
            if counted.insert(key) {
                *native_bytes = native_bytes
                    .checked_add(len)
                    .ok_or_else(|| BypassReason::UnsupportedSearchPath("native".into()))?;
            }
        } else {
            return Err(BypassReason::UnsupportedSearchPath("native".into()));
        }
        if paths.len() > MAX_PREDICTED_INPUTS || *native_bytes > MAX_NATIVE_INPUT_BYTES {
            return Err(BypassReason::UnsupportedSearchPath("native".into()));
        }
    }
    Ok(walk)
}

const THIN_ARCHIVE_MAGIC: &[u8; 8] = b"!<thin>\n";
const ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const MAX_LINKER_SCRIPT_BYTES: u64 = 64 * 1024;

fn has_archive_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["a", "lib", "rlib"]
                .iter()
                .any(|ext| extension.eq_ignore_ascii_case(ext))
        })
}

fn has_linker_script_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["so", "a"]
                .iter()
                .any(|ext| extension.eq_ignore_ascii_case(ext))
        })
}

fn has_binary_object_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(ARCHIVE_MAGIC)
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xce])
        || bytes.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
        || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbe])
        || bytes.starts_with(&[0xbe, 0xba, 0xfe, 0xca])
}

/// Strip `/* ... */` block comments and `# ...` line comments from a GNU ld
/// linker script while preserving quoted strings.
fn strip_linker_script_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_quote = false;
    while i < bytes.len() {
        if in_quote {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '"' {
                in_quote = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            in_quote = true;
            out.push('"');
            i += 1;
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.push(' ');
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() {
                out.push('\n');
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn contains_linker_keyword(text: &str, keyword: &str) -> bool {
    let bytes = text.as_bytes();
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(keyword) {
        let start = offset + pos;
        let end = start + keyword.len();
        let before_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let after_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        offset = end;
    }
    false
}

/// Refuse top-level files that pull in untracked files from subdirectories or
/// outside the searched directory:
/// - Thin archives (`!<thin>\n`), which reference external `.o` files.
/// - GNU ld linker scripts (`.so` / `.a` text files) that use `SEARCH_DIR`,
///   `INCLUDE`, or `INPUT`/`GROUP` with a path separator (`/` or `\`).
///   Same-directory linker scripts like pixi/conda `INPUT(libncursesw.so.6)`
///   remain cacheable because all referenced siblings live in the same `-L` dir.
fn is_untrackable_native_library(
    path: &Path,
    resolved_path: Option<&Path>,
    len: u64,
) -> Result<bool, BypassReason> {
    use std::io::Read;

    let check_archive = len >= THIN_ARCHIVE_MAGIC.len() as u64
        && (has_archive_extension(path) || resolved_path.is_some_and(has_archive_extension));
    let check_script = len > 0
        && (has_linker_script_extension(path)
            || resolved_path.is_some_and(has_linker_script_extension));
    if !check_archive && !check_script {
        return Ok(false);
    }

    let mut file = std::fs::File::open(path).map_err(|error| BypassReason::InputRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let mut header = [0_u8; THIN_ARCHIVE_MAGIC.len()];
    let mut read_len = 0;
    while read_len < header.len() {
        let n = file
            .read(&mut header[read_len..])
            .map_err(|error| BypassReason::InputRead {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        if n == 0 {
            break;
        }
        read_len += n;
    }
    let prefix = &header[..read_len];
    if check_archive && prefix == THIN_ARCHIVE_MAGIC {
        return Ok(true);
    }
    if !check_script || prefix.is_empty() || has_binary_object_magic(prefix) {
        return Ok(false);
    }
    // Fail closed on oversized non-binary `.so`/`.a` files so a large linker
    // script cannot hide directives past the read cap.
    if len > MAX_LINKER_SCRIPT_BYTES {
        return Ok(true);
    }

    let mut bytes = Vec::with_capacity(len as usize);
    bytes.extend_from_slice(prefix);
    file.take(MAX_LINKER_SCRIPT_BYTES - read_len as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| BypassReason::InputRead {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    // Fail closed on non-UTF-8 non-binary `.so`/`.a` files.
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(true);
    };
    let uncommented = strip_linker_script_comments(text);
    if contains_linker_keyword(&uncommented, "SEARCH_DIR")
        || contains_linker_keyword(&uncommented, "INCLUDE")
    {
        return Ok(true);
    }
    if (contains_linker_keyword(&uncommented, "INPUT")
        || contains_linker_keyword(&uncommented, "GROUP"))
        && uncommented.contains(['/', '\\'])
    {
        return Ok(true);
    }
    Ok(false)
}

/// Record every symlink and intermediate directory inside `canonical_root`
/// traversed when resolving a native file symlink, so retargeting or replacing
/// an intermediate component during compilation is caught by
/// [`NativeWalk::verify_not_modified_since`] without watching unrelated parent
/// directories outside `canonical_root` (e.g. `/tmp` for absolute symlinks).
///
/// Intermediate symlinks that are strict ancestor prefixes of `canonical_root`
/// (such as macOS `/tmp -> /private/tmp` or a symlinked workspace parent) or
/// the searched `directory` root itself are traversed without refusing caching;
/// any other intermediate symlink living outside `canonical_root` is refused.
fn record_symlink_chain(
    path: &Path,
    directory: &Path,
    canonical_root: &Path,
    walk: &mut NativeWalk,
) -> Result<(), BypassReason> {
    use std::collections::VecDeque;
    use std::path::Component;

    enum OwnedComponent {
        Prefix(OsString),
        RootDir,
        CurDir,
        ParentDir,
        Normal(OsString),
    }

    fn owned_components(path: &Path) -> Vec<OwnedComponent> {
        path.components()
            .map(|component| match component {
                Component::Prefix(prefix) => {
                    OwnedComponent::Prefix(prefix.as_os_str().to_os_string())
                }
                Component::RootDir => OwnedComponent::RootDir,
                Component::CurDir => OwnedComponent::CurDir,
                Component::ParentDir => OwnedComponent::ParentDir,
                Component::Normal(name) => OwnedComponent::Normal(name.to_os_string()),
            })
            .collect()
    }

    let canonical_in_root = |candidate: &Path| -> Result<bool, BypassReason> {
        let canonical = candidate
            .canonicalize()
            .map_err(|error| BypassReason::InputRead {
                path: candidate.to_path_buf(),
                message: error.to_string(),
            })?;
        Ok(canonical.starts_with(canonical_root))
    };

    let Some(file_name) = path.file_name() else {
        return Ok(());
    };
    let mut cursor = path.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut pending = VecDeque::from([OwnedComponent::Normal(file_name.to_os_string())]);
    let mut expansions = 0_usize;
    while let Some(component) = pending.pop_front() {
        match component {
            OwnedComponent::Prefix(prefix) => cursor.push(prefix),
            OwnedComponent::RootDir => cursor.push(std::path::MAIN_SEPARATOR_STR),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                cursor = normalize_components(&cursor.join(".."));
            }
            OwnedComponent::Normal(name) => {
                cursor.push(name);
                let meta = std::fs::symlink_metadata(&cursor).map_err(|error| {
                    BypassReason::InputRead {
                        path: cursor.clone(),
                        message: error.to_string(),
                    }
                })?;
                if meta.file_type().is_symlink() {
                    expansions += 1;
                    if expansions > 64 {
                        return Err(BypassReason::UnsupportedSearchPath("native".into()));
                    }
                    let parent = cursor.parent().filter(|p| !p.as_os_str().is_empty());
                    if let Some(parent) = parent
                        && canonical_in_root(parent)?
                    {
                        walk.directories.insert(parent.to_path_buf());
                        walk.aliases.insert(cursor.clone());
                    } else {
                        let target_canonical =
                            cursor
                                .canonicalize()
                                .map_err(|error| BypassReason::InputRead {
                                    path: cursor.clone(),
                                    message: error.to_string(),
                                })?;
                        let is_root_ancestor = cursor == directory
                            || (canonical_root != target_canonical
                                && canonical_root.starts_with(&target_canonical));
                        if !is_root_ancestor {
                            return Err(BypassReason::UnsupportedSearchPath("native".into()));
                        }
                    }
                    let target =
                        std::fs::read_link(&cursor).map_err(|error| BypassReason::InputRead {
                            path: cursor.clone(),
                            message: error.to_string(),
                        })?;
                    if target.is_absolute() {
                        cursor = PathBuf::new();
                    } else {
                        cursor.pop();
                    }
                    for part in owned_components(&target).into_iter().rev() {
                        pending.push_front(part);
                    }
                } else if !pending.is_empty() && meta.is_dir() && canonical_in_root(&cursor)? {
                    walk.directories.insert(cursor.clone());
                }
            }
        }
    }
    if let Some(parent) = cursor.parent()
        && !parent.as_os_str().is_empty()
        && canonical_in_root(parent)?
    {
        walk.directories.insert(parent.to_path_buf());
    }
    Ok(())
}

/// pkg-config and CMake metadata. Headers stay hashed: linker scripts can
/// `INCLUDE` files from a search path, and `+verbatim` names any file.
fn is_linker_irrelevant_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["pc", "cmake"]
                .iter()
                .any(|ignored| extension.eq_ignore_ascii_case(ignored))
        })
}

/// Build-system metadata files that CMake, Make, and Ninja place alongside
/// libraries in a build directory. Most embed the build directory path, which
/// prevents cross-checkout reuse when a build script emits
/// `cargo:rustc-link-search=native=<build-dir>`. Match both exact filename and
/// first-line signature so real libraries or archives with these names stay
/// hashed. A linker script sharing both the filename and `#` header line would
/// also be skipped.
fn is_cmake_build_file(path: &Path) -> bool {
    use std::io::{BufRead, BufReader, Read};

    const MAX_FIRST_LINE_BYTES: u64 = 4096;

    let read_first_line = || -> Option<String> {
        let file = std::fs::File::open(path).ok()?;
        let mut line = String::new();
        BufReader::new(file.take(MAX_FIRST_LINE_BYTES))
            .read_line(&mut line)
            .ok()?;
        Some(line)
    };
    let starts_with = |prefix: &str| read_first_line().is_some_and(|line| line.starts_with(prefix));

    match path.file_name().and_then(|name| name.to_str()) {
        Some(".ninja_deps") => starts_with("# ninjadeps"),
        Some(".ninja_log") => starts_with("# ninja log v"),
        Some("CMakeCache.txt") => starts_with("# This is the CMakeCache file."),
        Some("DartConfiguration.tcl") => starts_with("# This file is configured by CMake"),
        Some("Makefile" | "build.ninja" | "rules.ninja") => {
            starts_with("# CMAKE generated file: DO NOT EDIT!")
        }
        Some("compile_commands.json") => starts_with("["),
        // `install_manifest.txt` has no header; each line is the absolute path
        // of an installed file.
        Some("install_manifest.txt") => read_first_line().is_some_and(|line| {
            let installed = Path::new(line.trim_end());
            installed.is_absolute() && installed.is_file()
        }),
        _ => false,
    }
}

fn render_argument(argument: &Argument) -> Result<OsString, BypassReason> {
    let rendered = match argument {
        Argument::Plain(value) => value.clone(),
        Argument::Path { flag, path } => format!(
            "{flag}={}",
            path.to_str()
                .ok_or_else(|| BypassReason::NonUtf8Path(path.clone()))?
        ),
        Argument::SearchPath { kind, path } => format!(
            "-L{kind}={}",
            path.to_str()
                .ok_or_else(|| BypassReason::NonUtf8Path(path.clone()))?
        ),
        Argument::Extern { name, path } => match path {
            Some(path) => format!(
                "--extern={name}={}",
                path.to_str()
                    .ok_or_else(|| BypassReason::NonUtf8Path(path.clone()))?
            ),
            None => format!("--extern={name}"),
        },
        Argument::Emit(_) => unreachable!("emit arguments are removed before rendering"),
        Argument::RemapPath { from, to } => format!(
            "--remap-path-prefix={}={to}",
            from.to_str()
                .ok_or_else(|| BypassReason::NonUtf8Path(from.clone()))?
        ),
        // Nothing links while emitting dep-info, so the prefix is inert here;
        // it is replayed verbatim to keep the command faithful.
        Argument::OsoPrefix {
            path,
            trailing_slash,
        } => format!(
            "--codegen=link-arg=-Wl,-oso_prefix,{}{}",
            path.to_str()
                .ok_or_else(|| BypassReason::NonUtf8Path(path.clone()))?,
            if *trailing_slash { "/" } else { "" }
        ),
        // Nothing links while emitting dep-info either; replayed verbatim for
        // the same reason as the prefix above.
        Argument::InstallName(name) => {
            format!("--codegen=link-arg=-Wl,-install_name,@rpath/{name}")
        }
        Argument::Rpath(directory) => format!("--codegen=link-arg=-Wl,-rpath,{directory}"),
        Argument::FuseLd(selection) => format!("--codegen=link-arg=-fuse-ld={selection}"),
        // Nothing links while emitting dep-info; replayed verbatim.
        Argument::LinkResource(path) => format!(
            "--codegen=link-arg={}",
            path.to_str()
                .ok_or_else(|| BypassReason::NonUtf8Path(path.clone()))?
        ),
    };
    Ok(rendered.into())
}

const ENVIRONMENT_RECORD: &[u8] = b"# env-dep:";

/// Stands for the value of an `# env-dep:` record in a stored dep-info file.
const ENVIRONMENT_VALUE: &[u8] = b"${mbx_environment_value}";

/// Replace the value of every `# env-dep:` record with a placeholder.
///
/// A dep-info file is stored beside the result it describes, in a shared cache
/// too, and rustc writes each value it read into it. [`restore_environment`]
/// puts the values back. An unset variable's record has no value to replace.
pub fn redact_environment(contents: &[u8]) -> Vec<u8> {
    let mut redacted = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        match environment_record(line) {
            Some((name, _, ending)) => {
                for part in [ENVIRONMENT_RECORD, name, b"=", ENVIRONMENT_VALUE, ending] {
                    redacted.extend_from_slice(part);
                }
            }
            None => redacted.extend_from_slice(line),
        }
    }
    redacted
}

/// Put the values [`redact_environment`] removed back, as rustc spells them.
///
/// `environment` holds what this compilation reads. A result is only restored
/// when its key agrees with those values, so they are the ones removed. A
/// record naming a variable without one is an error rather than a dep-info
/// file that would tell Cargo something untrue.
pub fn restore_environment(
    contents: &[u8],
    environment: &BTreeMap<String, Option<String>>,
) -> Result<Vec<u8>, BypassReason> {
    let mut restored = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        match environment_record(line) {
            Some((name, value, ending)) if value == ENVIRONMENT_VALUE => {
                let text = std::str::from_utf8(name).map_err(|_| {
                    BypassReason::MalformedDepInfo("environment name is not UTF-8".into())
                })?;
                let variable = unescape_environment(text)?;
                let Some(Some(value)) = environment.get(&variable) else {
                    return Err(BypassReason::MalformedDepInfo(format!(
                        "no value to restore for environment input {variable}"
                    )));
                };
                let value = escape_environment(value);
                for part in [ENVIRONMENT_RECORD, name, b"=", value.as_bytes(), ending] {
                    restored.extend_from_slice(part);
                }
            }
            _ => restored.extend_from_slice(line),
        }
    }
    Ok(restored)
}

/// The `# env-dep:` line rustc would write for a crate that read `value` from
/// the variable `name`.
pub fn environment_record_line(name: &str, value: &str) -> String {
    format!(
        "# env-dep:{}={}\n",
        escape_environment(name),
        escape_environment(value)
    )
}

/// The escaped name, escaped value, and line ending of an `# env-dep:` record
/// that carries a value.
fn environment_record(line: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let record = line.strip_prefix(ENVIRONMENT_RECORD)?;
    // As `str::lines` splits them for the parser: a lone `\r` is content.
    let end = if record.ends_with(b"\r\n") {
        record.len() - 2
    } else if record.ends_with(b"\n") {
        record.len() - 1
    } else {
        record.len()
    };
    let (record, ending) = record.split_at(end);
    let separator = record.iter().position(|byte| *byte == b'=')?;
    Some((&record[..separator], &record[separator + 1..], ending))
}

/// The inverse of [`unescape_environment`], matching rustc's own escaping.
fn escape_environment(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_environment(value: &str) -> Result<String, BypassReason> {
    let mut output = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            output.push(character);
            continue;
        }
        match characters.next() {
            Some('\\') => output.push('\\'),
            Some('n') => output.push('\n'),
            Some('r') => output.push('\r'),
            Some(character) => {
                return Err(BypassReason::MalformedDepInfo(format!(
                    "unknown environment escape \\{character}"
                )));
            }
            None => {
                return Err(BypassReason::MalformedDepInfo(
                    "environment input ends with an unterminated escape".into(),
                ));
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn redacted_dep_info_holds_no_values_and_restores_byte_for_byte() {
        let original: &[u8] = b"target: src/lib.rs\n\n\
            # env-dep:TOKEN=canary-7f3a9\n\
            # env-dep:EMPTY=\n\
            # env-dep:UNSET\n\
            # env-dep:LINES=canary\\ncanary\\r\\\\canary=canary\n\
            # env-dep:WINDOWS=canary\r\n\
            # env-dep:LAST=canary";
        let redacted = redact_environment(original);
        let text = std::str::from_utf8(&redacted).unwrap();
        assert!(!text.contains("canary"), "{text}");
        assert!(text.contains("# env-dep:UNSET\n"), "{text}");

        let environment = RustcDepInfo::parse(std::str::from_utf8(original).unwrap()).unwrap();
        assert_eq!(
            environment.environment["LINES"].as_deref(),
            Some("canary\ncanary\r\\canary=canary")
        );
        let restored = restore_environment(&redacted, &environment.environment).unwrap();
        assert_eq!(restored, original);
        assert!(restore_environment(&redacted, &BTreeMap::new()).is_err());
    }

    #[test]
    fn parses_files_spaces_and_environment_records() {
        let parsed = RustcDepInfo::parse(
            "target/lib.rlib: src/lib.rs src/a\\ file.rs generated.rs\n\
             src/lib.rs:\n\
             # env-dep:SET=value\\nnext\n\
             # env-dep:UNSET\n\
             # env-dep:SLASH=a\\\\b\n",
        )
        .unwrap();
        assert_eq!(
            parsed.files,
            vec![
                PathBuf::from("generated.rs"),
                PathBuf::from("src/a file.rs"),
                PathBuf::from("src/lib.rs"),
            ]
        );
        assert_eq!(parsed.environment["SET"], Some("value\nnext".into()));
        assert_eq!(parsed.environment["UNSET"], None);
        assert_eq!(parsed.environment["SLASH"], Some(r"a\b".into()));
    }

    #[test]
    fn malformed_dep_info_bypasses_caching() {
        for contents in [
            "",
            "target: ",
            "target: src/trailing\\\n",
            "target: src/lib.rs\n# env-dep:NAME=bad\\q\n",
        ] {
            assert!(RustcDepInfo::parse(contents).is_err(), "{contents:?}");
        }
    }

    #[test]
    fn native_directory_byte_limit_is_cumulative() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("input.lib"), b"xx").unwrap();
        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = MAX_NATIVE_INPUT_BYTES - 1;
        let mut counted = BTreeSet::new();

        assert_eq!(
            collect_native_directory(
                &native,
                &roots,
                &mut paths,
                &mut native_bytes,
                &mut counted,
                &mut BTreeMap::new(),
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into()))
        );
    }

    #[test]
    fn native_directory_walked_twice_counts_bytes_once() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(native.join("lib")).unwrap();
        std::fs::write(native.join("input.lib"), b"xx").unwrap();
        std::fs::write(native.join("lib").join("nested.lib"), b"yyy").unwrap();
        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();

        for dir in [&native, &native, &native.join("lib")] {
            collect_native_directory(
                dir,
                &roots,
                &mut paths,
                &mut native_bytes,
                &mut counted,
                &mut BTreeMap::new(),
            )
            .unwrap();
        }

        assert_eq!(paths.len(), 2);
        assert_eq!(native_bytes, 5);
    }

    #[test]
    fn native_directory_charges_files_already_named_as_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(&native).unwrap();
        let archive = native.join("libfoo.a");
        std::fs::write(&archive, b"xx").unwrap();
        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::from([archive]);
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();

        collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(native_bytes, 2);
    }

    #[test]
    fn native_directory_skips_files_the_linker_never_reads() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        for ignored in [
            "lib/pkgconfig/zlib.pc",
            "check.dSYM/Contents/Resources/Relocations/aarch64/check.yml",
            "cmake/Config.cmake",
            "top.pc",
        ] {
            let path = native.join(ignored);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"prefix=/abs/target\n").unwrap();
        }
        std::fs::write(native.join("libz.a"), b"!<arch>\n").unwrap();
        std::fs::create_dir_all(native.join("lib")).unwrap();
        std::fs::write(native.join("lib/libz.so.1"), b"elf").unwrap();
        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();

        collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            vec![native.join("libz.a")]
        );
    }

    #[test]
    fn native_directory_skips_cmake_build_metadata_by_name_and_header() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("build");
        std::fs::create_dir_all(&native).unwrap();
        let installed = directory.path().join("installed.h");
        std::fs::write(&installed, b"").unwrap();
        let manifest_line = format!("{}\n", installed.display());

        let metadata_files = [
            (".ninja_deps", "# ninjadeps\n\u{4}"),
            (".ninja_log", "# ninja log v5\n1\t2\t0\tlibz.a\t9f\n"),
            (
                "CMakeCache.txt",
                "# This is the CMakeCache file.\n# For build in directory: /checkout/a\n",
            ),
            (
                "DartConfiguration.tcl",
                "# This file is configured by CMake automatically as DartConfiguration.tcl\n",
            ),
            (
                "Makefile",
                "# CMAKE generated file: DO NOT EDIT!\nCMAKE_BINARY_DIR = /checkout/a\n",
            ),
            (
                "build.ninja",
                "# CMAKE generated file: DO NOT EDIT!\n# Generated by Ninja\n",
            ),
            (
                "rules.ninja",
                "# CMAKE generated file: DO NOT EDIT!\n# Generated by Ninja\n",
            ),
            (
                "compile_commands.json",
                "[\n{\"directory\": \"/checkout/a\"}\n]\n",
            ),
            ("install_manifest.txt", manifest_line.as_str()),
        ];
        for (name, content) in metadata_files {
            std::fs::write(native.join(name), content).unwrap();
        }
        std::fs::write(native.join("libz.a"), b"!<arch>\n").unwrap();

        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();
        let walk = collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            vec![native.join("libz.a")]
        );
        assert_eq!(walk.skipped.len(), metadata_files.len());
    }

    #[test]
    fn native_directory_keeps_files_named_like_cmake_metadata_without_matching_header() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("build");
        std::fs::create_dir_all(&native).unwrap();

        let non_metadata = [
            (".ninja_deps", b"!<arch>\n".as_slice()),
            (".ninja_log", b"!<arch>\n".as_slice()),
            ("CMakeCache.txt", b"!<arch>\n".as_slice()),
            ("DartConfiguration.tcl", b"!<arch>\n".as_slice()),
            ("Makefile", b"!<arch>\n".as_slice()),
            ("build.ninja", b"!<arch>\n".as_slice()),
            ("rules.ninja", b"!<arch>\n".as_slice()),
            ("compile_commands.json", b"!<arch>\n".as_slice()),
            ("install_manifest.txt", b"relative/path.h\n".as_slice()),
        ];
        for (name, content) in non_metadata {
            std::fs::write(native.join(name), content).unwrap();
        }

        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();
        let walk = collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(paths.len(), non_metadata.len());
        assert!(walk.skipped.is_empty());
    }

    #[test]
    fn native_directory_detects_modification_of_skipped_cmake_file_during_compilation() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("build");
        std::fs::create_dir_all(&native).unwrap();
        let makefile = native.join("Makefile");
        std::fs::write(&makefile, "# CMAKE generated file: DO NOT EDIT!\n").unwrap();

        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();
        let walk = collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert!(paths.is_empty());
        assert!(walk.skipped.contains(&makefile));

        let dir_modified = std::fs::metadata(&native).unwrap().modified().unwrap();
        let started_at = dir_modified + std::time::Duration::from_secs(1);
        let after_start = started_at + std::time::Duration::from_secs(1);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&makefile)
            .unwrap()
            .set_modified(after_start)
            .unwrap();
        assert_eq!(
            walk.verify_not_modified_since(started_at),
            Err(BypassReason::InputModifiedDuringCompilation(makefile))
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_directory_ignores_subdirectories_and_directory_symlinks_outside_root() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let env_root = directory.path().join("env");
        let native = env_root.join("lib");
        let share_terminfo = env_root.join("share/terminfo/x");
        let include = env_root.join("include");
        let clang_include = native.join("clang/19/include");
        std::fs::create_dir_all(&share_terminfo).unwrap();
        std::fs::create_dir_all(&include).unwrap();
        std::fs::create_dir_all(&clang_include).unwrap();
        std::fs::write(share_terminfo.join("xterm"), b"terminfo").unwrap();
        std::fs::write(include.join("omp.h"), b"// omp").unwrap();
        std::fs::write(native.join("libudev.so.1"), b"elf").unwrap();
        symlink("../share/terminfo", native.join("terminfo")).unwrap();
        symlink("../../../../include/omp.h", clang_include.join("omp.h")).unwrap();
        symlink(".", native.join("loop")).unwrap();

        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();

        collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            vec![native.join("libudev.so.1")]
        );
        assert_eq!(native_bytes, 3);
    }

    #[cfg(unix)]
    #[test]
    fn native_directory_deduplicates_versioned_symlinks_and_hardlinks_in_budget() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(&native).unwrap();
        let real = native.join("libfoo.so.1.2");
        std::fs::write(&real, b"0123456789").unwrap();
        symlink("libfoo.so.1.2", native.join("libfoo.so.1")).unwrap();
        symlink("libfoo.so.1", native.join("libfoo.so")).unwrap();
        std::fs::hard_link(&real, native.join("libfoo_hard.so")).unwrap();

        let roots = native_input_roots(directory.path(), &[]);
        let mut paths = BTreeSet::new();
        // Leave room for exactly one copy of the 10-byte library. Counting the
        // symlink aliases or hardlink separately would exceed the 2 GiB cap.
        let mut native_bytes = MAX_NATIVE_INPUT_BYTES - 10;
        let mut counted = BTreeSet::new();

        collect_native_directory(
            &native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(native_bytes, MAX_NATIVE_INPUT_BYTES);
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            vec![
                native.join("libfoo.so"),
                native.join("libfoo.so.1"),
                native.join("libfoo.so.1.2"),
                native.join("libfoo_hard.so"),
            ]
        );
    }

    #[test]
    fn duplicate_native_search_paths_are_deduplicated_across_discovery_and_prediction() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let native = root.join("native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        std::fs::write(native.join("libfoo.a"), b"!<arch>\n").unwrap();
        std::fs::write(native.join("verbatim.o"), b"obj-v1").unwrap();

        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=metadata,link".into(),
            format!("-Lnative={}", native.display()).into(),
            format!("-Lnative={}", native.join(".").display()).into(),
            source.clone().into_os_string(),
        ])
        .unwrap();
        let mappings = vec![PathMapping::new(root, "workspace")];
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();
        let discovered = invocation
            .discover_inputs_with_mappings(
                &dep_info,
                root,
                &mappings,
                &mbx_cache_core::NoFileDigestCache,
            )
            .unwrap();
        assert!(
            discovered
                .inputs
                .iter()
                .any(|input| input.path == native.join("verbatim.o")),
            "object files stay hashed because +verbatim and linker scripts can consume them"
        );
        let mut context = library_context(root, mappings.clone());
        discovered.clone().apply_to(&mut context).unwrap();
        let action = invocation.action(context.clone()).unwrap();
        let prediction = invocation.prediction(&context, &discovered).unwrap();
        assert_eq!(
            prediction
                .inputs
                .iter()
                .filter(|input| input.starts_with(crate::NATIVE_DIRECTORY_PREDICTION_PREFIX))
                .count(),
            1
        );
        assert!(
            !prediction
                .inputs
                .iter()
                .any(|input| input.ends_with("verbatim.o")),
            "native-only files are omitted from the prediction list in favor of @native-directory"
        );

        let predicted = prediction
            .discover(root, &mappings, &mbx_cache_core::NoFileDigestCache)
            .unwrap();
        let mut predicted_context = library_context(root, mappings.clone());
        predicted.apply_to(&mut predicted_context).unwrap();
        assert_eq!(invocation.action(predicted_context).unwrap(), action);

        // Editing an object file in `-L native=` must invalidate the key.
        std::fs::write(native.join("verbatim.o"), b"obj-v2").unwrap();
        let updated = prediction
            .discover(root, &mappings, &mbx_cache_core::NoFileDigestCache)
            .unwrap();
        let mut updated_context = library_context(root, mappings);
        updated.apply_to(&mut updated_context).unwrap();
        assert_ne!(
            invocation.action(updated_context).unwrap().digest,
            action.digest
        );
    }

    #[test]
    fn discovery_command_removes_real_outputs() {
        let invocation = RustcInvocation::parse(&args(&[
            "--crate-name=widget",
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "--out-dir=target/debug/deps",
            "-o",
            "target/debug/libwidget.rlib",
            "src/lib.rs",
        ]))
        .unwrap();
        let output = if cfg!(windows) {
            PathBuf::from(r"C:\tmp\mbx cache\inputs.d")
        } else {
            PathBuf::from("/tmp/mbx cache/inputs.d")
        };
        let command = invocation.dep_info_command(&output).unwrap();
        let arguments = command
            .arguments()
            .iter()
            .map(|value| value.to_string_lossy())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            vec![
                "--crate-name=widget",
                "--crate-type=lib",
                &format!("--emit=dep-info={}", output.display()),
                "src/lib.rs",
            ]
        );
    }

    #[test]
    fn discovery_hashes_externs_and_custom_targets() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("src/lib.rs");
        let external = root.join("target/libdependency.rlib");
        let target = root.join("targets/custom.json");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(external.parent().unwrap()).unwrap();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        std::fs::write(&external, "dependency artifact\n").unwrap();
        std::fs::write(&target, "{}\n").unwrap();

        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=metadata".into(),
            format!("--extern=dependency={}", external.display()).into(),
            format!("--target={}", target.display()).into(),
            source.clone().into_os_string(),
        ])
        .unwrap();
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();
        let discovered = invocation.discover_inputs(&dep_info, root).unwrap();
        assert_eq!(discovered.inputs.len(), 3);

        std::fs::remove_file(&external).unwrap();
        assert!(matches!(
            invocation.discover_inputs(&dep_info, root),
            Err(BypassReason::InputRead { path, .. }) if path == external
        ));
    }

    /// macOS writes extended attributes to a file a second or two after an
    /// app saves it, moving its change time alone. That must not discard a
    /// compilation as if the source had changed: it leaves it uncached. It
    /// must not hide a content change to another input either.
    #[cfg(unix)]
    #[test]
    fn a_metadata_write_during_compilation_bypasses_without_discarding() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join("lib.rs");
        let module = directory.path().join("module.rs");
        std::fs::write(&library, "mod module;\n").unwrap();
        std::fs::write(&module, "pub fn module() {}\n").unwrap();
        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            library.clone().into_os_string(),
        ])
        .unwrap();
        let dep_info = RustcDepInfo::parse(&format!(
            "output: {} {}\n",
            library.display(),
            module.display()
        ))
        .unwrap();
        let identity = |path: &Path| {
            FileIdentity::for_digest_cache(path, &std::fs::metadata(path).unwrap()).unwrap()
        };
        // Settled metadata snapshots, whatever the host's timestamp tick.
        let Some(settled) = identity(&library).filter(|identity| identity.changed.is_some()) else {
            return; // No change token on this filesystem.
        };
        let before = BTreeMap::from([
            (library.clone(), FileSnapshot::from(settled.clone())),
            (
                module.clone(),
                FileSnapshot::from(identity(&module).unwrap()),
            ),
        ]);

        let mode = std::fs::metadata(&library).unwrap().permissions().mode();
        std::fs::set_permissions(&library, std::fs::Permissions::from_mode(mode)).unwrap();
        if identity(&library) == Some(settled) {
            return; // The change time did not move within this tick.
        }
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        assert_eq!(
            discovered.verify_not_modified_since_with_snapshots(SystemTime::UNIX_EPOCH, &before),
            Err(BypassReason::InputMetadataChangedDuringCompilation(
                library.clone()
            ))
        );

        // A rewrite of a different length is still a content change, even
        // behind the earlier metadata-only one.
        std::fs::write(&module, "pub fn module() { let _ = 1; }\n").unwrap();
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        assert_eq!(
            discovered.verify_not_modified_since_with_snapshots(SystemTime::UNIX_EPOCH, &before),
            Err(BypassReason::InputModifiedDuringCompilation(module))
        );
    }

    #[test]
    fn discovery_rejects_inputs_modified_during_compilation() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("lib.rs");
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            source.clone().into_os_string(),
        ])
        .unwrap();
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();

        assert_eq!(
            discovered.verify_not_modified_since(modified),
            Err(BypassReason::InputModifiedDuringCompilation(source))
        );
    }

    #[test]
    fn profile_use_is_discovered_verified_and_rehashed_by_prediction() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let profile = root.join("profile.profdata");
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        std::fs::write(&profile, "first profile").unwrap();
        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            format!("-Cprofile-use={}", profile.display()).into(),
            "lib.rs".into(),
        ])
        .unwrap();
        let mappings = vec![PathMapping::new(root, "workspace")];
        let dep_info = RustcDepInfo::parse("widget.d: lib.rs\n").unwrap();
        let discover = || {
            invocation
                .discover_inputs_with_mappings(
                    &dep_info,
                    root,
                    &mappings,
                    &mbx_cache_core::NoFileDigestCache,
                )
                .unwrap()
        };
        let initial_inputs = discover();
        assert!(
            initial_inputs
                .inputs
                .iter()
                .any(|input| input.path == profile)
        );
        let mut context = library_context(root, mappings.clone());
        initial_inputs.clone().apply_to(&mut context).unwrap();
        let initial_action = invocation.action(context.clone()).unwrap();
        let prediction = invocation.prediction(&context, &initial_inputs).unwrap();

        std::fs::write(&profile, "updated profile").unwrap();
        assert_eq!(
            initial_inputs.verify(),
            Err(BypassReason::InputChanged(profile.clone()))
        );
        context.inputs.clear();
        let predicted = prediction
            .discover(root, &mappings, &mbx_cache_core::NoFileDigestCache)
            .unwrap();
        predicted.clone().apply_to(&mut context).unwrap();
        let predicted_action = invocation.action(context.clone()).unwrap();
        assert_ne!(predicted_action.digest, initial_action.digest);
        context.inputs.clear();
        discover().apply_to(&mut context).unwrap();
        assert_eq!(predicted_action, invocation.action(context).unwrap());

        let missing_profile = root.join("missing.profdata");
        let missing_invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            format!("-Cprofile-use={}", missing_profile.display()).into(),
            "lib.rs".into(),
        ])
        .unwrap();
        assert!(matches!(
            missing_invocation.discover_inputs_with_mappings(
                &dep_info,
                root,
                &mappings,
                &mbx_cache_core::NoFileDigestCache,
            ),
            Err(BypassReason::InputRead { path, .. }) if path == missing_profile
        ));
    }

    #[cfg(unix)]
    #[test]
    fn precompile_snapshot_does_not_depend_on_the_host_clock() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("lib.rs");
        std::fs::write(&source, "pub fn library() {0}\n").unwrap();
        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            source.clone().into_os_string(),
        ])
        .unwrap();
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        let snapshot = FileSnapshot::capture(&source).unwrap().unwrap();
        let before = BTreeMap::from([(source.clone(), snapshot)]);

        // Every ordinary mtime is after the epoch. The unchanged identity is
        // nevertheless enough proof when the filesystem clock is far ahead.
        discovered
            .verify_not_modified_since_with_snapshots(SystemTime::UNIX_EPOCH, &before)
            .unwrap();

        // Conversely, a filesystem clock far behind must not conceal a write.
        // Let the coarse ZFS timestamp tick advance before this same-length rewrite.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&source, "pub fn library() {1}\n").unwrap();
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        assert_eq!(
            discovered.verify_not_modified_since_with_snapshots(
                SystemTime::now() + std::time::Duration::from_secs(60),
                &before,
            ),
            Err(BypassReason::InputModifiedDuringCompilation(source))
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_only_check_compares_sources_after_a_generated_file() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("lib.rs");
        let generated = directory.path().join("a_generated.rs");
        std::fs::write(&source, "pub fn library() {0}\n").unwrap();
        let invocation = RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=dep-info,metadata".into(),
            source.clone().into_os_string(),
        ])
        .unwrap();
        let before = BTreeMap::from([(
            source.clone(),
            FileSnapshot::capture(&source).unwrap().unwrap(),
        )]);
        // The compiler writes a generated input that sorts first, then the
        // source changes while it runs.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&generated, "// generated\n").unwrap();
        // Far beyond any fixed offset from the start time.
        std::fs::File::options()
            .write(true)
            .open(&generated)
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(30 * 86_400))
            .unwrap();
        std::fs::write(&source, "pub fn library() {1}\n").unwrap();
        let dep_info = RustcDepInfo::parse(&format!(
            "output: {} {}\n",
            generated.display(),
            source.display()
        ))
        .unwrap();
        let discovered = invocation
            .discover_inputs(&dep_info, directory.path())
            .unwrap();
        assert_eq!(
            discovered.verify_snapshots_unchanged(&before),
            Err(BypassReason::InputModifiedDuringCompilation(source))
        );
    }

    /// An external MSVC toolset directory, outside every mapped root.
    fn toolchain_native_directory(version: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!(
                r"C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\{version}\lib\x64"
            ))
        } else {
            PathBuf::from(format!("/opt/msvc/{version}/lib/x64"))
        }
    }

    fn library_with_native_search(source: &Path, directory: &Path) -> RustcInvocation {
        RustcInvocation::parse(&[
            "--crate-name=widget".into(),
            "--crate-type=lib".into(),
            "--emit=metadata,link".into(),
            format!("-Lnative={}", directory.display()).into(),
            source.to_path_buf().into_os_string(),
        ])
        .unwrap()
    }

    fn library_context(root: &Path, mappings: Vec<PathMapping>) -> ActionContext {
        ActionContext {
            compiler: crate::CompilerIdentity {
                toolchain: "core:rust@test".into(),
                rustc_version: "test".into(),
                host: std::env::consts::ARCH.into(),
                driver: None,
            },
            working_dir: root.to_path_buf(),
            path_mappings: mappings,
            environment: BTreeMap::new(),
            portable_environment: BTreeSet::new(),
            inputs: Vec::new(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn unmapped_toolchain_directory_cannot_hide_a_static_archive() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        let toolchain = toolchain_native_directory("14.51.36231");
        let invocation = library_with_native_search(&source, &toolchain);
        let mappings = vec![PathMapping::new(root, "workspace")];
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();

        let context = library_context(root, mappings.clone());
        assert!(matches!(
            invocation.invocation_digest(&context),
            Err(BypassReason::UnmappedAbsolutePath(path)) if path == toolchain
        ));
        assert_eq!(
            invocation.discover_inputs_with_mappings(
                &dep_info,
                root,
                &mappings,
                &mbx_cache_core::NoFileDigestCache,
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into()))
        );
    }

    #[test]
    fn source_level_static_link_cannot_hide_an_unmapped_archive() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let external = directory.path().join("external");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&external).unwrap();
        let source = workspace.join("lib.rs");
        std::fs::write(
            &source,
            "#[link(name = \"foo\", kind = \"static\")] unsafe extern \"C\" {}\n",
        )
        .unwrap();
        std::fs::write(external.join("libfoo.a"), b"first archive").unwrap();
        let invocation = library_with_native_search(&source, &external);
        let mappings = vec![PathMapping::new(&workspace, "workspace")];
        let context = library_context(&workspace, mappings.clone());
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();

        // rustc's dep-info names the source but not an archive from #[link].
        // A path-only key would restore a stale rlib after libfoo.a changed.
        assert!(matches!(
            invocation.invocation_digest(&context),
            Err(BypassReason::UnmappedAbsolutePath(path)) if path == external
        ));
        assert_eq!(
            invocation.discover_inputs_with_mappings(
                &dep_info,
                &workspace,
                &mappings,
                &mbx_cache_core::NoFileDigestCache,
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into()))
        );
    }

    #[cfg(windows)]
    #[test]
    fn project_directory_with_toolchain_suffix_is_not_trusted() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "pub fn library() {}\n").unwrap();
        let fake_toolchain = directory.path().join("MSVC/14.51.36231/lib/x64");
        let invocation = library_with_native_search(&source, &fake_toolchain);
        let context = library_context(&root, vec![PathMapping::new(&root, "workspace")]);

        // The apparent toolset version cannot make a mutable project archive inert.
        assert!(matches!(
            invocation.invocation_digest(&context),
            Err(BypassReason::UnmappedAbsolutePath(path)) if path == fake_toolchain
        ));
    }

    #[test]
    fn unmapped_native_directory_still_refuses_a_native_link() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("main.rs");
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let toolchain = toolchain_native_directory("14.51.36231");
        let invocation = RustcInvocation::parse_with(
            &[
                "--crate-name=app".into(),
                "--crate-type=bin".into(),
                "--emit=link".into(),
                format!("-Lnative={}", toolchain.display()).into(),
                source.clone().into_os_string(),
            ],
            crate::ParseOptions::caching_native_links(true),
        )
        .unwrap();
        let mappings = vec![PathMapping::new(root, "workspace")];

        // A linker reads those directories, so their contents stay inputs the
        // key must account for, and an unmapped one stays a bypass.
        let context = library_context(root, mappings.clone());
        assert!(matches!(
            invocation.invocation_digest(&context),
            Err(BypassReason::UnmappedAbsolutePath(_))
        ));
        let dep_info = RustcDepInfo::parse(&format!("output: {}\n", source.display())).unwrap();
        assert_eq!(
            invocation.discover_inputs_with_mappings(
                &dep_info,
                root,
                &mappings,
                &mbx_cache_core::NoFileDigestCache
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into()))
        );
    }

    #[test]
    fn discovery_resolves_parent_components_against_the_working_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let shared = directory.path().join("shared.rs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&shared, "pub fn shared() {}\n").unwrap();

        let invocation = RustcInvocation::parse(&args(&[
            "--crate-name=widget",
            "--crate-type=lib",
            "--emit=metadata",
            "../shared.rs",
        ]))
        .unwrap();
        let dep_info = RustcDepInfo::parse("output: ../shared.rs\n").unwrap();
        let discovered = invocation.discover_inputs(&dep_info, &root).unwrap();

        assert_eq!(discovered.inputs.len(), 1);
        assert_eq!(discovered.inputs[0].path, shared);
    }

    #[test]
    fn rustc_dep_info_round_trip_discovers_real_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(
            root.join("lib.rs"),
            "mod child; const _: &str = include_str!(\"data file.txt\"); \
             const _: &str = env!(\"MBX_DISCOVERY_TEST\"); \
             const _: Option<&str> = option_env!(\"MBX_DISCOVERY_UNSET\");",
        )
        .unwrap();
        std::fs::write(root.join("child.rs"), "pub fn child() {}\n").unwrap();
        std::fs::write(root.join("data file.txt"), "included\n").unwrap();

        let invocation = RustcInvocation::parse(&args(&[
            "--crate-name=mbx_cache_discovery_test",
            "--crate-type=lib",
            "--emit=metadata,link",
            "lib.rs",
        ]))
        .unwrap();
        let dep_info_path = root.join("discovery inputs.d");
        let discovery_command = invocation.dep_info_command(&dep_info_path).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = match Command::new(rustc)
            .args(discovery_command.arguments())
            .current_dir(root)
            .env("MBX_DISCOVERY_TEST", "observed")
            .env_remove("MBX_DISCOVERY_UNSET")
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("failed to execute rustc: {error}"),
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed = RustcDepInfo::read(&dep_info_path).unwrap();
        let discovered = invocation.discover_inputs(&parsed, root).unwrap();
        assert_eq!(
            discovered.environment["MBX_DISCOVERY_TEST"],
            Some("observed".into())
        );
        assert_eq!(discovered.environment["MBX_DISCOVERY_UNSET"], None);
        assert_eq!(discovered.inputs.len(), 3);
        assert!(
            discovered
                .inputs
                .iter()
                .all(|input| input.digest.algorithm == "blake3")
        );
        let mut context = ActionContext {
            compiler: crate::CompilerIdentity {
                toolchain: "core:rust@test".into(),
                rustc_version: "test".into(),
                host: std::env::consts::ARCH.into(),
                driver: None,
            },
            working_dir: root.to_path_buf(),
            path_mappings: vec![crate::PathMapping::new(root, "workspace")],
            environment: BTreeMap::new(),
            portable_environment: BTreeSet::new(),
            inputs: Vec::new(),
        };
        discovered.clone().apply_to(&mut context).unwrap();
        let action = invocation.action(context).unwrap();
        let descriptor: serde_json::Value = serde_json::from_slice(&action.bytes).unwrap();
        assert_eq!(
            descriptor["environment"]["MBX_DISCOVERY_TEST"],
            *CacheDigest::blake3(b"observed").hash
        );
        discovered.verify().unwrap();
        std::fs::write(root.join("child.rs"), "pub fn changed() {}\n").unwrap();
        assert_eq!(
            discovered.verify(),
            Err(BypassReason::InputChanged(root.join("child.rs")))
        );
    }

    /// A ledger that answers with a sentinel and remembers what was recorded.
    struct SentinelLedger {
        known: FileIdentity,
        digest: CacheDigest,
        recorded: std::sync::Mutex<Vec<RecordedFileDigest>>,
    }

    impl FileDigestCache for SentinelLedger {
        fn find(&self, scope: FileDigestScope, files: &[FileIdentity]) -> Vec<Option<CacheDigest>> {
            assert_eq!(scope, FileDigestScope::Content);
            files
                .iter()
                .map(|file| (*file == self.known).then(|| self.digest.clone()))
                .collect()
        }

        fn record(&self, scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
            assert_eq!(scope, FileDigestScope::Content);
            self.recorded.lock().unwrap().extend(entries);
        }
    }

    #[cfg(unix)]
    struct ReplacingLedger {
        path: PathBuf,
        replacement: PathBuf,
        recorded: std::sync::Mutex<Vec<RecordedFileDigest>>,
    }

    #[cfg(unix)]
    impl FileDigestCache for ReplacingLedger {
        fn find(&self, scope: FileDigestScope, files: &[FileIdentity]) -> Vec<Option<CacheDigest>> {
            assert_eq!(scope, FileDigestScope::Content);
            assert_eq!(files.len(), 1);
            std::fs::remove_file(&self.path).unwrap();
            std::fs::rename(&self.replacement, &self.path).unwrap();
            // Digests of files changed this moment are withheld from reuse.
            std::thread::sleep(std::time::Duration::from_millis(50));
            vec![None]
        }

        fn record(&self, scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
            assert_eq!(scope, FileDigestScope::Content);
            self.recorded.lock().unwrap().extend(entries);
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovery_binds_a_replacement_digest_to_the_replacement_identity() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = root.join("libdep.rlib");
        let replacement = root.join("replacement.rlib");
        std::fs::write(&path, b"original....").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        std::fs::write(&replacement, b"replacement!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        let ledger = ReplacingLedger {
            path: path.clone(),
            replacement,
            recorded: std::sync::Mutex::new(Vec::new()),
        };

        let discovered = DiscoveredInputs::from_paths(
            root,
            BTreeSet::from([path.clone()]),
            BTreeMap::new(),
            &ledger,
        )
        .unwrap();
        let current = FileIdentity::for_digest_cache(&path, &std::fs::metadata(&path).unwrap())
            .unwrap()
            .unwrap();
        let digest = CacheDigest::blake3_file(&path).unwrap();

        assert_eq!(discovered.inputs[0].digest, digest);
        assert_eq!(discovered.identities[0].as_ref(), Some(&current));
        assert_eq!(
            ledger.recorded.lock().unwrap().as_slice(),
            &[RecordedFileDigest {
                file: current,
                digest,
            }]
        );
        discovered.verify().unwrap();
    }

    #[test]
    fn discovery_reuses_recorded_digests_and_records_fresh_ones() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let known_path = root.join("libdep.rlib");
        let fresh_path = root.join("lib.rs");
        std::fs::write(&known_path, b"rlib bytes").unwrap();
        std::fs::write(&fresh_path, b"fn lib() {}").unwrap();
        // Digests of files written this moment are withheld from reuse.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let metadata = std::fs::metadata(&known_path).unwrap();
        // A sentinel digest that hashing could never produce proves the read
        // was skipped: the discovered input carries it verbatim.
        let sentinel = CacheDigest {
            algorithm: "blake3".into(),
            hash: "c".repeat(64),
            size: metadata.len(),
        };
        let ledger = SentinelLedger {
            known: FileIdentity::describe(&known_path, &metadata).unwrap(),
            digest: sentinel.clone(),
            recorded: std::sync::Mutex::new(Vec::new()),
        };

        let discovered = DiscoveredInputs::from_paths(
            root,
            BTreeSet::from([known_path.clone(), fresh_path.clone()]),
            BTreeMap::new(),
            &ledger,
        )
        .unwrap();

        let by_path = |path: &Path| {
            discovered
                .inputs
                .iter()
                .find(|input| input.path == path)
                .unwrap()
                .digest
                .clone()
        };
        assert_eq!(
            by_path(&known_path),
            sentinel,
            "the recorded digest answers"
        );
        assert_eq!(
            by_path(&fresh_path),
            CacheDigest::blake3_file(&fresh_path).unwrap(),
            "an unrecorded file is hashed"
        );
        let recorded = ledger.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1, "only the fresh hash is recorded");
        assert_eq!(recorded[0].file.path, fresh_path);
        assert_eq!(recorded[0].digest, by_path(&fresh_path));
    }

    /// Verification after the compiler runs confirms an input by its recorded
    /// identity rather than by reading it again; a file that has moved on is
    /// still read and still fails. Only where the identity carries a change
    /// time, which is what makes the stat as good as the read.
    #[cfg(unix)]
    #[test]
    fn verification_trusts_an_unchanged_identity_and_rereads_a_changed_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let known_path = root.join("libdep.rlib");
        std::fs::write(&known_path, b"rlib bytes").unwrap();
        let metadata = std::fs::metadata(&known_path).unwrap();
        // The sentinel could never come from hashing the file, so a verify
        // that passes can only have trusted the identity.
        let sentinel = CacheDigest {
            algorithm: "blake3".into(),
            hash: "c".repeat(64),
            size: metadata.len(),
        };
        let ledger = SentinelLedger {
            known: FileIdentity::describe(&known_path, &metadata).unwrap(),
            digest: sentinel,
            recorded: std::sync::Mutex::new(Vec::new()),
        };
        let discovered = DiscoveredInputs::from_paths(
            root,
            BTreeSet::from([known_path.clone()]),
            BTreeMap::new(),
            &ledger,
        )
        .unwrap();

        discovered.verify().unwrap();

        // Rewritten with the same length: the identity moves with the write,
        // so the file is read again and the sentinel no longer matches it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&known_path, b"RLIB BYTES").unwrap();
        assert_eq!(
            discovered.verify(),
            Err(BypassReason::InputChanged(known_path.clone()))
        );

        std::fs::remove_file(&known_path).unwrap();
        assert!(matches!(
            discovered.verify(),
            Err(BypassReason::InputRead { path, .. }) if path == known_path
        ));
    }

    /// A rewrite that restores length and modification time must still be
    /// hashed: the platform change token moves with every write, so the
    /// identity the ledger recorded no longer describes the file.
    #[cfg(unix)]
    #[test]
    fn a_disguised_rewrite_is_not_answered_from_the_ledger() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = root.join("lib.rs");
        std::fs::write(&path, b"fn lib() -> u8 { 1 }").unwrap();
        let before = std::fs::metadata(&path).unwrap();
        let identity = FileIdentity::describe(&path, &before).unwrap();

        // Same length, modification time put back: only the change token can
        // tell this file has new contents. Filesystems such as ZFS stamp
        // files from a 1 ms tick, so wait for the change token to move.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"fn lib() -> u8 { 2 }").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
            .unwrap();
        drop(file);
        let after = std::fs::metadata(&path).unwrap();
        let disguised = FileIdentity::describe(&path, &after).unwrap();
        assert_eq!(disguised.len, identity.len);
        assert_eq!(disguised.modified, identity.modified);
        assert_ne!(
            disguised, identity,
            "the change token must expose the rewrite"
        );

        let ledger = SentinelLedger {
            known: identity,
            digest: CacheDigest {
                algorithm: "blake3".into(),
                hash: "e".repeat(64),
                size: after.len(),
            },
            recorded: std::sync::Mutex::new(Vec::new()),
        };
        let discovered = DiscoveredInputs::from_paths(
            root,
            BTreeSet::from([path.clone()]),
            BTreeMap::new(),
            &ledger,
        )
        .unwrap();
        assert_eq!(
            discovered.inputs[0].digest,
            CacheDigest::blake3_file(&path).unwrap(),
            "the disguised rewrite is hashed, not answered from the ledger"
        );
    }
    #[cfg(unix)]
    #[test]
    fn native_subdirectories_and_directory_symlinks_do_not_affect_action_keys() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let native = root.join("env/lib");
        let share = root.join("env/share/terminfo");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::create_dir_all(&share).unwrap();
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        std::fs::write(native.join("libudev.so.1"), "v1").unwrap();
        symlink("libudev.so.1", native.join("libudev.so")).unwrap();
        std::fs::write(share.join("xterm"), "terminfo-v1").unwrap();
        symlink("../share/terminfo", native.join("terminfo")).unwrap();
        std::fs::create_dir_all(native.join("clang/19")).unwrap();
        std::fs::write(native.join("clang/19/omp.h"), "header-v1").unwrap();

        let invocation = library_with_native_search(&source, &native);
        let mappings = vec![PathMapping::new(root, "workspace")];
        let dep_info = RustcDepInfo {
            files: vec![source],
            environment: BTreeMap::new(),
        };
        let discover = || {
            invocation
                .discover_inputs_with_mappings(
                    &dep_info,
                    root,
                    &mappings,
                    &mbx_cache_core::NoFileDigestCache,
                )
                .unwrap()
        };
        let original = discover();
        assert!(
            original
                .inputs
                .iter()
                .all(|input| !input.path.starts_with(native.join("terminfo"))
                    && !input.path.starts_with(native.join("clang")))
        );
        let mut context = library_context(root, mappings.clone());
        original.clone().apply_to(&mut context).unwrap();
        let initial = invocation.action(context.clone()).unwrap();
        let prediction = invocation.prediction(&context, &original).unwrap();
        context.inputs.clear();

        // Editing files inside ignored subdirectories or directory symlinks
        // pointing outside `lib/` leaves the action key unchanged.
        std::fs::write(share.join("xterm"), "terminfo-v2").unwrap();
        std::fs::write(native.join("clang/19/omp.h"), "header-v2").unwrap();
        let predicted = prediction
            .discover(root, &mappings, &mbx_cache_core::NoFileDigestCache)
            .unwrap();
        let mut predicted_context = context.clone();
        predicted.apply_to(&mut predicted_context).unwrap();
        assert_eq!(invocation.action(predicted_context).unwrap(), initial);

        // Retargeting a versioned file symlink invalidates the action key even
        // though the physical file bytes were deduplicated during scanning.
        std::fs::write(native.join("libudev.so.2"), "v2").unwrap();
        std::fs::remove_file(native.join("libudev.so")).unwrap();
        symlink("libudev.so.2", native.join("libudev.so")).unwrap();
        let predicted = prediction
            .discover(root, &mappings, &mbx_cache_core::NoFileDigestCache)
            .unwrap();
        let mut predicted_context = context.clone();
        predicted.apply_to(&mut predicted_context).unwrap();
        let retargeted = invocation.action(predicted_context).unwrap();
        assert_ne!(retargeted.digest, initial.digest);
        let mut discovered_context = context;
        discover().apply_to(&mut discovered_context).unwrap();
        assert_eq!(retargeted, invocation.action(discovered_context).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn native_directory_entry_replaced_or_removed_during_compilation_is_not_published() {
        use std::os::unix::fs::symlink;
        for change in ["replace", "remove"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let source = root.join("lib.rs");
            let native = root.join("native");
            std::fs::write(&source, "pub fn value() {}\n").unwrap();
            std::fs::create_dir_all(&native).unwrap();
            std::fs::write(native.join("libwidget.so.1"), "first").unwrap();
            std::fs::write(native.join("libwidget.so.2"), "second").unwrap();
            let alias = native.join("libwidget.so");
            symlink("libwidget.so.1", &alias).unwrap();
            // Made before the compilation starts, so renaming it over the
            // alias leaves no timestamp on the link that postdates the start.
            let older = root.join("older");
            symlink("libwidget.so.2", &older).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            let started_at = SystemTime::now();
            std::thread::sleep(std::time::Duration::from_millis(50));
            match change {
                "replace" => std::fs::rename(&older, &alias).unwrap(),
                _ => std::fs::remove_file(&alias).unwrap(),
            }
            let discovered = library_with_native_search(&source, &native)
                .discover_inputs_with_mappings(
                    &RustcDepInfo {
                        files: vec![source],
                        environment: BTreeMap::new(),
                    },
                    root,
                    &[PathMapping::new(root, "workspace")],
                    &mbx_cache_core::NoFileDigestCache,
                )
                .unwrap();
            assert_eq!(
                discovered.verify_not_modified_since(started_at),
                Err(BypassReason::InputModifiedDuringCompilation(native)),
                "{change}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_proven_input_change_outranks_a_changed_native_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let native = root.join("native");
        std::fs::create_dir(&native).unwrap();
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        let before = BTreeMap::from([(
            source.clone(),
            FileSnapshot::capture(&source).unwrap().unwrap(),
        )]);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started_at = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&source, "pub fn other() {}\n").unwrap();
        std::fs::write(native.join("libwidget.a"), "new").unwrap();
        let discovered = library_with_native_search(&source, &native)
            .discover_inputs_with_mappings(
                &RustcDepInfo {
                    files: vec![source.clone()],
                    environment: BTreeMap::new(),
                },
                root,
                &[PathMapping::new(root, "workspace")],
                &mbx_cache_core::NoFileDigestCache,
            )
            .unwrap();
        // The archive is new, so it only has a timestamp; sorted before it,
        // the snapshotted source is the proof that discards the result.
        assert_eq!(
            discovered.verify_not_modified_since_with_snapshots(started_at, &before),
            Err(BypassReason::InputModifiedDuringCompilation(source))
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_directory_alias_cycles_in_subdirectories_are_ignored() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        for name in ["first", "second"] {
            std::fs::create_dir_all(native.join(name)).unwrap();
        }
        symlink("../second", native.join("first/next")).unwrap();
        symlink("../first", native.join("second/next")).unwrap();
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();
        collect_native_directory(
            &native,
            &native_input_roots(directory.path(), &[]),
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert!(paths.is_empty());
        assert_eq!(native_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn native_file_symlinks_are_rehashed_on_prediction() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let native = directory.path().join("cellar/lib");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&native).unwrap();
        let source = workspace.join("lib.rs");
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        std::fs::write(native.join("libssl.3.dylib"), "first").unwrap();
        symlink("libssl.3.dylib", native.join("libssl.dylib")).unwrap();
        let opt = directory.path().join("opt");
        symlink(&native, &opt).unwrap();
        let invocation = library_with_native_search(&source, &opt);
        let mappings = vec![
            PathMapping::new(&workspace, "workspace"),
            PathMapping::new(&opt, "native"),
        ];
        let dep_info = RustcDepInfo {
            files: vec![source],
            environment: BTreeMap::new(),
        };
        let discover = || {
            invocation
                .discover_inputs_with_mappings(
                    &dep_info,
                    &workspace,
                    &mappings,
                    &mbx_cache_core::NoFileDigestCache,
                )
                .unwrap()
        };
        let original = discover();
        let mut context = library_context(&workspace, mappings.clone());
        original.clone().apply_to(&mut context).unwrap();
        let initial = invocation.action(context.clone()).unwrap();
        let prediction = invocation.prediction(&context, &original).unwrap();
        context.inputs.clear();
        let mut previous = initial.digest;
        for change in ["contents", "add", "retarget", "remove"] {
            match change {
                "contents" => std::fs::write(native.join("libssl.3.dylib"), "updated").unwrap(),
                "add" => std::fs::write(native.join("libssl.4.dylib"), "replacement").unwrap(),
                "retarget" => {
                    std::fs::remove_file(native.join("libssl.dylib")).unwrap();
                    symlink("libssl.4.dylib", native.join("libssl.dylib")).unwrap();
                }
                _ => std::fs::remove_file(native.join("libssl.3.dylib")).unwrap(),
            }
            let predicted = prediction
                .discover(&workspace, &mappings, &mbx_cache_core::NoFileDigestCache)
                .unwrap();
            let mut predicted_context = context.clone();
            predicted.apply_to(&mut predicted_context).unwrap();
            let predicted_action = invocation.action(predicted_context).unwrap();
            let mut discovered_context = context.clone();
            discover().apply_to(&mut discovered_context).unwrap();
            assert_eq!(
                predicted_action,
                invocation.action(discovered_context).unwrap()
            );
            assert_ne!(predicted_action.digest, previous, "{change}");
            previous = predicted_action.digest;
        }
        std::fs::remove_file(native.join("libssl.dylib")).unwrap();
        let outside = directory.path().join("outside");
        std::fs::write(&outside, "untracked").unwrap();
        symlink(&outside, native.join("libssl.dylib")).unwrap();
        assert!(
            prediction
                .discover(&workspace, &mappings, &mbx_cache_core::NoFileDigestCache)
                .is_err()
        );
        std::fs::remove_file(native.join("libssl.dylib")).unwrap();
        symlink(".", native.join("loop")).unwrap();
        assert!(
            prediction
                .discover(&workspace, &mappings, &mbx_cache_core::NoFileDigestCache)
                .is_ok()
        );
    }

    #[test]
    fn native_thin_archives_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(native.join("objects")).unwrap();
        std::fs::write(native.join("objects/foo.o"), b"obj").unwrap();
        std::fs::write(native.join("libfoo.a"), b"!<thin>\nobjects/foo.o\n").unwrap();
        let roots = native_input_roots(directory.path(), &[]);
        assert_eq!(
            collect_native_directory(
                &native,
                &roots,
                &mut BTreeSet::new(),
                &mut 0,
                &mut BTreeSet::new(),
                &mut BTreeMap::new(),
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into())),
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_file_symlink_through_intermediate_directory_catches_retarget() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let native = root.join("native");
        let versions = native.join("versions");
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        for version in ["v1", "v2"] {
            std::fs::create_dir_all(versions.join(version)).unwrap();
            let archive = versions.join(version).join("libwidget.a");
            std::fs::write(&archive, version).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&archive)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
                .unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        let current = versions.join("current");
        symlink("v1", &current).unwrap();
        symlink("versions/current/libwidget.a", native.join("libwidget.a")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started_at = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Retargeting the intermediate symlink updates `versions` and `current`
        // without touching `native`'s mtime or `v2/libwidget.a`'s old mtime.
        std::fs::remove_file(&current).unwrap();
        symlink("v2", &current).unwrap();
        let discovered = library_with_native_search(&source, &native)
            .discover_inputs_with_mappings(
                &RustcDepInfo {
                    files: vec![source],
                    environment: BTreeMap::new(),
                },
                root,
                &[PathMapping::new(root, "workspace")],
                &mbx_cache_core::NoFileDigestCache,
            )
            .unwrap();
        assert!(matches!(
            discovered.verify_not_modified_since(started_at),
            Err(BypassReason::InputModifiedDuringCompilation(path))
                if path == current || path == versions
        ));
    }

    #[cfg(unix)]
    #[test]
    fn discovery_deduplicates_versioned_symlinks_before_digest_cache_resolve() {
        use std::os::unix::fs::symlink;
        use std::sync::Mutex;

        struct CountingDigestCache {
            resolved_paths: Mutex<Vec<PathBuf>>,
        }

        impl FileDigestCache for CountingDigestCache {
            fn find(
                &self,
                _scope: FileDigestScope,
                files: &[FileIdentity],
            ) -> Vec<Option<CacheDigest>> {
                vec![None; files.len()]
            }

            fn resolve(
                &self,
                _scope: FileDigestScope,
                files: &[FileIdentity],
            ) -> Vec<FileDigestResolution> {
                self.resolved_paths
                    .lock()
                    .unwrap()
                    .extend(files.iter().map(|file| file.path.clone()));
                files
                    .iter()
                    .map(|file| {
                        FileDigestResolution::Digest(CacheDigest::blake3_file(&file.path).unwrap())
                    })
                    .collect()
            }

            fn record(&self, _scope: FileDigestScope, _digests: Vec<RecordedFileDigest>) {}
        }

        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("native");
        std::fs::create_dir_all(&native).unwrap();
        let real = native.join("libfoo.so.1.2");
        std::fs::write(&real, b"shared-object-bytes").unwrap();
        let link1 = native.join("libfoo.so.1");
        let link0 = native.join("libfoo.so");
        symlink("libfoo.so.1.2", &link1).unwrap();
        symlink("libfoo.so.1", &link0).unwrap();

        let cache = CountingDigestCache {
            resolved_paths: Mutex::new(Vec::new()),
        };
        let discovered = DiscoveredInputs::from_paths(
            directory.path(),
            BTreeSet::from([link0.clone(), link1.clone(), real.clone()]),
            BTreeMap::new(),
            &cache,
        )
        .unwrap();

        assert_eq!(cache.resolved_paths.lock().unwrap().len(), 1);
        assert_eq!(discovered.inputs.len(), 3);
        let expected = CacheDigest::blake3(b"shared-object-bytes");
        for input in &discovered.inputs {
            assert_eq!(input.digest, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_absolute_symlink_does_not_watch_directories_outside_search_root() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join("lib.rs");
        let native = root.join("native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(&source, "pub fn value() {}\n").unwrap();
        let target = native.join("libfoo.so.1");
        std::fs::write(&target, b"elf").unwrap();
        let canonical_target = target.canonicalize().unwrap();
        symlink(&canonical_target, native.join("libfoo.so")).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(50));
        let started_at = SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Mutating a sibling file in `root` (outside `native/`) changes
        // `root`'s mtime, which must not fail `verify_not_modified_since`.
        std::fs::write(root.join("unrelated.txt"), b"churn").unwrap();

        let discovered = library_with_native_search(&source, &native)
            .discover_inputs_with_mappings(
                &RustcDepInfo {
                    files: vec![source],
                    environment: BTreeMap::new(),
                },
                root,
                &[PathMapping::new(root, "workspace")],
                &mbx_cache_core::NoFileDigestCache,
            )
            .unwrap();
        discovered.verify_not_modified_since(started_at).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_file_symlink_hopping_through_external_symlink_is_refused() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let native = root.join("native");
        let v1 = native.join("versions/v1");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::write(v1.join("libfoo.a"), b"!<arch>\n").unwrap();
        // External symlink outside `native/` that points back into `native/`.
        let external_link = root.join("current");
        symlink(&v1, &external_link).unwrap();
        symlink(external_link.join("libfoo.a"), native.join("libfoo.a")).unwrap();

        let roots = native_input_roots(root, &[]);
        assert_eq!(
            collect_native_directory(
                &native,
                &roots,
                &mut BTreeSet::new(),
                &mut 0,
                &mut BTreeSet::new(),
                &mut BTreeMap::new(),
            ),
            Err(BypassReason::UnsupportedSearchPath("native".into())),
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_absolute_symlink_through_symlinked_ancestor_succeeds() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let real_parent = root.join("real_parent");
        let real_native = real_parent.join("native");
        std::fs::create_dir_all(&real_native).unwrap();
        std::fs::write(real_native.join("libfoo.so.1"), b"\x7fELF").unwrap();
        // Symlinked ancestor directory (like macOS `/tmp -> /private/tmp`).
        let link_parent = root.join("link_parent");
        symlink(&real_parent, &link_parent).unwrap();
        let linked_native = link_parent.join("native");
        symlink(
            linked_native.join("libfoo.so.1"),
            linked_native.join("libfoo.so"),
        )
        .unwrap();

        let roots = native_input_roots(root, &[]);
        let mut paths = BTreeSet::new();
        let mut native_bytes = 0;
        let mut counted = BTreeSet::new();
        collect_native_directory(
            &linked_native,
            &roots,
            &mut paths,
            &mut native_bytes,
            &mut counted,
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(native_bytes, 4);
    }

    #[test]
    fn native_linker_scripts_allow_same_dir_and_refuse_other_dirs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let roots = native_input_roots(root, &[]);

        // Pixi/conda-style same-directory linker script is cacheable.
        let same_dir = root.join("same_dir");
        std::fs::create_dir_all(&same_dir).unwrap();
        std::fs::write(same_dir.join("libncursesw.so.6"), b"\x7fELF").unwrap();
        std::fs::write(
            same_dir.join("libncursesw.so"),
            b"/* GNU ld script: https://example.invalid/doc */\nINPUT(libncursesw.so.6 -ltinfo)\n",
        )
        .unwrap();
        let mut paths = BTreeSet::new();
        collect_native_directory(
            &same_dir,
            &roots,
            &mut paths,
            &mut 0,
            &mut BTreeSet::new(),
            &mut BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(paths.len(), 2);

        // Linker scripts referencing subdirectories or external paths bypass,
        // including after `# /*` line comments, and oversized or non-UTF-8
        // non-binary `.so` files fail closed.
        let large_script = format!("{}INPUT(sub/libfoo.so.1)\n", " ".repeat(70 * 1024));
        for (name, bytes) in [
            ("subdir_input", b"INPUT(sub/libfoo.so.1)\n".as_slice()),
            (
                "abs_group",
                b"GROUP ( /lib/x86_64-linux-gnu/libc.so.6 )\n".as_slice(),
            ),
            (
                "search_dir",
                b"SEARCH_DIR(sub)\nINPUT(libfoo.so.1)\n".as_slice(),
            ),
            ("include_dir", b"INCLUDE extra.ld\n".as_slice()),
            (
                "hash_comment_with_block_open",
                b"# /* not a block comment\nINPUT(sub/libfoo.so.1)\n".as_slice(),
            ),
            ("oversized_non_binary", large_script.as_bytes()),
            (
                "non_utf8_non_binary",
                b"\xff\xfeINPUT(sub/libfoo.so)\n".as_slice(),
            ),
        ] {
            let native = root.join(name);
            std::fs::create_dir_all(&native).unwrap();
            std::fs::write(native.join("libfoo.so"), bytes).unwrap();
            assert_eq!(
                collect_native_directory(
                    &native,
                    &roots,
                    &mut BTreeSet::new(),
                    &mut 0,
                    &mut BTreeSet::new(),
                    &mut BTreeMap::new(),
                ),
                Err(BypassReason::UnsupportedSearchPath("native".into())),
                "{name}"
            );
        }
    }

    #[test]
    fn object_digest_key_rejects_zero_inode() {
        let identity = FileIdentity {
            path: PathBuf::from("/tmp/libfoo.so"),
            len: 42,
            modified: SystemTime::UNIX_EPOCH,
            changed: Some((1, 2)),
            object: Some(mbx_cache_core::FileObjectIdentity {
                device_major: 1,
                device_minor: 2,
                mount_id: 3,
                inode: 0,
            }),
        };
        assert_eq!(ObjectDigestKey::from_identity(&identity), None);
    }
}
