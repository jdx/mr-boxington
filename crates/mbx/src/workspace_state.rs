//! Portable Cargo scheduler state carried beside an exported action closure.

use crate::config::Config;
use jdx_err::{Context as _, Result, bail};
use mbx_cache_core::{CacheDigest, LocalCas};
use mbx_cache_store::{ExportAdditions, WorkspaceTarget};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, FileTimes};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

/// Bundles under the first version's name do not say whether they hold code for
/// one processor or crates checked against a live database, and those under the
/// second's hold crates whose macros read files Cargo does not check, so they
/// restore no scheduler state.
pub(crate) const ATTACHMENT: &str = "cargo-workspace-state-v3";
const VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    version: u8,
    workspaces: Vec<WorkspaceState>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceState {
    workspace_root: PathBuf,
    signature: CacheDigest,
    /// The processor this target was built on, when Cargo recorded flags that
    /// compile for it. Cargo takes the restored outputs for fresh and never
    /// asks for a key that would tell the machines apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_cpu: Option<String>,
    inline_archive: CacheDigest,
    inline_files: Vec<FileMetadata>,
    references: Vec<FileReference>,
    symlinks: Vec<Symlink>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileReference {
    path: PathBuf,
    source: FileSource,
    mode: u32,
    modified_secs: u64,
    modified_nanos: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileMetadata {
    path: PathBuf,
    mode: u32,
    modified_secs: u64,
    modified_nanos: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FileSource {
    Cas(CacheDigest),
    Mbx,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Symlink {
    path: PathBuf,
    target: PathBuf,
    directory: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RestoreOutcome {
    pub(crate) files: u64,
    pub(crate) referenced_bytes: u64,
}

/// Capture every recorded Cargo target as a manifest plus an inline metadata tar.
pub(crate) fn capture(store: &Path, targets: &[WorkspaceTarget]) -> Result<ExportAdditions> {
    let executable = std::env::current_exe()?;
    let executable_digest = CacheDigest::blake3_file(&executable)?;
    let cas = LocalCas::new(store);
    let mut objects = BTreeSet::new();
    let mut workspaces = Vec::new();
    for target in targets {
        if !target.target_dir.is_dir() || !target.workspace_root.is_dir() {
            continue;
        }
        let recorded = scan_fingerprints(&target.target_dir)?;
        let host_cpu = if recorded.native {
            match crate::host_cpu::of_workspace(&target.workspace_root) {
                Ok(host_cpu) => Some(host_cpu),
                Err(error) => {
                    log::warn!(
                        "leaving {} out of the bundle: it was compiled for this machine's processor, which is unknown: {error:#}",
                        target.target_dir.display()
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let mut captured = BTreeSet::new();
        let workspace = capture_workspace(
            &cas,
            target,
            host_cpu,
            &recorded.left_out,
            &executable_digest,
            &mut captured,
        )?;
        // The first scan does not speak for what a build wrote after it.
        if scan_fingerprints(&target.target_dir)? != recorded {
            log::warn!(
                "leaving {} out of the bundle: a build changed it during the export",
                target.target_dir.display()
            );
            continue;
        }
        objects.append(&mut captured);
        workspaces.push(workspace);
    }
    if workspaces.is_empty() {
        return Ok(ExportAdditions::default());
    }
    let bytes = serde_json::to_vec(&Bundle {
        version: VERSION,
        workspaces,
    })?;
    let digest = CacheDigest::blake3(&bytes);
    cas.store_bytes(&digest, &bytes)?;
    objects.insert(digest.clone());
    Ok(ExportAdditions {
        attachments: BTreeMap::from([(ATTACHMENT.to_owned(), digest)]),
        objects,
    })
}

fn capture_workspace(
    cas: &LocalCas,
    target: &WorkspaceTarget,
    host_cpu: Option<String>,
    left_out: &BTreeSet<PathBuf>,
    executable_digest: &CacheDigest,
    objects: &mut BTreeSet<CacheDigest>,
) -> Result<WorkspaceState> {
    let temporary = mbx_cache_core::shared_tempfile_builder().tempfile_in(cas.root())?;
    let mut archive = tar::Builder::new(temporary.reopen()?);
    let mut references = Vec::new();
    let mut inline_files = Vec::new();
    let mut symlinks = Vec::new();
    for path in tree_entries(&target.target_dir)? {
        if path.ancestors().any(|parent| left_out.contains(parent)) {
            continue;
        }
        let relative = path.strip_prefix(&target.target_dir)?.to_path_buf();
        validate_relative_path(&relative)?;
        let metadata = std::fs::symlink_metadata(&path)?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            archive.append_dir(&relative, &path)?;
        } else if kind.is_symlink() {
            let link = std::fs::read_link(&path)?;
            validate_link(&relative, &link)?;
            symlinks.push(Symlink {
                path: relative,
                target: link,
                directory: path.metadata().is_ok_and(|metadata| metadata.is_dir()),
            });
        } else if kind.is_file() {
            let digest = CacheDigest::blake3_file(&path)?;
            let source = if digest == *executable_digest {
                Some(FileSource::Mbx)
            } else if cas.path_for(&digest)?.is_file() {
                objects.insert(digest.clone());
                Some(FileSource::Cas(digest))
            } else {
                None
            };
            if let Some(source) = source {
                let (modified_secs, modified_nanos) = modified_parts(&metadata);
                references.push(FileReference {
                    path: relative,
                    source,
                    mode: file_mode(&metadata),
                    modified_secs,
                    modified_nanos,
                });
            } else {
                archive.append_path_with_name(&path, &relative)?;
                let (modified_secs, modified_nanos) = modified_parts(&metadata);
                inline_files.push(FileMetadata {
                    path: relative,
                    mode: file_mode(&metadata),
                    modified_secs,
                    modified_nanos,
                });
            }
        }
    }
    archive.finish()?;
    drop(archive);
    let inline_archive = CacheDigest::blake3_file(temporary.path())?;
    cas.store_file(&inline_archive, temporary.path())?;
    objects.insert(inline_archive.clone());
    Ok(WorkspaceState {
        workspace_root: target.workspace_root.clone(),
        signature: workspace_signature(&target.workspace_root)?,
        host_cpu,
        inline_archive,
        inline_files,
        references,
        symlinks,
    })
}

/// Restore the state matching the current Cargo workspace into an empty target.
pub(crate) fn restore(
    config: &Config,
    store: &Path,
    attachment: &CacheDigest,
    workspace_root: &Path,
    target_dir: &Path,
    target_requested: bool,
    lease: &crate::target::ViewLease,
) -> Result<Option<RestoreOutcome>> {
    restore_with(
        config,
        store,
        attachment,
        workspace_root,
        target_dir,
        target_requested,
        lease,
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn restore_with(
    config: &Config,
    store: &Path,
    attachment: &CacheDigest,
    workspace_root: &Path,
    target_dir: &Path,
    target_requested: bool,
    lease: &crate::target::ViewLease,
    after_place: impl FnOnce(),
) -> Result<Option<RestoreOutcome>> {
    let cas = LocalCas::new(store);
    let bundle_path = cas
        .find(attachment)?
        .ok_or_else(|| jdx_err::err!("workspace-state attachment is missing"))?;
    let bundle: Bundle = serde_json::from_slice(&std::fs::read(bundle_path)?)?;
    if bundle.version != VERSION || bundle.workspaces.is_empty() {
        bail!("unsupported or invalid Cargo workspace-state attachment");
    }
    let signature = workspace_signature(workspace_root)?;
    let Some(state) = bundle
        .workspaces
        .iter()
        .find(|state| state.workspace_root == workspace_root)
        .or_else(|| {
            let mut matches = bundle
                .workspaces
                .iter()
                .filter(|state| state.signature == signature);
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
    else {
        return Ok(None);
    };
    validate_state(state)?;
    if let Some(host_cpu) = &state.host_cpu
        && !crate::host_cpu::of_workspace(workspace_root).is_ok_and(|here| here == *host_cpu)
    {
        log::debug!("leaving out workspace state that was compiled for another processor");
        return Ok(None);
    }
    let destination =
        crate::target::place(config, workspace_root, target_dir, target_requested, lease)
            .unwrap_or_else(|| target_dir.to_path_buf());
    after_place();
    if destination.exists() && std::fs::read_dir(&destination)?.next().is_some() {
        log::debug!(
            "leaving the non-empty target directory {} alone",
            destination.display()
        );
        return Ok(None);
    }
    let parent = destination
        .parent()
        .ok_or_else(|| jdx_err::err!("target directory has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".mbx-workspace-state-")
        .tempdir_in(parent)?;
    let staged_target = staging.path().join("target");
    std::fs::create_dir(&staged_target)?;
    unpack_inline(&cas, &state.inline_archive, &staged_target)?;
    for metadata in &state.inline_files {
        set_file_metadata(
            &staged_target.join(&metadata.path),
            metadata.mode,
            metadata.modified_secs,
            metadata.modified_nanos,
        )?;
    }
    let executable = std::env::current_exe()?;
    let bytes = materialize_references(&cas, &executable, &staged_target, &state.references)?;
    restore_symlinks(&staged_target, &state.symlinks)?;
    if destination.exists() {
        std::fs::remove_dir(&destination).wrap_err_with(|| {
            format!(
                "could not replace empty target directory {}",
                destination.display()
            )
        })?;
    }
    std::fs::rename(&staged_target, &destination)?;
    crate::target::touch_managed(config, workspace_root, target_dir);
    record_restored_use(&cas, attachment, state);
    Ok(Some(RestoreOutcome {
        files: state.references.len() as u64,
        referenced_bytes: bytes,
    }))
}

/// Mark the store objects this restore materialized as used, as a cache hit
/// does for the objects it restores, so eviction does not take them for
/// abandoned the day after an import.
fn record_restored_use(cas: &LocalCas, attachment: &CacheDigest, state: &WorkspaceState) {
    let now = std::time::SystemTime::now();
    let references = state
        .references
        .iter()
        .filter_map(|reference| match &reference.source {
            FileSource::Cas(digest) => Some(digest),
            FileSource::Mbx => None,
        });
    for digest in [attachment, &state.inline_archive]
        .into_iter()
        .chain(references)
    {
        cas.record_use(digest, now);
    }
}

fn unpack_inline(cas: &LocalCas, digest: &CacheDigest, destination: &Path) -> Result<()> {
    let path = cas
        .find(digest)?
        .ok_or_else(|| jdx_err::err!("workspace-state inline archive is missing"))?;
    let mut archive = tar::Archive::new(File::open(path)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        validate_relative_path(&path)?;
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() && !kind.is_gnu_sparse() {
            bail!("workspace-state archive contains a non-file entry");
        }
        if !entry.unpack_in(destination)? {
            bail!("workspace-state archive contains an unsafe path");
        }
    }
    Ok(())
}

fn materialize_references(
    cas: &LocalCas,
    executable: &Path,
    destination: &Path,
    references: &[FileReference],
) -> Result<u64> {
    let sources = references
        .iter()
        .map(|reference| {
            let source = match &reference.source {
                FileSource::Cas(digest) => cas.path_for(digest)?,
                FileSource::Mbx => executable.to_path_buf(),
            };
            let size = std::fs::metadata(&source)?.len();
            Ok((reference, source, size))
        })
        .collect::<Result<Vec<_>>>()?;
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(sources.len().max(1));
    let next = AtomicUsize::new(0);
    let error = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((reference, source, _)) = sources.get(index) else {
                        break;
                    };
                    if error.lock().unwrap().is_some() {
                        break;
                    }
                    let result = restore_reference(destination, reference, source);
                    if let Err(found) = result {
                        *error.lock().unwrap() = Some(found);
                        break;
                    }
                }
            });
        }
    });
    if let Some(error) = error.into_inner().unwrap() {
        return Err(error);
    }
    Ok(sources.iter().map(|(_, _, size)| size).sum())
}

fn restore_reference(root: &Path, reference: &FileReference, source: &Path) -> Result<()> {
    let destination = root.join(&reference.path);
    mbx_cache_core::clone_or_copy(source, &destination)?;
    set_file_metadata(
        &destination,
        reference.mode,
        reference.modified_secs,
        reference.modified_nanos,
    )
}

/// Create the bundle's links, refusing any that leads out of `root`.
///
/// [`validate_link`] reads one link's text. Links can also combine: through
/// `u -> .`, the target `u/u/../..` leaves the directory although its own text
/// does not. The restored tree is asked instead of the list of links, because
/// it knows which names the file system treats as the same.
fn restore_symlinks(root: &Path, links: &[Symlink]) -> Result<()> {
    for link in links {
        let mut parent = root.to_path_buf();
        for component in link.path.parent().into_iter().flat_map(Path::components) {
            parent.push(component);
            if std::fs::symlink_metadata(&parent)?.is_symlink() {
                bail!(
                    "workspace state places {} below a link",
                    link.path.display()
                );
            }
        }
        create_symlink(&link.target, &root.join(&link.path), link.directory)?;
    }
    for link in links {
        if !resolves_inside(root, link)? {
            bail!(
                "workspace state contains unsafe link {}",
                link.path.display()
            );
        }
    }
    Ok(())
}

/// Whether following `link` stays below `root` at every step, whatever the
/// parts that do not exist yet turn out to be. A loop, or a chain too long for
/// any system to follow, leads nowhere and so not outside either.
fn resolves_inside(root: &Path, link: &Symlink) -> Result<bool> {
    /// The most links any supported system follows in one path, which is
    /// Windows. Linux stops at 40 and macOS at 32.
    const MAX_LINKS: usize = 63;

    let parts = |path: &Path| {
        path.components()
            .rev()
            .map(|component| component.as_os_str().to_owned())
            .collect::<Vec<_>>()
    };
    // `reached` never holds a link, so removing its last part is what `..` does.
    let mut reached = link.path.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut pending = parts(&link.target);
    // `link` itself is the first.
    let mut followed = 1;
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            None | Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                if !reached.pop() {
                    return Ok(false);
                }
            }
            Some(Component::Normal(name)) => {
                let next = reached.join(name);
                let path = root.join(&next);
                match std::fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_symlink() => {
                        followed += 1;
                        if followed > MAX_LINKS {
                            return Ok(true);
                        }
                        pending.extend(parts(&std::fs::read_link(&path)?));
                    }
                    _ => reached = next,
                }
            }
            Some(Component::Prefix(_) | Component::RootDir) => return Ok(false),
        }
    }
    Ok(true)
}

fn validate_state(state: &WorkspaceState) -> Result<()> {
    state.signature.validate()?;
    state.inline_archive.validate()?;
    for metadata in &state.inline_files {
        validate_relative_path(&metadata.path)?;
    }
    for reference in &state.references {
        validate_relative_path(&reference.path)?;
        if let FileSource::Cas(digest) = &reference.source {
            digest.validate()?;
        }
    }
    for link in &state.symlinks {
        validate_relative_path(&link.path)?;
        validate_link(&link.path, &link.target)?;
    }
    Ok(())
}

fn tree_entries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let mut entries = std::fs::read_dir(&directory)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

/// What Cargo's fingerprints say about a target directory that Cargo itself
/// does not check again once the directory is restored.
#[derive(Default, PartialEq, Eq)]
struct Recorded {
    /// Flags that compile for the building machine's own processor are among
    /// its rustflags, or in a variable a build script reads.
    native: bool,
    /// The fingerprint directories of crates that depend on `sqlx`. Their
    /// macros may have asked a database that has changed since, so they are
    /// left out: Cargo then compiles those crates again, through the cache.
    /// So are those whose fingerprint cannot be parsed, and those whose macros
    /// can read files of the package that Cargo does not know about.
    left_out: BTreeSet<PathBuf>,
    /// Every fingerprint read, to tell whether a build has changed one since.
    contents: BTreeMap<PathBuf, CacheDigest>,
}

fn scan_fingerprints(target_dir: &Path) -> Result<Recorded> {
    let mut recorded = Recorded::default();
    let entries = tree_entries(target_dir)?;
    let reading = entries
        .iter()
        .filter_map(|path| crate::macro_files::marked_unit(path))
        .collect::<BTreeSet<_>>();
    for path in &entries {
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
            && let Some(unit) = fingerprint_directory(path)
            && path.is_file()
        {
            let text = std::fs::read_to_string(path)
                .wrap_err_with(|| format!("could not read {}", path.display()))?;
            recorded
                .contents
                .insert(path.clone(), CacheDigest::blake3(text.as_bytes()));
            // Escapes in a recorded value would hide where its words end.
            let mut strings = Vec::new();
            let readable = serde_json::from_str(&text)
                .map(|json| collect_strings(json, &mut strings))
                .is_ok();
            recorded.native |= !readable
                || strings
                    .iter()
                    .any(|value| crate::host_cpu::selects_native(value));
            // A dependency is recorded by the name the crate knows it under.
            if !readable
                || strings.iter().any(|name| name == "sqlx")
                || fingerprint_unit(unit).is_some_and(|hash| reading.contains(hash))
            {
                recorded.left_out.insert(unit.to_path_buf());
            }
        }
    }
    Ok(recorded)
}

/// The directory of the fingerprint `path` belongs to, unless a build script
/// wrote the file.
fn fingerprint_directory(path: &Path) -> Option<&Path> {
    let unit = path.parent()?;
    let mut above = unit.ancestors().map(|directory| directory.file_name());
    let mut next = || above.next().flatten()?.to_str();
    let known = match (next(), next(), next(), next()) {
        (_, Some(".fingerprint"), ..) => true,
        // Cargo's layout with a directory per unit: `build/<package>/<hash>`.
        (Some("fingerprint"), Some(hash), Some(_), Some("build")) => hash != "out",
        _ => false,
    };
    known.then_some(unit)
}

/// The hash Cargo names the unit of a fingerprint directory with.
fn fingerprint_unit(directory: &Path) -> Option<&str> {
    let name = directory.file_name()?.to_str()?;
    if name == "fingerprint" {
        return directory.parent()?.file_name()?.to_str();
    }
    name.rsplit_once('-').map(|(_, hash)| hash)
}

fn collect_strings(json: serde_json::Value, strings: &mut Vec<String>) {
    match json {
        serde_json::Value::String(value) => strings.push(value),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_strings(value, strings);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.into_values() {
                collect_strings(value, strings);
            }
        }
        _ => {}
    }
}

fn workspace_signature(root: &Path) -> Result<CacheDigest> {
    let mut bytes = b"cargo-workspace-state-v1\0".to_vec();
    for name in ["Cargo.toml", "Cargo.lock"] {
        let path = root.join(name);
        if path.is_file() {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(&std::fs::read(path)?);
            bytes.push(0);
        }
    }
    Ok(CacheDigest::blake3(&bytes))
}

fn validate_relative_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("workspace state contains unsafe path {}", path.display());
    }
    Ok(())
}

fn validate_link(path: &Path, target: &Path) -> Result<()> {
    if target.is_absolute() {
        bail!("workspace state contains unsafe link {}", path.display());
    }
    let mut depth = path
        .parent()
        .map_or(0, |parent| parent.components().count());
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => bail!("workspace state contains unsafe link {}", path.display()),
        }
    }
    Ok(())
}

