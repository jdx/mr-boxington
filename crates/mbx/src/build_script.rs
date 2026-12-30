//! Cache Cargo build-script execution after the script has declared its inputs.

use crate::ar::ArDeterminism;
use crate::materialize::{
    apply_file_mode, denormalize_output_text, file_mode, find_blobs, normalize_output_text,
    normalize_output_text_with_aliases, read_canonical_blob, read_verified_blob, record_action_hit,
    replay_bytes, staging_directory, validate_file_mode, with_resolved_root_aliases,
    written_spellings,
};
use crate::package_files::{self, Listing, State as PackageFileState};
use crate::session;
use jdx_err::{Context as _, Result, bail};
use mbx_cache_core::{
    ActionPrediction, AgentRequest, AgentResponse, CacheDigest, CacheDirectory, CacheDirectoryNode,
    CacheFileNode, CacheSymlinkNode, FileDigestCache, FileDigestResolution, FileDigestScope,
    FileIdentity, NoFileDigestCache, RecordedFileDigest, RemoteActionResult, RestoreStats,
    canonical_json, digest_file, digest_file_validated,
};
use mbx_cache_rustc::PathMapping;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime};

pub(crate) const ADAPTER: &str = "build-script";

/// The newest build-script prediction version this client writes: 7 for a run
/// that wrote files into its package, 6 for one whose output names link
/// directories outside `OUT_DIR`, and 5 for any other.
/// A change that a released reader would refuse also needs a new
/// [`mbx_cache_core::TASK_MANIFEST_GENERATION`].
pub(crate) const PREDICTION_VERSION: u8 = 7;

/// The build-script action descriptor schema this client writes.
///
/// Results stored before resolved stream roots were normalized may still
/// contain the publishing checkout's canonical target paths. Keys before 6
/// named no profile, so profiles that compile a script identically shared
/// their runs.
///
/// Digesting environment values did not move this number. The descriptor kept
/// its shape, the keys differ anyway, and a cache server refuses uploads of a
/// schema newer than the one it knows.
pub(crate) const ACTION_SCHEMA_VERSION: u8 = 6;

/// Which checks approved a result: the search for embedded paths and, from 5,
/// the one for files written into the package. It is in the action key as well
/// as the invocation key: an older mbx sharing the cache would otherwise store
/// its unchecked result under the same action key, over one that was checked.
/// This is not the schema version, which a cache server
/// refuses when it is newer than the one it knows.
const PORTABILITY_VERSION: u8 = 5;

#[derive(Debug, Serialize)]
struct Invocation<'a> {
    binary_action: &'a CacheDigest,
    kind: &'static str,
    version: u8,
}

#[derive(Debug, Serialize)]
struct Action<'a> {
    /// `brepro` for a script whose archives mbx rewrites to the member date
    /// `lib /Brepro` writes, which the script's own output does not show.
    /// Absent from every other key, which stays as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_dates: Option<&'static str>,
    /// The `ZERO_AR_DATE` the script will read, so a change of archive policy
    /// is a different entry instead of a stale restore. See [`crate::ar`].
    archive_timestamps: Option<&'a str>,
    binary_action: &'a CacheDigest,
    /// Digests from [`environment_digest`], like `environment`.
    cargo_environment: &'a BTreeMap<String, Option<String>>,
    /// What the paths in `DEP_*` variables hold, from [`dependency_paths`].
    /// Absent from the key of a script given none, which stays as it was.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    dependency_paths: &'a BTreeMap<String, InputState>,
    /// The package directory of a result kept per checkout. Checkouts that
    /// share one target directory share `OUT_DIR` too, so that alone does not
    /// tell them apart. Absent from every other key, which stays as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout: Option<&'a str>,
    /// The spellings, at this location, of each root other than `OUT_DIR`
    /// that the output embeds. A result that names only roots every checkout
    /// shares, such as `CARGO_HOME` or a registry package's directory, is then
    /// reused across checkouts. Absent from every key without such a root.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    embedded_roots: &'a BTreeMap<&'static str, BTreeSet<String>>,
    /// The variables the script declares, each with the digest of its value
    /// or `null` when unset. Never the values: this descriptor is stored as a
    /// blob, in a shared cache too, and a script may watch a token.
    environment: &'a BTreeMap<String, Option<String>>,
    /// The commit checked out around the package, `null` when there is none,
    /// for a result keyed on it: its output embedded that commit, or no
    /// commit could be read when it ran. Absent from every other key.
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<Option<&'a str>>,
    /// The processor this machine's compilers mean by `native`, when a
    /// variable the script reads tells them to compile for it. Absent from
    /// every other key, which stays as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    host_cpu: Option<&'a str>,
    inputs: &'a BTreeMap<String, InputState>,
    kind: &'static str,
    /// Whether each link search directory the output names exists. Absent
    /// from the key of a run that names none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    link_dirs: &'a BTreeMap<&'a str, bool>,
    out_dir: Option<&'a str>,
    /// What each file the script wrote into its package holds. A run whose
    /// files are missing or stale here has another key, so the script runs.
    /// Absent from the key of a run that wrote none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    package_files: &'a BTreeMap<&'a str, PackageFileState>,
    /// [`PORTABILITY_VERSION`].
    portability: u8,
    /// Where the package and its workspace sit in their checkout, from
    /// [`checkout_positions`]. Absent from the key of a package in none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    positions: &'a BTreeMap<&'static str, BTreeSet<String>>,
    /// The profile directory the script runs for, such as `${target}/debug`.
    /// `OUT_DIR`'s placeholder hides it and the binary's own key is the same
    /// in every profile that compiles it identically, yet a script can read
    /// the profile out of `OUT_DIR` and emit something that names it.
    profile: &'a str,
    version: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum InputState {
    Missing,
    /// A path through a regular file, which can never exist.
    BlockedByFile,
    File {
        digest: CacheDigest,
    },
    Directory {
        digest: CacheDigest,
    },
    Symlink {
        target: String,
        referent: Box<InputState>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prediction {
    #[serde(default)]
    default_package: bool,
    /// The roots, named by their environment variables, whose paths the
    /// output embeds. Version 4 records them; earlier versions only recorded
    /// whether there was any, and key a non-portable result on `OUT_DIR`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    embedded_roots: Vec<String>,
    environment: Vec<String>,
    /// Whether the key names the commit checked out around the package.
    /// Version 5 sets it when the output embedded that commit, or when no
    /// commit could be read, so a checkout that has one does not reuse the
    /// result. Earlier versions never looked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    head: bool,
    inputs: Vec<String>,
    /// The absolute link search directories outside `OUT_DIR` that the output
    /// names. The key says which of them exist, so a run is not replayed where
    /// a directory it filled is gone. Version 6 is version 5 with some.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    link_dirs: Vec<String>,
    /// The files the script wrote or removed in its package, relative to it. Version 7
    /// names some, and may name link directories too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    package_files: Vec<String>,
    portable_out_dir: bool,
    version: u8,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    kind: String,
    stderr: CacheDigest,
    stdout: CacheDigest,
    version: u8,
}

struct Restored {
    stats: RestoreStats,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Preserve the real program beside Cargo's expected path and replace it with mbx.
pub(crate) fn install(executable: &Path, binary_action: &CacheDigest) -> Result<()> {
    // Cargo decides whether a build-script compilation is fresh partly by
    // comparing this path's mtime with its dependencies. The path becomes a
    // shim below, but it still has to look as new as the binary it represents:
    // copying the mbx executable can otherwise give it mbx's older mtime and
    // make Cargo compile the build script again on every invocation.
    let modified = std::fs::metadata(executable)?
        .modified()
        .wrap_err("failed to inspect the build-script modification time")?;
    let real = session::build_script_real_path(executable);
    let temporary = real.with_extension("mbx-real-new");
    let _ = std::fs::remove_file(&temporary);
    std::fs::copy(executable, &temporary).wrap_err("failed to preserve the build script")?;
    // `copy` carries the source's mode, and a build script restored by hard
    // link is the store's read-only object, so this copy of it cannot be
    // opened for writing. The timestamp is set through a read-only handle,
    // which an owner may do and which works whichever way the restore landed.
    crate::materialize::set_modified(&temporary, modified)?;
    let _ = std::fs::remove_file(&real);
    std::fs::rename(&temporary, &real)?;
    std::fs::write(
        build_script_action_path(&real),
        canonical_json(binary_action)?,
    )?;

    // Each Cargo-owned path needs only a tiny launcher. Pin one mbx binary
    // beside the profile and let every launcher start it while carrying its
    // own path out of band. Besides saving local disk, keeping the launchers
    // distinct preserves the mtimes Cargo uses for freshness. Unix writes a
    // script. Cargo needs an executable on Windows, so mbx writes the small
    // one it embeds there.
    let mbx = std::env::current_exe().wrap_err("failed to locate the mbx shim")?;
    let _ = std::fs::remove_file(executable);
    let installed = install_launcher(&mbx, executable).and_then(|_| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(executable)?
            .set_times(std::fs::FileTimes::new().set_modified(modified))
    });
    if let Err(error) = installed {
        let _ = std::fs::rename(&real, executable);
        return Err(error).wrap_err("failed to install the build-script shim");
    }
    Ok(())
}

/// The name of the directory that pins this mbx binary under a profile.
///
/// Sixteen hex digits name the binary uniquely enough, and keep the path
/// short enough for a shebang line.
pub(crate) fn pinned_binary_identity(mbx: &Path) -> std::io::Result<String> {
    let metadata = std::fs::metadata(mbx)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    let absolute = std::path::absolute(mbx)?;
    let mut identity = absolute.as_os_str().as_encoded_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(&metadata.len().to_le_bytes());
    identity.extend_from_slice(&modified.map_or(0, |time| time.as_nanos()).to_le_bytes());
    let identity = CacheDigest::blake3(&identity);
    Ok(identity.hash.get(..16).unwrap_or(&identity.hash).to_owned())
}

/// Replace a stand-in copied from another target directory with one for `mbx`,
/// which may not be the mbx that made the copy. `executable` will sit `depth`
/// levels below `profile` once its unit is renamed into place, and keeps its
/// modification time, which Cargo reads for freshness.
pub(crate) fn replace_launcher(
    mbx: &Path,
    executable: &Path,
    profile: &Path,
    depth: usize,
) -> std::io::Result<()> {
    let modified = std::fs::metadata(executable)?.modified()?;
    // Removed first, because the copy may share its inode with the donor's.
    std::fs::remove_file(executable)?;
    install_launcher_below(mbx, executable, profile, depth)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(executable)?
        .set_times(std::fs::FileTimes::new().set_modified(modified))
}

#[cfg(unix)]
fn install_launcher(mbx: &Path, executable: &Path) -> std::io::Result<()> {
    let depth = profile_depth(executable);
    let profile = executable
        .ancestors()
        .nth(depth)
        .ok_or_else(|| std::io::Error::other("build-script path has no Cargo profile directory"))?;
    install_launcher_below(mbx, executable, profile, depth)?;
    // Recorded only once the launcher is in place, so a failed install is not
    // taken for a profile whose launchers are all current. Written on every
    // install: rewriting a few bytes is cheaper than reading them first, and
    // it keeps a moved profile's marker current.
    if let Some(root) = crate::target_seed::launcher_root(profile) {
        let _ = std::fs::write(profile.join(crate::target_seed::LAUNCHER_ROOT_MARKER), root);
    }
    Ok(())
}

/// Pin `mbx` under `profile` and write its launcher at `executable`, which
/// sits, or will sit, `depth` levels below the profile.
#[cfg(unix)]
fn install_launcher_below(
    mbx: &Path,
    executable: &Path,
    profile: &Path,
    depth: usize,
) -> std::io::Result<()> {
    // Put the pinned binary under the profile, which every build script of
    // that profile shares, so the launcher stays portable when a target
    // directory moves between checkouts or CI runners.
    let relative = PathBuf::from(".mbx-build-script-shims")
        .join(pinned_binary_identity(mbx)?)
        .join("mbx");
    let pinned = profile.join(&relative);
    install_pinned_binary(mbx, &pinned)?;
    // Name the pinned binary as the interpreter when the kernel can take it
    // from a shebang. A shell launcher drops every variable whose name is not
    // a shell identifier (dash does), and Cargo passes some, such as tauri's
    // `DEP_TAURI_CORE:PATH__...`, to the build script. The kernel hands the
    // interpreter the script's path as its first argument, which is how the
    // shim learns which build script it stands in for.
    let launcher = absolute_shebang(&profile.join(&relative))
        .unwrap_or_else(|| shell_launcher(&relative, depth));
    std::fs::write(executable, launcher)?;
    std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755))
}

/// The launcher for a path no shebang can name: a shell script that reaches the
/// pinned binary by a path relative to itself, `depth` levels below the profile.
#[cfg(unix)]
fn shell_launcher(relative: &Path, depth: usize) -> String {
    format!(
        "#!/bin/sh\n{}=\"$0\" exec \"$(dirname \"$0\")/{}{}\" \"$@\"\n",
        session::BUILD_SCRIPT_SHIM_PATH_ENV,
        "../".repeat(depth - 1),
        relative.to_string_lossy(),
    )
}

/// The longest shebang line Linux has historically accepted, `#!` included.
#[cfg(unix)]
const SHEBANG_LIMIT: usize = 127;

/// A shebang line that runs `interpreter` directly, if the kernel will accept
/// it: the path has to be absolute, free of whitespace (the kernel splits the
/// line there), and short enough to fit.
#[cfg(unix)]
fn absolute_shebang(interpreter: &Path) -> Option<String> {
    let interpreter = std::path::absolute(interpreter).ok()?;
    let interpreter = interpreter.to_str()?;
    let acceptable = !interpreter.contains(char::is_whitespace)
        && !interpreter.contains('\0')
        && interpreter.len() + 2 <= SHEBANG_LIMIT;
    acceptable.then(|| format!("#!{interpreter}\n"))
}

/// Point a launcher copied from another target directory at the mbx pinned in
/// `profile`, which the launcher sits `depth` levels below. A launcher that is
/// not a direct shebang one is left alone, since its relative path already
/// resolves in the copy.
///
/// The launcher is replaced rather than edited, because the copy may share its
/// inode with the donor's.
#[cfg(unix)]
pub(crate) fn retarget_launcher(
    launcher: &Path,
    profile: &Path,
    depth: usize,
) -> std::io::Result<()> {
    const MARKER: &str = "/.mbx-build-script-shims/";
    let metadata = std::fs::metadata(launcher)?;
    if metadata.len() > 4096 {
        return Ok(());
    }
    let Ok(content) = std::fs::read_to_string(launcher) else {
        return Ok(());
    };
    let Some(line) = content.strip_prefix("#!") else {
        return Ok(());
    };
    let Some((_, rest)) = line.split_once(MARKER) else {
        return Ok(());
    };
    if line.lines().count() != 1 || line.contains(' ') {
        return Ok(());
    }
    let interpreter = std::path::absolute(profile)?
        .join(".mbx-build-script-shims")
        .join(rest.trim_end());
    // The receiving profile's path may be too long for a shebang even though
    // the donor's was not, so fall back to the relative shell launcher.
    let shebang = absolute_shebang(&interpreter).unwrap_or_else(|| {
        shell_launcher(
            &Path::new(".mbx-build-script-shims").join(rest.trim_end()),
            depth,
        )
    });
    if shebang == content {
        return Ok(());
    }
    let modified = metadata.modified()?;
    let temporary = tempfile::NamedTempFile::new_in(launcher.parent().unwrap_or(profile))?;
    std::fs::write(temporary.path(), shebang)?;
    std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o755))?;
    crate::materialize::set_modified(temporary.path(), modified)
        .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
    temporary.persist(launcher).map_err(|error| error.error)?;
    Ok(())
}

/// The directory under `.mbx-build-script-shims` whose `mbx` the launcher at
/// `path` execs, whether the launcher names it in a shebang or reaches it from
/// a shell script. `None` for a file that is not a launcher, such as a build
/// script mbx never replaced.
#[cfg(unix)]
pub(crate) fn pinned_identity(path: &Path) -> Option<String> {
    read_pinned_identity(path).ok().flatten()
}

/// As [`pinned_identity`], with a file that could not be read told apart from
/// one that is not a launcher.
#[cfg(unix)]
pub(crate) fn read_pinned_identity(path: &Path) -> std::io::Result<Option<String>> {
    if std::fs::metadata(path)?.len() > 4096 {
        return Ok(None);
    }
    let content = std::fs::read(path)?;
    Ok(std::str::from_utf8(&content)
        .ok()
        .and_then(launcher_identity)
        .map(str::to_owned))
}

#[cfg(unix)]
fn launcher_identity(launcher: &str) -> Option<&str> {
    let (_, rest) = launcher
        .strip_prefix("#!")?
        .split_once("/.mbx-build-script-shims/")?;
    let (identity, rest) = rest.split_once('/')?;
    let named = rest
        .strip_prefix("mbx")
        .is_some_and(|after| after.is_empty() || after.starts_with(['\n', '"']));
    // The identity becomes a directory name, so it has to be the plain digest
    // `install_launcher` writes and nothing that could lead elsewhere.
    let plain = !identity.is_empty() && identity.bytes().all(|byte| byte.is_ascii_alphanumeric());
    (named && plain).then_some(identity)
}

/// How many levels a build-script executable sits below its Cargo profile
/// directory: `<profile>/build/<unit>/<name>` before Cargo 1.100, and
/// `<profile>/build/<package>/<hash>/out/<name>` from it. An old-layout unit
/// directory is `<package>-<hash>`, so it is never named `out`.
fn profile_depth(executable: &Path) -> usize {
    if executable.parent().and_then(Path::file_name) == Some("out".as_ref()) {
        5
    } else {
        3
    }
}

