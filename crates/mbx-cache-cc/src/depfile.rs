//! Dependency-list parsing and input discovery for C and C++ compiles.

use crate::{
    CcActionContext, CcActionInput, CcBypassReason, CcCompilerFamily, MAX_INPUT_BYTES,
    MAX_MANIFEST_ENTRIES, MAX_PREDICTED_INPUTS, normalize_components,
};
use mbx_cache_core::{
    CacheDigest, FileDigestCache, FileDigestResolution, FileDigestScope, FileIdentity,
    FileSnapshot, RecordedFileDigest, digest_file, digest_file_validated,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Marker distinguishing an include-directory name manifest from a file input.
pub const INCLUDE_MANIFEST_PREFIX: &str = "@include-manifest:";

/// Directives whose operands are consumed by the assembler, after the
/// compiler has finished producing its dependency list.
const ASSEMBLER_INPUT_DIRECTIVES: &[&[u8]] = &[b".include", b".incbin", b".sinclude"];

const SCAN_CHUNK_BYTES: usize = 64 * 1024;

/// How much text after a directive is certain to be in view when it is judged.
/// An operand further away than this counts as one that reads a file.
const SCAN_LOOKAHEAD_BYTES: usize = 256;

/// Whether a mention of a directive starts in the first `starts` bytes of a
/// text. What follows those bytes is there to judge the mention by.
pub(crate) type DirectiveSearch = fn(text: &[u8], starts: usize) -> bool;

/// A parsed GNU-style dependency list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CcDepfile {
    /// Prerequisite files named by the first rule.
    pub files: Vec<PathBuf>,
}