fn modified_parts(metadata: &std::fs::Metadata) -> (u64, u32) {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or_default()
}

#[cfg(unix)]
fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    metadata.mode()
}

#[cfg(not(unix))]
fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    u32::from(metadata.permissions().readonly())
}

fn set_file_metadata(path: &Path, mode: u32, secs: u64, nanos: u32) -> Result<()> {
    if nanos >= 1_000_000_000 {
        bail!("workspace state contains an invalid timestamp");
    }
    let modified = UNIX_EPOCH
        .checked_add(std::time::Duration::new(secs, nanos))
        .ok_or_else(|| jdx_err::err!("workspace state contains an out-of-range timestamp"))?;
    #[cfg(unix)]
    File::options()
        .read(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(modified))
        .wrap_err_with(|| format!("could not restore the timestamp of {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .wrap_err_with(|| format!("could not restore the mode of {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let mut permissions = std::fs::metadata(path)?.permissions();
        // Not Unix, so this clears only the read-only attribute.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions.clone())?;
        File::options()
            .write(true)
            .open(path)?
            .set_times(FileTimes::new().set_modified(modified))
            .wrap_err_with(|| format!("could not restore the timestamp of {}", path.display()))?;
        permissions.set_readonly(mode == 1);
        std::fs::set_permissions(path, permissions)
            .wrap_err_with(|| format!("could not restore the permissions of {}", path.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, destination: &Path, _directory: bool) -> Result<()> {
    std::os::unix::fs::symlink(target, destination)?;
    Ok(())
}

#[cfg(windows)]
fn create_symlink(target: &Path, destination: &Path, directory: bool) -> Result<()> {
    if directory {
        std::os::windows::fs::symlink_dir(target, destination)?;
    } else {
        std::os::windows::fs::symlink_file(target, destination)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn restore_links(links: &[(&str, &str)]) -> (tempfile::TempDir, Result<()>) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("staging/target");
        std::fs::create_dir_all(root.join("debug/deps")).unwrap();
        std::fs::write(root.join("debug/deps/lib.so.1"), b"library").unwrap();
        let links = links
            .iter()
            .map(|(path, target)| Symlink {
                path: path.into(),
                target: target.into(),
                directory: false,
            })
            .collect::<Vec<_>>();
        for link in &links {
            validate_relative_path(&link.path).unwrap();
            validate_link(&link.path, &link.target).unwrap();
        }
        let restored = restore_symlinks(&root, &links);
        (directory, restored)
    }

    #[cfg(unix)]
    #[test]
    fn links_that_only_leave_the_target_together_are_refused() {
        for links in [
            // Each of these passes the check of its own text.
            &[("u", "."), ("p", "u/u/../..")][..],
            &[("p", "u/u/../.."), ("u", ".")],
            &[("u", "."), ("p", "u/u/../.."), ("p/escaped", "anything")],
            &[("debug/up", ".."), ("p", "debug/up/../missing")],
            &[("here", "debug"), ("here/link", "deps")],
        ] {
            let (directory, restored) = restore_links(links);
            assert!(restored.is_err(), "{links:?}");
            for outside in ["escaped", "staging/escaped"] {
                assert!(
                    std::fs::symlink_metadata(directory.path().join(outside)).is_err(),
                    "{links:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_that_stay_in_the_target_are_restored() {
        let (directory, restored) = restore_links(&[
            ("debug/deps/lib.so", "lib.so.1"),
            ("debug/lib.so", "deps/../deps/lib.so"),
            ("debug/not-built-yet", "../release/app"),
            ("latest", "debug"),
            ("through", "latest/deps/lib.so"),
            ("loop", "loop"),
            ("debug/there", "back"),
            ("debug/back", "there"),
        ]);
        restored.unwrap();
        let root = directory.path().join("staging/target");
        for link in ["debug/deps/lib.so", "debug/lib.so", "through"] {
            assert_eq!(
                std::fs::read(root.join(link)).unwrap(),
                b"library",
                "{link}"
            );
        }
    }

    #[test]
    fn fingerprints_say_what_cargo_would_not_check_again() {
        let target = tempfile::tempdir().unwrap();
        let unit = |name: &str, json: &str| {
            let unit = target.path().join("debug/.fingerprint").join(name);
            std::fs::create_dir_all(&unit).unwrap();
            std::fs::write(unit.join("lib.json"), json).unwrap();
            unit
        };
        unit(
            "plain",
            r#"{"rustflags":["-O"],"deps":[[1,"sqlx_core",false]]}"#,
        );
        let recorded = scan_fingerprints(target.path()).unwrap();
        assert!(!recorded.native);
        assert!(recorded.left_out.is_empty());
        // Another build is told apart even where it is sorted the same.
        unit("plain", r#"{"rustflags":["-O2"],"deps":[]}"#);
        let rebuilt = scan_fingerprints(target.path()).unwrap();
        assert!(!rebuilt.native && rebuilt.left_out.is_empty());
        assert!(rebuilt != recorded);

        // The value ends in a line break, which JSON writes as an escape.
        let script =
            r#"{"local":[{"RerunIfEnvChanged":{"var":"CFLAGS","val":"-march=native\n"}}]}"#;
        unit("script", script);
        let user = unit("user", r#"{"rustflags":[],"deps":[[1,"sqlx",false,2]]}"#);
        let recorded = scan_fingerprints(target.path()).unwrap();
        assert!(recorded.native);
        assert_eq!(recorded.left_out, BTreeSet::from([user.clone()]));

        let broken = unit("broken", r#"{"rustflags":["-Ctarget-cpu="#);
        let recorded = scan_fingerprints(target.path()).unwrap();
        assert_eq!(recorded.left_out, BTreeSet::from([user, broken]));

        // Cargo's other layout, beside a file a build script wrote.
        let target = tempfile::tempdir().unwrap();
        let build = target.path().join("debug/build");
        for generated in [
            "app-1/out/fingerprint",
            "app-1/out/nested/fingerprint",
            "app/2/out/fingerprint",
            "app/2/out/nested/fingerprint",
        ] {
            let generated = build.join(generated);
            std::fs::create_dir_all(&generated).unwrap();
            std::fs::write(generated.join("table.json"), "{").unwrap();
        }
        let unit = build.join("app/2/fingerprint");
        std::fs::create_dir_all(&unit).unwrap();
        assert!(scan_fingerprints(target.path()).unwrap() == Recorded::default());
        std::fs::write(unit.join("lib.json"), "{").unwrap();
        let recorded = scan_fingerprints(target.path()).unwrap();
        assert!(recorded.native);
        assert_eq!(recorded.left_out, BTreeSet::from([unit]));
    }
}