/// Put `mbx` at `destination`, complete from the moment it appears there. One
/// that is already there stays: a launcher needs some mbx at the path it
/// names, and any mbx can stand in for a build script. A profile that lost its
/// own binaries is given the running mbx under the names its launchers kept.
/// None is ever
/// written in place, so sharing an inode with the source is safe.
#[cfg(unix)]
pub(crate) fn install_pinned_binary(mbx: &Path, destination: &Path) -> std::io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| std::io::Error::other("pinned shim has no parent directory"))?;
    std::fs::create_dir_all(parent)?;

    // macOS can SIGKILL an exec through a hard link created moments earlier.
    // A copied inode published by rename does not hit that kernel race. Races
    // between installers are harmless because this identity names identical
    // mbx bytes, and rename keeps the destination complete at every instant.
    #[cfg(target_os = "macos")]
    {
        if destination.exists() {
            return Ok(());
        }
        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        std::fs::copy(mbx, temporary.path())?;
        let mut permissions = std::fs::metadata(temporary.path())?.permissions();
        permissions.set_mode(permissions.mode() | 0o100);
        std::fs::set_permissions(temporary.path(), permissions)?;
        let (file, temporary) = temporary.into_parts();
        drop(file);
        temporary
            .persist(destination)
            .map_err(|error| error.error)?;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        match std::fs::hard_link(mbx, destination) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
            Err(_) => {}
        }

        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        std::fs::copy(mbx, temporary.path())?;
        let mut permissions = std::fs::metadata(temporary.path())?.permissions();
        permissions.set_mode(permissions.mode() | 0o100);
        std::fs::set_permissions(temporary.path(), permissions)?;
        let (file, temporary) = temporary.into_parts();
        drop(file);
        match std::fs::hard_link(&temporary, destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

#[cfg(not(unix))]
fn install_launcher(mbx: &Path, executable: &Path) -> std::io::Result<()> {
    let depth = profile_depth(executable);
    let profile = executable
        .ancestors()
        .nth(depth)
        .ok_or_else(|| std::io::Error::other("build-script path has no Cargo profile directory"))?;
    install_launcher_below(mbx, executable, profile, depth)
}

/// Pin `mbx` under `profile` and write a launcher for it at `executable`. The
/// launcher searches the directories above it, so it needs no depth.
#[cfg(not(unix))]
#[cfg_attr(not(mbx_build_script_launcher), allow(unused_variables))]
fn install_launcher_below(
    mbx: &Path,
    executable: &Path,
    profile: &Path,
    _depth: usize,
) -> std::io::Result<()> {
    #[cfg(mbx_build_script_launcher)]
    match install_embedded_launcher(mbx, executable, profile) {
        Ok(()) => return Ok(()),
        Err(error) => log::debug!(
            "copying mbx to {} because its launcher could not be installed: {error}",
            executable.display()
        ),
    }
    // A complete mbx at the build script's path works wherever the launcher
    // does not: in an mbx built without one, and where mbx cannot be pinned
    // under the profile. It costs far more, because Windows scans each new
    // executable before its first run and the cost follows the file's size.
    std::fs::copy(mbx, executable).map(|_| ())
}

/// The launcher this mbx was built with: `launcher/main.rs`, compiled by the
/// build script.
#[cfg(mbx_build_script_launcher)]
const LAUNCHER: &[u8] = include_bytes!(env!("MBX_BUILD_SCRIPT_LAUNCHER"));

/// Write the launcher to a build script's path and pin this mbx under the
/// profile for it to start.
#[cfg(mbx_build_script_launcher)]
fn install_embedded_launcher(mbx: &Path, executable: &Path, profile: &Path) -> std::io::Result<()> {
    use crate::build_script_launcher as launcher;

    let identity = pinned_binary_identity(mbx)?;
    // The launcher reads the pinned binary's directory from the end of its
    // own file, and looks for it by a path relative to itself, so a target
    // directory that moves keeps working.
    let trailer = launcher::trailer(&identity)
        .ok_or_else(|| std::io::Error::other("the pinned mbx has no name a launcher can carry"))?;
    install_pinned_binary(
        mbx,
        &profile
            .join(launcher::SHIMS_DIRECTORY)
            .join(&identity)
            .join("mbx.exe"),
    )?;
    let mut installed = Vec::with_capacity(LAUNCHER.len() + trailer.len());
    installed.extend_from_slice(LAUNCHER);
    installed.extend_from_slice(&trailer);
    std::fs::write(executable, installed)
}

/// Pin `mbx` at `destination` by hard link, which Windows does not scan
/// again, or by a copy when the two are on different volumes.
#[cfg(mbx_build_script_launcher)]
pub(crate) fn install_pinned_binary(mbx: &Path, destination: &Path) -> std::io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| std::io::Error::other("pinned shim has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    match std::fs::hard_link(mbx, destination) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(_) => {}
    }
    // Races between installers are harmless because this identity names
    // identical mbx bytes, and the rename publishes a complete file.
    let temporary = tempfile::NamedTempFile::new_in(parent)?.into_temp_path();
    std::fs::copy(mbx, &temporary)?;
    match temporary.persist_noclobber(destination) {
        Ok(()) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

/// Apply mbx's archive-timestamp policy to a build script's environment.
///
/// Set on every host rather than only on macOS: the variable is read by Apple's
/// archive tools wherever they run, which includes cctools cross-compiling to
/// an Apple target from Linux, and is inert for toolchains that do not know it.
/// See [`crate::ar`] for why the timestamp matters to the cache.
fn apply_ar_determinism(command: &mut Command) {
    let inherited = std::env::var_os(crate::ar::ZERO_AR_DATE).is_some();
    if crate::ar::normalizes(ar_mode(), ar_profile().as_deref(), inherited) {
        command.env(crate::ar::ZERO_AR_DATE, "1");
    }
}

fn ar_mode() -> ArDeterminism {
    std::env::var(session::AR_DETERMINISM_ENV).map_or_else(
        |_| ArDeterminism::default(),
        |value| ArDeterminism::parse(&value),
    )
}

fn ar_profile() -> Option<String> {
    std::env::var(crate::ar::PROFILE).ok()
}

/// The `ZERO_AR_DATE` this build script will see, for its cache key.
fn archive_timestamp_key() -> Option<String> {
    // `var_os`, matching `apply_ar_determinism`: the two have to agree about
    // whether a value was inherited, including one that is not UTF-8.
    let inherited = std::env::var_os(crate::ar::ZERO_AR_DATE);
    crate::ar::effective_zero_ar_date(ar_mode(), ar_profile().as_deref(), inherited.as_deref())
}

fn target_env() -> Option<String> {
    std::env::var("CARGO_CFG_TARGET_ENV").ok()
}

/// Whether mbx rewrites the member dates of this script's archives.
fn rewrites_archive_dates() -> bool {
    crate::ar::rewrites_dates(
        ar_mode(),
        ar_profile().as_deref(),
        std::env::var_os(crate::ar::ZERO_AR_DATE).is_some(),
        target_env().as_deref(),
    )
}

/// Before a script runs: whether an archive an earlier run rewrote is in its
/// `OUT_DIR`, and the record of that run is cleared.
fn begin_archive_dates() -> bool {
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return false;
    };
    if !crate::ar::is_msvc_target(target_env().as_deref()) {
        return false;
    }
    let earlier = crate::ar::has_rewritten_archive(Path::new(&out_dir));
    if crate::ar::mark_pending(Path::new(&out_dir)).is_err() {
        // A record that names rewritten archives is history to keep, as it
        // stands; any other would only vouch for a run that is starting.
        let keeps_history = matches!(
            crate::ar::read_record(Path::new(&out_dir)),
            Some((
                crate::ar::DateState::Rewritten | crate::ar::DateState::Pending,
                _
            ))
        );
        if !keeps_history {
            crate::ar::remove_record(Path::new(&out_dir));
        } else {
            // The record could not be marked, so it still stands while the
            // script runs. Nothing from this run is published, and seeding
            // checks a `rewritten` record against the archives themselves.
            return true;
        }
    }
    earlier
}

/// Bring `out_dir`'s archives and the record beside it in line with the
/// policy after a script ran. Returns whether the run may be published.
fn settle_archive_dates(out_dir: &Path, earlier_rewritten: bool) -> bool {
    if !crate::ar::is_msvc_target(target_env().as_deref()) {
        return true;
    }
    if rewrites_archive_dates() {
        return match crate::ar::rewrite_out_dir(out_dir) {
            Ok(archives) => {
                if let Err(error) =
                    crate::ar::write_record(out_dir, crate::ar::DateState::Rewritten, &archives)
                {
                    // Seeding trusts only a record, so none is safe.
                    crate::ar::remove_record(out_dir);
                    log::debug!("archive-date record was not written: {error}");
                }
                true
            }
            Err(error) => {
                // Some archives may already be rewritten: the record stays
                // pending, naming every archive it knew and every one found,
                // so a later run knows. If they cannot be listed, the record
                // as `begin_archive_dates` left it is not overwritten.
                if let Ok(found) = crate::ar::archives_in(out_dir) {
                    let mut names: std::collections::BTreeSet<String> = found
                        .iter()
                        .map(|archive| crate::ar::relative_name(out_dir, archive))
                        .collect();
                    if let Some((_, earlier)) = crate::ar::read_record(out_dir) {
                        names.extend(earlier);
                    }
                    let names: Vec<String> = names.into_iter().collect();
                    let _ = crate::ar::write_record(out_dir, crate::ar::DateState::Pending, &names);
                }
                session::report_shim_warning(&format!(
                    "archive member dates were not rewritten, so the build-script result is not cached: {error}"
                ));
                record_bypass("build-script-archive-dates");
                false
            }
        };
    }
    // An earlier run's rewritten archive that this run left alone would be
    // published under a key that says nothing was rewritten.
    if earlier_rewritten {
        // The record is kept, so the next run knows the same until the
        // script replaces those archives.
        if let Ok(archives) = crate::ar::archives_in(out_dir) {
            let names: Vec<String> = archives
                .iter()
                .map(|archive| crate::ar::relative_name(out_dir, archive))
                .collect();
            let _ = crate::ar::write_record(out_dir, crate::ar::DateState::Rewritten, &names);
        }
        record_bypass("build-script-archive-dates");
        return false;
    }
    if let Err(error) = crate::ar::write_record(out_dir, crate::ar::DateState::Kept, &[]) {
        crate::ar::remove_record(out_dir);
        log::debug!("archive-date record was not written: {error}");
    }
    true
}

/// Record what a restored result's archives carry, which its key decided.
fn record_restored_archive_dates(out_dir: &Path) {
    if !crate::ar::is_msvc_target(target_env().as_deref()) {
        return;
    }
    let result = if rewrites_archive_dates() {
        crate::ar::archives_in(out_dir).and_then(|archives| {
            let names: Vec<String> = archives
                .iter()
                .map(|archive| crate::ar::relative_name(out_dir, archive))
                .collect();
            crate::ar::write_record(out_dir, crate::ar::DateState::Rewritten, &names)
        })
    } else {
        crate::ar::write_record(out_dir, crate::ar::DateState::Kept, &[])
    };
    if let Err(error) = result {
        crate::ar::remove_record(out_dir);
        log::debug!("archive-date record was not written: {error}");
    }
}

/// Time this build-script run as its own unit, until the returned guard drops.
///
/// Held by the shim around both the cached run and the uncached fallback, so
/// a run that falls back is timed through the script it runs.
pub(crate) fn start_timing() -> Option<crate::phase_timing::Invocation> {
    let invoked = session::build_script_invocation_path()?;
    let timing = crate::phase_timing::start("build-script", Some(stats_label()));
    let out_dir = std::env::var_os("OUT_DIR").map(std::path::PathBuf::from);
    let (unit_id, dependencies) =
        crate::unit_graph::build_script_run_unit(out_dir.as_deref(), &invoked);
    crate::phase_timing::identify(unit_id, dependencies);
    Some(timing)
}

/// Run the preserved program without consulting the cache.
pub(crate) fn run_real() -> ExitCode {
    let Some(invoked) = session::build_script_invocation_path() else {
        return ExitCode::FAILURE;
    };
    let Some(real) = session::find_build_script_real_path(&invoked) else {
        eprintln!("mbx[error]: the preserved build script is missing");
        return ExitCode::FAILURE;
    };
    let mut command = Command::new(real);
    command.args(session::build_script_arguments());
    command.env_remove(session::BUILD_SCRIPT_SHIM_PATH_ENV);
    apply_ar_determinism(&mut command);
    // Only where an mbx session supplies the policy: plain Cargo does not load
    // a saved `ar_determinism`, and must not rewrite under the default.
    let in_session = std::env::var_os(session::AR_DETERMINISM_ENV).is_some();
    let earlier_rewritten = in_session && begin_archive_dates();
    match command.status() {
        Ok(status) => {
            // Nothing is published here, but the archives the script made
            // still get the dates the cache would give them.
            if in_session
                && status.success()
                && let Some(out_dir) = std::env::var_os("OUT_DIR")
            {
                settle_archive_dates(Path::new(&out_dir), earlier_rewritten);
            }
            crate::materialize::exit_code(status)
        }
        Err(error) => {
            eprintln!("mbx[error]: failed to execute the build script: {error}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn run() -> Result<ExitCode> {
    let invoked = session::build_script_invocation_path()
        .ok_or_else(|| jdx_err::err!("build-script shim has no argv0"))?;
    let real = session::find_build_script_real_path(&invoked)
        .ok_or_else(|| jdx_err::err!("preserved build script is missing"))?;
    let action_path = build_script_action_path(&real);
    let action_bytes = std::fs::read(&action_path)?;
    let binary_action: CacheDigest = serde_json::from_slice(&action_bytes)?;
    if binary_action.validate().is_err() || canonical_json(&binary_action)? != action_bytes {
        bail!("build-script binary action is not canonical");
    }
    let invocation_bytes = canonical_json(&Invocation {
        binary_action: &binary_action,
        kind: ADAPTER,
        version: PORTABILITY_VERSION,
    })?;
    let invocation = CacheDigest::blake3(&invocation_bytes);
    let head = checkout_head();

    // Whether the run below follows a lookup. The agent counted that lookup,
    // so the run is its miss; without one the run was never consulted.
    let mut looked_up = false;
    let predicted = find_prediction(&invocation)?;
    if let Some(prediction) = &predicted
        && !prediction_predates_commit_check(prediction, &head)
        && let Some((action_bytes, action)) = build_action(&binary_action, prediction, &head)?
    {
        looked_up = true;
        // A result that fails to restore is a miss like any other: running the
        // script republishes it, where bypassing would leave it broken.
        match restore(&action, &action_bytes, prediction) {
            Ok(Some(restored)) => {
                if let Some(out_dir) = std::env::var_os("OUT_DIR") {
                    record_restored_archive_dates(Path::new(&out_dir));
                }
                record_action_hit(&action, restored.stats, &stats_label());
                replay_bytes(&restored.stdout, &restored.stderr)?;
                // A grouped export follows this run's receipt rather than the
                // cumulative manifest. Keep a restored script in that receipt
                // so the next CI job can look it up too. Recording is only
                // bookkeeping after its output reached Cargo: a failure must
                // not run an already-restored script a second time.
                if let Err(error) = record_prediction(invocation, action, prediction) {
                    session::report_shim_warning(&format!(
                        "restored build-script prediction was not recorded: {error:#}"
                    ));
                }
                return Ok(ExitCode::SUCCESS);
            }
            Ok(None) => {}
            Err(error) => {
                session::report_restore_failure("build-script result was not restored", &error)
            }
        }
    }
    if !looked_up {
        let mut requests: Vec<_> =
            crate::rustc::build_script_run_record(mbx_cache_core::COMPILATION_UNCONSULTED)
                .into_iter()
                .collect();
        requests.push(AgentRequest::RecordUnconsulted);
        let _ = session::request_agent(&requests);
    }

    // Whatever the last run recorded no longer holds once this one starts: a
    // script that dies half way must not leave a record that vouches for it.
    let earlier_rewritten = begin_archive_dates();
    let package_before = list_package();
    let mut command = Command::new(&real);
    command.args(session::build_script_arguments());
    command.env_remove(session::BUILD_SCRIPT_SHIM_PATH_ENV);
    apply_ar_determinism(&mut command);
    let started = Instant::now();
    let started_at = run_start_stamp();
    let output = command
        .output()
        .wrap_err("failed to execute the build script")?;
    session::record_compiler_invocation(
        if looked_up { "miss" } else { "unconsulted" },
        Some(&stats_label()),
        crate::util::duration_ns(started.elapsed()),
    );
    replay_bytes(&output.stdout, &output.stderr)?;
    if !output.status.success() {
        return Ok(crate::materialize::exit_code(output.status));
    }

    let publishable = std::env::var_os("OUT_DIR")
        .is_none_or(|out_dir| settle_archive_dates(Path::new(&out_dir), earlier_rewritten));
    let caching = (|| -> Result<()> {
        if !publishable {
            return Ok(());
        }
        let CheckoutHead::Read(commit) = &head else {
            record_bypass("build-script-unreadable-head");
            return Ok(());
        };
        if checkout_head() != head {
            // The script may have read either commit, so the output cannot be
            // searched for the one it embeds.
            record_bypass("build-script-head-moved");
            return Ok(());
        }
        let Some(mut prediction) =
            parse_prediction(&output.stdout, &output.stderr, commit.as_deref())?
        else {
            record_bypass("build-script-always-rerun");
            return Ok(());
        };
        let known = predicted.as_ref().map_or(&[][..], |old| &old.package_files);
        name_package_files(&mut prediction, package_before.as_ref(), known)?;
        if prediction
            .package_files
            .iter()
            .map(String::len)
            .sum::<usize>()
            > package_files::NAMES_LIMIT
            // JSON escapes can make names several times longer.
            || prediction_payload(&prediction)?.len()
                > mbx_cache_core::MAX_ACTION_PREDICTION_PAYLOAD
        {
            record_bypass("build-script-many-package-files");
            return Ok(());
        }
        let Some((action_bytes, action)) = build_action(&binary_action, &prediction, &head)? else {
            record_bypass("build-script-always-rerun");
            return Ok(());
        };
        if declared_inputs_changed_since(&prediction, started_at)? {
            // The result is keyed to the inputs as the run left them, but the
            // script read them as they were before. Cargo runs it again, and
            // that run starts from the tree this one left.
            record_bypass("build-script-wrote-its-inputs");
            return Ok(());
        }
        if streams_keep_a_root(&output.stdout, &output.stderr, &build_script_mappings()) {
            // Restored as written, the text would name this checkout in
            // another one.
            record_bypass("build-script-unportable-output");
            return Ok(());
        }
        publish(&action, &action_bytes, &output.stdout, &output.stderr)?;
        record_prediction(invocation, action, &prediction)
    })();
    if let Err(error) = caching {
        // The script has already run and its streams have already reached
        // Cargo. Cache bookkeeping may fail, but retrying the program would
        // duplicate arbitrary side effects and every emitted directive.
        session::report_unstored("build-script result", &error);
    }
    Ok(ExitCode::SUCCESS)
}

/// The package this script runs for, as its files stand now.
fn list_package() -> Option<Listing> {
    let package = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    // The target directory, mbx's store and Cargo's home can all sit in the
    // package, and other processes write there while the script runs.
    let mut excluded = vec![package.join("target"), std::env::temp_dir()];
    excluded.extend(
        [session::TARGET_DIR_ENV, session::GC_CACHE_DIR_ENV]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from),
    );
    excluded.extend(cargo_home(|name| std::env::var_os(name).map(PathBuf::from)));
    if let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) {
        excluded.extend(crate::cargo_layout::out_dir_profile(&out_dir).map(Path::to_path_buf));
        excluded.push(out_dir);
    }
    Some(Listing::read(&package, &excluded))
}

/// Name in `prediction` what the run wrote or removed in its package since
/// `before`.
///
/// A script can leave a file alone that already holds what it would write, or
/// find one already gone that it would remove. The files `known` from its
/// earlier run are kept, so such a run does not vouch for a checkout that
/// differs in them.
fn name_package_files(
    prediction: &mut Prediction,
    before: Option<&Listing>,
    known: &[String],
) -> Result<()> {
    let (Some(before), Some(after)) = (before, list_package()) else {
        return Ok(());
    };
    let package = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let files = package_files::with_known(after.written_since(before)?, known, &package);
    if !files.is_empty() {
        prediction.package_files = files.into_iter().collect();
        prediction.version = PREDICTION_VERSION;
    }
    Ok(())
}

fn record_bypass(kind: &str) {
    let _ = session::request_agent(&[AgentRequest::RecordBypass { kind: kind.into() }]);
}

/// The package Cargo is running this build script for, when it says.
fn cargo_package_name() -> Option<String> {
    std::env::var("CARGO_PKG_NAME")
        .ok()
        .filter(|name| !name.is_empty() && name.len() <= 200 && !name.chars().any(char::is_control))
}

/// The label a run is recorded under, as its timing names it: every package's
/// build script is the crate `build_script_build`, so that alone would merge
/// them all in the slow-compilation report. The crate name is kept when Cargo
/// did not provide a package.
fn stats_label() -> String {
    cargo_package_name().map_or_else(
        || "build_script_build".into(),
        |package| format!("{package} build script"),
    )
}

fn build_script_action_path(real: &Path) -> PathBuf {
    let mut path = real.as_os_str().to_os_string();
    path.push(".action");
    PathBuf::from(path)
}

fn find_prediction(invocation: &CacheDigest) -> Result<Option<Prediction>> {
    let task = std::env::var(session::BUILD_ENV).wrap_err("build session has no task identity")?;
    let responses = session::request_agent(&[AgentRequest::FindActionPrediction {
        task,
        invocation: invocation.clone(),
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::ActionPrediction {
            prediction: Some(found),
        }) if found.adapter == ADAPTER && found.invocation == *invocation => {
            let prediction = decode_prediction(&found.payload)?;
            // Older predictions judged portability without resolving symlinks
            // in the output, so a portable verdict cannot be trusted. Treat
            // the prediction as absent and let the run record a current one.
            Ok((!prediction_predates_resolved_paths(&prediction)).then_some(prediction))
        }
        Some(AgentResponse::ActionPrediction { prediction: None }) => Ok(None),
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected build-script prediction response"),
    }
}

fn decode_prediction(payload: &str) -> Result<Prediction> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    if canonical_json(&value)? != payload.as_bytes() {
        bail!("cached build-script prediction is unsupported");
    }
    let has_default_package = value
        .as_object()
        .is_some_and(|value| value.contains_key("default_package"));
    let prediction: Prediction = serde_json::from_value(value)?;
    let supported_version = match prediction.version {
        // Version 1 predates Cargo-default package inputs. Every prediction it
        // stored came from explicit rerun directives, so false is exact.
        1 => !has_default_package && !prediction.default_package,
        2 | 3 => has_default_package && prediction.embedded_roots.is_empty(),
        // Version 4 names the embedded roots, and is portable exactly when
        // it names none. Version 5 also says whether the key names the
        // checked-out commit.
        4..=7 => {
            has_default_package
                && prediction.portable_out_dir == prediction.embedded_roots.is_empty()
                && prediction.embedded_roots.iter().all(|name| {
                    EMBEDDABLE_ROOTS.contains(&name.as_str())
                        || CHECKOUT_ROOTS.contains(&name.as_str())
                })
        }
        _ => false,
    };
    if !supported_version
        || (prediction.head && prediction.version < 5)
        || (prediction.version < 7 && (prediction.version == 6) == prediction.link_dirs.is_empty())
        || (prediction.version == 7) == prediction.package_files.is_empty()
        || (prediction.default_package
            && (prediction.inputs != ["${build_script_manifest_dir}"]
                || !prediction.environment.is_empty()))
    {
        bail!("cached build-script prediction is unsupported");
    }
    Ok(prediction)
}

/// Whether a prediction's portable verdict came from a check that searched
/// only the spellings in the environment. Version 3 also searches the
/// symlink-resolved ones.
fn prediction_predates_resolved_paths(prediction: &Prediction) -> bool {
    prediction.portable_out_dir && prediction.version < 3
}

/// Whether a prediction was recorded without checking the output for the
/// commit while a commit is checked out now. Before version 5 a result that
/// embeds the commit was keyed without it, so a checkout of another commit
/// would replay it. With no commit checked out there is none to go stale,
/// which keeps registry packages' results.
fn prediction_predates_commit_check(prediction: &Prediction, head: &CheckoutHead) -> bool {
    prediction.version < 5 && *head != CheckoutHead::Read(None)
}

fn record_prediction(
    invocation: CacheDigest,
    action: CacheDigest,
    prediction: &Prediction,
) -> Result<()> {
    let task = std::env::var(session::BUILD_ENV)?;
    let payload = prediction_payload(prediction)?;
    let responses = session::request_agent(&[AgentRequest::RecordActionPrediction {
        task,
        prediction: ActionPrediction {
            invocation,
            action,
            adapter: ADAPTER.into(),
            payload,
        },
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::ActionPredictionRecorded) => {
            // Only once the agent took the prediction, as for a compilation.
            if let Some(record) =
                crate::rustc::build_script_run_record(mbx_cache_core::COMPILATION_RECORDED)
            {
                let _ = session::request_agent(&[record]);
            }
            Ok(())
        }
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent did not record the build-script prediction"),
    }
}

/// Serialize a prediction in the schema version that produced it.
///
/// A restored v1 prediction has no `default_package` field. Re-recording it
/// with the current Rust type would add that false field, turning it into an
/// invalid hybrid which the v1 decoder deliberately rejects on the next run.
fn prediction_payload(prediction: &Prediction) -> Result<String> {
    let mut payload = serde_json::to_value(prediction)?;
    if prediction.version == 1 {
        let object = payload.as_object_mut().ok_or_else(|| {
            jdx_err::err!("build-script prediction did not serialize to an object")
        })?;
        object.remove("default_package");
    }
    Ok(String::from_utf8(canonical_json(&payload)?)?)
}

/// Whether a directive hands the linker a path in the target directory that
/// is not inside `OUT_DIR`. Only `OUT_DIR` is restored on a hit, so a link path
/// elsewhere (rusty_v8 downloads its archive to `gn_out/obj`) would be replayed
/// pointing at nothing, and the script has to run again in every checkout.
/// `OUT_DIR` normalizes to its own placeholder, so any `${target` left in the
/// value is a path outside it, as is a `..` that climbs out of `OUT_DIR`.
fn links_outside_out_dir(directive: &str, mappings: &[PathMapping]) -> bool {
    let Some((name, value)) = directive.split_once('=') else {
        return false;
    };
    let links = name.starts_with("rustc-link-search")
        || name.starts_with("rustc-link-arg")
        || name.starts_with("rustc-cdylib-link-arg")
        || name == "rustc-flags";
    if !links {
        return false;
    }
    let value = normalize_environment_value(value, mappings);
    // Normalization is textual, so `${build_script_out_dir}/../native` still
    // reads as inside `OUT_DIR` while naming a sibling. Resolve parent
    // components lexically: a path rooted in `OUT_DIR` that stays below it is
    // restored, and any other `..` may leave the restored tree.
    //
    // A relative path is resolved by the linker from the build script's working
    // directory, which can place it in the target directory too.
    let bases = relative_bases();
    // The word after `-l` or `-framework` names a library, not a path.
    let mut names_library = false;
    let relative_in_target = {
        value.split(' ').any(|word| {
            let skip = std::mem::replace(
                &mut names_library,
                matches!(word, "-l" | "-framework" | "-weak_framework"),
            );
            !skip
                && word
                    .split(['=', ','])
                    .any(|token| relative_token_is_in_target(token, &bases, mappings))
        })
    };
    relative_in_target
        || value.contains("${target")
        || value.split([' ', '=', ',']).any(|token| {
            let rooted = token
                .strip_prefix("${build_script_out_dir")
                .and_then(|rest| rest.split_once('}'))
                .map(|(_, rest)| rest);
            let mut depth = 0_usize;
            for part in rooted.unwrap_or(token).split(['/', '\\']) {
                match part {
                    ".." if rooted.is_some() && depth > 0 => depth -= 1,
                    ".." => return true,
                    "" | "." => {}
                    _ => depth += 1,
                }
            }
            false
        })
}

/// The directories a relative link path may be resolved from: the build
/// script's working directory, and the workspace root that rustc runs in.
fn relative_bases() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    bases.extend(std::env::current_dir().ok());
    bases.extend(std::env::var_os(session::WORKSPACE_ROOT_ENV).map(PathBuf::from));
    bases
}

/// Whether a relative path argument lands in the target directory from any of
/// `bases` once its `.` and `..` components are resolved.
fn relative_token_is_in_target(token: &str, bases: &[PathBuf], mappings: &[PathMapping]) -> bool {
    // An attached `-L<path>` carries its path after the flag.
    let token = token.strip_prefix("-L").unwrap_or(token);
    let path = Path::new(token);
    if token.is_empty() || token.starts_with(['-', '$']) || !path.is_relative() {
        return false;
    }
    bases.iter().any(|base| {
        let mut resolved = PathBuf::new();
        for component in base.join(path).components() {
            match component {
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::CurDir => {}
                other => resolved.push(other),
            }
        }
        normalize_environment_value(&resolved.to_string_lossy(), mappings).contains("${target")
    })
}

/// Whether recorded output carries such a directive. Predictions stored before
/// this check existed can still resolve to one.
fn output_links_outside_out_dir(stdout: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    output_links_outside_out_dir_with(text, &build_script_mappings())
}

fn output_links_outside_out_dir_with(text: &str, mappings: &[PathMapping]) -> bool {
    text.lines()
        .filter_map(cargo_directive)
        .any(|directive| links_outside_out_dir(directive, mappings))
}

/// The directories a directive adds to the library search path.
fn link_search_paths(directive: &str) -> Vec<&str> {
    fn without_kind(value: &str) -> &str {
        match value.split_once('=') {
            Some(("all" | "crate" | "dependency" | "framework" | "native", path)) => path,
            _ => value,
        }
    }
    match directive.split_once('=') {
        Some(("rustc-link-search", value)) => vec![without_kind(value.trim_end())],
        Some(("rustc-flags", value)) => {
            let mut words = value.split_whitespace();
            let mut paths = Vec::new();
            while let Some(word) = words.next() {
                let path = match word.strip_prefix("-L") {
                    Some("") => words.next(),
                    attached => attached,
                };
                paths.extend(path.map(without_kind));
            }
            paths
        }
        _ => Vec::new(),
    }
}

/// The directive a line of build-script output holds, if any. Cargo trims the
/// line before looking for one.
fn cargo_directive(line: &str) -> Option<&str> {
    let line = line.trim();
    line.strip_prefix("cargo::")
        .or_else(|| line.strip_prefix("cargo:"))
}

/// The absolute link search directories outside `OUT_DIR` that `text` names,
/// spelled as the key names them. `OUT_DIR` is left out because a hit restores
/// it.
fn external_link_dirs(text: &str, mappings: &[PathMapping]) -> BTreeSet<String> {
    text.lines()
        .filter_map(cargo_directive)
        .flat_map(link_search_paths)
        .filter(|path| Path::new(path).is_absolute())
        .map(|path| normalize_environment_value(path, mappings))
        .filter(|path| !path.starts_with("${build_script_out_dir"))
        .collect()
}

fn output_names_missing_link_dir(stdout: &[u8], mappings: &[PathMapping]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    external_link_dirs(text, mappings).iter().any(|dir| {
        let dir = denormalize_output_text(dir.as_bytes(), mappings);
        !Path::new(&String::from_utf8_lossy(&dir).into_owned()).is_dir()
    })
}

/// The prediction for a run that printed `stdout` and `stderr`, with `commit`
/// checked out around the package (`None` when there is none).
fn parse_prediction(
    stdout: &[u8],
    stderr: &[u8],
    commit: Option<&str>,
) -> Result<Option<Prediction>> {
    let text = std::str::from_utf8(stdout).wrap_err("build-script stdout is not UTF-8")?;
    let mappings = build_script_mappings();
    let mut prediction = parse_prediction_with_mappings(text, &mappings, commit)?;
    if let Some(prediction) = &mut prediction
        && let Some(commit) = commit
    {
        prediction.head = prediction.head || embeds_commit(stderr, commit);
    }
    if let Some(prediction) = &mut prediction {
        let roots = embedded_root_needles(|name| std::env::var_os(name));
        for name in printed_checkouts(stdout, stderr, &roots, &mappings) {
            if !prediction.embedded_roots.iter().any(|root| root == name) {
                prediction.embedded_roots.push(name.into());
            }
        }
        prediction.portable_out_dir = prediction.embedded_roots.is_empty();
    }
    Ok(prediction)
}

fn parse_prediction_with_mappings(
    text: &str,
    mappings: &[PathMapping],
    commit: Option<&str>,
) -> Result<Option<Prediction>> {
    let mut inputs = BTreeSet::new();
    let mut environment = BTreeSet::new();
    for directive in text.lines().filter_map(cargo_directive) {
        if let Some(path) = directive.strip_prefix("rerun-if-changed=") {
            // Cargo treats the empty path as an always-rerun declaration. No
            // finite action key can preserve that contract.
            if path.is_empty() {
                return Ok(None);
            }
            let path = normalize_environment_value(path, mappings);
            // A generated file cannot also be an input to the execution that
            // generated it. Build scripts use this shape to make Cargo run
            // them every time (shadow-rs does so in release builds), and
            // publishing it under a key derived after execution makes two
            // different results contend for one local action. Preserve the
            // script's always-rerun contract instead of trying to cache it.
            if path.starts_with("${build_script_out_dir}")
                || path.starts_with("${build_script_out_dir:")
            {
                return Ok(None);
            }
            inputs.insert(path);
        } else if let Some(name) = directive.strip_prefix("rerun-if-env-changed=")
            && !name.is_empty()
        {
            environment.insert(name.to_string());
        } else if links_outside_out_dir(directive, mappings) {
            return Ok(None);
        }
    }
    let default_package = inputs.is_empty() && environment.is_empty();
    if default_package {
        // With no rerun directives Cargo treats the complete package source as
        // the build script's input. Keep that implicit declaration explicit in
        // the prediction so equivalent package trees can share the execution.
        inputs.insert("${build_script_manifest_dir}".into());
    }
    let (embedded_roots, out_dir_embeds_commit) = embedded_roots(commit)?;
    // With no commit checked out the script saw none, and a checkout that has
    // one must not reuse what it printed instead.
    let head =
        commit.is_none_or(|commit| out_dir_embeds_commit || embeds_commit(text.as_bytes(), commit));
    let link_dirs = external_link_dirs(text, mappings)
        .into_iter()
        .collect::<Vec<_>>();
    let version = if link_dirs.is_empty() { 5 } else { 6 };
    Ok(Some(Prediction {
        default_package,
        inputs: inputs.into_iter().collect(),
        environment: environment.into_iter().collect(),
        head,
        portable_out_dir: embedded_roots.is_empty(),
        embedded_roots,
        link_dirs,
        package_files: Vec::new(),
        version,
    }))
}

fn build_action(
    binary_action: &CacheDigest,
    prediction: &Prediction,
    head: &CheckoutHead,
) -> Result<Option<(Vec<u8>, CacheDigest)>> {
    let head = match (prediction.head, head) {
        (false, _) => None,
        (true, CheckoutHead::Read(commit)) => Some(commit.as_deref()),
        // The key needs the commit and it cannot be read.
        (true, CheckoutHead::Unreadable) => return Ok(None),
    };
    let working_dir = std::env::current_dir()?;
    let mappings = build_script_mappings();
    let mut inputs = BTreeMap::new();
    let mut checkout_local = false;
    for declared in &prediction.inputs {
        let resolved_name =
            String::from_utf8(denormalize_output_text(declared.as_bytes(), &mappings))
                .expect("denormalizing UTF-8 paths preserves UTF-8");
        let path = Path::new(&resolved_name);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            working_dir.join(path)
        };
        let excluded = if prediction.default_package {
            default_package_exclusions(&resolved)?
        } else {
            Vec::new()
        };
        let tree = InputTree::read(&resolved, &mappings, &excluded, &[], 0)?;
        // Cargo reruns a script on every build when it cannot stat an explicit
        // watch. Continued absence is not a stable execution input: the script
        // can rely on this contract to read state it cannot otherwise declare.
        // Check the tree used for the key itself, on lookups as well as stores,
        // so predictions cached before this guard cannot replay stale output.
        if tree.missing_root() || tree.blocked_by_file() {
            return Ok(None);
        }
        checkout_local = checkout_local || is_git_metadata(&resolved) || tree.holds_git_metadata();
        let state = tree.state(&mut |path| CacheDigest::blake3_file(path))?;
        inputs.insert(declared.clone(), state);
    }
    let environment = prediction
        .environment
        .iter()
        .map(|name| {
            let value = std::env::var_os(name)
                .map(|value| {
                    value
                        .into_string()
                        .map_err(|_| jdx_err::err!("environment input is not UTF-8: {name}"))
                })
                .transpose()?
                .map(|value| environment_digest(&value, &mappings));
            Ok((name.clone(), value))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let cargo_environment = cargo_environment(&mappings);
    let Some(dependency_paths) = dependency_path_states(&mappings) else {
        return Ok(None);
    };
    let link_dirs = prediction
        .link_dirs
        .iter()
        .map(|declared| {
            let resolved = denormalize_output_text(declared.as_bytes(), &mappings);
            let resolved =
                String::from_utf8(resolved).expect("denormalizing UTF-8 paths preserves UTF-8");
            (declared.as_str(), Path::new(&resolved).is_dir())
        })
        .collect::<BTreeMap<_, _>>();
    let mut package_files = BTreeMap::new();
    for name in &prediction.package_files {
        let package = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
        // Nor can a file that cannot be read be keyed.
        let Ok(Some(state)) = PackageFileState::read(&package, name, &mappings) else {
            return Ok(None);
        };
        package_files.insert(name.as_str(), state);
    }
    // Before version 4 a prediction only says whether the output embeds a
    // root, so any such result is keyed on the output directory.
    let out_dir_embedded = if prediction.version < 4 {
        !prediction.portable_out_dir
    } else {
        prediction
            .embedded_roots
            .iter()
            .any(|name| name == "OUT_DIR")
    };
    let mut embedded_roots = embedded_root_needles(|name| std::env::var_os(name))
        .into_iter()
        .filter(|(name, _)| {
            *name != "OUT_DIR" && prediction.embedded_roots.iter().any(|root| root == name)
        })
        .collect::<BTreeMap<_, _>>();
    // `out_dir` keys the literal path. Its short name depends on what was
    // created beside it, so the same path can get another one after a clean.
    if out_dir_embedded
        && let Some(short) = std::env::var_os("OUT_DIR")
            .and_then(|path| crate::util::short_spelling(Path::new(&path)))
    {
        embedded_roots.insert(
            "OUT_DIR",
            BTreeSet::from([short.to_string_lossy().into_owned()]),
        );
    }
    let out_dir = (out_dir_embedded || checkout_local)
        .then(|| std::env::var("OUT_DIR"))
        .transpose()?;
    let checkout = checkout_local
        .then(|| std::env::var("CARGO_MANIFEST_DIR"))
        .transpose()?;
    // Cargo always sets OUT_DIR for a script; without one there is no
    // profile to name.
    let profile = std::env::var_os("OUT_DIR")
        .map(|out_dir| execution_profile(Path::new(&out_dir), &mappings))
        .unwrap_or_default();
    let positions = checkout_positions(|name| std::env::var_os(name).map(PathBuf::from));
    let archive_timestamps = archive_timestamp_key();
    let host_cpu = if prediction
        .environment
        .iter()
        .map(String::as_str)
        .chain(["CARGO_ENCODED_RUSTFLAGS"])
        .filter_map(|name| std::env::var(name).ok())
        .any(|value| crate::host_cpu::selects_native(&value))
    {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        match crate::host_cpu::fingerprint(&rustc) {
            Ok(host_cpu) => Some(host_cpu),
            // The key needs the processor and it cannot be named.
            Err(_) => return Ok(None),
        }
    } else {
        None
    };
    let bytes = canonical_json(&Action {
        archive_dates: rewrites_archive_dates().then_some("brepro"),
        archive_timestamps: archive_timestamps.as_deref(),
        binary_action,
        cargo_environment: &cargo_environment,
        dependency_paths: &dependency_paths,
        checkout: checkout.as_deref(),
        embedded_roots: &embedded_roots,
        environment: &environment,
        head,
        host_cpu: host_cpu.as_deref(),
        inputs: &inputs,
        kind: ADAPTER,
        link_dirs: &link_dirs,
        out_dir: out_dir.as_deref(),
        package_files: &package_files,
        portability: PORTABILITY_VERSION,
        positions: &positions,
        profile: &profile,
        version: ACTION_SCHEMA_VERSION,
    })?;
    let digest = CacheDigest::blake3(&bytes);
    Ok(Some((bytes, digest)))
}

/// Cargo's build-script declarations also invalidate the package's rustc
/// compilations. Proc macros may read these paths without putting them in
/// dep-info, so the declarations must be hashed before any compilation lookup.
/// Read Cargo's recorded stdout, even when execution caching is disabled or
/// Cargo ran the build script outside mbx.
pub(crate) struct CompilationInputs {
    pub(crate) input: mbx_cache_rustc::ActionInput,
    /// Cargo's own `OUT_DIR`. The shim later points the process variable at a
    /// stable copy, so a declared `OUT_DIR` dependency has to read this value
    /// both when the key is taken and when it is verified.
    out_dir: PathBuf,
    manifest_dir: PathBuf,
    mappings: Vec<PathMapping>,
    implicit_package: bool,
    compiler_directories: Vec<PathBuf>,
    /// The compilation can run no proc macro, so a watched git file keys by
    /// its declared path alone. See [`cannot_run_proc_macro`].
    skip_git_metadata: bool,
}

impl CompilationInputs {
    /// Read only this package's declarations, ignoring an inherited OUT_DIR
    /// when a nested Cargo invocation compiles a package without a build script.
    pub(crate) fn for_package(
        out_dir: &Path,
        manifest_dir: &Path,
        skip_git_metadata: bool,
    ) -> Result<Option<Self>> {
        // Nested Cargo commands can inherit their caller's OUT_DIR. Cargo
        // replaces it for a package with a build script, but leaves it alone
        // for packages without one; those must not read the caller's inputs.
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(manifest_dir.join("Cargo.toml"))?)?;
        let has_script = match manifest
            .get("package")
            .and_then(|package| package.get("build"))
        {
            Some(toml::Value::Boolean(enabled)) => *enabled,
            Some(toml::Value::String(_)) => true,
            None => manifest_dir.join("build.rs").is_file(),
            Some(_) => bail!("unsupported Cargo build-script declaration"),
        };
        if has_script {
            Self::read(out_dir, manifest_dir, skip_git_metadata).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Capture Cargo's declarations using the session's shared content ledger.
    pub(crate) fn read(
        out_dir: &Path,
        manifest_dir: &Path,
        skip_git_metadata: bool,
    ) -> Result<Self> {
        Self::read_with_cache(
            out_dir,
            manifest_dir,
            session::file_digest_cache(),
            skip_git_metadata,
        )
    }

    /// Capture a compilation key with an explicit ledger, including all file
    /// contents, directory membership, symlink targets, and declared variables.
    fn read_with_cache(
        out_dir: &Path,
        manifest_dir: &Path,
        digests: &dyn FileDigestCache,
        skip_git_metadata: bool,
    ) -> Result<Self> {
        let unit = out_dir
            .parent()
            .ok_or_else(|| jdx_err::err!("OUT_DIR has no parent"))?;
        // Cargo 1.100 moved the recorded output from `output` to `run/stdout`.
        let output = if unit.join("run").is_dir() {
            unit.join("run/stdout")
        } else {
            unit.join("output")
        };
        let mappings = build_script_mappings_with_env(|name| match name {
            "OUT_DIR" => Some(out_dir.to_path_buf()),
            "CARGO_MANIFEST_DIR" => Some(manifest_dir.to_path_buf()),
            _ => std::env::var_os(name).map(PathBuf::from),
        });
        let mut inputs = Self {
            input: mbx_cache_rustc::ActionInput {
                path: output,
                digest: CacheDigest::blake3(&[]),
            },
            out_dir: out_dir.to_path_buf(),
            manifest_dir: manifest_dir.to_path_buf(),
            mappings,
            implicit_package: false,
            compiler_directories: [
                std::env::var_os(session::TARGET_DIR_ENV).map(PathBuf::from),
                // Also covers Cargo's separate build directory, and callers
                // without mbx's target-directory environment.
                out_dir.ancestors().nth(3).map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            .map(std::fs::canonicalize)
            .collect::<std::io::Result<_>>()?,
            skip_git_metadata,
        };
        (inputs.input.digest, inputs.implicit_package) = inputs.digest(digests)?;
        Ok(inputs)
    }

    /// Rebuild the declaration signature, rejecting explicit watches that
    /// include compiler outputs rather than silently excluding watched files.
    fn digest(&self, digests: &dyn FileDigestCache) -> Result<(CacheDigest, bool)> {
        let stdout = match std::fs::read_to_string(&self.input.path) {
            Ok(stdout) => stdout,
            // Cargo writes the record only after the script exits, so a probe
            // the script runs itself finds nothing yet.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(
                    mbx_cache_rustc::BypassReason::BuildScriptDeclarationsPending(
                        self.input.path.clone(),
                    )
                    .into(),
                );
            }
            Err(error) => {
                return Err(error).wrap_err("failed to read Cargo's build-script declarations");
            }
        };
        let mut inputs = BTreeMap::new();
        let mut environment = BTreeMap::new();
        // Declared git paths keyed by name alone. Never inside a package that
        // itself lives in git metadata, where every path would qualify.
        let mut path_only = BTreeMap::new();
        // The package's own location is checked as spelled and as resolved,
        // since Cargo keeps an alias to it in `CARGO_MANIFEST_DIR`. A location
        // that cannot be resolved keeps every content in the key.
        let may_skip = self.skip_git_metadata
            && !is_git_metadata(&self.manifest_dir)
            && std::fs::canonicalize(&self.manifest_dir).is_ok_and(|real| !is_git_metadata(&real));
        for line in stdout.lines() {
            let Some(directive) = line
                .strip_prefix("cargo::")
                .or_else(|| line.strip_prefix("cargo:"))
            else {
                continue;
            };
            if let Some(path) = directive.strip_prefix("rerun-if-changed=") {
                // An empty declaration asks Cargo to rerun every time. There
                // is no finite compilation key that preserves that contract.
                if path.is_empty() {
                    bail!("build script declares an always-changing input");
                }
                let tree = InputTree::read(
                    &self.manifest_dir.join(path),
                    &self.mappings,
                    &[],
                    &self.compiler_directories,
                    0,
                )?;
                let name = normalize_environment_value(path, &self.mappings);
                // A symlink below the path can reach an ordinary file outside git
                // metadata, which stays in the key by contents.
                if may_skip
                    && !tree.holds_symlink()
                    && resolves_to_git_metadata(&self.manifest_dir.join(path))
                {
                    // Cargo reruns a script on every build for a path through
                    // a file, so that case keeps failing as it always did.
                    if tree.blocked_by_file() {
                        bail!("build-script input runs through a file: {path}");
                    }
                    path_only.insert(name, tree.shape());
                } else {
                    inputs.insert(name, tree);
                }
            } else if let Some(name) = directive.strip_prefix("rerun-if-env-changed=")
                && !name.is_empty()
            {
                let value = if name == "OUT_DIR" {
                    Some(self.out_dir.as_os_str().to_owned())
                } else {
                    std::env::var_os(name)
                }
                .map(|value| {
                    value
                        .into_string()
                        .map_err(|_| jdx_err::err!("environment input is not UTF-8: {name}"))
                })
                .transpose()?
                // Cargo's `OUT_DIR` names the checkout; the placeholder lets
                // checkouts with the same declarations share a key.
                .map(|value| {
                    if name == "OUT_DIR" {
                        normalize_environment_value(&value, &self.mappings)
                    } else {
                        value
                    }
                });
                environment.insert(name, value);
            }
        }
        // A script that declares only skipped git paths still declared
        // something, so it is not the implicit package case.
        let implicit_package = inputs.is_empty() && environment.is_empty() && path_only.is_empty();
        if implicit_package {
            inputs.insert(
                "${build_script_manifest_dir}".into(),
                InputTree::read(
                    &self.manifest_dir,
                    &self.mappings,
                    &default_package_exclusions(&self.manifest_dir)?,
                    &[],
                    0,
                )?,
            );
        }
        // Cargo reruns the script on every build for a path through a file,
        // and a macro may read what lies behind it, a linked worktree's real
        // `HEAD`, which no key covers.
        if let Some((path, _)) = inputs.iter().find(|(_, tree)| tree.blocked_by_file()) {
            bail!("build-script input runs through a file: {path}");
        }
        let mut paths = BTreeSet::new();
        for tree in inputs.values() {
            tree.files(&mut paths);
        }
        let files = compilation_file_digests(paths, digests)?;
        let inputs = inputs
            .into_iter()
            .map(|(path, tree)| Ok((path, tree.state(&mut |path| Ok(files[path].clone()))?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        // Without skipped paths the key is the original pair, so cache entries
        // made before this rule stay valid.
        let digest = if path_only.is_empty() {
            CacheDigest::blake3(&canonical_json(&(inputs, environment))?)
        } else {
            CacheDigest::blake3(&canonical_json(&(inputs, environment, path_only))?)
        };
        Ok((digest, implicit_package))
    }

    /// Check the current bytes independently of any cached discovery digests.
    pub(crate) fn verify(&self) -> Result<()> {
        // Verify from disk even when the session ledger answered discovery.
        if self.digest(&NoFileDigestCache)?.0 != self.input.digest {
            if self.implicit_package {
                // The implicit tree can contain runtime state (including a
                // cache configured inside the package). Such a mutation
                // prevents publication, but does not invalidate rustc's local
                // result. Its actual dep-info inputs are checked separately.
                bail!("implicit build-script inputs changed during compilation");
            }
            return Err(mbx_cache_rustc::BypassReason::BuildScriptInputsChanged(
                self.input.path.clone(),
            )
            .into());
        }
        Ok(())
    }
}

/// Keep directory membership and symlink targets in the key while resolving
/// regular-file contents in one ledger request for the entire declared tree.
enum InputTree {
    Missing,
    BlockedByFile,
    File(PathBuf),
    Directory(BTreeMap<String, Self>),
    Symlink { target: String, referent: Box<Self> },
}

impl InputTree {
    /// Capture an input's shape, following symlinks and preserving missing paths.
    fn read(
        path: &Path,
        mappings: &[PathMapping],
        excluded: &[PathBuf],
        compiler_directories: &[PathBuf],
        symlink_depth: usize,
    ) -> Result<Self> {
        Self::read_at(
            path,
            mappings,
            excluded,
            compiler_directories,
            symlink_depth,
            true,
        )
    }

    /// Check output overlap at each declared root and symlink referent; ordinary
    /// descendants stay within the parent already checked.
    fn read_at(
        path: &Path,
        mappings: &[PathMapping],
        excluded: &[PathBuf],
        compiler_directories: &[PathBuf],
        symlink_depth: usize,
        check_overlap: bool,
    ) -> Result<Self> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            // A path through a file, such as another checkout's `.git/HEAD` read
            // from a linked worktree, where `.git` is a file. It is as absent as
            // a missing path, but kept apart from one in the key.
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return Ok(Self::BlockedByFile);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(if runs_through_a_file(path) {
                    Self::BlockedByFile
                } else {
                    Self::Missing
                });
            }
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            if symlink_depth >= 64 {
                bail!("declared build-script input contains a symlink cycle");
            }
            let target = std::fs::read_link(path)?;
            let resolved = path.parent().unwrap_or_else(|| Path::new("")).join(&target);
            return Ok(Self::Symlink {
                target: normalize_environment_value(&target.to_string_lossy(), mappings),
                referent: Box::new(Self::read(
                    &resolved,
                    mappings,
                    excluded,
                    compiler_directories,
                    symlink_depth + 1,
                )?),
            });
        }
        if check_overlap && !compiler_directories.is_empty() {
            let resolved = std::fs::canonicalize(path)?;
            if compiler_directories.iter().any(|directory| {
                resolved.starts_with(directory)
                    || (metadata.is_dir() && directory.starts_with(&resolved))
            }) {
                // Explicit watches must retain their complete meaning. Do not
                // omit target files a macro might read; run rustc uncached
                // instead of treating its own output writes as source edits.
                return Err(
                    mbx_cache_rustc::BypassReason::BuildScriptInputOverlapsOutputs(
                        path.to_path_buf(),
                    )
                    .into(),
                );
            }
        }
        if metadata.is_file() {
            return Ok(Self::File(path.to_path_buf()));
        }
        if metadata.is_dir() {
            let children = std::fs::read_dir(path)?
                .map(|entry| {
                    let entry = entry?;
                    if excluded.iter().any(|excluded| entry.path() == *excluded) {
                        return Ok(None);
                    }
                    Ok(Some((
                        entry.file_name().to_string_lossy().into_owned(),
                        // A child's ordinary path cannot reach outside its
                        // checked parent. Symlink referents are checked anew.
                        Self::read_at(
                            &entry.path(),
                            mappings,
                            excluded,
                            compiler_directories,
                            symlink_depth,
                            false,
                        )?,
                    )))
                })
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            return Ok(Self::Directory(children));
        }
        bail!(
            "declared build-script input is not a file or directory: {}",
            path.display()
        )
    }

    /// Whether any entry in the tree is a symlink.
    fn holds_symlink(&self) -> bool {
        match self {
            Self::Symlink { .. } => true,
            Self::Directory(children) => children.values().any(Self::holds_symlink),
            Self::Missing | Self::BlockedByFile | Self::File(_) => false,
        }
    }

    /// What kind of thing the root is, for a key that leaves out contents.
    fn shape(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::BlockedByFile => "blocked",
            Self::File(_) => "file",
            Self::Directory(_) => "directory",
            Self::Symlink { referent, .. } => referent.shape(),
        }
    }

    /// Whether the watched root is absent, including a dangling symlink.
    /// Missing descendants of an existing directory are not explicit watches.
    fn missing_root(&self) -> bool {
        match self {
            Self::Missing => true,
            Self::Symlink { referent, .. } => referent.missing_root(),
            Self::BlockedByFile | Self::File(_) | Self::Directory(_) => false,
        }
    }

    /// Whether some path in the tree runs through a regular file.
    fn blocked_by_file(&self) -> bool {
        match self {
            Self::BlockedByFile => true,
            Self::Missing | Self::File(_) => false,
            Self::Directory(children) => children.values().any(Self::blocked_by_file),
            Self::Symlink { referent, .. } => referent.blocked_by_file(),
        }
    }

    /// Whether a declared directory holds git metadata, by the signs
    /// [`is_git_metadata`] looks for above a path: a `.git` entry, or `HEAD`
    /// beside `objects` and `refs`. A script watching it can read one
    /// checkout's `HEAD` among the others it holds. A `.git` file counts too:
    /// a linked worktree's or a submodule's can point elsewhere by a relative
    /// path that reads the same in every checkout.
    fn holds_git_metadata(&self) -> bool {
        match self {
            Self::Directory(children) => {
                matches!(
                    children.get(".git"),
                    Some(Self::Directory(_) | Self::File(_) | Self::Symlink { .. })
                ) || (matches!(children.get("HEAD"), Some(Self::File(_)))
                    && matches!(children.get("objects"), Some(Self::Directory(_)))
                    && matches!(children.get("refs"), Some(Self::Directory(_))))
                    || children.values().any(Self::holds_git_metadata)
            }
            Self::Symlink { referent, .. } => referent.holds_git_metadata(),
            Self::Missing | Self::BlockedByFile | Self::File(_) => false,
        }
    }

    /// Collect regular files across declarations for one batched ledger lookup.
    fn files(&self, paths: &mut BTreeSet<PathBuf>) {
        match self {
            Self::Missing | Self::BlockedByFile => {}
            Self::File(path) => {
                paths.insert(path.clone());
            }
            Self::Directory(children) => {
                for child in children.values() {
                    child.files(paths);
                }
            }
            Self::Symlink { referent, .. } => referent.files(paths),
        }
    }

    /// Hash the captured tree using the caller's strategy for regular files.
    fn state(
        self,
        digest_file: &mut impl FnMut(&Path) -> Result<CacheDigest>,
    ) -> Result<InputState> {
        Ok(match self {
            Self::Missing => InputState::Missing,
            Self::BlockedByFile => InputState::BlockedByFile,
            Self::File(path) => InputState::File {
                digest: digest_file(&path)?,
            },
            Self::Directory(children) => InputState::Directory {
                digest: CacheDigest::blake3(&canonical_json(
                    &children
                        .into_iter()
                        .map(|(name, tree)| Ok((name, tree.state(digest_file)?)))
                        .collect::<Result<BTreeMap<_, _>>>()?,
                )?),
            },
            Self::Symlink { target, referent } => InputState::Symlink {
                target,
                referent: Box::new(referent.state(digest_file)?),
            },
        })
    }
}

/// Reuse only digests whose file identities still match; validate and publish
/// misses under the same content scope used by rustc's dep-info inputs.
pub(crate) fn compilation_file_digests(
    paths: BTreeSet<PathBuf>,
    digests: &dyn FileDigestCache,
) -> Result<BTreeMap<PathBuf, CacheDigest>> {
    let identified = paths
        .into_iter()
        .map(|path| {
            let identity = FileIdentity::for_digest_cache(&path, &std::fs::metadata(&path)?)?;
            Ok((path, identity))
        })
        .collect::<Result<Vec<_>>>()?;
    let queries = identified
        .iter()
        .filter_map(|(_, identity)| identity.clone())
        .collect::<Vec<_>>();
    let mut resolved = digests
        .resolve(FileDigestScope::Content, &queries)
        .into_iter();
    let mut files = BTreeMap::new();
    let mut fresh = Vec::new();
    for (path, identity) in identified {
        let cached = identity
            .as_ref()
            .and_then(|identity| match resolved.next() {
                Some(FileDigestResolution::Digest(digest))
                    if identity.len == digest.size
                        && identity.still_describes().unwrap_or(false) =>
                {
                    Some(digest)
                }
                _ => None,
            });
        let digest = if let Some(digest) = cached {
            digest
        } else if let Some(observed) = digest_file_validated(FileDigestScope::Content, &path)? {
            let digest = observed
                .resolution
                .into_digest()
                .ok_or_else(|| jdx_err::err!("content digest resolution returned no digest"))?;
            if let Some(file) = observed.cache_identity
                && file.len == digest.size
            {
                fresh.push(RecordedFileDigest {
                    file,
                    digest: digest.clone(),
                });
            }
            digest
        } else {
            digest_file(FileDigestScope::Content, &path)?
                .into_digest()
                .ok_or_else(|| jdx_err::err!("content digest resolution returned no digest"))?
        };
        files.insert(path, digest);
    }
    digests.record(FileDigestScope::Content, fresh);
    Ok(files)
}

/// Hash all files in an explicit build-script execution input without exclusions.
#[cfg(test)]
fn input_state(path: &Path, mappings: &[PathMapping]) -> Result<InputState> {
    input_state_at(path, mappings, &[], 0)
}

/// Whether a watched input is a checkout's git metadata, as a script that
/// bakes in the commit watches `HEAD` and the branch it names.
///
/// What it read there belongs to one checkout: a linked worktree keeps its own
/// `HEAD` under the shared git directory, at a path every other checkout can
/// read, so a result keyed on those files alone would restore one worktree's
/// commit into another. A git directory is recognized by its contents, since a
/// bare repository or a separate git directory need not be called `.git`, and
/// by a `.git` component, since in a linked worktree that is a file. Decided
/// whenever a key is built rather than recorded in the prediction, so it also
/// holds for predictions published before it.
fn is_git_metadata(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == ".git")
        || path.ancestors().any(|directory| {
            directory.join("HEAD").is_file()
                && directory.join("objects").is_dir()
                && directory.join("refs").is_dir()
        })
}

/// Whether a declared path lies inside a `.git` entry by its spelling and by
/// where it actually resolves, deliberately narrower than [`is_git_metadata`],
/// whose bare-repository shape also matches ordinary fixture directories, so `.git/../data.txt` or a symlink out of a `.git`
/// directory keeps its contents in the key. A path that cannot be resolved
/// is not skipped.
fn resolves_to_git_metadata(path: &Path) -> bool {
    let has_dot_git = |path: &Path| {
        path.components()
            .any(|component| component.as_os_str() == ".git")
    };
    has_dot_git(path)
        && std::fs::canonicalize(path).is_ok_and(|real| has_dot_git(&real))
        && !symlink_from_dot_git(path)
}

/// Whether the `.git` component or any component below it is a symlink, so a
/// link in the middle of a watched path cannot lead out of git metadata.
fn symlink_from_dot_git(path: &Path) -> bool {
    let mut prefix = PathBuf::new();
    let mut inside = false;
    for component in path.components() {
        prefix.push(component);
        inside = inside || component.as_os_str() == ".git";
        if inside && std::fs::symlink_metadata(&prefix).is_ok_and(|metadata| metadata.is_symlink())
        {
            return true;
        }
    }
    false
}

/// Whether a rustc invocation can run no proc macro, so nothing it executes
/// can read a watched git file that dep-info does not record.
///
/// All of these must hold: no `--extern` at all (an ordinary rlib can
/// re-export a proc macro); no `-L` path rustc loads crates from, so only
/// `dependency=`, `native=` and `framework=` (a plain, `all=` or `crate=` path
/// lets `extern crate` find a proc macro); and an explicit crate type list of
/// only `lib` and `rlib`, since a linked output can name a watched file in a
/// link argument; and no `--sysroot`, whose libraries can include a proc
/// macro. Anything this cannot read with certainty counts as capable.
pub(crate) fn cannot_run_proc_macro(arguments: &[OsString]) -> bool {
    let mut crate_types = 0;
    let mut index = 0;
    while index < arguments.len() {
        let Some(argument) = arguments[index].to_str() else {
            return false;
        };
        index += 1;
        let mut value = |inline: Option<&str>| -> Option<String> {
            match inline {
                Some(value) => Some(value.to_owned()),
                None => {
                    let next = arguments.get(index)?.to_str()?.to_owned();
                    index += 1;
                    Some(next)
                }
            }
        };
        if argument == "--extern" || argument.starts_with("--extern=") {
            return false;
        } else if argument == "--sysroot" || argument.starts_with("--sysroot=") {
            // A custom sysroot can hold a proc macro rustc loads by name.
            return false;
        } else if argument.starts_with('@') {
            // An argument file that was not expanded may hold anything.
            return false;
        } else if argument.starts_with("-L") {
            let inline = (argument.len() > 2).then(|| &argument[2..]);
            let Some(search) = value(inline) else {
                return false;
            };
            let allowed = search
                .split_once('=')
                .is_some_and(|(kind, _)| matches!(kind, "dependency" | "native" | "framework"));
            if !allowed {
                return false;
            }
        } else if argument == "--crate-type" || argument.starts_with("--crate-type=") {
            let inline = argument.strip_prefix("--crate-type=");
            let Some(types) = value(inline) else {
                return false;
            };
            for kind in types.split(',') {
                if !matches!(kind, "lib" | "rlib") {
                    return false;
                }
                crate_types += 1;
            }
        }
    }
    crate_types > 0
}

/// Whether the nearest existing ancestor of a missing path is not a directory.
///
/// Unix reports such a path as "not a directory", but Windows reports it as
/// not found, the same as any missing path.
fn runs_through_a_file(path: &Path) -> bool {
    for ancestor in path.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(metadata) => return !metadata.is_dir(),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Hash Cargo's implicit package input while omitting package build directories.
#[cfg(test)]
fn package_input_state(path: &Path, mappings: &[PathMapping]) -> Result<InputState> {
    let excluded = default_package_exclusions(path)?;
    input_state_at(path, mappings, &excluded, 0)
}

/// What Cargo's package-wide default input leaves out of `package`.
pub(crate) fn default_package_exclusions(package: &Path) -> Result<Vec<PathBuf>> {
    let mut excluded = vec![package.join(".git"), package.join("target")];
    if let Some(target) = std::env::var_os(session::TARGET_DIR_ENV) {
        let target = std::path::absolute(target)?;
        if target.starts_with(package) {
            excluded.push(target);
        }
    }
    Ok(excluded)
}

/// Preserve the execution adapter's direct content reads using the same tree
/// representation as compilation-input discovery.
#[cfg(test)]
fn input_state_at(
    path: &Path,
    mappings: &[PathMapping],
    excluded: &[PathBuf],
    symlink_depth: usize,
) -> Result<InputState> {
    InputTree::read(path, mappings, excluded, &[], symlink_depth)?
        .state(&mut |path| CacheDigest::blake3_file(path))
}

/// The moment a run starts, as the file system's own clock reports it.
///
/// File times come from a clock that can lag the one `SystemTime` reads by a
/// tick or more, so comparing the two misjudges a write made in the first
/// moments of a run or an input edited just before it. A file created now
/// carries the time any write from here on will carry or exceed. The earlier of
/// that and the process clock is used, so a file system whose clock runs ahead
/// of this machine's (a network mount, say) cannot push the start past a write.
/// Falls back to the process clock when no file can be made.
fn run_start_stamp() -> SystemTime {
    let now = SystemTime::now();
    let stamp = std::env::var_os("OUT_DIR").and_then(|out_dir| {
        let path = Path::new(&out_dir).join(format!(".mbx-run-start-{}", std::process::id()));
        std::fs::write(&path, b"").ok()?;
        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let _ = std::fs::remove_file(&path);
        modified
    });
    stamp.map_or(now, |stamp| stamp.min(now))
}

/// Whether anything a prediction declares as an input was modified at or after
/// `started`.
fn declared_inputs_changed_since(prediction: &Prediction, started: SystemTime) -> Result<bool> {
    let since = started;
    let mappings = build_script_mappings();
    let working_dir = std::env::current_dir()?;
    for declared in &prediction.inputs {
        let resolved_name =
            String::from_utf8(denormalize_output_text(declared.as_bytes(), &mappings))
                .expect("denormalizing UTF-8 paths preserves UTF-8");
        let path = working_dir.join(resolved_name);
        let excluded = if prediction.default_package {
            default_package_exclusions(&path)?
        } else {
            Vec::new()
        };
        if modified_since(&path, &excluded, since, 0)? {
            return Ok(true);
        }
    }
    for path in dependency_paths(|name| std::env::var_os(name), std::env::vars_os()) {
        if modified_since(&path, &dependency_path_exclusions(&path)?, since, 0)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn modified_since(
    path: &Path,
    excluded: &[PathBuf],
    since: SystemTime,
    symlink_depth: usize,
) -> Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A missing input may have been there when the script started.
            // Removing it changed its parent directory.
            // Look at the nearest directory that still exists, following a
            // link: unlinking through one changes the directory it points to.
            // A link that was replaced during the run shows in its own time.
            for ancestor in path.ancestors().skip(1) {
                match std::fs::symlink_metadata(ancestor) {
                    Ok(own) => {
                        // A link whose target is gone cannot say what happened
                        // to it, so count it as a change.
                        let Ok(target) = std::fs::metadata(ancestor) else {
                            return Ok(true);
                        };
                        return Ok(own.modified()? >= since || target.modified()? >= since);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.modified()? >= since {
        return Ok(true);
    }
    if metadata.file_type().is_symlink() {
        if symlink_depth >= 64 {
            return Ok(false);
        }
        let target = std::fs::read_link(path)?;
        let resolved = path.parent().unwrap_or_else(|| Path::new("")).join(target);
        return modified_since(&resolved, excluded, since, symlink_depth + 1);
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if !excluded.iter().any(|excluded| entry.path() == *excluded)
                && modified_since(&entry.path(), excluded, since, symlink_depth)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The roots whose paths an output may embed, named by the variables that
/// hold them. Each has its own placeholder in the cached directives.
const EMBEDDABLE_ROOTS: [&str; 5] = [
    "OUT_DIR",
    "CARGO_MANIFEST_DIR",
    session::WORKSPACE_ROOT_ENV,
    session::TARGET_DIR_ENV,
    "CARGO_HOME",
];

/// The checkouts a build script may read outside its workspace, as predictions
/// name them. No variable holds them; see [`checkout_roots`]. Unlike the other
/// roots they have no placeholder, so a result that names one, in a file or in
/// what it printed, is keyed on the checkout's path.
const CHECKOUT_ROOTS: [&str; 2] = ["workspace_checkout", "package_checkout"];

/// The checkouts around the workspace and the package, where they reach
/// past both. A Cargo workspace in a subfolder of its repository can have
/// scripts that name files elsewhere in that repository, and such a path
/// belongs to one checkout as much as a path into the workspace does.
fn checkout_roots(
    environment: impl Fn(&str) -> Option<PathBuf>,
) -> Vec<(&'static str, BTreeSet<PathBuf>)> {
    // Each as given and as resolved: a workspace reached through a symlink
    // lies in the checkout around the link and in the one it points into.
    let known = [session::WORKSPACE_ROOT_ENV, "CARGO_MANIFEST_DIR"].map(|name| {
        let given = environment(name).filter(|root| root.is_absolute());
        let resolved = given.as_deref().and_then(plain_canonical);
        given.into_iter().chain(resolved).collect::<BTreeSet<_>>()
    });
    let mut seen = BTreeSet::new();
    CHECKOUT_ROOTS
        .into_iter()
        .zip(&known)
        .filter_map(|(name, starts)| {
            let checkouts = starts
                .iter()
                .flat_map(|start| enclosing_checkouts(start))
                .filter(|checkout| {
                    !known
                        .iter()
                        .flatten()
                        .any(|root| checkout.starts_with(root))
                })
                .filter(|checkout| seen.insert(checkout.clone()))
                .collect::<BTreeSet<_>>();
            (!checkouts.is_empty()).then_some((name, checkouts))
        })
        .collect()
}

/// Where the package sits below the outermost checkout [`enclosing_checkouts`]
/// finds for it, and where the workspace does if that checkout holds both.
/// Each is spelled with `/`, for the path as given and as resolved.
///
/// A script that climbs out of its checkout prints a path nothing here can
/// recognise. The same package or workspace deeper in another repository,
/// where the same climb stays inside, must not reuse that result. Every
/// checkout of one repository has them in the same place. A dependency kept
/// elsewhere does not depend on the workspace's place, so workspaces of any
/// layout share its result. One that Cargo downloaded has no position at all,
/// even where a checkout, such as a home directory kept in git, holds both. A
/// local package below `CARGO_HOME` has one like any other.
fn checkout_positions(
    environment: impl Fn(&str) -> Option<PathBuf>,
) -> BTreeMap<&'static str, BTreeSet<String>> {
    let located = |name: &str| {
        let given = environment(name).filter(|path| path.is_absolute());
        let resolved = given.as_deref().and_then(plain_canonical);
        given
            .into_iter()
            .chain(resolved)
            .filter_map(|path| Some((enclosing_checkouts(&path).pop()?, path)))
            .collect::<Vec<_>>()
    };
    let positions = |located: &[(PathBuf, PathBuf)]| {
        located
            .iter()
            .filter_map(|(checkout, path)| {
                let parts = path
                    .strip_prefix(checkout)
                    .ok()?
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                Some(parts.join("/"))
            })
            .collect::<BTreeSet<_>>()
    };
    let package = located("CARGO_MANIFEST_DIR");
    let downloads = cargo_home(&environment)
        .into_iter()
        .flat_map(|home| ["registry", "git"].map(|name| home.join(name)))
        .flat_map(|downloads| plain_canonical(&downloads).into_iter().chain([downloads]))
        .collect::<Vec<_>>();
    let shared = package
        .iter()
        .any(|(_, path)| downloads.iter().any(|root| path.starts_with(root)));
    if shared {
        return BTreeMap::new();
    }
    let workspace = located(session::WORKSPACE_ROOT_ENV);
    let together = workspace
        .iter()
        .any(|(checkout, _)| package.iter().any(|(other, _)| other == checkout));
    [
        ("package", positions(&package)),
        (
            "workspace",
            if together {
                positions(&workspace)
            } else {
                BTreeSet::new()
            },
        ),
    ]
    .into_iter()
    .filter(|(_, positions)| !positions.is_empty())
    .collect()
}

/// `path` with its symlinks resolved, without the prefix Windows adds.
fn plain_canonical(path: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    let plain = resolved.to_str().and_then(without_verbatim_prefix);
    Some(plain.map_or(resolved, PathBuf::from))
}

/// The root of the checkout that holds `start`, under any version control
/// [`crate::util::is_checkout_root`] knows, and for a git submodule also that
/// of the project it is part of.
fn enclosing_checkouts(start: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for directory in start.ancestors() {
        // Every path is below the filesystem root, so it tells nothing.
        if directory.parent().is_none() {
            break;
        }
        if !crate::util::is_checkout_root(directory) {
            continue;
        }
        found.push(directory.to_path_buf());
        // A linked worktree's git directory names the one it shares. Any other
        // `.git` file may be a submodule's. For a repository that only keeps
        // its git directory elsewhere, the outer checkout is one more path to
        // look for, and its own root still tells it apart.
        let may_be_submodule = directory.join(".git").is_file()
            && find_git_dir(directory)
                .is_ok_and(|git| git.is_some_and(|git| !git.join("commondir").exists()));
        if !may_be_submodule {
            break;
        }
    }
    found
}

/// A Windows verbatim path as most programs write it: `\\?\C:\work` as
/// `C:\work`, and `\\?\UNC\server\share` as `\\server\share`. `canonicalize`
/// returns the verbatim form there, which a script may well strip.
pub(crate) fn without_verbatim_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    (rest.as_bytes().get(1) == Some(&b':')).then(|| rest.to_string())
}

/// Each set root with its spellings: the value as given and, where it
/// differs, the symlink-resolved path a script gets from `canonicalize`, with
/// and without the prefix Windows puts on it, each also by its 8.3 short name.
///
/// The managed target directory is a symlink, so a script that canonicalizes a
/// path under `OUT_DIR` writes the resolved spelling, which names the managed
/// target rather than the checkout. Searching only for the spelling in the
/// environment would call that output portable and restore it, still naming
/// the checkout that produced it, into another.
fn embedded_root_needles(
    environment: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, BTreeSet<String>)> {
    let spellings = |value: &OsString| {
        let mut needles = BTreeSet::new();
        if let Ok(resolved) = std::fs::canonicalize(value) {
            let resolved = resolved.to_string_lossy().into_owned();
            needles.extend(without_verbatim_prefix(&resolved));
            needles.insert(resolved);
        }
        needles.insert(value.to_string_lossy().into_owned());
        let short = needles
            .iter()
            .filter_map(|needle| crate::util::short_spelling(Path::new(needle)))
            .map(|short| short.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        needles.extend(short);
        needles
    };
    let checkouts = checkout_roots(|name| environment(name).map(PathBuf::from));
    EMBEDDABLE_ROOTS
        .into_iter()
        .filter_map(|name| Some((name, environment(name)?)))
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name, spellings(&value)))
        .chain(checkouts.into_iter().map(|(name, roots)| {
            let needles = roots
                .into_iter()
                .flat_map(|root| spellings(&root.into_os_string()))
                .collect();
            (name, needles)
        }))
        .collect()
}

/// The checkouts whose paths a script printed, other than those below a root
/// that has a placeholder.
fn printed_checkouts(
    stdout: &[u8],
    stderr: &[u8],
    roots: &[(&'static str, BTreeSet<String>)],
    mappings: &[PathMapping],
) -> Vec<&'static str> {
    roots
        .iter()
        .filter(|(name, _)| CHECKOUT_ROOTS.contains(name))
        .filter(|(_, needles)| {
            let paths = needles.iter().cloned().collect::<Vec<_>>();
            // A root at the checkout's own path, such as a `CARGO_HOME` that
            // other checkouts share, would hide the paths looked for here.
            let is_checkout =
                |root: &Path| root.to_str().is_some_and(|root| needles.contains(root));
            let mappings = mappings
                .iter()
                .filter(|mapping| {
                    !is_checkout(&mapping.root)
                        && !mapping
                            .root
                            .canonicalize()
                            .is_ok_and(|root| is_checkout(&root))
                })
                .cloned()
                .collect::<Vec<_>>();
            [stdout, stderr]
                .into_iter()
                .any(|stream| names_unmapped_path(stream, &mappings, &paths))
        })
        .map(|(name, _)| *name)
        .collect()
}

/// The roots whose paths appear in the output tree, in a file or a symlink
/// target, and whether `commit` appears there too. The roots are empty when
/// the tree is portable to any location.
fn embedded_roots(commit: Option<&str>) -> Result<(Vec<String>, bool)> {
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return Ok((vec!["OUT_DIR".into()], false));
    };
    let roots = embedded_root_needles(|name| std::env::var_os(name));
    let root = PathBuf::from(&out_dir);
    if !root.is_dir() {
        return Ok((Vec::new(), false));
    }
    search_output_tree(&root, &roots, commit)
}

/// Search the tree at `root` for each root's spellings and for `commit`. A
/// commit also counts in an entry's name, since a restore recreates the names
/// a run chose; a root's path cannot fit in one name.
fn search_output_tree(
    root: &Path,
    roots: &[(&'static str, BTreeSet<String>)],
    commit: Option<&str>,
) -> Result<(Vec<String>, bool)> {
    // A script writes a path however its format does: `{:?}` doubles every
    // Windows separator and writes a control character as `\u{1b}`, and some
    // write forward slashes. The action key keeps
    // the unescaped spellings, so these are only searched for.
    let written = roots
        .iter()
        .map(|(name, needles)| {
            let written = needles
                .iter()
                .flat_map(|needle| {
                    let debug = format!("{needle:?}");
                    written_spellings(needle)
                        .into_iter()
                        .map(|(spelling, _)| spelling)
                        .chain([debug[1..debug.len() - 1].to_string()])
                })
                .collect::<BTreeSet<_>>();
            (*name, written)
        })
        .collect::<Vec<_>>();
    let mut found = BTreeSet::new();
    let mut found_commit = false;
    let mut search = |haystack: &[u8]| {
        // Such an output may name any of them, and the commit.
        if crate::embedded_text::may_hide_text(haystack) {
            found.extend(written.iter().map(|(name, _)| *name));
            found_commit |= commit.is_some();
        }
        if let Some(commit) = commit
            && !found_commit
        {
            found_commit = embeds_commit(haystack, commit);
        }
        // `lib.exe` records the path an object was given by, which for
        // `aws-lc-sys` is a short name. A linker only labels the member with
        // it, so it does not tie the archive to this checkout.
        let labels = crate::ar::long_names(haystack).unwrap_or(0..0);
        let names = |needle: &str| {
            let find = |text: &[u8]| crate::embedded_text::contains(text, needle);
            if has_numbered_short_name(needle.as_bytes()) {
                find(&haystack[..labels.start]) || find(&haystack[labels.end..])
            } else {
                find(haystack)
            }
        };
        for (name, needles) in &written {
            if !found.contains(name) && needles.iter().any(|needle| names(needle)) {
                found.insert(*name);
            }
        }
    };
    let mut named_commit = false;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if let Some(commit) = commit
                && !named_commit
            {
                named_commit = embeds_commit(entry.file_name().as_encoded_bytes(), commit);
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                let target = std::fs::read_link(entry.path())?;
                search(target.to_string_lossy().as_bytes());
            }
        }
    }
    for path in walk_files(root)? {
        search(&std::fs::read(path)?);
    }
    Ok((
        found.into_iter().map(String::from).collect(),
        found_commit || named_commit,
    ))
}

/// The fewest leading characters of a commit id that count as naming it, the
/// length `git rev-parse --short` starts from.
const COMMIT_ABBREVIATION: usize = 7;

/// Whether `haystack` names `commit`, in full or by an abbreviation of at
/// least [`COMMIT_ABBREVIATION`] characters, in either case.
///
/// Any occurrence counts, whatever surrounds it: `git describe` puts a `g`
/// before the abbreviation, and a format may run it into other text. Missing
/// an embedded commit would replay a stale one, while a chance match only
/// keys the result on the commit, so the search errs towards matching.
fn embeds_commit(haystack: &[u8], commit: &str) -> bool {
    let Some(prefix) = commit.get(..COMMIT_ABBREVIATION) else {
        return false;
    };
    [prefix.to_ascii_lowercase(), prefix.to_ascii_uppercase()]
        .iter()
        .any(|needle| crate::embedded_text::contains(haystack, needle))
}

/// The commit checked out where a build script runs, as `git rev-parse HEAD`
/// in its working directory would report it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckoutHead {
    /// The commit id, or `None` outside a repository or on a branch with no
    /// commit yet.
    Read(Option<String>),
    /// A commit that may be there but could not be read: mbx's own read of
    /// git's files did not settle it, and `git` could not be run or failed
    /// for a reason other than finding no repository or no commit. A script
    /// may still read the commit another way, so its result is not stored.
    Unreadable,
}

/// Read the commit checked out around the build script's working directory.
///
/// Git's own files answer for an ordinary checkout or linked worktree, at
/// the cost of a few small reads. Anything they cannot settle, such as a
/// reference format mbx does not read, is asked of `git`, which is what a
/// script would run. So is a repository the environment relocates: the
/// script inherits those variables, and its `git` follows them. When `git`
/// cannot answer either, or `GIT_DIR` sends it past a checkout on disk to a
/// place with no commit, the commit is [`CheckoutHead::Unreadable`].
fn checkout_head() -> CheckoutHead {
    let Ok(working_dir) = std::env::current_dir() else {
        return CheckoutHead::Unreadable;
    };
    if GIT_LOCATION_ENV
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    {
        let told = git_rev_parse_head(&working_dir);
        let named = std::env::var_os("GIT_DIR").is_some_and(|value| !value.is_empty());
        return if named {
            head_where_git_dir_is_named(told, &working_dir)
        } else {
            told
        };
    }
    let git_dir = match find_git_dir(&working_dir) {
        Ok(git_dir) => git_dir,
        Err(()) => return git_rev_parse_head(&working_dir),
    };
    let Some(git_dir) = git_dir else {
        return CheckoutHead::Read(None);
    };
    match read_head_commit(&git_dir) {
        Some(commit) => CheckoutHead::Read(Some(commit)),
        None => git_rev_parse_head(&working_dir),
    }
}

/// What `git` answered where `GIT_DIR` names the repository, set against the
/// checkout on disk.
///
/// `GIT_DIR` keeps `git` from searching, so its finding no commit there says
/// nothing of a checkout around `working_dir`. A script that reads git's
/// files itself, or through a library that does not follow the variable,
/// still reads that checkout's commit, so the commit is unknown.
fn head_where_git_dir_is_named(told: CheckoutHead, working_dir: &Path) -> CheckoutHead {
    if told == CheckoutHead::Read(None) && find_git_dir(working_dir) != Ok(None) {
        CheckoutHead::Unreadable
    } else {
        told
    }
}

/// The variables that move where `git` finds a repository or its references,
/// past what [`find_git_dir`] and [`read_head_commit`] model.
const GIT_LOCATION_ENV: [&str; 5] = [
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_WORK_TREE",
];

/// The git directory of the nearest checkout enclosing `start`: a `.git`
/// directory, or the one a linked worktree's `.git` file points at. `Err`
/// for a `.git` file that names none.
fn find_git_dir(start: &Path) -> std::result::Result<Option<PathBuf>, ()> {
    for directory in start.ancestors() {
        let dot_git = directory.join(".git");
        let Ok(metadata) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if metadata.is_dir() {
            return Ok(Some(dot_git));
        }
        let contents = std::fs::read_to_string(&dot_git).map_err(|_| ())?;
        let target = contents
            .strip_prefix("gitdir:")
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .ok_or(())?;
        return Ok(Some(directory.join(target)));
    }
    Ok(None)
}

/// The commit `git_dir`'s `HEAD` resolves to through loose or packed
/// references, or `None` when these files do not settle it.
fn read_head_commit(git_dir: &Path) -> Option<String> {
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim()),
        Err(_) => git_dir.to_path_buf(),
    };
    let mut value = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    // Follow a short chain of symbolic references, as git does.
    for _ in 0..5 {
        let trimmed = value.trim();
        let Some(name) = trimmed.strip_prefix("ref:").map(str::trim) else {
            return is_commit_id(trimmed).then(|| trimmed.to_ascii_lowercase());
        };
        if !name.starts_with("refs/") || name.split('/').any(|part| part == "..") {
            return None;
        }
        value = match std::fs::read_to_string(common_dir.join(name)) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return packed_reference(&common_dir, name);
            }
            Err(_) => return None,
        };
    }
    None
}