impl CcDepfile {
    /// Read and parse the dependency list the compiler wrote.
    pub fn read(path: &Path) -> Result<Self, CcBypassReason> {
        let contents =
            std::fs::read_to_string(path).map_err(|error| CcBypassReason::DepfileRead {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
        Self::parse(&contents)
    }

    /// Read the dependency output emitted by the selected compiler family.
    pub fn read_for(path: &Path, family: CcCompilerFamily) -> Result<Self, CcBypassReason> {
        if family.is_msvc() {
            Self::read_msvc(path)
        } else {
            Self::read(path)
        }
    }

    /// Read MSVC's `/sourceDependencies` JSON output.
    pub fn read_msvc(path: &Path) -> Result<Self, CcBypassReason> {
        let contents = std::fs::read(path).map_err(|error| CcBypassReason::DepfileRead {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        let value: serde_json::Value = serde_json::from_slice(&contents)
            .map_err(|error| CcBypassReason::MalformedDepfile(error.to_string()))?;
        let data = value
            .get("Data")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| CcBypassReason::MalformedDepfile("missing Data object".into()))?;
        if data
            .get("ImportedModules")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|modules| !modules.is_empty())
            || data.get("ProvidedModule").is_some_and(|module| {
                !module.is_null() && module.as_str().is_none_or(|s| !s.is_empty())
            })
        {
            return Err(CcBypassReason::MalformedDepfile(
                "C++ module dependencies are not modeled".into(),
            ));
        }
        let includes = data
            .get("Includes")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| CcBypassReason::MalformedDepfile("missing Includes array".into()))?;
        let files = includes
            .iter()
            .map(|entry| {
                entry.as_str().map(PathBuf::from).ok_or_else(|| {
                    CcBypassReason::MalformedDepfile("non-string include path".into())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { files })
    }

    /// Parse a GNU-style dependency list.
    ///
    /// Only the first rule is read. The adapter never passes `-MP`, so a
    /// well-formed file the adapter asked for has exactly one rule, and
    /// anything further is ignored rather than guessed at.
    pub fn parse(contents: &str) -> Result<Self, CcBypassReason> {
        let joined = join_continuations(contents)?;
        let (_, prerequisites) = joined
            .lines()
            .find_map(|line| line.split_once(RULE_SEPARATOR))
            .ok_or_else(|| CcBypassReason::MalformedDepfile("no dependency rule".into()))?;
        let files = split_prerequisites(prerequisites)?;
        Ok(Self { files })
    }
}

const RULE_SEPARATOR: &str = ": ";

impl CcDepfile {
    /// Render the dependency list a caller asked for, the way the driver
    /// writes one: the rule's targets, then every prerequisite on its own
    /// continued line, then, for `-MP`, an empty rule per header so make does
    /// not fail when one is deleted. `source` is the file that was compiled
    /// and gets no phony rule, exactly as the driver leaves it out.
    ///
    /// Escapes are the ones `parse` reads back: a space, a `#`, and a `$` in
    /// a path. A quoted target gets the same treatment; a literal one is
    /// written as given, which is what `-MT` promises.
    pub fn render(
        targets: &[crate::DepfileTarget],
        files: &[PathBuf],
        source: &Path,
        phony_targets: bool,
    ) -> String {
        let mut rendered = String::new();
        for (index, target) in targets.iter().enumerate() {
            if index > 0 {
                rendered.push(' ');
            }
            if target.quoted {
                rendered.push_str(&escape_make_word(&target.name));
            } else {
                rendered.push_str(&target.name);
            }
        }
        rendered.push(':');
        for file in files {
            rendered.push_str(" \\\n ");
            rendered.push_str(&escape_make_word(&file.to_string_lossy()));
        }
        rendered.push('\n');
        if phony_targets {
            for file in files.iter().filter(|file| file.as_path() != source) {
                rendered.push_str(&escape_make_word(&file.to_string_lossy()));
                rendered.push_str(":\n");
            }
        }
        rendered
    }
}

/// Quote a word for make the way the driver does in a dependency list.
fn escape_make_word(word: &str) -> String {
    let mut escaped = String::with_capacity(word.len());
    for character in word.chars() {
        match character {
            ' ' => escaped.push_str("\\ "),
            '#' => escaped.push_str("\\#"),
            '$' => escaped.push_str("$$"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Join physical lines the compiler wrapped with a trailing backslash.
fn join_continuations(contents: &str) -> Result<String, CcBypassReason> {
    let mut joined = String::with_capacity(contents.len());
    let mut continued = false;
    for line in contents.lines() {
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        let (text, continues) = match trimmed.strip_suffix('\\') {
            Some(text) => (text, true),
            None => (trimmed, false),
        };
        if continued {
            joined.push(' ');
        }
        joined.push_str(text.trim_end_matches(['\t']));
        if !continues {
            joined.push('\n');
        }
        continued = continues;
    }
    if continued {
        return Err(CcBypassReason::MalformedDepfile(
            "unterminated line continuation".into(),
        ));
    }
    Ok(joined)
}

/// Split a prerequisite list, honoring exactly the escapes make defines.
///
/// Anything else escaped is a spelling this parser does not model, and a
/// mis-parsed prerequisite would silently drop an input from the key.
fn split_prerequisites(value: &str) -> Result<Vec<PathBuf>, CcBypassReason> {
    // Most compiler paths contain no make escapes. Copy each whole UTF-8
    // path once instead of growing a String one character at a time.
    if memchr::memchr2(b'\\', b'$', value.as_bytes()).is_none() {
        return Ok(value
            .split([' ', '\t'])
            .filter(|word| !word.is_empty())
            .map(PathBuf::from)
            .collect());
    }
    split_escaped_prerequisites(value)
}

fn split_escaped_prerequisites(value: &str) -> Result<Vec<PathBuf>, CcBypassReason> {
    let mut files = Vec::new();
    let mut current = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            ' ' | '\t' => {
                if !current.is_empty() {
                    files.push(PathBuf::from(std::mem::take(&mut current)));
                }
            }
            '\\' => match characters.next() {
                Some(' ') => current.push(' '),
                Some('#') => current.push('#'),
                Some(other) => {
                    return Err(CcBypassReason::MalformedDepfile(format!(
                        "unmodeled escape \\{other}"
                    )));
                }
                None => {
                    return Err(CcBypassReason::MalformedDepfile(
                        "trailing escape character".into(),
                    ));
                }
            },
            '$' => match characters.next() {
                Some('$') => current.push('$'),
                Some(other) => {
                    return Err(CcBypassReason::MalformedDepfile(format!(
                        "unmodeled variable reference ${other}"
                    )));
                }
                None => {
                    return Err(CcBypassReason::MalformedDepfile(
                        "trailing variable reference".into(),
                    ));
                }
            },
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        files.push(PathBuf::from(current));
    }
    Ok(files)
}

/// A complete, content-addressed compiler input manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcDiscoveredInputs {
    working_dir: PathBuf,
    /// Content-addressed inputs, including include-directory manifests.
    pub inputs: Vec<CcActionInput>,
    /// What each file input looked like on disk when its digest was
    /// established, index-aligned with `inputs`; `None` for manifests and
    /// where the filesystem gave nothing to compare against later.
    identities: Vec<Option<FileIdentity>>,
    /// Whether a header reads the search order, as recorded when the inputs
    /// were last published. `None` when nothing recorded it.
    ///
    /// A stale answer can only cost a miss: the content digests of every file
    /// and directory listing are part of the key, so a changed header or tree
    /// no longer matches the key this answer would have produced.
    pub search_order_dependent: Option<bool>,
    /// The sorted include operands that are looked up through the search path,
    /// recorded with `search_order_dependent` when it is `Some(false)`.
    pub search_order_operands: Option<Vec<String>>,
}

impl CcDiscoveredInputs {
    /// Digest every file the compilation read, and summarize the directories it
    /// searched.
    ///
    /// Digesting the files answers "did any input change". The directory
    /// manifests answer the question a dependency list cannot: whether a header
    /// that was *not* read now exists somewhere that would shadow one that was.
    pub fn collect(
        working_dir: &Path,
        files: BTreeSet<PathBuf>,
        directories: BTreeSet<PathBuf>,
        digests: &dyn FileDigestCache,
    ) -> Result<Self, CcBypassReason> {
        if !working_dir.is_absolute() {
            return Err(CcBypassReason::RelativeWorkingDirectory(
                working_dir.to_path_buf(),
            ));
        }
        let directories = minimal_manifest_directories(directories);
        if files.len() + directories.len() > MAX_PREDICTED_INPUTS {
            return Err(CcBypassReason::TooManyInputs);
        }
        let working_dir = normalize_components(working_dir);
        let mut inputs = Vec::with_capacity(files.len() + directories.len());
        let mut total_bytes = 0_u64;
        // Stat everything first so one batched ledger lookup can stand in for
        // rereading headers the session already scanned and hashed. A ledger
        // entry in the cc scope was recorded after the timestamp-macro scan
        // passed, so a hit skips the scan for the same reason it skips the
        // hash: the identity says the contents have not changed since both
        // were established.
        let mut identified = Vec::with_capacity(files.len());
        for path in files {
            let metadata = std::fs::metadata(&path).map_err(|error| CcBypassReason::InputRead {
                path: path.clone(),
                message: error.to_string(),
            })?;
            if !metadata.is_file() {
                return Err(CcBypassReason::InputRead {
                    path,
                    message: "input is not a regular file".into(),
                });
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            if total_bytes > MAX_INPUT_BYTES {
                return Err(CcBypassReason::TooManyInputs);
            }
            let identity = FileIdentity::for_digest_cache(&path, &metadata).map_err(|error| {
                CcBypassReason::InputRead {
                    path: path.clone(),
                    message: error.to_string(),
                }
            })?;
            identified.push((path, identity));
        }
        let queries = identified
            .iter()
            .filter_map(|(_, identity)| identity.clone())
            .collect::<Vec<_>>();
        let mut recorded = digests
            .resolve(FileDigestScope::CcInput, &queries)
            .into_iter();
        let mut identities = Vec::with_capacity(inputs.capacity());
        let mut fresh = Vec::new();
        for (path, identity) in identified {
            let resolution = identity
                .as_ref()
                .and_then(|_| recorded.next())
                .unwrap_or(FileDigestResolution::Unresolved);
            let cached = match resolution {
                FileDigestResolution::Digest(digest)
                    if identity.as_ref().is_some_and(|identity| {
                        identity.len == digest.size && identity.still_describes().unwrap_or(false)
                    }) =>
                {
                    Some(Ok(digest))
                }
                FileDigestResolution::EmbeddedTimestampMacro
                    if identity
                        .as_ref()
                        .is_some_and(|identity| identity.still_describes().unwrap_or(false)) =>
                {
                    Some(Err(CcBypassReason::EmbeddedTimestampMacro(path.clone())))
                }
                FileDigestResolution::Digest(_)
                | FileDigestResolution::EmbeddedTimestampMacro
                | FileDigestResolution::Unresolved => None,
            };
            let digest = if let Some(cached) = cached {
                identities.push(identity);
                cached?
            } else {
                let observed =
                    digest_file_validated(FileDigestScope::CcInput, &path).map_err(|error| {
                        CcBypassReason::InputRead {
                            path: path.clone(),
                            message: error.to_string(),
                        }
                    })?;
                let (resolution, observed_identity) = if let Some(observed) = observed {
                    let identity = observed.cache_identity.clone();
                    if let FileDigestResolution::Digest(digest) = &observed.resolution
                        && let Some(file) = observed.cache_identity
                        && file.len == digest.size
                    {
                        fresh.push(RecordedFileDigest {
                            file,
                            digest: digest.clone(),
                        });
                    }
                    (observed.resolution, identity)
                } else {
                    let resolution =
                        digest_file(FileDigestScope::CcInput, &path).map_err(|error| {
                            CcBypassReason::InputRead {
                                path: path.clone(),
                                message: error.to_string(),
                            }
                        })?;
                    (resolution, None)
                };
                let FileDigestResolution::Digest(digest) = resolution else {
                    return Err(CcBypassReason::EmbeddedTimestampMacro(path));
                };
                identities.push(observed_identity);
                digest
            };
            inputs.push(CcActionInput { path, digest });
        }
        if !fresh.is_empty() {
            digests.record(FileDigestScope::CcInput, fresh);
        }
        let mut manifest_entries = 0_usize;
        for directory in directories {
            let digest = include_manifest(&directory, &mut manifest_entries)?;
            inputs.push(CcActionInput {
                path: PathBuf::from(format!("{INCLUDE_MANIFEST_PREFIX}{}", directory.display())),
                digest,
            });
            identities.push(None);
        }
        Ok(Self {
            working_dir,
            inputs,
            identities,
            search_order_dependent: None,
            search_order_operands: None,
        })
    }

    /// File inputs, excluding include-directory manifests.
    pub fn files(&self) -> impl Iterator<Item = &CcActionInput> {
        self.inputs
            .iter()
            .filter(|input| !is_manifest_input(&input.path))
    }

    /// Reject inputs whose modification time overlaps the compiler invocation.
    ///
    /// Contents are hashed after the compiler reports the paths it read. This
    /// timestamp barrier prevents a write that landed during the compile from
    /// being mistaken for the contents that produced the object; `verify`
    /// closes the remaining race after hashing.
    pub fn verify_not_modified_since(&self, started_at: SystemTime) -> Result<(), CcBypassReason> {
        self.verify_not_modified_since_with_snapshots(started_at, &BTreeMap::new())
    }

    /// Reject inputs that changed from snapshots captured before the driver
    /// ran, falling back to the wall-clock barrier for discovered headers.
    pub fn verify_not_modified_since_with_snapshots(
        &self,
        started_at: SystemTime,
        before: &BTreeMap<PathBuf, FileSnapshot>,
    ) -> Result<(), CcBypassReason> {
        for input in self.files() {
            if let Some(previous) = before.get(&input.path)
                && previous.proves_content_change()
            {
                let metadata =
                    std::fs::metadata(&input.path).map_err(|error| CcBypassReason::InputRead {
                        path: input.path.clone(),
                        message: error.to_string(),
                    })?;
                let identity = FileIdentity::for_digest_cache(&input.path, &metadata)
                    .map_err(|error| CcBypassReason::InputRead {
                        path: input.path.clone(),
                        message: error.to_string(),
                    })?
                    .or_else(|| FileIdentity::describe(&input.path, &metadata));
                if previous.matches(identity.as_ref(), &input.digest) {
                    continue;
                }
                return Err(CcBypassReason::InputModifiedDuringCompilation(
                    input.path.clone(),
                ));
            }
            let metadata =
                std::fs::metadata(&input.path).map_err(|error| CcBypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                })?;
            let modified = metadata
                .modified()
                .map_err(|error| CcBypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                })?;
            if modified >= started_at {
                return Err(CcBypassReason::InputModifiedDuringCompilation(
                    input.path.clone(),
                ));
            }
        }
        Ok(())
    }

    /// Compatibility form for callers that captured metadata identities.
    pub fn verify_not_modified_since_with_identities(
        &self,
        started_at: SystemTime,
        before: &BTreeMap<PathBuf, FileIdentity>,
    ) -> Result<(), CcBypassReason> {
        let snapshots = before
            .iter()
            .map(|(path, identity)| (path.clone(), identity.clone().into()))
            .collect();
        self.verify_not_modified_since_with_snapshots(started_at, &snapshots)
    }

    /// Confirm every discovered file before publication, degrading a changed
    /// input to a miss rather than storing an object under a stale key.
    ///
    /// A file still wearing the identity `collect` recorded is confirmed by
    /// that stat alone where the identity carries a change time, which cannot
    /// be set from user space and so shows a rewrite that restored the old
    /// modification time. One whose identity moved, that had none, or that a
    /// platform without change times described, is read and hashed again.
    pub fn verify(&self) -> Result<(), CcBypassReason> {
        for (index, input) in self.inputs.iter().enumerate() {
            if is_manifest_input(&input.path) {
                continue;
            }
            let read_error = |error: std::io::Error| CcBypassReason::InputRead {
                path: input.path.clone(),
                message: error.to_string(),
            };
            if let Some(Some(identity)) = self.identities.get(index)
                && identity.can_skip_content_verification()
                && identity.still_describes().map_err(read_error)?
            {
                continue;
            }
            let matches = input.digest.matches_file(&input.path).map_err(|error| {
                CcBypassReason::InputRead {
                    path: input.path.clone(),
                    message: error.to_string(),
                }
            })?;
            if !matches {
                return Err(CcBypassReason::InputChanged(input.path.clone()));
            }
        }
        Ok(())
    }

    /// Merge the manifest into an action context after confirming both use the
    /// same compiler working directory.
    pub fn apply_to(self, context: &mut CcActionContext) -> Result<(), CcBypassReason> {
        if normalize_components(&context.working_dir) != self.working_dir {
            return Err(CcBypassReason::DiscoveryWorkingDirectory);
        }
        context.inputs.extend(self.inputs);
        context.search_order_dependent = self.search_order_dependent;
        context.search_order_operands = self.search_order_operands;
        Ok(())
    }
}

/// Drop include directories already covered by an ancestor's recursive manifest.
///
/// Discovered headers often contribute hundreds of nested parent directories,
/// especially for amalgamated C sources. Keeping both an ancestor and its
/// descendants walks and hashes the same subtree repeatedly, and can exhaust
/// the manifest-entry budget even though the ancestor already names every
/// includable file below it.
fn minimal_manifest_directories(directories: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut directories = directories
        .into_iter()
        .map(|directory| {
            let normalized = manifest_directory_identity(&directory);
            (directory, normalized)
        })
        .collect::<Vec<_>>();
    directories.sort_by(|(left, left_normalized), (right, right_normalized)| {
        left_normalized
            .as_deref()
            .unwrap_or(left)
            .components()
            .count()
            .cmp(
                &right_normalized
                    .as_deref()
                    .unwrap_or(right)
                    .components()
                    .count(),
            )
            .then_with(|| {
                folded_directory(left_normalized.as_deref().unwrap_or(left)).cmp(&folded_directory(
                    right_normalized.as_deref().unwrap_or(right),
                ))
            })
            .then_with(|| left_normalized.cmp(right_normalized))
            .then_with(|| left.cmp(right))
    });

    let mut minimal = Vec::<(PathBuf, Option<PathBuf>)>::new();
    for (directory, normalized) in directories {
        if !minimal
            .iter()
            .any(|(_, ancestor)| match (ancestor, &normalized) {
                (Some(ancestor), Some(normalized)) => {
                    manifest_covers(ancestor, normalized)
                        || spelled_differently_covers(ancestor, normalized)
                }
                _ => false,
            })
        {
            minimal.push((directory, normalized));
        }
    }
    minimal
        .into_iter()
        .map(|(directory, _)| directory)
        .collect()
}

/// A directory as it orders among its peers.
///
/// `cl /sourceDependencies` reports the headers it read in lower case while
/// `/I` keeps the caller's spelling, so the same directory reaches the set
/// as `Include` and `include` and which one a run saw first must not decide
/// the order. Windows folds case; everywhere else spellings are distinct
/// directories and stay as they are.
fn folded_directory(directory: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(directory.to_string_lossy().to_lowercase())
    } else {
        directory.to_path_buf()
    }
}

/// Whether `ancestor` covers `descendant` although the two spell their shared
/// prefix differently.
///
/// Windows has several names for one directory: any letter case, the 8.3 short
/// name a build script passes to stay under `MAX_PATH`, and the verbatim form
/// `canonicalize` returns. The key resolves them all to one name, so a
/// directory kept here only because of its spelling would be published in a
/// key that a lookup, which starts from the resolved names, never computes.
///
/// Two spellings are one directory only when the filesystem resolves them to
/// the same place: a case-sensitive directory keeps `Include` and `include`
/// apart, and nothing is merged on other platforms.
fn spelled_differently_covers(ancestor: &Path, descendant: &Path) -> bool {
    if !cfg!(windows) || !may_spell_a_prefix_of(ancestor, descendant) {
        return false;
    }
    // The ancestor, spelled the way the descendant spells it.
    let respelled = descendant
        .components()
        .take(ancestor.components().count())
        .collect::<PathBuf>();
    let (Ok(ancestor_place), Ok(respelled_place)) = (
        std::fs::canonicalize(ancestor),
        std::fs::canonicalize(&respelled),
    ) else {
        return false;
    };
    ancestor_place == respelled_place && manifest_covers(&respelled, descendant)
}

/// Whether the leading components of `descendant` could be another Windows
/// spelling of `ancestor`.
///
/// This reads only the text, to spare unrelated pairs a filesystem lookup. A
/// short name says too little about the long one to compare them, so any
/// component with a `~` might match.
fn may_spell_a_prefix_of(ancestor: &Path, descendant: &Path) -> bool {
    use std::path::Component;

    let mut descendant = descendant.components();
    ancestor
        .components()
        .all(|ancestor| match (ancestor, descendant.next()) {
            (Component::Prefix(left), Some(Component::Prefix(right))) => {
                same_volume(left.kind(), right.kind())
            }
            (Component::Normal(left), Some(Component::Normal(right))) => {
                let left = left.to_string_lossy();
                let right = right.to_string_lossy();
                left.contains('~')
                    || right.contains('~')
                    || left.to_lowercase() == right.to_lowercase()
            }
            (left, right) => Some(left) == right,
        })
}

/// Whether two path prefixes name one drive or share, verbatim or not.
fn same_volume(left: std::path::Prefix<'_>, right: std::path::Prefix<'_>) -> bool {
    use std::path::Prefix::{Disk, UNC, VerbatimDisk, VerbatimUNC};

    match (left, right) {
        (Disk(left) | VerbatimDisk(left), Disk(right) | VerbatimDisk(right)) => {
            left.eq_ignore_ascii_case(&right)
        }
        (
            UNC(left_server, left_share) | VerbatimUNC(left_server, left_share),
            UNC(right_server, right_share) | VerbatimUNC(right_server, right_share),
        ) => {
            let folded = |name: &std::ffi::OsStr| name.to_string_lossy().to_lowercase();
            folded(left_server) == folded(right_server) && folded(left_share) == folded(right_share)
        }
        _ => left == right,
    }
}

/// Lexical parent removal is safe only when the removed directory exists and
/// is not a symlink: `link/..` can name a completely different physical tree.
/// An unprovable path keeps its own manifest instead of joining another root.
fn manifest_directory_identity(directory: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in directory.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let metadata = std::fs::symlink_metadata(&normalized).ok()?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return None;
                }
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    Some(normalized)
}

/// Whether walking `ancestor` recursively is guaranteed to visit `descendant`.
///
/// Component-aware normalization rejects a lexical prefix that escapes through
/// `..`. The walk follows symlinked directories, but does not enter a system
/// root through one (see [`include_names_with`]).
fn manifest_covers(ancestor: &Path, descendant: &Path) -> bool {
    let Ok(relative) = descendant.strip_prefix(ancestor) else {
        return false;
    };
    if relative.as_os_str().is_empty() {
        return true;
    }
    let mut current = ancestor.to_path_buf();
    let mut linked = false;
    for component in relative.components() {
        current.push(component);
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            return false;
        };
        linked |= metadata.file_type().is_symlink();
        if linked {
            let entered = std::fs::canonicalize(&current)
                .is_ok_and(|resolved| resolved.is_dir() && !crate::is_system_path(&resolved));
            if !entered {
                return false;
            }
        } else if !metadata.is_dir() {
            return false;
        }
    }
    true
}

fn is_manifest_input(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.starts_with(INCLUDE_MANIFEST_PREFIX))
}

/// Digest the includable names in each directory, reading no file contents.
///
/// Taken once before the compiler runs and again before publishing, this is
/// what detects a header that appeared in a search directory *while* the
/// compilation was in flight. The manifest recorded in the key is the one from
/// after the compile, and without this check that later state would be claimed
/// as the state the compiler saw.
pub fn manifest_snapshot(
    directories: &BTreeSet<PathBuf>,
) -> Result<BTreeMap<PathBuf, CacheDigest>, CcBypassReason> {
    let mut budget = 0_usize;
    minimal_manifest_directories(directories.iter().cloned().collect())
        .into_iter()
        .map(|directory| {
            include_manifest(&directory, &mut budget).map(|digest| (directory, digest))
        })
        .collect()
}

/// Extensions a file must carry to be a plausible `#include` target.
///
/// An extensionless name also qualifies: C++ standard headers are spelled that
/// way and projects ship their own.
///
/// `gch` and `pch` are here because a precompiled header answers an `#include`
/// without being named by one. GCC prefers `foo.h.gch` over `foo.h` on its own,
/// with nothing on the command line to say so, which is precisely the
/// substitution these manifests exist to notice -- and the one case the
/// adapter's explicit precompiled-header bypass cannot see.
const INCLUDABLE_EXTENSIONS: &[&str] = &[
    "c", "c++", "cc", "cpp", "cxx", "def", "gch", "h", "h++", "hh", "hpp", "hxx", "inc", "inl",
    "ipp", "pch", "s", "tcc",
];

/// Whether a file name could be what an `#include` directive names.
///
/// The manifest exists to notice a file appearing where it would shadow a
/// header that was read. A build writes its own objects, dependency files, and
/// archives into these directories -- often the very directory a generated
/// header lives in -- and none of those can shadow an include. Counting them
/// would make the key depend on how many sibling compilations had finished,
/// which is not a property of this compilation at all.
fn is_includable(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => INCLUDABLE_EXTENSIONS
            .binary_search(&extension.to_ascii_lowercase().as_str())
            .is_ok(),
        // No extension, or a leading-dot name like `.keep`.
        _ => !name.starts_with('.'),
    }
}