/// The commit `packed-refs` records for `name`.
fn packed_reference(common_dir: &Path, name: &str) -> Option<String> {
    let packed = std::fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (commit, reference) = line.split_once(' ')?;
        (reference == name && is_commit_id(commit)).then(|| commit.to_ascii_lowercase())
    })
}

/// A full SHA-1 or SHA-256 object id.
fn is_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Ask `git` for the commit, in the environment the script itself runs in.
///
/// There is no commit for a script to read when `git` finds no repository,
/// or finds one whose `HEAD` names no commit. Every other failure leaves the
/// commit unknown: `git` refusing a repository another user owns, or one
/// whose format or configuration it rejects, does not stop a script that
/// reads the repository through a library from finding the commit. So does
/// failing to start `git` at all.
fn git_rev_parse_head(working_dir: &Path) -> CheckoutHead {
    let mut git = Command::new("git");
    git.current_dir(working_dir);
    rev_parse_head(git)
}

/// Run `git`, already given its working directory and environment, for the
/// commit `HEAD` names.
fn rev_parse_head(mut git: Command) -> CheckoutHead {
    let output = git
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        // A failure is told apart by its message, which git translates.
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if is_commit_id(&commit) {
                CheckoutHead::Read(Some(commit.to_ascii_lowercase()))
            } else {
                CheckoutHead::Unreadable
            }
        }
        // `--verify --quiet` exits 1 in silence when the repository is there
        // and `HEAD` resolves to nothing, as on a branch with no commit yet.
        Ok(output) if output.status.code() == Some(1) => CheckoutHead::Read(None),
        Ok(output) if git_found_no_repository(&output.stderr) => CheckoutHead::Read(None),
        Ok(_) | Err(_) => CheckoutHead::Unreadable,
    }
}