/// Digest the sorted includable file names beneath a directory.
///
/// Names only: the contents of anything actually read are digested as inputs,
/// so this exists purely to notice a file appearing where it could shadow one
/// of them. A directory that does not exist has an empty manifest, which is
/// what makes "the directory was created" a key change rather than an error.
///
/// Every call walks the directory afresh. Directory timestamps advance in
/// coarse ticks on some filesystems, so unchanged metadata cannot prove that no
/// header appeared or vanished; a cached answer would make the snapshots taken
/// before and after a compilation agree even when the compiler saw a different
/// header search result.
fn include_manifest(directory: &Path, budget: &mut usize) -> Result<CacheDigest, CcBypassReason> {
    include_manifest_with(directory, budget, &|path| std::fs::read_dir(path))
}

fn include_manifest_with(
    directory: &Path,
    budget: &mut usize,
    read_dir: &impl Fn(&Path) -> std::io::Result<std::fs::ReadDir>,
) -> Result<CacheDigest, CcBypassReason> {
    let names = include_names_with(directory, budget, read_dir, false)?;
    let digest = CacheDigest::blake3(names.join("\n").as_bytes());
    Ok(digest)
}

/// The file names that appear under more than one of these directories.
///
/// The order of the directories cannot change which file an include finds for
/// any other name, wherever it sits in the search. Every file counts, whatever
/// its extension, and names that differ only in letter case are the same name,
/// because the filesystem may treat them so. A generator that collects its
/// include directories in a hash set emits them in a different order on every
/// run; knowing these names is what lets those runs share one key, provided no
/// header looks one of them up (see [`SearchOrderScan`]).
///
/// `None` whenever the answer cannot be established: a directory under a
/// system root, one that cannot be listed, a symlinked directory beneath one
/// (its contents are not walked), or a tree larger than the manifest budget. A
/// `None` only keeps the order in the key.
pub fn shadowable_include_names(directories: &[PathBuf]) -> Option<BTreeSet<String>> {
    let mut budget = 0_usize;
    let mut seen = BTreeSet::new();
    let mut shadowable = BTreeSet::new();
    for directory in directories {
        if crate::is_system_path(directory) {
            return None;
        }
        let Ok(names) = include_names_with(
            directory,
            &mut budget,
            &|path| std::fs::read_dir(path),
            true,
        ) else {
            return None;
        };
        for name in names {
            if !seen.insert(name.clone()) {
                shadowable.insert(name);
            }
        }
    }
    Some(shadowable)
}

/// What a set of headers says about the include search order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchOrderScan {
    /// A header reads the order itself (`#include_next`, a computed include,
    /// a `..` operand), or could not be read.
    pub dependent: bool,
    /// The operands looked up through the search path, normalized to the
    /// spelling of [`shadowable_include_names`]. A quoted operand that resolves
    /// beside its includer never reaches the search path and is left out.
    pub operands: BTreeSet<String>,
}

/// Scan these headers for what they say about the search order.
///
/// `#include_next` continues the search after the directory that found the
/// current header, so the order is part of its meaning. An operand with a `..`
/// component names a file relative to whichever search directory is tried,
/// which the directory listings cannot see; a quoted one that resolves beside
/// its includer never reaches the search path, and is left out. Every other
/// operand is returned, so a caller that knows which names exist in two
/// directories can tell whether any include could find the wrong one.
pub fn scan_search_order<'a>(files: impl IntoIterator<Item = &'a Path>) -> SearchOrderScan {
    let mut operands = BTreeSet::new();
    let dependent = SearchOrderScan {
        dependent: true,
        operands: BTreeSet::new(),
    };
    for file in files {
        // An unreadable file cannot be shown safe.
        let Ok(contents) = std::fs::read(file) else {
            return dependent;
        };
        let parent = file.parent();
        // A header under a system root is found after every `-I` directory,
        // so `#include_next` in it continues past them and never through
        // them.
        let system = crate::is_system_path(file);
        // The compiler joins backslash-continued lines before it reads a
        // directive, so a directive split across lines is scanned whole.
        let joined = join_continued_lines(&contents);
        // A newline inside a block comment is one space to the preprocessor,
        // but reading it as a line break too costs nothing: either reading
        // finding an order-sensitive directive keeps the order.
        //
        // Comment markers inside an angle-bracket operand are part of the
        // name (`<sub//../x.h>`), which this reading cannot tell from a
        // comment, so the readings also include one that removes none.
        for (keep_newlines, strip) in [(true, true), (false, true), (true, false), (false, false)] {
            let text = if strip {
                strip_comments(&joined, keep_newlines)
            } else {
                joined.clone()
            };
            for line in text.split(|byte| *byte == b'\n') {
                match classify_include_line(line, parent, system, strip) {
                    IncludeLine::Unrelated => {}
                    IncludeLine::Dependent => return dependent,
                    IncludeLine::Operand(operand) => {
                        operands.insert(operand);
                    }
                }
            }
        }
        if operands.len() > MAX_SEARCH_OPERANDS {
            return dependent;
        }
    }
    SearchOrderScan {
        dependent: false,
        operands,
    }
}