/// Whether `stderr` holds git's fatal error for finding no repository.
///
/// Git exits 128 for every fatal error, so only the message separates this
/// one from the others. All of its forms start alike, whether git searched
/// the parent directories, stopped at a filesystem boundary, or was given a
/// `GIT_DIR` or a `.git` file naming a directory that is not a repository.
/// Git before 2.17 capitalised the first word.
fn git_found_no_repository(stderr: &[u8]) -> bool {
    const NO_REPOSITORY: &[u8] = b"fatal: not a git repository";
    stderr.split(|byte| *byte == b'\n').any(|line| {
        line.get(..NO_REPOSITORY.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(NO_REPOSITORY))
    })
}

fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    Ok(files)
}

/// Whether either stream names a root by its resolved path without its `\\?\`
/// prefix, where that differs from the root as Cargo names it: through a
/// junction, for one. It is not rewritten, because declared watches are
/// normalized the same way and `..` after a junction means something else than
/// after the directory it points to.
fn streams_keep_a_root(stdout: &[u8], stderr: &[u8], mappings: &[PathMapping]) -> bool {
    let plain = mappings
        .iter()
        .filter_map(|mapping| mapping.root.canonicalize().ok())
        .filter_map(|resolved| resolved.to_str().and_then(without_verbatim_prefix))
        .collect::<Vec<_>>();
    [stdout, stderr]
        .into_iter()
        .any(|stream| names_unmapped_path(stream, mappings, &plain))
        || directives_keep_a_short_name(stdout, mappings, &plain)
}