/// Most distinct include operands a scan keeps; a header set that names more
/// keeps the order in the key rather than grow the prediction.
const MAX_SEARCH_OPERANDS: usize = 16 * 1024;

/// Replace each comment with a space, as translation phase 3 does, so a
/// directive broken up by one (`#/**/include`) is still seen. String and
/// character literals are skipped over, so a `/*` or `//` inside one starts
/// nothing; a literal ends at its line, so an apostrophe in prose cannot run
/// on. A block comment that never closes runs to the end of the file.
fn strip_comments(contents: &[u8], keep_newlines: bool) -> Vec<u8> {
    let mut stripped = Vec::with_capacity(contents.len());
    let mut index = 0;
    while index < contents.len() {
        let rest = &contents[index..];
        if rest.starts_with(b"/*") {
            index += 2;
            while index < contents.len() && !contents[index..].starts_with(b"*/") {
                if keep_newlines && contents[index] == b'\n' {
                    stripped.push(b'\n');
                }
                index += 1;
            }
            index = (index + 2).min(contents.len());
            stripped.push(b' ');
        } else if rest.starts_with(b"//") {
            while index < contents.len() && contents[index] != b'\n' {
                index += 1;
            }
            stripped.push(b' ');
        } else if matches!(contents[index], b'"' | b'\'') {
            let quote = contents[index];
            stripped.push(quote);
            index += 1;
            while index < contents.len() && contents[index] != b'\n' {
                let byte = contents[index];
                stripped.push(byte);
                index += 1;
                if byte == b'\\' && index < contents.len() && contents[index] != b'\n' {
                    stripped.push(contents[index]);
                    index += 1;
                } else if byte == quote {
                    break;
                }
            }
        } else {
            stripped.push(contents[index]);
            index += 1;
        }
    }
    stripped
}