/// Whether a Cargo directive names a checkout by a short name that is not
/// rewritten: that of one of the resolved paths in `plain`, or one of
/// something below a root.
///
/// Only directives that can affect a build count. `aws-lc-sys` also prints
/// what `cl.exe` said about files it named that way, plainly and as warnings,
/// and refusing the result for it would run the script in every checkout.
fn directives_keep_a_short_name(stdout: &[u8], mappings: &[PathMapping], plain: &[String]) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let directives = String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| cargo_directive(line).is_some_and(|it| !it.starts_with("warning=")))
        .collect::<Vec<_>>()
        .join("\n");
    let short = plain
        .iter()
        .filter_map(|path| crate::util::short_spelling(Path::new(path)))
        .filter_map(|short| short.to_str().map(String::from))
        .collect::<Vec<_>>();
    names_unmapped_path(directives.as_bytes(), mappings, &short)
        || names_short_child(&normalize_output_text_with_aliases(
            directives.as_bytes(),
            mappings,
        ))
}

/// Whether normalized text names something below a checkout's root by a
/// numbered short name, such as `${target}\debug\build\AWS-LC~1`. Windows
/// numbers names in the order they were created, so in another checkout the
/// same name can belong to a different directory.
fn names_short_child(text: &[u8]) -> bool {
    [
        "${build_script_out_dir",
        "${build_script_manifest_dir",
        "${workspace",
        "${target",
    ]
    .iter()
    .any(|root| {
        memchr::memmem::find_iter(text, root.as_bytes())
            .any(|start| has_numbered_short_name(up_to_next_path(&text[start + root.len()..])))
    })
}

/// `text`, which starts inside a path, up to the end of its line or the start
/// of another absolute path. A space or a comma alone may belong to the path.
fn up_to_next_path(text: &[u8]) -> &[u8] {
    let line = text.split(|byte| *byte == b'\n').next().unwrap_or(text);
    let end = (1..line.len()).find(|&index| {
        let next = &line[index..];
        (line[index - 1].is_ascii_whitespace() || b"\"';,|=".contains(&line[index - 1]))
            && (next.starts_with(b"${")
                || next.starts_with(br"\\")
                || (next.len() > 2
                    && next[0].is_ascii_alphabetic()
                    && next[1] == b':'
                    && matches!(next[2], b'\\' | b'/')))
    });
    &line[..end.unwrap_or(line.len())]
}

/// Whether `text` holds the `~1` of a numbered 8.3 short name.
fn has_numbered_short_name(text: &[u8]) -> bool {
    text.windows(2)
        .any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit())
}

/// Whether normalizing `stream` would leave one of `paths` to be restored as
/// written. Each is marked in the same pass that rewrites the roots, longest
/// first, so a path under another root is seen before that root replaces its
/// start, and a path that is itself a root is still rewritten.
fn names_unmapped_path(stream: &[u8], mappings: &[PathMapping], paths: &[String]) -> bool {
    const MARKER: &str = "mbx_unmapped_path";
    let mut marked = with_resolved_root_aliases(mappings);
    marked.extend(paths.iter().map(|path| PathMapping::new(path, MARKER)));
    let opening = format!("${{{MARKER}");
    let count = |text: &[u8]| {
        text.windows(opening.len())
            .filter(|window| *window == opening.as_bytes())
            .count()
    };
    // Only what the rewrite adds: a script may print the marker's text itself.
    count(&normalize_output_text(stream, &marked)) > count(stream)
}

fn publish(action: &CacheDigest, action_bytes: &[u8], stdout: &[u8], stderr: &[u8]) -> Result<()> {
    let out_dir = PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| jdx_err::err!("build script has no OUT_DIR"))?,
    );
    let staging = staging_directory()?;
    let mut blobs = Vec::new();
    let root = store_directory(&out_dir, staging.path(), &mut blobs)?;
    let mappings = build_script_mappings();
    let stdout = stage_bytes(
        staging.path(),
        "stdout",
        &normalize_output_text_with_aliases(stdout, &mappings),
    )?;
    let stderr = stage_bytes(
        staging.path(),
        "stderr",
        &normalize_output_text_with_aliases(stderr, &mappings),
    )?;
    let action_blob = stage_bytes(staging.path(), "action", action_bytes)?;
    let metadata = canonical_json(&Metadata {
        kind: ADAPTER.into(),
        version: 1,
        stdout: stdout.0.clone(),
        stderr: stderr.0.clone(),
    })?;
    let metadata = stage_bytes(staging.path(), "metadata", &metadata)?;
    blobs.extend([stdout, stderr, action_blob, metadata.clone()]);
    let mut requests = Vec::new();
    let mut seen = BTreeSet::new();
    for (digest, source) in blobs {
        if seen.insert(digest.clone()) {
            // Copied, never linked: `OUT_DIR` files a later run of the
            // script may write again in place, and staging files.
            requests.push(AgentRequest::StoreBlob {
                digest,
                source,
                link: false,
            });
        }
    }
    requests.push(AgentRequest::StoreActionResult {
        result: RemoteActionResult {
            action: action.clone(),
            metadata: Some(metadata.0),
            output_root: Some(root),
            version: 1,
        },
    });
    for response in session::request_agent(&requests)? {
        match response {
            AgentResponse::Stored { .. } | AgentResponse::ActionStored { .. } => {}
            AgentResponse::Error { message } => bail!(message),
            _ => bail!("cache agent returned an unexpected build-script store response"),
        }
    }
    Ok(())
}

fn stage_bytes(directory: &Path, name: &str, bytes: &[u8]) -> Result<(CacheDigest, PathBuf)> {
    let path = directory.join(name);
    std::fs::write(&path, bytes)?;
    Ok((CacheDigest::blake3(bytes), path))
}

fn store_directory(
    directory: &Path,
    staging: &Path,
    blobs: &mut Vec<(CacheDigest, PathBuf)>,
) -> Result<CacheDigest> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut entries = std::fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| jdx_err::err!("OUT_DIR entry name is not UTF-8"))?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(path)?;
            if target.is_absolute()
                || target
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                bail!("OUT_DIR contains a symlink that may escape it");
            }
            symlinks.push(CacheSymlinkNode {
                name,
                mode: 0,
                target: target.to_string_lossy().into_owned(),
            });
        } else if metadata.is_dir() {
            directories.push(CacheDirectoryNode {
                name,
                mode: file_mode(&metadata),
                digest: store_directory(&path, staging, blobs)?,
            });
        } else if metadata.is_file() {
            let digest = CacheDigest::blake3_file(&path)?;
            blobs.push((digest.clone(), path));
            files.push(CacheFileNode {
                name,
                mode: file_mode(&metadata),
                executable: is_executable(&metadata),
                digest,
            });
        } else {
            bail!("OUT_DIR contains an unsupported entry");
        }
    }
    let bytes = canonical_json(&CacheDirectory {
        directories,
        files,
        symlinks,
        version: 1,
    })?;
    let name = format!("directory-{}", blobs.len());
    let staged = stage_bytes(staging, &name, &bytes)?;
    blobs.push(staged.clone());
    Ok(staged.0)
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

fn restore(
    action: &CacheDigest,
    action_bytes: &[u8],
    prediction: &Prediction,
) -> Result<Option<Restored>> {
    let responses = session::request_agent(&[AgentRequest::FindActionResult {
        action: action.clone(),
    }])?;
    let result = match responses.into_iter().next() {
        Some(AgentResponse::ActionResult {
            result: Some(result),
        }) => result,
        Some(AgentResponse::ActionResult { result: None }) => return Ok(None),
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected build-script lookup response"),
    };
    if result.version != 1 || result.action != *action {
        bail!("cached build-script result has an invalid identity");
    }
    let metadata_digest = result
        .metadata
        .ok_or_else(|| jdx_err::err!("cached build-script result has no metadata"))?;
    let root = result
        .output_root
        .ok_or_else(|| jdx_err::err!("cached build-script result has no output tree"))?;
    let roots = find_blobs(&[action.clone(), metadata_digest.clone()])?;
    if read_verified_blob(&roots[0], action, "build-script action")? != action_bytes {
        bail!("cached build-script action descriptor differs");
    }
    let metadata: Metadata =
        read_canonical_blob(&roots[1], &metadata_digest, "build-script metadata")?;
    if metadata.version != 1 || metadata.kind != ADAPTER {
        bail!("cached build-script metadata is unsupported");
    }
    let streams = find_blobs(&[metadata.stdout.clone(), metadata.stderr.clone()])?;
    let stdout = read_verified_blob(&streams[0], &metadata.stdout, "build-script stdout")?;
    let stderr = read_verified_blob(&streams[1], &metadata.stderr, "build-script stderr")?;
    let out_dir = PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| jdx_err::err!("build script has no OUT_DIR"))?,
    );
    let mappings = build_script_mappings();
    let stdout = denormalize_output_text(&stdout, &mappings);
    // A result stored before such scripts were excluded names a link target
    // that is gone. Decline before installing its tree, so the rerun starts
    // from the OUT_DIR Cargo left rather than from stale cached files.
    if output_links_outside_out_dir(&stdout) {
        return Ok(None);
    }
    // A prediction recorded without link directories left them out of the key
    // too. Its result is replayed only where all of them exist, and otherwise
    // the run records which ones to key on.
    if prediction.link_dirs.is_empty() && output_names_missing_link_dir(&stdout, &mappings) {
        return Ok(None);
    }
    let stderr = denormalize_output_text(&stderr, &mappings);
    let parent = out_dir
        .parent()
        .ok_or_else(|| jdx_err::err!("OUT_DIR has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let staged = tempfile::tempdir_in(parent)?;
    let started = Instant::now();
    let (files, bytes) = restore_directory(&root, staged.path())?;
    if out_dir.exists() {
        std::fs::remove_dir_all(&out_dir)?;
    }
    std::fs::rename(staged.path(), &out_dir)?;
    let _ = staged.keep();
    Ok(Some(Restored {
        stats: RestoreStats {
            duration_ns: started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX),
            output_files: files,
            output_bytes: bytes,
            copied_output_files: files,
            copied_output_bytes: bytes,
            ..RestoreStats::default()
        },
        stdout,
        stderr,
    }))
}

/// Roots whose machine-specific spellings may appear in build-script state.
fn build_script_mappings() -> Vec<PathMapping> {
    build_script_mappings_with_env(|name| std::env::var_os(name).map(PathBuf::from))
}

/// The profile directory of a script's `OUT_DIR`, as the key names it.
///
/// An `OUT_DIR` outside Cargo's layout names no profile directory, so the key
/// takes the whole directory instead, under every root but `OUT_DIR`'s own
/// placeholder, which would hide it again.
fn execution_profile(out_dir: &Path, mappings: &[PathMapping]) -> String {
    match crate::cargo_layout::out_dir_profile(out_dir) {
        Some(profile) => normalize_environment_value(&profile.to_string_lossy(), mappings),
        None => {
            let mappings = mappings
                .iter()
                .filter(|mapping| !mapping.placeholder.starts_with("build_script_out_dir"))
                .cloned()
                .collect::<Vec<_>>();
            normalize_environment_value(&out_dir.to_string_lossy(), &mappings)
        }
    }
}

/// Cargo's home directory, where Cargo itself would find it.
fn cargo_home(environment: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    let set = environment("CARGO_HOME").filter(|home| !home.as_os_str().is_empty());
    set.or_else(|| {
        ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|name| environment(name).map(|home| home.join(".cargo")))
    })
}

/// Construct build-script mappings from an injectable environment lookup.
///
/// There is deliberately no profile root: only the path keeps profiles apart.
fn build_script_mappings_with_env(
    environment: impl Fn(&str) -> Option<PathBuf>,
) -> Vec<PathMapping> {
    let mut mappings = Vec::new();
    for (name, placeholder) in [
        ("OUT_DIR", "build_script_out_dir"),
        ("CARGO_MANIFEST_DIR", "build_script_manifest_dir"),
        (session::WORKSPACE_ROOT_ENV, "workspace"),
        (session::TARGET_DIR_ENV, "target"),
    ] {
        if let Some(root) = environment(name) {
            mappings.push(PathMapping::new(root, placeholder));
        }
    }
    if let Some(cargo_home) = cargo_home(&environment) {
        mappings.push(PathMapping::new(
            cargo_home.join("registry"),
            "cargo_registry",
        ));
        mappings.push(PathMapping::new(cargo_home, "cargo_home"));
    }
    if cfg!(windows) {
        let short = short_name_mappings(&mappings, crate::util::short_spelling);
        mappings.extend(short);
    }
    mappings
}

/// A mapping for each root's 8.3 short name. `aws-lc-sys` prints its `OUT_DIR`
/// that way to stay under `MAX_PATH`, and the text has to come back as the
/// receiving checkout's short name.
///
/// A root without a short name is mapped as it is, because a result stored
/// where it had one still has to be restored. These go after the ordinary
/// mappings, which win where both are spelled alike.
fn short_name_mappings(
    mappings: &[PathMapping],
    short_spelling: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<PathMapping> {
    mappings
        .iter()
        .map(|mapping| {
            PathMapping::new(
                short_spelling(&mapping.root).unwrap_or_else(|| mapping.root.clone()),
                format!("{}:short", mapping.placeholder),
            )
        })
        .collect()
}

fn normalize_environment_value(value: &str, mappings: &[PathMapping]) -> String {
    String::from_utf8(normalize_output_text_with_aliases(
        value.as_bytes(),
        mappings,
    ))
    .expect("normalizing UTF-8 paths preserves UTF-8")
}

/// What the key records of one environment value: the digest of its portable
/// spelling, so checkouts agree on it and the value itself is never stored.
fn environment_digest(value: &str, mappings: &[PathMapping]) -> String {
    CacheDigest::blake3(normalize_environment_value(value, mappings).as_bytes()).hash
}

/// Cargo-provided values that are implicit inputs to the build-script unit.
/// Cargo reruns the script when these change even though scripts do not emit
/// `rerun-if-env-changed` for them, so the execution key must do the same.
fn cargo_environment(mappings: &[PathMapping]) -> BTreeMap<String, Option<String>> {
    const FIXED: &[&str] = &[
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_MANIFEST_DIR",
        "CARGO_MANIFEST_LINKS",
        "CARGO_MANIFEST_PATH",
        "DEBUG",
        "HOST",
        "NUM_JOBS",
        "OPT_LEVEL",
        "PROFILE",
        "TARGET",
    ];
    let mut names = FIXED
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<BTreeSet<_>>();
    names.extend(std::env::vars().filter_map(|(name, _)| {
        ["CARGO_CFG_", "CARGO_FEATURE_", "CARGO_PKG_", "DEP_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            .then_some(name)
    }));
    names
        .into_iter()
        .map(|name| {
            let value = std::env::var(&name)
                .ok()
                .map(|value| environment_digest(&value, mappings));
            (name, value)
        })
        .collect()
}

/// The paths a script's dependencies hand it in `DEP_*` variables, of those a
/// build can change.
///
/// Cargo runs a script again whenever the script of a dependency with `links`
/// ran, so a script need not declare what it reads through these variables,
/// and the variables hold the same text after the files behind them change.
///
/// Files outside every package, checkout and build directory, such as
/// `/usr/include`, are left out, as are the sources in Cargo's home, which do
/// not change under one path. Those paths still count by name.
fn dependency_paths(
    environment: impl Fn(&str) -> Option<OsString>,
    variables: impl Iterator<Item = (OsString, OsString)>,
) -> BTreeSet<PathBuf> {
    let cargo_home = cargo_home(|name| environment(name).map(PathBuf::from));
    let cargo_homes = cargo_home
        .iter()
        .cloned()
        .chain(cargo_home.as_ref().and_then(|home| plain_canonical(home)))
        .collect::<Vec<_>>();
    // A target directory, even one inside Cargo's home, is written by builds.
    let target = environment(session::TARGET_DIR_ENV).map(PathBuf::from);
    let targets = target
        .iter()
        .cloned()
        .chain(target.as_ref().and_then(|target| plain_canonical(target)))
        .collect::<Vec<_>>();
    let can_change = |path: &Path| {
        if targets.iter().any(|target| path.starts_with(target)) {
            return true;
        }
        !cargo_homes.iter().any(|home| path.starts_with(home))
            && path.ancestors().any(|directory| {
                // Cargo marks its target and build directories with the tag.
                ["Cargo.toml", ".git", "CACHEDIR.TAG"]
                    .iter()
                    .any(|marker| directory.join(marker).exists())
            })
    };
    variables
        .filter(|(name, _)| name.to_str().is_some_and(|name| name.starts_with("DEP_")))
        .flat_map(|(_, value)| {
            // One path may itself hold the separator of a list.
            if Path::new(&value).is_absolute() && Path::new(&value).exists() {
                vec![PathBuf::from(value)]
            } else {
                std::env::split_paths(&value).collect()
            }
        })
        .filter(|path| path.is_absolute())
        // Either spelling will do: a link outside every package can lead into
        // one, and a link in a package can lead out of it.
        .filter(|path| {
            can_change(path) || plain_canonical(path).is_some_and(|real| can_change(&real))
        })
        .collect()
}

/// What to leave out of one of the [`dependency_paths`]. Unlike a package root,
/// it can hold an ordinary directory named `target`, such as headers for each
/// target, so that one is left out only when Cargo marked it as its own.
///
/// A path that is a link is followed first, spelled as [`InputTree::read`] and
/// [`modified_since`] spell it, because they compare what they find by name.
fn dependency_path_exclusions(path: &Path) -> Result<Vec<PathBuf>> {
    let mut path = path.to_path_buf();
    for _ in 0..64 {
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or_else(|| Path::new("")).join(target);
    }
    let named_target = path.join("target");
    let mut excluded = default_package_exclusions(&path)?;
    if !named_target.join("CACHEDIR.TAG").exists() {
        excluded.retain(|directory| *directory != named_target);
    }
    Ok(excluded)
}

/// What [`dependency_paths`] hold, by their portable names. `None` when that
/// cannot be keyed: a path cannot be read, or it is a directory around this
/// package or its `OUT_DIR`, which changes with the build itself.
fn dependency_path_states(mappings: &[PathMapping]) -> Option<BTreeMap<String, InputState>> {
    let own = ["CARGO_MANIFEST_DIR", "OUT_DIR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .flat_map(|path| [plain_canonical(&path), Some(path)])
        .flatten()
        .collect::<Vec<_>>();
    // One dependency often names both a directory and one inside it.
    let mut digests = HashMap::<PathBuf, CacheDigest>::new();
    let mut states = BTreeMap::new();
    for path in dependency_paths(|name| std::env::var_os(name), std::env::vars_os()) {
        let excluded = dependency_path_exclusions(&path).ok()?;
        let real = plain_canonical(&path);
        if own.iter().any(|own| {
            own.starts_with(&path) || real.as_ref().is_some_and(|real| own.starts_with(real))
        }) {
            return None;
        }
        let state = InputTree::read(&path, mappings, &excluded, &[], 0)
            .and_then(|tree| {
                tree.state(&mut |file| {
                    if let Some(digest) = digests.get(file) {
                        return Ok(digest.clone());
                    }
                    let digest = CacheDigest::blake3_file(file)?;
                    digests.insert(file.to_path_buf(), digest.clone());
                    Ok(digest)
                })
            })
            .inspect_err(|error| {
                log::debug!(
                    "cannot key {} for a build script: {error:#}",
                    path.display()
                );
            })
            .ok()?;
        states.insert(
            normalize_environment_value(&path.to_string_lossy(), mappings),
            state,
        );
    }
    Some(states)
}

/// Copies run at once while restoring one OUT_DIR. Each copy is cheap on its
/// own, but where an on-access scanner holds every new file it is the wait
/// that dominates, and that overlaps.
const MAX_RESTORE_COPIES: usize = 8;

fn restore_directory(root: &CacheDigest, destination: &Path) -> Result<(u64, u64)> {
    // Directory records are looked up one tree level at a time, and every
    // file's contents together after that, so a wide OUT_DIR costs a few round
    // trips rather than one per file.
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut level = vec![(root.clone(), destination.to_path_buf())];
    while !level.is_empty() {
        let digests = level
            .iter()
            .map(|(digest, _)| digest.clone())
            .collect::<Vec<_>>();
        let paths = find_blobs(&digests)?;
        let mut next = Vec::new();
        for ((digest, destination), path) in level.into_iter().zip(paths) {
            let directory: CacheDirectory =
                read_canonical_blob(&path, &digest, "build-script output directory")?;
            if directory.version != 1 {
                bail!("cached build-script output directory is unsupported");
            }
            std::fs::create_dir_all(&destination)?;
            for node in directory.files {
                validate_name(&node.name)?;
                validate_file_mode(&node, node.executable)?;
                let target = destination.join(&node.name);
                files.push((node, target));
            }
            for node in directory.directories {
                validate_name(&node.name)?;
                next.push((node.digest, destination.join(node.name)));
            }
            for node in directory.symlinks {
                validate_name(&node.name)?;
                let target = Path::new(&node.target);
                if target.is_absolute()
                    || target
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir))
                {
                    bail!("cached build-script output has an unsafe symlink");
                }
                symlinks.push((node.target, destination.join(node.name)));
            }
        }
        level = next;
    }
    let sources = find_blobs(
        &files
            .iter()
            .map(|(node, _)| node.digest.clone())
            .collect::<Vec<_>>(),
    )?;
    copy_restored_files(&files, &sources)?;
    for (target, link) in symlinks {
        restore_symlink(&target, &link)?;
    }
    let bytes = files.iter().fold(0_u64, |bytes, (node, _)| {
        bytes.saturating_add(node.digest.size)
    });
    Ok((files.len() as u64, bytes))
}

fn copy_restored_files(files: &[(CacheFileNode, PathBuf)], sources: &[PathBuf]) -> Result<()> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let copy = || -> Result<()> {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (Some((node, target)), Some(source)) = (files.get(index), sources.get(index))
            else {
                return Ok(());
            };
            if std::fs::copy(source, target)? != node.digest.size {
                bail!("restored build-script output has the wrong size");
            }
            apply_file_mode(target, node.mode, node.executable)?;
        }
    };
    let workers = files.len().min(MAX_RESTORE_COPIES);
    if workers <= 1 {
        return copy();
    }
    std::thread::scope(|scope| {
        let handles = (0..workers).map(|_| scope.spawn(copy)).collect::<Vec<_>>();
        handles.into_iter().try_for_each(|handle| {
            handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    })
}

/// Accept only a plain file name. A root or a Windows drive is also a single
/// component, and joining one would replace the directory being restored.
fn validate_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(only)), None) if only == name => Ok(()),
        _ => bail!("cached build-script output has an unsafe name"),
    }
}

#[cfg(unix)]
fn restore_symlink(target: &str, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}
#[cfg(not(unix))]
fn restore_symlink(_: &str, _: &Path) -> Result<()> {
    bail!("cached OUT_DIR symlinks are unsupported on this platform")
}

// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.95.
#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn a_restored_name_is_one_plain_file_name() {
        for name in ["lib.rs", "..data", "with space", ".hidden"] {
            validate_name(name).unwrap();
        }
        for name in ["", ".", "..", "/", "//", "/etc", "a/b", "a/", "./a", "../a"] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
        #[cfg(windows)]
        for name in ["\\", "C:", "C:\\", "C:file", "a\\b", "\\\\server\\share"] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
    }

    /// The prediction payloads that clients of the current manifest
    /// generation write. Released clients read only the first generation and
    /// refuse a payload they do not know, warning for each compilation it
    /// would have spared. When this fails because an adapter changed what it
    /// writes, and a reader of the current generation would refuse the new
    /// payload, bump `mbx_cache_core::TASK_MANIFEST_GENERATION` and update
    /// this list; clients then publish to the new generation and still read
    /// every older one.
    ///
    /// Build-script version 7 needed no new generation: it arrived with
    /// [`PORTABILITY_VERSION`] 5, which older readers do not look up.
    #[test]
    fn prediction_payload_versions_belong_to_the_current_manifest_generation() {
        assert_eq!(
            (
                mbx_cache_core::TASK_MANIFEST_GENERATION,
                mbx_cache_rustc::PREDICTION_VERSION,
                mbx_cache_cc::PREDICTION_VERSION,
                PREDICTION_VERSION,
            ),
            (2, 6, 2, 7),
            "(manifest generation, rustc, cc, build-script)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_script_shims_pin_one_binary_per_profile_in_either_layout() {
        for unit in [
            "build/fixture-0123456789abcdef/build-script-build",
            "build/fixture/0123456789abcdef/out/build_script_build",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let profile = directory.path().join("target/debug");
            let executable = profile.join(unit);
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::write(&executable, b"compiled build script").unwrap();

            install(&executable, &CacheDigest::blake3(b"action")).unwrap();

            assert!(
                profile.join(".mbx-build-script-shims").is_dir(),
                "{unit} should pin mbx beside its profile"
            );
            let launcher = std::fs::read_to_string(&executable).unwrap();
            let pinned = if let Some(path) = launcher
                .strip_prefix("#!")
                .filter(|path| !path.starts_with("/bin/sh\n"))
            {
                PathBuf::from(path.trim_end())
            } else {
                let relative = launcher
                    .split("exec \"$(dirname \"$0\")/")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap();
                executable.parent().unwrap().join(relative)
            };
            assert!(
                pinned.is_file(),
                "{unit} launcher should reach the pinned binary"
            );
        }
    }

    #[cfg(mbx_build_script_launcher)]
    #[test]
    fn build_script_shims_are_small_launchers_that_reach_one_pinned_binary() {
        use crate::build_script_launcher as launcher;

        for unit in [
            "build/fixture-0123456789abcdef/build-script-build.exe",
            "build/fixture/0123456789abcdef/out/build_script_build.exe",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let profile = directory.path().join("target").join("debug");
            let executable = profile.join(unit);
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::write(&executable, b"compiled build script").unwrap();
            let modified = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            crate::materialize::set_modified(&executable, modified).unwrap();

            install(&executable, &CacheDigest::blake3(b"action")).unwrap();

            let mbx = std::env::current_exe().unwrap();
            let installed = std::fs::read(&executable).unwrap();
            assert!(
                installed.len() < std::fs::metadata(&mbx).unwrap().len() as usize / 4,
                "{unit} should not be a copy of mbx"
            );
            assert_eq!(installed[..LAUNCHER.len()], *LAUNCHER);
            let identity = launcher::trailer_identity(&installed).unwrap();
            let pinned = profile
                .join(".mbx-build-script-shims")
                .join(identity)
                .join("mbx.exe");
            assert_eq!(
                std::fs::metadata(&pinned).unwrap().len(),
                std::fs::metadata(&mbx).unwrap().len()
            );
            assert_eq!(
                launcher::plan(&executable),
                Some(launcher::Plan::Mbx(pinned)),
                "{unit} launcher should reach the pinned binary"
            );
            // Cargo compares this time with the build script's dependencies.
            assert_eq!(
                std::fs::metadata(&executable).unwrap().modified().unwrap(),
                modified
            );
            assert_eq!(
                std::fs::read(session::build_script_real_path(&executable)).unwrap(),
                b"compiled build script"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_launcher_says_which_pinned_binary_it_execs() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("target/debug");
        let executable = profile.join("build/fixture/0123456789abcdef/out/build_script_build");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"compiled build script").unwrap();
        assert_eq!(pinned_identity(&executable), None);

        install(&executable, &CacheDigest::blake3(b"action")).unwrap();

        let pinned = std::fs::read_dir(profile.join(".mbx-build-script-shims"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned_identity(&executable).as_ref(), pinned.first());
        // Both kinds of launcher name it, whichever this directory got.
        let relative = Path::new(".mbx-build-script-shims/0123abcd/mbx");
        assert_eq!(
            launcher_identity(&shell_launcher(relative, 5)),
            Some("0123abcd")
        );
        assert_eq!(
            launcher_identity("#!/target/debug/.mbx-build-script-shims/0123abcd/mbx\n"),
            Some("0123abcd")
        );
        for other in [
            "#!/bin/sh\nexec /usr/bin/true\n",
            "#!/target/debug/.mbx-build-script-shims/../mbx\n",
            "#!/target/debug/.mbx-build-script-shims/0123abcd/mbx-other\n",
            "/target/debug/.mbx-build-script-shims/0123abcd/mbx\n",
        ] {
            assert_eq!(launcher_identity(other), None, "{other:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn build_script_launcher_runs_mbx_without_a_shell() {
        // A short root with no whitespace, since a long or spaced `TMPDIR`
        // correctly gets the shell launcher instead.
        let directory = tempfile::Builder::new()
            .prefix("m")
            .tempdir_in("/tmp")
            .unwrap();
        let executable = directory
            .path()
            .join("target/debug/build/fixture-0123456789abcdef/build-script-build");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"compiled build script").unwrap();

        install(&executable, &CacheDigest::blake3(b"action")).unwrap();

        let launcher = std::fs::read_to_string(&executable).unwrap();
        let interpreter = launcher.strip_prefix("#!").expect("a shebang launcher");
        assert!(
            !interpreter.contains("sh\n") && Path::new(interpreter.trim_end()).is_absolute(),
            "launcher should name the pinned mbx directly: {launcher:?}"
        );
        assert!(launcher.len() <= SHEBANG_LIMIT + 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_profile_gets_its_launchers_repaired() {
        let directory = tempfile::Builder::new()
            .prefix("m")
            .tempdir_in("/tmp")
            .unwrap();
        let old = directory.path().join("old/debug");
        let new = directory.path().join("new/debug");
        let executable = old.join("build/fixture/0123456789abcdef/out/build_script_build");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"compiled build script").unwrap();
        install(&executable, &CacheDigest::blake3(b"action")).unwrap();

        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::rename(&old, &new).unwrap();
        crate::target_seed::repair_launchers(&new, true);

        let launcher = std::fs::read_to_string(
            new.join("build/fixture/0123456789abcdef/out/build_script_build"),
        )
        .unwrap();
        let pinned = launcher.strip_prefix("#!").expect("a shebang launcher");
        assert!(
            Path::new(pinned.trim_end()).starts_with(&new)
                && Path::new(pinned.trim_end()).is_file(),
            "launcher should name the moved profile's pinned binary: {launcher:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn absolute_shebang_refuses_paths_the_kernel_would_split_or_truncate() {
        assert!(absolute_shebang(Path::new("/tmp/target/debug/mbx")).is_some());
        assert!(absolute_shebang(Path::new("/tmp/with space/mbx")).is_none());
        let long = format!("/{}/mbx", "a".repeat(SHEBANG_LIMIT));
        assert!(absolute_shebang(Path::new(&long)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn retargeted_launcher_names_the_receiving_profiles_pinned_binary() {
        let directory = tempfile::tempdir().unwrap();
        let donor = directory.path().join("donor/debug");
        let receiver = directory.path().join("receiver/debug");
        let launcher = receiver.join("build/fixture/build-script-build");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(
            &launcher,
            format!("#!{}/.mbx-build-script-shims/0123/mbx\n", donor.display()),
        )
        .unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        crate::filetime_compat::set_file_mtime(
            &launcher,
            filetime::FileTime::from_system_time(modified),
        )
        .unwrap();

        retarget_launcher(&launcher, &receiver, 3).unwrap();

        assert_eq!(
            std::fs::read_to_string(&launcher).unwrap(),
            format!(
                "#!{}/.mbx-build-script-shims/0123/mbx\n",
                receiver.display()
            )
        );
        assert_eq!(
            std::fs::metadata(&launcher).unwrap().modified().unwrap(),
            modified
        );

        // A receiving path too long for a shebang gets the relative launcher.
        let long = directory
            .path()
            .join("a".repeat(SHEBANG_LIMIT))
            .join("debug");
        let launcher = long.join("build/fixture/hash/out/build_script_build");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(
            &launcher,
            format!("#!{}/.mbx-build-script-shims/0123/mbx\n", donor.display()),
        )
        .unwrap();

        retarget_launcher(&launcher, &long, 5).unwrap();

        let rewritten = std::fs::read_to_string(&launcher).unwrap();
        assert!(rewritten.starts_with("#!/bin/sh\n"), "{rewritten}");
        assert!(
            rewritten.contains("/../../../../.mbx-build-script-shims/0123/mbx"),
            "{rewritten}"
        );
    }

    #[test]
    fn build_script_shim_keeps_the_compiled_binary_mtime() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory
            .path()
            .join("target/debug/build/fixture/build-script-build");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"compiled build script").unwrap();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        crate::filetime_compat::set_file_mtime(
            &executable,
            filetime::FileTime::from_system_time(modified),
        )
        .unwrap();

        install(&executable, &CacheDigest::blake3(b"action")).unwrap();

        assert_eq!(
            std::fs::metadata(&executable).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(
            std::fs::metadata(session::build_script_real_path(&executable))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
    }

    #[test]
    fn directives_are_deduplicated_and_both_cargo_spellings_are_accepted() {
        let parsed = parse_prediction(b"cargo:rerun-if-changed=src/a.h\ncargo::rerun-if-changed=src/a.h\ncargo:rerun-if-env-changed=MODE\n", b"", None).unwrap().unwrap();
        assert!(!parsed.default_package);
        assert_eq!(parsed.inputs, ["src/a.h"]);
        assert_eq!(parsed.environment, ["MODE"]);
        let encoded = String::from_utf8(canonical_json(&parsed).unwrap()).unwrap();
        assert_eq!(decode_prediction(&encoded).unwrap(), parsed);
    }

    #[test]
    fn packages_without_build_scripts_ignore_an_inherited_out_dir() {
        let package = tempfile::tempdir().unwrap();
        let manifest = package.path().join("Cargo.toml");
        let out_dir = package.path().join("foreign/out");
        for declaration in ["", "build = false\n"] {
            std::fs::write(
                &manifest,
                format!("[package]\nname = \"fixture\"\n{declaration}"),
            )
            .unwrap();
            assert!(
                CompilationInputs::for_package(&out_dir, package.path(), false)
                    .unwrap()
                    .is_none()
            );
        }
        std::fs::write(
            &manifest,
            "[package]\nname = \"fixture\"\nbuild = \"builder/main.rs\"\n",
        )
        .unwrap();
        assert!(CompilationInputs::for_package(&out_dir, package.path(), false).is_err());
    }

    #[test]
    fn compilation_inputs_read_both_cargo_layouts_and_verify_directory_changes() {
        for output_name in ["output", "run/stdout"] {
            let package = tempfile::tempdir().unwrap();
            let out_dir = package.path().join("target/debug/build/fixture/out");
            let output = out_dir.parent().unwrap().join(output_name);
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::create_dir_all(output.parent().unwrap()).unwrap();
            std::fs::write(&output, "cargo::rerun-if-changed=data\n").unwrap();
            let snapshot = || CompilationInputs::read(&out_dir, package.path(), false).unwrap();
            let missing = snapshot();
            missing.verify().unwrap();
            std::fs::create_dir(package.path().join("data")).unwrap();
            let error = missing.verify().unwrap_err();
            assert_eq!(
                error.downcast_ref::<mbx_cache_rustc::BypassReason>(),
                Some(&mbx_cache_rustc::BypassReason::BuildScriptInputsChanged(
                    output.clone()
                ))
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "build-script inputs changed during compilation (declarations: {})",
                    output.display()
                )
            );
            let empty = snapshot();
            assert_ne!(missing.input.digest, empty.input.digest);
            std::fs::write(package.path().join("data/new.txt"), "new").unwrap();
            let populated = snapshot();
            assert_ne!(empty.input.digest, populated.input.digest);
            std::fs::write(
                &output,
                "cargo:rerun-if-changed=data\ncargo::rerun-if-changed=data\n",
            )
            .unwrap();
            assert_eq!(populated.input.digest, snapshot().input.digest);
            std::fs::write(&output, "cargo::rerun-if-changed=\n").unwrap();
            assert!(CompilationInputs::read(&out_dir, package.path(), false).is_err());
            std::fs::remove_file(&output).unwrap();
            // A script probing `$RUSTC` runs before Cargo records its output,
            // which is an expected bypass rather than a failed read.
            let error = CompilationInputs::read(&out_dir, package.path(), false)
                .err()
                .unwrap();
            assert_eq!(
                error.downcast_ref::<mbx_cache_rustc::BypassReason>(),
                Some(
                    &mbx_cache_rustc::BypassReason::BuildScriptDeclarationsPending(output.clone())
                )
            );
        }
    }

    #[test]
    fn a_path_through_a_file_is_absent_but_not_missing() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file"), "").unwrap();
        let state = |path: &str| input_state(&directory.path().join(path), &[]).unwrap();
        assert_eq!(state("file/child"), InputState::BlockedByFile);
        assert_eq!(state("absent/child"), InputState::Missing);
        // Windows reports both as not found, so the ancestor decides.
        assert!(runs_through_a_file(
            &directory.path().join("file/child/more")
        ));
        assert!(!runs_through_a_file(&directory.path().join("absent/child")));
    }

    /// Unavailable watches cannot form keys, including predictions recorded by
    /// versions which cached an ordinary missing path as a stable input.
    #[cfg(unix)]
    #[test]
    fn an_unavailable_watch_cannot_form_an_execution_key() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(".git"), "gitdir: elsewhere\n").unwrap();
        std::fs::write(directory.path().join("plain"), "").unwrap();
        std::os::unix::fs::symlink(".git/HEAD", directory.path().join("head")).unwrap();
        std::os::unix::fs::symlink("absent", directory.path().join("dangling")).unwrap();
        let cacheable = |name: &str| {
            build_action(
                &CacheDigest::blake3(b"script"),
                &Prediction {
                    default_package: false,
                    embedded_roots: Vec::new(),
                    environment: Vec::new(),
                    head: false,
                    inputs: vec![directory.path().join(name).to_string_lossy().into_owned()],
                    link_dirs: Vec::new(),
                    package_files: Vec::new(),
                    portable_out_dir: true,
                    version: 3,
                },
                &CheckoutHead::Read(None),
            )
            .unwrap()
            .is_some()
        };
        assert!(!cacheable("head"));
        assert!(!cacheable(".git/HEAD"));
        assert!(cacheable("plain"));
        assert!(!cacheable("absent"));
        assert!(!cacheable("dangling"));
    }

    #[test]
    fn a_declaration_through_a_file_keeps_compilations_uncached() {
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        // As `.git/HEAD` reads in a linked worktree, where `.git` is a file.
        std::fs::write(package.path().join(".git"), "gitdir: elsewhere\n").unwrap();
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            "cargo::rerun-if-changed=.git/HEAD\n",
        )
        .unwrap();
        let error = CompilationInputs::read(&out_dir, package.path(), false)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("build-script input runs through a file: .git/HEAD"),
            "{error:#}"
        );
    }

    /// The implicit package input reaches such a path through a symlink.
    #[cfg(unix)]
    #[test]
    fn a_package_link_through_a_file_keeps_compilations_uncached() {
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(package.path().join(".git"), "gitdir: elsewhere\n").unwrap();
        std::os::unix::fs::symlink(".git/HEAD", package.path().join("head")).unwrap();
        std::fs::write(out_dir.parent().unwrap().join("output"), "").unwrap();
        let error = CompilationInputs::read(&out_dir, package.path(), false)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("build-script input runs through a file"),
            "{error:#}"
        );
    }

    /// Git metadata anywhere in a declared tree makes the result belong to one
    /// checkout: a nested repository, a bare layout, or a worktree's or
    /// submodule's `.git` file. A lone `HEAD` does not.
    #[test]
    fn a_tree_holds_git_metadata_by_a_git_directory_or_its_layout() {
        let holds = |build: &dyn Fn(&Path)| {
            let directory = tempfile::tempdir().unwrap();
            build(directory.path());
            InputTree::read(directory.path(), &[], &[], &[], 0)
                .unwrap()
                .holds_git_metadata()
        };
        assert!(holds(&|root| std::fs::create_dir_all(
            root.join("vendor/nested/.git")
        )
        .unwrap()));
        assert!(holds(&|root| {
            let bare = root.join("repository");
            std::fs::create_dir_all(bare.join("objects")).unwrap();
            std::fs::create_dir_all(bare.join("refs")).unwrap();
            std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }));
        assert!(holds(&|root| std::fs::write(
            root.join(".git"),
            "gitdir: elsewhere\n"
        )
        .unwrap()));
        assert!(!holds(&|root| {
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("HEAD"), "not a repository\n").unwrap();
        }));
    }

    #[test]
    fn unreadable_declarations_stay_a_failed_read() {
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        // A directory where the record belongs is a read failure, not a
        // record Cargo has yet to write.
        std::fs::create_dir(out_dir.parent().unwrap().join("output")).unwrap();
        let error = CompilationInputs::read(&out_dir, package.path(), false)
            .err()
            .unwrap();
        assert!(
            error
                .downcast_ref::<mbx_cache_rustc::BypassReason>()
                .is_none()
        );
        assert!(
            error
                .to_string()
                .contains("failed to read Cargo's build-script declarations")
        );
    }

    fn declare_out_dir_dependency(root: &Path) -> PathBuf {
        let out_dir = root.join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            "cargo::rerun-if-env-changed=OUT_DIR\n",
        )
        .unwrap();
        out_dir
    }

    #[test]
    fn a_declared_out_dir_dependency_survives_the_shim_replacing_the_variable() {
        // Replacing OUT_DIR is process-wide, so it happens in a child process.
        const CHILD_ENV: &str = "MBX_TEST_DECLARED_OUT_DIR_REPLACED";
        const NAME: &str = "build_script::tests::a_declared_out_dir_dependency_survives_the_shim_replacing_the_variable";
        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([NAME, "--exact", "--test-threads=1"])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains("test result: ok. 1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let package = tempfile::tempdir().unwrap();
        let out_dir = declare_out_dir_dependency(package.path());
        let inputs = CompilationInputs::read(&out_dir, package.path(), false).unwrap();
        // The shim moves OUT_DIR to a stable copy after the key is taken.
        unsafe { std::env::set_var("OUT_DIR", package.path().join("stable")) };
        inputs.verify().unwrap();
    }

    #[test]
    fn a_declared_out_dir_dependency_keys_checkouts_alike() {
        let digests = [(); 2].map(|()| {
            let package = tempfile::tempdir().unwrap();
            let out_dir = declare_out_dir_dependency(package.path());
            CompilationInputs::read(&out_dir, package.path(), false)
                .unwrap()
                .input
                .digest
        });
        assert_eq!(digests[0], digests[1]);
    }

    #[test]
    fn compilation_inputs_bypass_watches_that_overlap_compiler_outputs() {
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("artifacts/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let output = out_dir.parent().unwrap().join("output");
        for watch in [
            ".",
            "artifacts",
            "artifacts/debug",
            "artifacts/../artifacts",
            "artifacts/debug/build/fixture/out",
        ] {
            std::fs::write(&output, format!("cargo::rerun-if-changed={watch}\n")).unwrap();
            let error = CompilationInputs::read(&out_dir, package.path(), false)
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("overlaps compiler outputs"),
                "{error:#}"
            );
        }
        #[cfg(unix)]
        {
            let data = package.path().join("data");
            std::fs::create_dir(&data).unwrap();
            std::os::unix::fs::symlink("../artifacts/debug", data.join("outputs")).unwrap();
            std::fs::write(&output, "cargo::rerun-if-changed=data\n").unwrap();
            assert!(CompilationInputs::read(&out_dir, package.path(), false).is_err());
        }
    }

    #[test]
    fn compilation_inputs_batch_shared_digests_and_verify_without_the_ledger() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Ledger {
            entries: Mutex<BTreeMap<FileIdentity, CacheDigest>>,
            requests: Mutex<Vec<usize>>,
            misses: Mutex<usize>,
        }
        impl FileDigestCache for Ledger {
            fn find(
                &self,
                scope: FileDigestScope,
                files: &[FileIdentity],
            ) -> Vec<Option<CacheDigest>> {
                assert_eq!(scope, FileDigestScope::Content);
                self.requests.lock().unwrap().push(files.len());
                let entries = self.entries.lock().unwrap();
                files
                    .iter()
                    .map(|file| {
                        let digest = entries.get(file).cloned();
                        if digest.is_none() {
                            *self.misses.lock().unwrap() += 1;
                        }
                        digest
                    })
                    .collect()
            }

            fn record(&self, scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
                assert_eq!(scope, FileDigestScope::Content);
                self.entries
                    .lock()
                    .unwrap()
                    .extend(entries.into_iter().map(|entry| (entry.file, entry.digest)));
            }
        }

        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            "cargo::rerun-if-changed=data\n",
        )
        .unwrap();
        let data = package.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("a.txt"), "first").unwrap();
        std::fs::write(data.join("b.txt"), "second").unwrap();
        // Digests of files written this moment are withheld from reuse.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let ledger = Ledger::default();
        let first =
            CompilationInputs::read_with_cache(&out_dir, package.path(), &ledger, false).unwrap();
        let second =
            CompilationInputs::read_with_cache(&out_dir, package.path(), &ledger, false).unwrap();
        assert_eq!(first.input.digest, second.input.digest);
        assert_eq!(*ledger.requests.lock().unwrap(), [2, 2]);
        assert_eq!(
            *ledger.misses.lock().unwrap(),
            2,
            "unchanged targets reuse both content digests"
        );
        first.verify().unwrap();
        assert_eq!(
            *ledger.requests.lock().unwrap(),
            [2, 2],
            "verification must not consult the ledger"
        );
        std::fs::write(data.join("a.txt"), "other").unwrap();
        assert!(first.verify().is_err());
        let changed =
            CompilationInputs::read_with_cache(&out_dir, package.path(), &ledger, false).unwrap();
        assert_ne!(first.input.digest, changed.input.digest);
        assert_eq!(
            *ledger.misses.lock().unwrap(),
            3,
            "only the edited file needs a new digest"
        );
    }

    #[test]
    fn compilation_inputs_use_the_default_package_tree_without_target_outputs() {
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.parent().unwrap().join("output"), "").unwrap();
        let before = CompilationInputs::read(&out_dir, package.path(), false).unwrap();
        std::fs::write(out_dir.join("generated.rs"), "generated").unwrap();
        before.verify().unwrap();
        std::fs::write(package.path().join("new.txt"), "source").unwrap();
        assert!(before.verify().is_err());
    }

    #[test]
    fn no_declared_inputs_use_cargos_package_default() {
        let parsed = parse_prediction(b"cargo:rustc-cfg=hello\n", b"", None)
            .unwrap()
            .unwrap();
        assert!(parsed.default_package);
        assert_eq!(parsed.inputs, ["${build_script_manifest_dir}"]);
    }

    #[test]
    fn dependency_paths_are_those_a_build_can_change() {
        let root = tempfile::tempdir().unwrap();
        let at = |path: &str| root.path().join(path);
        for package in ["dep", "home/registry/src/index/sys-1.0.0"] {
            std::fs::create_dir_all(at(package).join("include")).unwrap();
            std::fs::write(at(package).join("Cargo.toml"), "").unwrap();
        }
        for directory in ["system/include", "home/target/out", "build/debug"] {
            std::fs::create_dir_all(at(directory)).unwrap();
        }
        std::fs::write(at("build/CACHEDIR.TAG"), "").unwrap();
        let environment = |name: &str| match name {
            "CARGO_HOME" => Some(at("home").into_os_string()),
            session::TARGET_DIR_ENV => Some(at("home/target").into_os_string()),
            _ => None,
        };
        let list = std::env::join_paths([at("dep/include"), at("system/include")]).unwrap();
        let variables = [
            ("DEP_A_INCLUDE", list),
            ("DEP_A_MISSING", at("dep/later.h").into_os_string()),
            ("DEP_B_VERSION", "1.2.3".into()),
            ("DEP_B_RELATIVE", "dep/include".into()),
            (
                "DEP_C_INCLUDE",
                at("home/registry/src/index/sys-1.0.0/include").into_os_string(),
            ),
            ("DEP_C_ROOT", at("home/target/out").into_os_string()),
            ("DEP_D_ROOT", at("build/debug").into_os_string()),
            ("OTHER", at("dep").into_os_string()),
        ]
        .map(|(name, value)| (OsString::from(name), value));
        assert_eq!(
            dependency_paths(environment, variables.into_iter()),
            BTreeSet::from([
                at("dep/include"),
                at("dep/later.h"),
                at("home/target/out"),
                at("build/debug"),
            ])
        );
    }

    #[test]
    fn a_dependency_path_leaves_out_only_a_target_directory_of_cargo() {
        let directory = tempfile::tempdir().unwrap();
        let include = directory.path().join("include");
        let target = include.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let header = target.join("config.h");
        let state = || {
            let excluded = dependency_path_exclusions(&include).unwrap();
            input_state_at(&include, &[], &excluded, 0).unwrap()
        };

        std::fs::write(&header, "one").unwrap();
        let first = state();
        std::fs::write(&header, "two").unwrap();
        assert_ne!(state(), first, "headers in an ordinary `target` count");

        std::fs::write(target.join("CACHEDIR.TAG"), "").unwrap();
        let tagged = state();
        std::fs::write(&header, "three").unwrap();
        assert_eq!(state(), tagged, "build output does not count");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_dependency_path_leaves_out_the_same_directories() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("dep/include/target");
        std::fs::create_dir_all(&target).unwrap();
        let header = target.join("config.h");
        std::fs::write(&header, "one").unwrap();
        // One link names its target from the root, the other beside itself.
        let absolute = directory.path().join("absolute");
        std::os::unix::fs::symlink(directory.path().join("dep/include"), &absolute).unwrap();
        let relative = directory.path().join("dep/relative");
        std::os::unix::fs::symlink("../absolute", &relative).unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let since = SystemTime::now() + hour;
        for path in [&absolute, &relative] {
            let state = || {
                let excluded = dependency_path_exclusions(path).unwrap();
                input_state_at(path, &[], &excluded, 0).unwrap()
            };
            let _ = std::fs::remove_file(target.join("CACHEDIR.TAG"));
            let first = state();
            std::fs::write(&header, format!("ordinary {}", path.display())).unwrap();
            assert_ne!(state(), first, "headers in an ordinary `target` count");

            std::fs::write(target.join("CACHEDIR.TAG"), "").unwrap();
            let tagged = state();
            std::fs::write(&header, format!("output {}", path.display())).unwrap();
            assert_eq!(state(), tagged, "build output does not count");

            // Only the build output is newer than the run.
            crate::filetime_compat::set_file_mtime(&header, (since + hour).into()).unwrap();
            let excluded = dependency_path_exclusions(path).unwrap();
            assert!(!modified_since(path, &excluded, since, 0).unwrap());
            assert!(modified_since(path, &[], since, 0).unwrap());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dependency_path_counts_as_what_its_links_lead_to() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let at = |path: &str| root.join(path);
        for directory in ["dep/include", "home/target/out", "system", "links"] {
            std::fs::create_dir_all(at(directory)).unwrap();
        }
        std::fs::write(at("dep/Cargo.toml"), "").unwrap();
        symlink(at("dep/include"), at("links/include")).unwrap();
        symlink(at("system"), at("links/system")).unwrap();
        symlink(at("home/target"), at("links/target")).unwrap();
        // The target directory is known by its link, and named by its real path.
        let environment = |name: &str| match name {
            "CARGO_HOME" => Some(at("home").into_os_string()),
            session::TARGET_DIR_ENV => Some(at("links/target").into_os_string()),
            _ => None,
        };
        let variables = [
            ("DEP_A_INCLUDE", at("links/include")),
            ("DEP_B_INCLUDE", at("links/system")),
            ("DEP_C_ROOT", at("home/target/out")),
        ]
        .map(|(name, value)| (OsString::from(name), value.into_os_string()));
        assert_eq!(
            dependency_paths(environment, variables.into_iter()),
            BTreeSet::from([at("links/include"), at("home/target/out")])
        );
    }

    #[test]
    fn environment_digests_follow_the_value_and_not_the_checkout() {
        let [first, second] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let mappings = |root: &Path| {
            build_script_mappings_with_env(|name| {
                (name == "CARGO_MANIFEST_DIR").then(|| root.to_path_buf())
            })
        };
        let digest = |root: &Path, value: &Path| {
            environment_digest(value.to_str().unwrap(), &mappings(root))
        };
        assert_eq!(
            digest(first.path(), &first.path().join("header.h")),
            digest(second.path(), &second.path().join("header.h")),
        );
        assert_ne!(
            environment_digest("one", &[]),
            environment_digest("two", &[])
        );
        assert_ne!(environment_digest("", &[]), environment_digest("one", &[]));
    }

    #[test]
    fn the_action_descriptor_holds_digests_of_environment_values() {
        const UNSET: &str = "MBX_TEST_NEVER_SET_BY_ANYTHING";
        let prediction = Prediction {
            default_package: false,
            embedded_roots: Vec::new(),
            environment: vec!["CARGO_PKG_NAME".into(), UNSET.into()],
            head: false,
            inputs: Vec::new(),
            link_dirs: Vec::new(),
            package_files: Vec::new(),
            portable_out_dir: true,
            version: 5,
        };
        let (bytes, _) = build_action(
            &CacheDigest::blake3(b"binary"),
            &prediction,
            &CheckoutHead::Read(None),
        )
        .unwrap()
        .unwrap();
        let descriptor: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // Cargo sets this for the test process itself.
        let digest = CacheDigest::blake3(env!("CARGO_PKG_NAME").as_bytes()).hash;
        assert_eq!(descriptor["environment"]["CARGO_PKG_NAME"], *digest);
        assert_eq!(descriptor["cargo_environment"]["CARGO_PKG_NAME"], *digest);
        assert!(descriptor["environment"][UNSET].is_null());
    }

    #[test]
    fn build_script_mappings_use_the_default_cargo_home() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let mappings = build_script_mappings_with_env(|name| match name {
            "HOME" => Some(home.clone()),
            _ => None,
        });
        let registry_input = home
            .join(".cargo")
            .join("registry")
            .join("src")
            .join("index")
            .join("widget-1.0.0")
            .join("src")
            .join("lib.rs");
        let registry_key = PathBuf::from("${cargo_registry}")
            .join("src")
            .join("index")
            .join("widget-1.0.0")
            .join("src")
            .join("lib.rs");

        assert_eq!(
            normalize_environment_value(&registry_input.to_string_lossy(), &mappings),
            registry_key.to_string_lossy()
        );
        let cargo_bin = home.join(".cargo").join("bin");
        assert_eq!(
            normalize_environment_value(&cargo_bin.to_string_lossy(), &mappings),
            PathBuf::from("${cargo_home}").join("bin").to_string_lossy()
        );
    }

    /// A script can read the profile's name out of its `OUT_DIR` and emit it,
    /// so profiles that compile the script identically run it under different
    /// keys.
    #[test]
    fn build_script_runs_stay_apart_between_profiles() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let profile_of = |out_dir: &Path| {
            let mappings = build_script_mappings_with_env(|name| match name {
                "OUT_DIR" => Some(out_dir.to_path_buf()),
                session::TARGET_DIR_ENV => Some(target.clone()),
                _ => None,
            });
            execution_profile(out_dir, &mappings)
        };
        let sep = std::path::MAIN_SEPARATOR;
        for unit in ["build/app-0def/out", "build/app/0123456789abcdef/out"] {
            let debug = profile_of(&target.join("debug").join(unit));
            assert_eq!(debug, format!("${{target}}{sep}debug"));
            assert_ne!(debug, profile_of(&target.join("alt").join(unit)));
        }
        // Outside Cargo's layout the whole directory tells the runs apart.
        assert_ne!(
            profile_of(&target.join("debug/generated")),
            profile_of(&target.join("alt/generated"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolved_target_link_searches_outside_out_dir_are_not_cached() {
        let directory = tempfile::tempdir().unwrap();
        let managed = directory.path().join("managed");
        std::fs::create_dir_all(managed.join("gn_out/obj")).unwrap();
        let target = directory.path().join("target");
        std::os::unix::fs::symlink(&managed, &target).unwrap();
        let mappings = [PathMapping::new(&target, "target")];
        let resolved = target.join("gn_out/obj").canonicalize().unwrap();
        let stdout = format!("cargo:rustc-link-search=native={}\n", resolved.display());

        assert!(
            parse_prediction_with_mappings(&stdout, &mappings, None)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn embedded_root_needles_include_the_resolved_spelling() {
        let directory = tempfile::tempdir().unwrap();
        let managed = std::fs::canonicalize(directory.path())
            .unwrap()
            .join("managed");
        std::fs::create_dir_all(managed.join("out")).unwrap();
        let link = directory.path().join("target");
        std::os::unix::fs::symlink(&managed, &link).unwrap();
        let out_dir = link.join("out");

        let roots = embedded_root_needles(|name| {
            (name == "OUT_DIR").then(|| out_dir.clone().into_os_string())
        });
        let [("OUT_DIR", needles)] = roots.as_slice() else {
            panic!("expected only OUT_DIR, got {roots:?}");
        };

        assert!(needles.contains(&out_dir.to_string_lossy().into_owned()));
        assert!(needles.contains(&managed.join("out").to_string_lossy().into_owned()));
    }

    #[test]
    fn a_checkout_is_a_root_only_where_it_reaches_past_the_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = plain_canonical(temporary.path()).unwrap();
        let repository = directory.join("repository");
        let package = repository.join("ws/demo");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir(repository.join(".git")).unwrap();
        let roots = |workspace: &Path, package: &Path| {
            checkout_roots(|name| match name {
                session::WORKSPACE_ROOT_ENV => Some(workspace.to_path_buf()),
                "CARGO_MANIFEST_DIR" => Some(package.to_path_buf()),
                _ => None,
            })
        };
        assert_eq!(
            roots(&repository.join("ws"), &package),
            [("workspace_checkout", BTreeSet::from([repository.clone()]))]
        );
        assert_eq!(roots(&repository, &package), []);

        // A path dependency in another repository has its own checkout.
        let other = directory.join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        std::fs::create_dir(other.join("dependency")).unwrap();
        assert_eq!(
            roots(&repository, &other.join("dependency")),
            [("package_checkout", BTreeSet::from([other.clone()]))]
        );

        // A workspace linked into another checkout lies in both.
        #[cfg(unix)]
        {
            std::fs::create_dir(other.join("ws")).unwrap();
            let link = repository.join("link");
            std::os::unix::fs::symlink(other.join("ws"), &link).unwrap();
            assert_eq!(
                roots(&link, &link),
                [("workspace_checkout", BTreeSet::from([repository, other]))]
            );
        }
    }

    #[test]
    fn a_submodule_also_belongs_to_its_parent_projects_checkout() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = plain_canonical(temporary.path()).unwrap();
        let repository = directory.join("repository");
        let submodule = repository.join("submodule");
        let worktree = repository.join("worktree");
        for path in [
            repository.join(".git/modules/submodule"),
            repository.join(".git/worktrees/worktree"),
            submodule.join("ws"),
            worktree.join("ws"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            submodule.join(".git"),
            "gitdir: ../.git/modules/submodule\n",
        )
        .unwrap();
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../.git/worktrees/worktree\n",
        )
        .unwrap();
        std::fs::write(
            repository.join(".git/worktrees/worktree/commondir"),
            "../..\n",
        )
        .unwrap();

        assert_eq!(
            enclosing_checkouts(&submodule.join("ws")),
            [submodule, repository]
        );
        // A linked worktree is a checkout of its own, wherever it is kept.
        assert_eq!(
            enclosing_checkouts(&worktree.join("ws")),
            std::slice::from_ref(&worktree)
        );

        // A repository whose git directory is kept elsewhere looks like a
        // submodule, and its own root still tells it apart.
        let separate = worktree.join("separate");
        std::fs::create_dir_all(directory.join("git-dir")).unwrap();
        std::fs::create_dir_all(separate.join("ws")).unwrap();
        std::fs::write(separate.join(".git"), "gitdir: ../../../git-dir\n").unwrap();
        assert_eq!(
            enclosing_checkouts(&separate.join("ws")),
            [separate, worktree]
        );

        // A jj workspace has no `.git`.
        let jj = directory.join("jj");
        std::fs::create_dir_all(jj.join(".jj")).unwrap();
        std::fs::create_dir(jj.join("ws")).unwrap();
        assert_eq!(enclosing_checkouts(&jj.join("ws")), [jj]);
    }

    #[test]
    fn a_position_covers_the_package_the_workspace_and_what_links_resolve_to() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = plain_canonical(temporary.path()).unwrap();
        let repository = directory.join("repository");
        let package = repository.join("ws/demo");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir(repository.join(".git")).unwrap();
        let positions = |workspace: &Path, package: &Path| {
            checkout_positions(|name| match name {
                session::WORKSPACE_ROOT_ENV => Some(workspace.to_path_buf()),
                "CARGO_MANIFEST_DIR" => Some(package.to_path_buf()),
                _ => None,
            })
        };
        let at = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        assert_eq!(
            positions(&repository.join("ws"), &package),
            BTreeMap::from([("package", at(&["ws/demo"])), ("workspace", at(&["ws"]))])
        );
        // The same package in a workspace at another depth.
        assert_eq!(
            positions(&repository, &package),
            BTreeMap::from([("package", at(&["ws/demo"])), ("workspace", at(&[""]))])
        );

        // A dependency in no checkout, or in its own, ignores the workspace.
        let registry = directory.join("registry/dependency");
        std::fs::create_dir_all(&registry).unwrap();
        assert!(positions(&repository.join("ws"), &registry).is_empty());
        let other = directory.join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        assert_eq!(
            positions(&repository.join("ws"), &other),
            BTreeMap::from([("package", at(&[""]))])
        );

        // So does one Cargo downloaded, below a home directory kept in git. A
        // local package there keeps its position.
        std::fs::create_dir(directory.join(".git")).unwrap();
        let project = directory.join("project/ws");
        let downloaded = directory.join("registry/src/dependency");
        for path in [&project, &downloaded] {
            std::fs::create_dir_all(path).unwrap();
        }
        let with_home = |home: &Path, package: &Path| {
            checkout_positions(|name| match name {
                session::WORKSPACE_ROOT_ENV => Some(project.clone()),
                "CARGO_MANIFEST_DIR" => Some(package.to_path_buf()),
                "CARGO_HOME" => Some(home.to_path_buf()),
                _ => None,
            })
        };
        assert!(with_home(&directory, &downloaded).is_empty());
        assert_eq!(with_home(&directory, &project).len(), 2);
        assert_eq!(with_home(Path::new(""), &project).len(), 2);

        #[cfg(unix)]
        {
            let link = repository.join("link");
            std::os::unix::fs::symlink(&package, &link).unwrap();
            assert_eq!(
                positions(&repository, &link)["package"],
                at(&["link", "ws/demo"])
            );
        }
    }

    #[test]
    fn a_printed_path_names_a_checkout_only_outside_the_mapped_roots() {
        let roots = [
            ("workspace_checkout", BTreeSet::from(["/repo".to_string()])),
            (
                session::WORKSPACE_ROOT_ENV,
                BTreeSet::from(["/repo/ws".to_string()]),
            ),
        ];
        let mappings = [PathMapping::new("/repo/ws", "workspace")];
        let named = |text: &str| printed_checkouts(text.as_bytes(), b"", &roots, &mappings);
        assert_eq!(
            named("cargo::rustc-env=DATA=/repo/shared"),
            ["workspace_checkout"]
        );
        assert_eq!(
            named("cargo::rustc-env=DATA=/repo/ws-shared"),
            ["workspace_checkout"]
        );
        assert!(named("cargo::rustc-env=DATA=/repo/ws/shared").is_empty());
        assert!(named("cargo::rustc-env=DATA=/repo-two/shared").is_empty());

        // Another root at the checkout's own path does not hide it.
        let mappings = [
            PathMapping::new("/repo", "cargo_home"),
            PathMapping::new("/repo/ws", "workspace"),
        ];
        let named = |text: &str| printed_checkouts(text.as_bytes(), b"", &roots, &mappings);
        assert_eq!(
            named("cargo::rustc-env=DATA=/repo/shared"),
            ["workspace_checkout"]
        );
        assert!(named("cargo::rustc-env=DATA=/repo/ws/shared").is_empty());
    }

    #[test]
    fn embedded_roots_are_found_however_a_script_writes_them() {
        let root = r#"C:\work "a"\package"#;
        let roots = [("CARGO_MANIFEST_DIR", BTreeSet::from([root.to_string()]))];
        for written in [
            root.to_string(),
            // `{:?}`, which also escapes the quotes.
            format!("include_str!({:?});", format!(r"{root}\data.txt")),
            root.replace('\\', r"\\"),
            root.replace('\\', "/"),
            serde_json::to_string(root).unwrap(),
        ] {
            let out_dir = tempfile::tempdir().unwrap();
            std::fs::write(out_dir.path().join("generated.rs"), &written).unwrap();
            let (found, _) = search_output_tree(out_dir.path(), &roots, None).unwrap();
            assert_eq!(found, ["CARGO_MANIFEST_DIR"], "{written}");
        }

        // `{:?}` escapes a control character differently from JSON.
        let root = "/work/\u{1b}/package";
        let roots = [("CARGO_MANIFEST_DIR", BTreeSet::from([root.to_string()]))];
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(out_dir.path().join("generated.rs"), format!("{root:?}")).unwrap();
        let (found, _) = search_output_tree(out_dir.path(), &roots, None).unwrap();
        assert_eq!(found, ["CARGO_MANIFEST_DIR"]);
    }

    #[test]
    fn a_short_named_root_is_restored_as_the_receivers_short_name() {
        let mappings = |out_dir: &str, short: Option<&str>| {
            let mut mappings = vec![
                PathMapping::new(out_dir, "build_script_out_dir"),
                PathMapping::new("/registry", "cargo_registry"),
            ];
            let short = short_name_mappings(&mappings, |path| {
                (path == Path::new(out_dir))
                    .then(|| short.map(PathBuf::from))
                    .flatten()
            });
            mappings.extend(short);
            mappings
        };
        let donor = mappings("/checkout-one/build/out", Some("/CHECKO~1/build/out"));
        let printed = b"cargo:root=/CHECKO~1/build/out\ncargo:lib=/checkout-one/build/out/lib\n\
            cargo:src=/registry/src\n";
        let stored = normalize_output_text_with_aliases(printed, &donor);
        assert_eq!(
            String::from_utf8_lossy(&stored),
            "cargo:root=${build_script_out_dir:short}\ncargo:lib=${build_script_out_dir}/lib\n\
             cargo:src=${cargo_registry}/src\n"
        );

        let restored = |receiver: &[PathMapping]| {
            String::from_utf8(denormalize_output_text(&stored, receiver)).unwrap()
        };
        assert_eq!(
            restored(&mappings(
                "/checkout-two/build/out",
                Some("/CHECKO~2/build/out")
            )),
            "cargo:root=/CHECKO~2/build/out\ncargo:lib=/checkout-two/build/out/lib\n\
             cargo:src=/registry/src\n"
        );
        // A volume without short names.
        assert_eq!(
            restored(&mappings("/two/build/out", None)),
            "cargo:root=/two/build/out\ncargo:lib=/two/build/out/lib\ncargo:src=/registry/src\n"
        );
    }

    #[test]
    fn a_short_name_that_only_labels_an_archive_member_is_portable() {
        let short = r"C:\work\CHECKO~1";
        let long = r"C:\work\checkout-one";
        let roots = [(
            "OUT_DIR",
            BTreeSet::from([short.to_string(), long.to_string()]),
        )];
        let archive = |label: &str, object: &str| {
            let mut bytes = b"!<arch>\n".to_vec();
            for (name, body) in [("/", "abc"), ("//", label), ("/0", object)] {
                bytes.extend(
                    format!(
                        "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                        0,
                        "",
                        "",
                        0,
                        body.len()
                    )
                    .bytes(),
                );
                bytes.extend(body.bytes());
                bytes.extend((body.len() % 2 == 1).then_some(b'\n'));
            }
            bytes
        };
        let found = |bytes: &[u8]| {
            let out_dir = tempfile::tempdir().unwrap();
            std::fs::write(out_dir.path().join("generated"), bytes).unwrap();
            let (found, _) = search_output_tree(out_dir.path(), &roots, None).unwrap();
            !found.is_empty()
        };

        assert!(!found(&archive(&format!("{short}\\a.obj\0"), "object")));
        assert!(found(&archive("a.obj\0", short)));
        assert!(found(&archive(&format!("{long}\\a.obj\0"), "object")));
        assert!(found(short.as_bytes()));
    }

    #[test]
    fn a_short_name_below_a_checkout_root_is_not_portable() {
        for text in [
            r"cargo:root=${target}\debug\build\AWS-LC~1\out",
            r"cargo:include=${build_script_out_dir:short}\GENERA~1",
            "cargo:include=${workspace:slash}/VENDOR~1/include",
            r"cargo:include=${build_script_out_dir}\generated headers\VERYL~1\include",
            r"cargo:include=C:\tool;${target}\it's, here\VERYL~1",
        ] {
            assert!(names_short_child(text.as_bytes()), "{text}");
        }
        for text in [
            r"cargo:include=${build_script_out_dir:short}\include",
            r"cargo:include=${cargo_registry}\src\INDEXC~1.IO-\AWS-LC~1.0",
            r"cargo:flags=-I ${target}\a -I ${cargo_registry}\src\INDEXC~1.IO-",
            "cargo:root=${target}/debug\ncargo:tool=C:/PROGRA~1/tool",
            r"cargo:root=${target}\a;C:\PROGRA~1\tool",
        ] {
            assert!(!names_short_child(text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn an_unmapped_path_under_another_root_is_still_seen() {
        let mappings = [
            PathMapping::new("/physical", "target"),
            PathMapping::new("/logical/checkout", "build_script_manifest_dir"),
        ];
        let paths = ["/physical/checkout".to_string()];
        let names = |text: &str| names_unmapped_path(text.as_bytes(), &mappings, &paths);

        assert!(names("cargo:rustc-env=HERE=/physical/checkout/data"));
        assert!(!names("cargo:rustc-env=HERE=/logical/checkout/data"));
        assert!(!names("cargo:rustc-env=HERE=/physical/other"));
        assert!(!names("cargo:warning=${mbx_unmapped_path}"));
        // A path that is a root itself is rewritten as that root.
        let root = ["/physical".to_string()];
        assert!(!names_unmapped_path(b"/physical/x", &mappings, &root));
    }

    #[test]
    fn verbatim_prefixes_are_removed_from_drive_and_share_paths() {
        assert_eq!(
            without_verbatim_prefix(r"\\?\C:\work").as_deref(),
            Some(r"C:\work")
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\server\share").as_deref(),
            Some(r"\\server\share")
        );
        // A volume name is not a path without its prefix.
        assert_eq!(without_verbatim_prefix(r"\\?\Volume{0}\work"), None);
        assert_eq!(without_verbatim_prefix("/work"), None);
    }

    #[test]
    fn version_one_predictions_remain_usable() {
        let payload =
            r#"{"environment":["MODE"],"inputs":["input.h"],"portable_out_dir":true,"version":1}"#;
        let parsed = decode_prediction(payload).unwrap();
        assert!(!parsed.default_package);
        assert_eq!(parsed.inputs, ["input.h"]);
        assert_eq!(parsed.environment, ["MODE"]);
        assert_eq!(
            prediction_payload(&parsed).unwrap(),
            payload,
            "a restored v1 prediction must remain decodable after it is recorded again"
        );
        assert!(
            decode_prediction(
                r#"{"environment":[],"inputs":["input.h"],"portable_out_dir":true,"version":2}"#
            )
            .is_err(),
            "version 2 must carry its default-package mode"
        );
    }

    #[test]
    fn predictions_judged_before_resolved_paths_are_not_trusted() {
        let payload = |portable: bool, version: u8| {
            format!(
                r#"{{"default_package":false,"environment":[],"inputs":["input.h"],"portable_out_dir":{portable},"version":{version}}}"#
            )
        };
        let stale = decode_prediction(&payload(true, 2)).unwrap();
        assert!(prediction_predates_resolved_paths(&stale));
        let conservative = decode_prediction(&payload(false, 2)).unwrap();
        assert!(!prediction_predates_resolved_paths(&conservative));
        let current = decode_prediction(&payload(true, 3)).unwrap();
        assert!(!prediction_predates_resolved_paths(&current));
    }

    #[test]
    fn version_four_predictions_name_their_embedded_roots() {
        let payload = |portable: bool, roots: &str| {
            format!(
                r#"{{"default_package":false,{roots}"environment":[],"inputs":["input.h"],"portable_out_dir":{portable},"version":4}}"#
            )
        };
        let embedded = payload(false, r#""embedded_roots":["CARGO_HOME"],"#);
        let parsed = decode_prediction(&embedded).unwrap();
        assert_eq!(parsed.embedded_roots, ["CARGO_HOME"]);
        assert_eq!(prediction_payload(&parsed).unwrap(), embedded);
        assert!(decode_prediction(&payload(true, "")).is_ok());
        // The verdict and the roots must agree, and only known roots count.
        assert!(decode_prediction(&payload(false, "")).is_err());
        assert!(decode_prediction(&payload(true, r#""embedded_roots":["CARGO_HOME"],"#)).is_err());
        assert!(decode_prediction(&payload(false, r#""embedded_roots":["HOME"],"#)).is_err());
        // Earlier versions never named roots.
        assert!(
            decode_prediction(
                r#"{"default_package":false,"embedded_roots":["CARGO_HOME"],"environment":[],"inputs":["input.h"],"portable_out_dir":false,"version":3}"#
            )
            .is_err()
        );
    }

    #[test]
    fn version_five_predictions_say_whether_the_key_names_the_commit() {
        let payload = |head: &str, version: u8| {
            format!(
                r#"{{"default_package":false,"environment":[],{head}"inputs":["input.h"],"portable_out_dir":true,"version":{version}}}"#
            )
        };
        let keyed = payload(r#""head":true,"#, 5);
        let parsed = decode_prediction(&keyed).unwrap();
        assert!(parsed.head);
        assert_eq!(prediction_payload(&parsed).unwrap(), keyed);
        assert!(!decode_prediction(&payload("", 5)).unwrap().head);
        // Earlier versions never looked for the commit.
        assert!(decode_prediction(&payload(r#""head":true,"#, 4)).is_err());

        // Nor can their verdicts be trusted where a commit is checked out.
        let commit = CheckoutHead::Read(Some("a".repeat(40)));
        let none = CheckoutHead::Read(None);
        let old = decode_prediction(&payload("", 4)).unwrap();
        assert!(prediction_predates_commit_check(&old, &commit));
        assert!(prediction_predates_commit_check(
            &old,
            &CheckoutHead::Unreadable
        ));
        assert!(!prediction_predates_commit_check(&old, &none));
        let current = decode_prediction(&payload("", 5)).unwrap();
        assert!(!prediction_predates_commit_check(&current, &commit));
    }

    #[test]
    fn a_commit_is_found_in_full_or_abbreviated_in_either_case() {
        let commit = "abc1234def5678abc1234def5678abc1234def56";
        for text in [
            format!("cargo:rustc-env=GIT_HASH={commit}"),
            "const SHORT: &str = \"abc1234\";".to_owned(),
            "v1.2.3-4-gabc1234def-dirty".to_owned(),
            "ABC1234DEF5678".to_owned(),
        ] {
            assert!(embeds_commit(text.as_bytes(), commit), "{text}");
        }
        for text in ["abc123", "bc1234def5678", "abc1235", ""] {
            assert!(!embeds_commit(text.as_bytes(), commit), "{text}");
        }
    }

    #[test]
    fn a_commit_in_an_output_entry_s_name_counts_as_embedded() {
        let commit = "abc1234def5678abc1234def5678abc1234def56";
        let constant = |root: &Path, relative: &str| {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "constant\n").unwrap();
        };
        let searched = |root: &Path| search_output_tree(root, &[], Some(commit)).unwrap().1;

        let plain = tempfile::tempdir().unwrap();
        constant(plain.path(), "nested/stamp.json");
        assert!(!searched(plain.path()));

        let file = tempfile::tempdir().unwrap();
        constant(file.path(), "abc1234def.json");
        assert!(searched(file.path()));

        let directory = tempfile::tempdir().unwrap();
        constant(directory.path(), "abc1234/stamp.json");
        assert!(searched(directory.path()));

        // Wide text names it too, and LTO data may hide it.
        let wide = tempfile::tempdir().unwrap();
        let text = "abc1234"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        std::fs::write(wide.path().join("a.o"), text).unwrap();
        assert!(searched(wide.path()));
        let packed = tempfile::tempdir().unwrap();
        std::fs::write(packed.path().join("a.o"), b"BC\xc0\xde").unwrap();
        assert!(searched(packed.path()));
    }

    #[test]
    fn the_checked_out_commit_is_read_from_git_s_files() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let other = "89abcdef0123456789abcdef0123456789abcdef";
        let root = tempfile::tempdir().unwrap();
        let git_dir = root.path().join(".git");
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();

        // A detached checkout, as CI makes.
        std::fs::write(git_dir.join("HEAD"), format!("{commit}\n")).unwrap();
        assert_eq!(read_head_commit(&git_dir).as_deref(), Some(commit));

        // A branch, loose and then packed.
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(read_head_commit(&git_dir), None, "an unborn branch");
        std::fs::write(
            git_dir.join("packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted\n{other} refs/heads/main\n"),
        )
        .unwrap();
        assert_eq!(read_head_commit(&git_dir).as_deref(), Some(other));
        std::fs::write(git_dir.join("refs/heads/main"), format!("{commit}\n")).unwrap();
        assert_eq!(read_head_commit(&git_dir).as_deref(), Some(commit));

        // A linked worktree: `.git` is a file naming its own git directory,
        // whose branches live in the common directory.
        let worktree_git = git_dir.join("worktrees/linked");
        std::fs::create_dir_all(&worktree_git).unwrap();
        std::fs::write(worktree_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(worktree_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let linked = root.path().join("linked/package");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            root.path().join("linked/.git"),
            format!("gitdir: {}\n", worktree_git.display()),
        )
        .unwrap();
        let found = find_git_dir(&linked).unwrap().unwrap();
        assert_eq!(found, worktree_git);
        assert_eq!(read_head_commit(&found).as_deref(), Some(commit));

        // A nested package finds the checkout above it, and a `.git` file
        // naming nothing is not read as a checkout.
        let nested = root.path().join("crates/nested");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_git_dir(&nested).unwrap(), Some(git_dir.clone()));
        std::fs::write(root.path().join("linked/.git"), "nonsense\n").unwrap();
        assert!(find_git_dir(&linked).is_err());
        let outside = tempfile::tempdir().unwrap();
        // A temporary directory is not normally inside a checkout; only
        // check the answer when it is not.
        if !outside
            .path()
            .ancestors()
            .any(|path| path.join(".git").exists())
        {
            assert_eq!(find_git_dir(outside.path()).unwrap(), None);
        }
    }

    /// `git` run in `directory` under `root`, seeing no repository above
    /// `root`, none the test process was pointed at, and no configuration
    /// but the repository's own.
    fn fixture_git(root: &Path, directory: &Path) -> Command {
        let configuration = root.join("gitconfig");
        std::fs::write(&configuration, "").unwrap();
        let mut git = Command::new("git");
        git.current_dir(directory);
        for name in GIT_LOCATION_ENV {
            git.env_remove(name);
        }
        git.env("GIT_CEILING_DIRECTORIES", root)
            .env("GIT_CONFIG_GLOBAL", configuration)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS");
        git
    }

    /// Run `git` in a fixture and return what it printed.
    fn run_fixture_git(root: &Path, directory: &Path, arguments: &[&str]) -> String {
        let output = fixture_git(root, directory)
            .args([
                "-c",
                "user.name=mbx",
                "-c",
                "user.email=mbx@example.invalid",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A repository under `root` with one commit, and that commit's id.
    fn committed_repository(root: &Path, name: &str) -> (PathBuf, String) {
        let repository = root.join(name);
        std::fs::create_dir(&repository).unwrap();
        run_fixture_git(root, &repository, &["init", "--quiet"]);
        run_fixture_git(
            root,
            &repository,
            &["commit", "--quiet", "--allow-empty", "--message", "first"],
        );
        let commit = run_fixture_git(root, &repository, &["rev-parse", "HEAD"]);
        (repository, commit)
    }

    #[test]
    fn git_finding_no_repository_or_no_commit_reads_as_no_commit() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();

        let plain = root.join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(
            rev_parse_head(fixture_git(root, &plain)),
            CheckoutHead::Read(None),
            "no repository"
        );

        let mut relocated = fixture_git(root, &plain);
        relocated.env("GIT_DIR", root.join("missing"));
        assert_eq!(
            rev_parse_head(relocated),
            CheckoutHead::Read(None),
            "a GIT_DIR that is not a repository"
        );

        let unborn = root.join("unborn");
        std::fs::create_dir(&unborn).unwrap();
        run_fixture_git(root, &unborn, &["init", "--quiet"]);
        assert_eq!(
            rev_parse_head(fixture_git(root, &unborn)),
            CheckoutHead::Read(None),
            "a branch with no commit yet"
        );

        let (repository, commit) = committed_repository(root, "committed");
        assert_eq!(
            rev_parse_head(fixture_git(root, &repository)),
            CheckoutHead::Read(Some(commit))
        );
    }

    /// `GIT_DIR` naming a place with no commit does not hide a checkout on
    /// disk from a script that reads git's files itself.
    #[test]
    fn a_git_dir_without_a_commit_does_not_speak_for_a_checkout_on_disk() {
        let commit = CheckoutHead::Read(Some("a".repeat(40)));
        let none = CheckoutHead::Read(None);
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("checkout/crates/package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir(root.path().join("checkout/.git")).unwrap();
        assert_eq!(
            head_where_git_dir_is_named(none.clone(), &package),
            CheckoutHead::Unreadable
        );
        assert_eq!(
            head_where_git_dir_is_named(commit.clone(), &package),
            commit
        );
        assert_eq!(
            head_where_git_dir_is_named(CheckoutHead::Unreadable, &package),
            CheckoutHead::Unreadable
        );

        // With no checkout on disk there is no commit for anything to read.
        // A temporary directory is not normally inside one; only check the
        // answer when it is not.
        let outside = tempfile::tempdir().unwrap();
        if !outside
            .path()
            .ancestors()
            .any(|path| path.join(".git").exists())
        {
            assert_eq!(
                head_where_git_dir_is_named(none.clone(), outside.path()),
                none
            );
        }
    }

    /// A script reading the repository through a library is not bound by
    /// what stops `git`, so these failures must not read as "no commit".
    #[test]
    fn git_failing_on_a_repository_leaves_the_commit_unknown() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();

        // The refusal `safe.directory` lifts, as in a container that mounts
        // a checkout made by another user. Git 2.35.3 and later have the
        // switch that stands in for the other user.
        let (owned_by_another, _) = committed_repository(root, "owned-by-another");
        let mut git = fixture_git(root, &owned_by_another);
        git.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
        assert_eq!(
            rev_parse_head(git),
            CheckoutHead::Unreadable,
            "a repository git treats as another user's"
        );

        let (unsupported, _) = committed_repository(root, "unsupported");
        run_fixture_git(
            root,
            &unsupported,
            &["config", "core.repositoryformatversion", "99"],
        );
        assert_eq!(
            rev_parse_head(fixture_git(root, &unsupported)),
            CheckoutHead::Unreadable,
            "a repository format git does not support"
        );

        let (misconfigured, _) = committed_repository(root, "misconfigured");
        std::fs::write(misconfigured.join(".git/config"), "[core\n").unwrap();
        assert_eq!(
            rev_parse_head(fixture_git(root, &misconfigured)),
            CheckoutHead::Unreadable,
            "a repository whose configuration git cannot parse"
        );

        let mut missing = Command::new(root.join("no-such-git"));
        missing.current_dir(root);
        assert_eq!(
            rev_parse_head(missing),
            CheckoutHead::Unreadable,
            "git cannot be started"
        );
    }

    #[test]
    fn only_git_s_no_repository_error_is_recognised() {
        for no_repository in [
            "fatal: not a git repository (or any of the parent directories): .git\n",
            "fatal: not a git repository: '/work/missing'\n",
            "fatal: not a git repository: /work/missing\n",
            "fatal: not a git repository (or any parent up to mount point /)\n\
             Stopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).\n",
            // Git before 2.17.
            "fatal: Not a git repository (or any of the parent directories): .git\n",
            "warning: unable to access '/root/.gitconfig': Permission denied\n\
             fatal: not a git repository (or any of the parent directories): .git\r\n",
        ] {
            assert!(
                git_found_no_repository(no_repository.as_bytes()),
                "{no_repository}"
            );
        }
        for other in [
            "",
            "fatal: detected dubious ownership in repository at '/work'\n\
             To add an exception for this directory, call:\n\n\
             \tgit config --global --add safe.directory /work\n",
            // Git 2.35.2 to 2.37.
            "fatal: unsafe repository ('/work' is owned by someone else)\n",
            "fatal: cannot use bare repository '/work' (safe.bareRepository is 'explicit')\n",
            "fatal: Expected git repo version <= 1, found 99\n",
            "fatal: bad config line 1 in file .git/config\n",
            "fatal: detected dubious ownership in repository at '/not a git repository'\n",
        ] {
            assert!(!git_found_no_repository(other.as_bytes()), "{other}");
        }
    }

    #[test]
    fn cargos_package_default_excludes_generated_and_vcs_trees() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("input"), "same").unwrap();
        std::fs::create_dir(directory.path().join("target")).unwrap();
        std::fs::create_dir(directory.path().join(".git")).unwrap();
        std::fs::write(directory.path().join("target/output"), "first").unwrap();
        std::fs::write(directory.path().join(".git/HEAD"), "first").unwrap();
        let first = package_input_state(directory.path(), &[]).unwrap();
        std::fs::write(directory.path().join("target/output"), "second").unwrap();
        std::fs::write(directory.path().join(".git/HEAD"), "second").unwrap();
        let second = package_input_state(directory.path(), &[]).unwrap();
        assert_eq!(first, second);
        std::fs::write(directory.path().join("input"), "changed").unwrap();
        let changed = package_input_state(directory.path(), &[]).unwrap();
        assert_ne!(second, changed);
    }

    #[test]
    fn an_empty_changed_path_bypasses_even_beside_other_inputs() {
        assert!(
            parse_prediction(
                b"cargo:rerun-if-changed=input.h\ncargo:rerun-if-changed=\ncargo:rerun-if-env-changed=MODE\n", b"", None
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn an_out_dir_changed_path_bypasses_execution_caching() {
        let directory = tempfile::tempdir().unwrap();
        let out_dir = directory.path().join("target/build/package/out");
        let directive = format!("cargo:rerun-if-changed={}/shadow.rs\n", out_dir.display());
        let mappings = [PathMapping::new(&out_dir, "build_script_out_dir")];

        assert!(
            parse_prediction_with_mappings(&directive, &mappings, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn external_link_search_directories_are_recorded_and_must_exist() {
        let directory = tempfile::tempdir().unwrap();
        let out_dir = directory.path().join("target/debug/build/ort-abc/out");
        let cache = directory.path().join("home/.cache/ort");
        let mappings = [PathMapping::new(&out_dir, "build_script_out_dir")];

        for output in [
            format!("cargo:rustc-link-search={}\n", cache.display()),
            format!("cargo::rustc-link-search=native={}\n", cache.display()),
            format!("  cargo:rustc-link-search=native={}  \r\n", cache.display()),
            format!("cargo:rustc-flags=-l z -L {}\n", cache.display()),
            format!("cargo:rustc-flags=-L{}\n", cache.display()),
        ] {
            let prediction = parse_prediction_with_mappings(&output, &mappings, None)
                .unwrap()
                .unwrap();
            assert_eq!(prediction.link_dirs, [cache.to_string_lossy()], "{output}");
            assert_eq!(prediction.version, 6);
            let payload = prediction_payload(&prediction).unwrap();
            assert_eq!(decode_prediction(&payload).unwrap(), prediction);

            std::fs::create_dir_all(&cache).unwrap();
            assert!(!output_names_missing_link_dir(output.as_bytes(), &mappings));
            std::fs::remove_dir(&cache).unwrap();
            assert!(
                output_names_missing_link_dir(output.as_bytes(), &mappings),
                "{output}"
            );
        }
        // OUT_DIR is restored by the hit, and a relative path or a library
        // name is not a directory this check can judge.
        let restored = format!(
            "cargo:rustc-link-search=native={}/lib\ncargo:rustc-link-search=native=vendor\ncargo:rustc-flags=-l {}\n",
            out_dir.display(),
            cache.display()
        );
        assert!(!output_names_missing_link_dir(
            restored.as_bytes(),
            &mappings
        ));
        let prediction = parse_prediction_with_mappings(&restored, &mappings, None)
            .unwrap()
            .unwrap();
        assert!(prediction.link_dirs.is_empty());
        assert_eq!(prediction.version, 5);
    }

    #[test]
    fn a_link_search_path_outside_out_dir_bypasses_execution_caching() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let out_dir = target.join("debug/build/v8-abc/out");
        let mappings = [
            PathMapping::new(&out_dir, "build_script_out_dir"),
            PathMapping::new(&target, "target"),
        ];

        let outside = format!(
            "cargo:rustc-link-search={}/debug/gn_out/obj\n",
            target.display()
        );
        assert!(
            parse_prediction_with_mappings(&outside, &mappings, None)
                .unwrap()
                .is_none()
        );
        let outside_kind = format!(
            "cargo:rustc-link-search=native={}/debug/gn_out/obj\n",
            target.display()
        );
        assert!(
            parse_prediction_with_mappings(&outside_kind, &mappings, None)
                .unwrap()
                .is_none()
        );
        let lib = format!("{}/debug/gn_out/obj/lib.a", target.display());
        for directive in [
            format!("rustc-link-arg={lib}"),
            format!("rustc-link-arg-bins={lib}"),
            format!("rustc-link-arg-bin=tool={lib}"),
            format!("rustc-cdylib-link-arg={lib}"),
            format!("rustc-flags=-L {}/debug/gn_out/obj", target.display()),
            format!("rustc-link-arg={}/a.o {lib}", out_dir.display()),
        ] {
            let line = format!("cargo:{directive}\n");
            assert!(
                parse_prediction_with_mappings(&line, &mappings, None)
                    .unwrap()
                    .is_none(),
                "{directive} must bypass caching"
            );
        }
        let escaping = format!(
            "cargo:rustc-link-search=native={}/../native\n",
            out_dir.display()
        );
        assert!(
            parse_prediction_with_mappings(&escaping, &mappings, None)
                .unwrap()
                .is_none()
        );
        assert!(output_links_outside_out_dir_with(&escaping, &mappings));
        let working_dir = std::env::current_dir().unwrap();
        let relative_mappings = [
            PathMapping::new(working_dir.join("target"), "target"),
            PathMapping::new(
                working_dir.join("target/debug/build/v8-abc/out"),
                "build_script_out_dir",
            ),
        ];
        let relative = "cargo:rustc-link-search=native=target/debug/gn_out/obj\n";
        assert!(
            parse_prediction_with_mappings(relative, &relative_mappings, None)
                .unwrap()
                .is_none()
        );
        assert!(output_links_outside_out_dir_with(
            relative,
            &relative_mappings
        ));
        let attached = "cargo:rustc-flags=-Ltarget/debug/gn_out/obj\n";
        assert!(
            parse_prediction_with_mappings(attached, &relative_mappings, None)
                .unwrap()
                .is_none()
        );
        let library = "cargo:rustc-flags=-l target\n";
        assert!(
            parse_prediction_with_mappings(library, &relative_mappings, None)
                .unwrap()
                .is_some()
        );
        let nested = format!("cargo:rustc-link-search={}/sub/../lib\n", out_dir.display());
        assert!(
            parse_prediction_with_mappings(&nested, &mappings, None)
                .unwrap()
                .is_some()
        );
        let inside = format!("cargo:rustc-link-search={}/lib\n", out_dir.display());
        assert!(
            parse_prediction_with_mappings(&inside, &mappings, None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn an_input_modified_after_the_run_started_is_noticed_in_a_tree() {
        let directory = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        std::fs::create_dir(directory.path().join("sub")).unwrap();
        let file = directory.path().join("sub/input");
        std::fs::write(&file, "x").unwrap();
        for path in [&file, &directory.path().join("sub"), directory.path()] {
            crate::filetime_compat::set_file_mtime(path, filetime::FileTime::from_system_time(old))
                .unwrap();
        }
        let since = SystemTime::now() - Duration::from_secs(30);
        assert!(!modified_since(directory.path(), &[], since, 0).unwrap());
        crate::filetime_compat::set_file_mtime(&file, filetime::FileTime::now()).unwrap();
        assert!(modified_since(directory.path(), &[], since, 0).unwrap());
        assert!(
            !modified_since(directory.path(), &[directory.path().join("sub")], since, 0).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_input_includes_its_referent_contents() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let referent = directory.path().join("referent");
        let link = directory.path().join("input");
        std::fs::write(&referent, "first").unwrap();
        symlink("referent", &link).unwrap();
        let first = input_state(&link, &[]).unwrap();
        std::fs::write(referent, "second").unwrap();
        let second = input_state(&link, &[]).unwrap();
        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_input_under_a_dangling_link_counts_as_changed() {
        let directory = tempfile::tempdir().unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(directory.path().join("gone"), &link).unwrap();
        let missing = link.join("flag");

        // Nothing says what became of the link's target, and that is no error.
        let since = SystemTime::now() + Duration::from_secs(3600);
        assert!(modified_since(&missing, &[], since, 0).unwrap());
    }

    /// A checkout whose build script printed `stdout`, with git metadata
    /// whose reflog holds `reflog`. Returns the key and verification result.
    fn git_checkout(
        stdout: &str,
        reflog: &str,
        source: &str,
        skip: bool,
    ) -> (tempfile::TempDir, CompilationInputs) {
        let package = tempfile::tempdir().unwrap();
        let root = package.path();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs/tags")).unwrap();
        std::fs::create_dir_all(root.join(".git/logs")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join(".git/logs/HEAD"), reflog).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), source).unwrap();
        std::fs::write(root.join("data.txt"), "data").unwrap();
        let out_dir = root.join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(out_dir.parent().unwrap().join("output"), stdout).unwrap();
        let inputs = CompilationInputs::read(&out_dir, root, skip).unwrap();
        (package, inputs)
    }

    const GIT_SCRIPT: &str = "cargo:rerun-if-changed=.git/HEAD\ncargo:rerun-if-changed=.git/logs/HEAD\ncargo:rerun-if-changed=.git/refs/tags\n";

    #[test]
    fn clones_with_different_reflogs_share_a_key_only_without_proc_macros() {
        let key = |reflog, skip| git_checkout(GIT_SCRIPT, reflog, "", skip).1.input.digest;
        assert_eq!(key("clone a 1", true), key("clone b 2", true));
        assert_ne!(key("clone a 1", false), key("clone b 2", false));
        // Skipping is a different key from hashing, so no old entry is reused.
        assert_ne!(key("clone a 1", true), key("clone a 1", false));
    }

    #[test]
    fn other_declarations_still_change_a_key_that_skips_git_metadata() {
        let base = |script: &str| git_checkout(script, "r", "", true).1.input.digest;
        let plain = base(GIT_SCRIPT);
        // A watched file that is not git metadata is hashed.
        let watched = format!("{GIT_SCRIPT}cargo:rerun-if-changed=data.txt\n");
        let first = base(&watched);
        assert_ne!(plain, first);
        let (package, inputs) = git_checkout(&watched, "r", "", true);
        std::fs::write(package.path().join("data.txt"), "changed").unwrap();
        assert!(inputs.verify().is_err());
        // A declared variable is keyed.
        let variable = format!("{GIT_SCRIPT}cargo:rerun-if-env-changed=MBX_TEST_GIT_SKIP_VAR\n");
        assert_ne!(plain, base(&variable));
        // The always-changing empty declaration still refuses a key.
        let package = tempfile::tempdir().unwrap();
        let out_dir = package.path().join("target/debug/build/fixture/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            format!("{GIT_SCRIPT}cargo:rerun-if-changed=\n"),
        )
        .unwrap();
        assert!(CompilationInputs::read(&out_dir, package.path(), true).is_err());
    }

    #[test]
    fn git_metadata_paths_stay_keyed_by_their_declared_path() {
        let one = git_checkout("cargo:rerun-if-changed=.git/HEAD\n", "r", "", true)
            .1
            .input
            .digest;
        let two = git_checkout("cargo:rerun-if-changed=.git/logs/HEAD\n", "r", "", true)
            .1
            .input
            .digest;
        assert_ne!(one, two);
        // Declaring only git metadata is not the implicit package case.
        let (_package, inputs) = git_checkout("cargo:rerun-if-changed=.git/HEAD\n", "r", "", true);
        assert!(!inputs.implicit_package);
    }

    #[test]
    fn the_implicit_package_tree_is_still_keyed_when_skipping_is_allowed() {
        let key = |source| git_checkout("", "r", source, true).1.input.digest;
        assert_ne!(key("a"), key("b"));
        assert!(git_checkout("", "r", "a", true).1.implicit_package);
    }

    #[test]
    fn verification_ignores_a_reflog_written_during_the_compile() {
        let (package, inputs) = git_checkout(GIT_SCRIPT, "before", "", true);
        std::fs::write(package.path().join(".git/logs/HEAD"), "after").unwrap();
        inputs.verify().unwrap();
        let (package, inputs) = git_checkout(GIT_SCRIPT, "before", "", false);
        std::fs::write(package.path().join(".git/logs/HEAD"), "after").unwrap();
        assert!(inputs.verify().is_err());
    }

    #[test]
    fn a_key_without_git_metadata_is_the_original_pair() {
        let (package, inputs) = git_checkout(
            "cargo:rerun-if-changed=data.txt\ncargo:rerun-if-env-changed=MBX_TEST_GIT_SKIP_VAR\n",
            "r",
            "",
            true,
        );
        let mut paths = BTreeSet::new();
        let tree = InputTree::read(&package.path().join("data.txt"), &[], &[], &[], 0).unwrap();
        tree.files(&mut paths);
        let state = tree
            .state(&mut |path| CacheDigest::blake3_file(path))
            .unwrap();
        let expected = CacheDigest::blake3(
            &canonical_json(&(
                BTreeMap::from([("data.txt".to_owned(), state)]),
                BTreeMap::from([("MBX_TEST_GIT_SKIP_VAR".to_owned(), None::<String>)]),
            ))
            .unwrap(),
        );
        assert_eq!(inputs.input.digest, expected);
    }

    #[test]
    fn a_package_inside_git_metadata_never_skips_contents() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join(".git/checkouts/pkg");
        std::fs::create_dir_all(root.join("target/debug/build/fixture/out")).unwrap();
        std::fs::write(root.join("data.txt"), "one").unwrap();
        let out_dir = root.join("target/debug/build/fixture/out");
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            "cargo:rerun-if-changed=data.txt\n",
        )
        .unwrap();
        let before = CompilationInputs::read(&out_dir, &root, true).unwrap();
        std::fs::write(root.join("data.txt"), "two").unwrap();
        assert!(before.verify().is_err());
    }

    #[test]
    fn a_watch_spelled_into_git_metadata_but_resolving_elsewhere_keeps_its_contents() {
        let key = |data: &str| {
            let (package, _) = git_checkout("", "r", "", true);
            std::fs::write(package.path().join("data.txt"), data).unwrap();
            let out_dir = package.path().join("target/debug/build/fixture/out");
            std::fs::write(
                out_dir.parent().unwrap().join("output"),
                "cargo:rerun-if-changed=.git/../data.txt\n",
            )
            .unwrap();
            let inputs = CompilationInputs::read(&out_dir, package.path(), true).unwrap();
            inputs.input.digest
        };
        assert_ne!(key("one"), key("two"));
    }

    #[cfg(unix)]
    #[test]
    fn a_package_reached_through_an_alias_into_git_metadata_never_skips() {
        let outer = tempfile::tempdir().unwrap();
        let real = outer.path().join(".git/checkouts/pkg");
        std::fs::create_dir_all(real.join("target/debug/build/fixture/out")).unwrap();
        std::fs::write(real.join("data.txt"), "one").unwrap();
        let alias = outer.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let out_dir = alias.join("target/debug/build/fixture/out");
        std::fs::write(
            out_dir.parent().unwrap().join("output"),
            format!(
                "cargo:rerun-if-changed={}\n",
                real.join(".git/../data.txt").display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(real.join(".git")).unwrap();
        let before = CompilationInputs::read(&out_dir, &alias, true).unwrap();
        std::fs::write(real.join("data.txt"), "two").unwrap();
        assert!(before.verify().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_below_a_watched_git_directory_keeps_its_referent_keyed() {
        let key = |data: &str| {
            let (package, _) = git_checkout("", "r", "", true);
            std::fs::write(package.path().join("data.txt"), data).unwrap();
            std::os::unix::fs::symlink(
                package.path().join("data.txt"),
                package.path().join(".git/logs/link"),
            )
            .unwrap();
            let out_dir = package.path().join("target/debug/build/fixture/out");
            std::fs::write(
                out_dir.parent().unwrap().join("output"),
                "cargo:rerun-if-changed=.git/logs\n",
            )
            .unwrap();
            CompilationInputs::read(&out_dir, package.path(), true)
                .unwrap()
                .input
                .digest
        };
        assert_ne!(key("one"), key("two"));
    }

    #[test]
    fn a_bare_shaped_directory_that_is_not_dot_git_keeps_its_contents_keyed() {
        let key = |data: &str| {
            let (package, _) = git_checkout("", "r", "", true);
            let fixture = package.path().join("fixtures/repo");
            std::fs::create_dir_all(fixture.join("objects")).unwrap();
            std::fs::create_dir_all(fixture.join("refs")).unwrap();
            std::fs::write(fixture.join("HEAD"), data).unwrap();
            let out_dir = package.path().join("target/debug/build/fixture/out");
            std::fs::write(
                out_dir.parent().unwrap().join("output"),
                "cargo:rerun-if-changed=fixtures/repo/HEAD\n",
            )
            .unwrap();
            CompilationInputs::read(&out_dir, package.path(), true)
                .unwrap()
                .input
                .digest
        };
        assert_ne!(key("one"), key("two"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_middle_of_a_watched_git_path_keeps_its_referent_keyed() {
        let key = |data: &str| {
            let (package, _) = git_checkout("", "r", "", true);
            let other = package.path().join(".git/other");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("HEAD"), data).unwrap();
            std::os::unix::fs::symlink("../other", package.path().join(".git/logs/link")).unwrap();
            let out_dir = package.path().join("target/debug/build/fixture/out");
            std::fs::write(
                out_dir.parent().unwrap().join("output"),
                "cargo:rerun-if-changed=.git/logs/link/HEAD\n",
            )
            .unwrap();
            CompilationInputs::read(&out_dir, package.path(), true)
                .unwrap()
                .input
                .digest
        };
        assert_ne!(key("one"), key("two"));
    }

    fn arguments(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_a_library_without_externs_or_crate_search_paths_runs_no_proc_macro() {
        let allowed = [
            &["--crate-type", "lib"][..],
            &["--crate-type=rlib"],
            &["--crate-type", "lib,rlib"],
            &["--crate-type", "lib", "-L", "dependency=/t/deps"],
            &["--crate-type", "lib", "-Lnative=/n", "-L", "framework=/f"],
        ];
        for list in allowed {
            assert!(cannot_run_proc_macro(&arguments(list)), "{list:?}");
        }
        let refused = [
            &["--crate-type", "lib", "--extern", "dep=/d.rlib"][..],
            &["--crate-type", "lib", "--extern=dep=/d.rlib"],
            &["--crate-type", "lib", "-L", "/plain"],
            &["--crate-type", "lib", "-L/plain"],
            &["--crate-type", "lib", "-L", "all=/x"],
            &["--crate-type", "lib", "-L", "crate=/x"],
            &["--crate-type", "lib", "-L", "dependency"],
            &["--crate-type", "lib", "-L"],
            &["--crate-type", "bin"],
            &["--crate-type", "lib,cdylib"],
            &["--crate-type", "dylib"],
            &["--crate-type=staticlib"],
            &["--crate-type", "proc-macro"],
            &["--crate-type", "lib", "--crate-type", "bin"],
            &["--crate-type", "lib", "--sysroot", "/s"],
            &["--crate-type", "lib", "--sysroot=/s"],
            &["--edition=2021"],
            &["--crate-type", "lib", "@args.txt"],
        ];
        for list in refused {
            assert!(!cannot_run_proc_macro(&arguments(list)), "{list:?}");
        }
    }
}