fn join_continued_lines(contents: &[u8]) -> Vec<u8> {
    let mut joined = Vec::with_capacity(contents.len());
    let mut index = 0;
    while index < contents.len() {
        if contents[index] == b'\\' {
            let rest = &contents[index + 1..];
            let skip = if rest.starts_with(b"\r\n") {
                2
            } else {
                usize::from(rest.starts_with(b"\n"))
            };
            if skip > 0 {
                index += 1 + skip;
                continue;
            }
        }
        joined.push(contents[index]);
        index += 1;
    }
    joined
}

enum IncludeLine {
    Unrelated,
    Dependent,
    Operand(String),
}

fn classify_include_line(
    line: &[u8],
    parent: Option<&Path>,
    system: bool,
    comments_stripped: bool,
) -> IncludeLine {
    let line = line.trim_ascii_start();
    // `__has_include_next` asks about the directories after the current one.
    if line
        .windows(b"__has_include_next".len())
        .any(|window| window == b"__has_include_next")
    {
        return if system {
            IncludeLine::Unrelated
        } else {
            IncludeLine::Dependent
        };
    }
    // `%:` and `??=` are other spellings of `#`.
    let Some(directive) = [&b"#"[..], b"%:", b"??="]
        .iter()
        .find_map(|hash| line.strip_prefix(*hash))
    else {
        return IncludeLine::Unrelated;
    };
    let directive = directive.trim_ascii_start();
    // `#import` is `#include` that reads each file once.
    let Some(rest) = directive
        .strip_prefix(b"include")
        .or_else(|| directive.strip_prefix(b"import"))
    else {
        return IncludeLine::Unrelated;
    };
    if rest.starts_with(b"_next") {
        return if system {
            IncludeLine::Unrelated
        } else {
            IncludeLine::Dependent
        };
    }
    // A computed include (`#include MACRO`) can expand to any operand,
    // including a parent-directory one, so it keeps the order. The operand
    // must open the rest of the line: a delimiter further on belongs to a
    // comment or a macro argument.
    let Some(open) = rest
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .filter(|open| matches!(rest[*open], b'"' | b'<'))
    else {
        // Prose in a comment (`#include's protect themselves`) reads this way
        // when comments are left in place; the readings that strip them
        // decide whether it is a real directive.
        return if comments_stripped {
            IncludeLine::Dependent
        } else {
            IncludeLine::Unrelated
        };
    };
    let quoted = rest[open] == b'"';
    let close = if quoted { b'"' } else { b'>' };
    let operand = &rest[open + 1..];
    let operand = &operand[..operand
        .iter()
        .position(|byte| *byte == close)
        .unwrap_or(operand.len())];
    let Ok(operand) = std::str::from_utf8(operand) else {
        return IncludeLine::Dependent;
    };
    // A quoted operand is tried beside its includer first, whatever the order.
    let beside_includer = quoted && parent.is_some_and(|parent| parent.join(operand).is_file());
    if operand
        .split(['/', '\\'])
        .any(|component| component == "..")
    {
        return if beside_includer {
            IncludeLine::Unrelated
        } else {
            IncludeLine::Dependent
        };
    }
    if beside_includer {
        return IncludeLine::Unrelated;
    }
    IncludeLine::Operand(normalize_include_operand(operand))
}

/// An include operand spelled as [`shadowable_include_names`] spells a name:
/// lowercase, `/` separated, without `.` or empty components.
pub fn normalize_include_operand(operand: &str) -> String {
    // A backslash separates components only on Windows. Elsewhere it is part
    // of a file name, which the directory listing keeps verbatim.
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    operand
        .to_lowercase()
        .split(separators)
        .filter(|component| !component.is_empty() && *component != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// The longest name [`include_names_with`] gives a directory behind links.
const MAX_LINK_NAME_BYTES: usize = 4096;

/// The sorted names beneath a directory, relative to it.
///
/// A manifest lists only plausible include targets, and those beneath a
/// symlinked directory too. The search-order check lists every file, folds
/// letter case, and refuses a symlinked directory.
///
/// Each directory is listed once, however many symlinks lead to it, so links
/// that form a cycle end. A link to a directory listed elsewhere is recorded as
/// `link//elsewhere`, which no file name can be mistaken for. Which of two
/// spellings gets the listing does not depend on the order the filesystem
/// returns entries in: what is beneath `directory` without a link comes first,
/// then the links in the order of their names.
///
/// What a link leads to is read through its resolved path. The compiler can
/// reach it by a shorter spelling than this walk does, so the number of links
/// on the way here must not decide whether it can be opened. That is also the
/// path checked against the system roots. Everything found there counts against
/// the budget, listed or not, because a link can lead to a tree of any size.
fn include_names_with(
    directory: &Path,
    budget: &mut usize,
    read_dir: &impl Fn(&Path) -> std::io::Result<std::fs::ReadDir>,
    strict: bool,
) -> Result<Vec<String>, CcBypassReason> {
    let input_error = |path: &Path, error: std::io::Error| CcBypassReason::InputRead {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    let mut names = Vec::new();
    // The directories links led to, by resolved path. Those beneath `directory`
    // itself need no record: a resolved path has no link in it, so one beneath
    // the resolved `directory` was listed before any link was followed.
    let mut listed = BTreeMap::<PathBuf, String>::new();
    // Resolved for the first link. Most trees have none and are spared that.
    let mut root = None::<PathBuf>;
    let elsewhere = |root: &Option<PathBuf>, listed: &BTreeMap<PathBuf, String>, path: &Path| {
        let beneath = root.as_ref().and_then(|root| path.strip_prefix(root).ok());
        beneath
            .map(|beneath| {
                let beneath = beneath.to_string_lossy();
                if cfg!(windows) {
                    beneath.replace('\\', "/")
                } else {
                    beneath.into_owned()
                }
            })
            .or_else(|| listed.get(path).cloned())
    };
    let mut links = BTreeMap::new();
    // The third part is whether a link led there, and so the path is resolved.
    let mut pending = vec![(directory.to_path_buf(), String::new(), false)];
    loop {
        while let Some((current, prefix, linked)) = pending.pop() {
            let entries = match read_dir(&current) {
                Ok(entries) => entries,
                // What a link led to was there a moment ago, so what it holds
                // is unknown rather than nothing.
                Err(error) if !linked && error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(input_error(&current, error)),
            };
            for entry in entries {
                let entry = entry.map_err(|error| input_error(&current, error))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    return Err(CcBypassReason::NonUtf8Path(entry.path()));
                };
                let relative = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                let file_type = entry
                    .file_type()
                    .map_err(|error| input_error(&entry.path(), error))?;
                if linked {
                    charge(budget)?;
                }
                if file_type.is_dir() {
                    let path = entry.path();
                    if linked {
                        if crate::is_system_path(&path) {
                            continue;
                        }
                        if let Some(elsewhere) = elsewhere(&root, &listed, &path) {
                            names.push(format!("{relative}//{elsewhere}"));
                            continue;
                        }
                        check_link_name(&relative)?;
                        listed.insert(path.clone(), relative.clone());
                    }
                    pending.push((path, relative, linked));
                    continue;
                }
                if file_type.is_symlink() && leads_to_directory(&entry.path())? {
                    if strict {
                        return Err(CcBypassReason::InputRead {
                            path: entry.path(),
                            message: "symlinked directory".into(),
                        });
                    }
                    // Now, so that links alone cannot make a walk long either.
                    if !linked {
                        charge(budget)?;
                    }
                    links.insert(relative, entry.path());
                    continue;
                }
                if !strict && !is_includable(name) {
                    continue;
                }
                let relative = if strict {
                    relative.to_lowercase()
                } else {
                    relative
                };
                if !linked {
                    charge(budget)?;
                }
                names.push(relative);
            }
        }
        let Some((link, path)) = links.pop_first() else {
            break;
        };
        if root.is_none() {
            let resolved =
                std::fs::canonicalize(directory).map_err(|error| input_error(directory, error))?;
            root = Some(resolved);
        }
        let resolved = std::fs::canonicalize(&path).map_err(|error| input_error(&path, error))?;
        // System roots are not enumerated, whichever way they are reached.
        if crate::is_system_path(&resolved) {
            names.push(link);
        } else if let Some(elsewhere) = elsewhere(&root, &listed, &resolved) {
            names.push(format!("{link}//{elsewhere}"));
        } else {
            check_link_name(&link)?;
            listed.insert(resolved.clone(), link.clone());
            pending.push((resolved, link, true));
        }
    }
    names.sort();
    Ok(names)
}

/// Refuse a directory reached through links by a name longer than any path a
/// system opens. Links that lead on to further links make each name longer than
/// the last, so the limit on entries alone would not bound the memory they take.
fn check_link_name(name: &str) -> Result<(), CcBypassReason> {
    if name.len() > MAX_LINK_NAME_BYTES {
        return Err(CcBypassReason::TooManyInputs);
    }
    Ok(())
}

/// Whether a symlink leads to a directory. One that leads nowhere does not, but
/// one that cannot be followed may hold headers this walk would leave out.
fn leads_to_directory(link: &Path) -> Result<bool, CcBypassReason> {
    match std::fs::metadata(link) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(CcBypassReason::InputRead {
            path: link.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

/// Count one more entry against the manifest budget.
fn charge(budget: &mut usize) -> Result<(), CcBypassReason> {
    *budget += 1;
    if *budget > MAX_MANIFEST_ENTRIES {
        return Err(CcBypassReason::TooManyInputs);
    }
    Ok(())
}

/// Search a file for a directive that reads another file, and digest the bytes
/// searched. `None` means one was found.
///
/// The file is read in pieces, because a source that carries data as an array
/// can be large and this memory is not part of what a compile was admitted for.
pub(crate) fn digest_without_directive(
    path: &Path,
    search: DirectiveSearch,
) -> std::io::Result<Option<CacheDigest>> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut size = 0_u64;
    let mut window = Vec::with_capacity(SCAN_CHUNK_BYTES + SCAN_LOOKAHEAD_BYTES);
    loop {
        let kept = window.len();
        let read = file
            .by_ref()
            .take(SCAN_CHUNK_BYTES as u64)
            .read_to_end(&mut window)?;
        hasher.update(&window[kept..]);
        size += read as u64;
        let starts = if read == 0 {
            window.len()
        } else {
            window.len().saturating_sub(SCAN_LOOKAHEAD_BYTES)
        };
        if search(&window, starts) {
            return Ok(None);
        }
        if read == 0 {
            return Ok(Some(CacheDigest {
                algorithm: "blake3".into(),
                hash: hasher.finalize().to_hex().to_string(),
                size,
            }));
        }
        window.drain(..starts);
    }
}

/// Whether preprocessed assembly can make the assembler read another file.
///
/// Searching for the directive text, including in comments and inactive
/// conditional branches, deliberately accepts false positives. Missing a real
/// directive would publish an object whose complete inputs are absent from the
/// key; bypassing an otherwise cacheable object is the safe outcome instead.
pub(crate) fn mentions_assembler_input(text: &[u8], starts: usize) -> bool {
    // Every directive begins with a dot and an ASCII letter. Search for that
    // letter in either case, then check the dot and complete token. Searching
    // for the letter also skips runs of dots in assembly labels.
    ASSEMBLER_INPUT_DIRECTIVES.iter().any(|directive| {
        memchr::memchr2_iter(directive[1], directive[1].to_ascii_uppercase(), text).any(|offset| {
            offset.checked_sub(1).is_some_and(|start| {
                start < starts
                    && text[start..]
                        .get(..directive.len())
                        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(directive))
            })
        })
    })
}

/// Whether C or C++ text names a directive that reads a file.
///
/// The text is not parsed, so a directive in a comment or an inactive branch
/// counts, as it does for assembly sources. `.include` is also how C and C++
/// spell a member of that name, so a mention is passed over when what follows
/// rules out the directive: a longer name, or a character that cannot begin
/// its operand. The operand is a string, which may come from a macro.
pub(crate) fn names_assembler_input(text: &[u8], starts: usize) -> bool {
    memchr::memchr_iter(b'.', &text[..starts]).any(|start| {
        let text = &text[start..];
        ASSEMBLER_INPUT_DIRECTIVES.iter().any(|directive| {
            text.get(..directive.len())
                .is_some_and(|name| name.eq_ignore_ascii_case(directive))
                && can_take_operand(&text[directive.len()..])
        })
    })
}

fn can_take_operand(rest: &[u8]) -> bool {
    if rest
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
    {
        return false;
    }
    // Stop at a line break: it ends a macro's definition, so a parenthesis on
    // the next line says nothing about the name before it.
    let next = rest.iter().find(|byte| !matches!(byte, b' ' | b'\t'));
    // A call, an assignment, or a further member access; a backquote only
    // occurs in prose.
    !matches!(next, Some(b'(' | b'=' | b'.' | b'-' | b'[' | b';' | b'`'))
}

#[cfg(test)]
#[path = "depfile_tests.rs"]
mod tests;

#[cfg(test)]
mod plain_depfile_tests {
    use super::*;

    #[test]
    fn plain_paths_preserve_whitespace_unicode_and_make_escapes() {
        for input in [
            "",
            " \t ",
            "src/main.c include/header.h",
            "\t路径/é.c  a#b.h\t",
            "a\u{a0}b.h",
            r"a\ b.h a\#b.h a$$b.h",
            r"bad\q.h",
            "bad$",
            "bad\\",
        ] {
            let expected = split_escaped_prerequisites(input);
            let actual = split_prerequisites(input);
            match (actual, expected) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{input}"),
                (Err(actual), Err(expected)) => {
                    assert_eq!(format!("{actual:?}"), format!("{expected:?}"))
                }
                results => panic!("mismatched results for {input}: {results:?}"),
            }
        }
    }

    #[test]
    #[ignore = "manual performance measurement; run in release mode"]
    fn benchmark_plain_depfile() {
        for count in [256, 4096] {
            for escaped in [false, true] {
                let prerequisites = (0..count)
                    .map(|index| {
                        format!(
                            " /workspace/{}/include/library-{index}/header-{index}.h",
                            if escaped {
                                r"some\ directory"
                            } else {
                                "some-directory"
                            }
                        )
                    })
                    .collect::<String>();
                let mut before = Vec::new();
                let mut after = Vec::new();
                for round in 0..15 {
                    for optimized in if round % 2 == 0 {
                        [false, true]
                    } else {
                        [true, false]
                    } {
                        let start = std::time::Instant::now();
                        for _ in 0..50 {
                            let result = if optimized {
                                split_prerequisites(std::hint::black_box(&prerequisites))
                            } else {
                                split_escaped_prerequisites(std::hint::black_box(&prerequisites))
                            };
                            std::hint::black_box(result.unwrap());
                        }
                        let sample = start.elapsed().as_secs_f64() * 1e6 / 50.0;
                        if optimized {
                            after.push(sample);
                        } else {
                            before.push(sample);
                        }
                    }
                }
                before.sort_by(f64::total_cmp);
                after.sort_by(f64::total_cmp);
                eprintln!(
                    "{count} paths, escaped={escaped}: before {:.3} us, after {:.3} us",
                    before[7], after[7]
                );
            }
        }
    }
}
