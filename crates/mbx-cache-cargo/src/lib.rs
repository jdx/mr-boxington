//! Cargo invocation resolution shared by mbx and embedded cache clients.
//!
//! This crate is intentionally unstable while the first embedders converge.
//! Breaking changes are made in a new pre-1.0 minor release.
#![deny(missing_docs)]

use mbx_cache_core::{CacheDigest, canonical_json};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";
const PROBE_GLOBAL_FLAGS: [&str; 3] = ["-C", "--config", "-Z"];
const PROBE_MANIFEST_TOGGLES: [&str; 3] = ["--offline", "--frozen", "--locked"];

/// Why Cargo could not report the storage roots for an invocation.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProbeFailure {
    /// Cargo could not be started or its output could not be read.
    Io(std::io::Error),
    /// Cargo exited unsuccessfully; stderr contains a bounded tail of its output.
    Exit {
        /// Cargo's process exit status.
        status: std::process::ExitStatus,
        /// The last five non-empty stderr lines, limited to 1 KiB.
        stderr: String,
    },
    /// Cargo's stdout was not valid metadata JSON.
    Json(serde_json::Error),
    /// A required metadata field was missing or was not a string.
    Schema(&'static str),
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cargo metadata I/O error: {error}"),
            Self::Exit { status, stderr } => {
                write!(f, "cargo metadata failed with {status}")?;
                if !stderr.is_empty() {
                    write!(f, ":\n{stderr}")?;
                }
                Ok(())
            }
            Self::Json(error) => write!(f, "invalid cargo metadata JSON: {error}"),
            Self::Schema(field) => write!(f, "cargo metadata {field} missing or not a string"),
        }
    }
}

impl std::error::Error for ProbeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

/// Cargo-resolved roots and the stable prediction-manifest identity for one invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoInvocation {
    /// Cargo's resolved workspace root.
    pub workspace_root: PathBuf,
    /// Cargo's resolved output directory.
    pub target_dir: PathBuf,
    /// Cargo's intermediate build directory, when reported by this Cargo version.
    pub build_dir: Option<PathBuf>,
    /// Whether a flag, environment value, or Cargo configuration explicitly selected the target.
    pub target_dir_requested: bool,
    /// Cross-checkout identity used to select the action-prediction manifest.
    pub build_identity: String,
}

/// Cargo's resolved paths without reading the lockfile for a prediction identity.
#[derive(Debug, PartialEq, Eq)]
pub struct CargoRoots {
    /// Member manifests, when reported by Cargo.
    pub workspace_members: Option<Vec<PathBuf>>,
    /// Workspace root.
    pub workspace_root: PathBuf,
    /// Output directory.
    pub target_dir: PathBuf,
    /// Intermediate directory, if reported.
    pub build_dir: Option<PathBuf>,
    /// Whether a flag, environment variable, or Cargo configuration named the
    /// target directory outright.
    ///
    /// Cargo prefers `--target-dir` over `CARGO_TARGET_DIR`, so a build carrying
    /// that flag cannot be moved by setting the environment: cargo would write
    /// where the flag says while the shim had been told the managed path, and
    /// the whole build would stop keying against anything it could reuse. The
    /// value can equal the default location and still have been asked for, so
    /// comparing paths cannot answer this.
    pub target_dir_requested: bool,
}

impl CargoRoots {
    fn into_invocation(self, arguments: &[String]) -> CargoInvocation {
        CargoInvocation {
            build_identity: build_identity(&self.workspace_root, arguments),
            workspace_root: self.workspace_root,
            target_dir: self.target_dir,
            target_dir_requested: self.target_dir_requested,
            build_dir: self.build_dir,
        }
    }
}

/// Resolve one Cargo invocation exactly enough for a cache session.
pub fn resolve(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> CargoInvocation {
    resolve_in(
        cache_root().as_deref(),
        cargo,
        arguments,
        working_dir,
        target_dir_env,
    )
}

fn resolve_in(
    cache: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> CargoInvocation {
    let (reported, arguments) = probed_roots(
        cache,
        effective_cargo_home().as_deref(),
        cargo,
        arguments,
        working_dir,
        target_dir_env.as_deref(),
        false,
    );
    resolve_with_reported(
        arguments,
        working_dir,
        target_dir_env,
        reported.ok().map(|metadata| metadata.roots),
    )
}

/// Resolve one Cargo invocation only when Cargo successfully reports its roots.
///
/// Persistent Cargo shims use this form to distinguish a usable build from an
/// invocation they should pass through, while retaining the successful
/// metadata result for the session instead of probing twice.
pub fn resolve_reported(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Option<CargoInvocation> {
    try_resolve_reported(cargo, arguments, working_dir, target_dir_env).ok()
}

/// Resolve Cargo's reported roots, preserving the reason a metadata probe failed.
///
/// Like [`resolve_reported`], this reuses successful metadata records while
/// their inputs remain valid. Failures are never cached. An unsuccessful exit
/// includes Cargo's status and the last five non-empty stderr lines, limited
/// to 1 KiB; the full stderr is also logged at debug level.
///
/// # Errors
///
/// Returns an error if Cargo cannot be run, exits unsuccessfully, or reports
/// invalid JSON or missing/non-string required metadata fields.
pub fn try_resolve_reported(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Result<CargoInvocation, ProbeFailure> {
    try_resolve_reported_from_home(
        cache_root().as_deref(),
        effective_cargo_home().as_deref(),
        cargo,
        arguments,
        working_dir,
        target_dir_env,
    )
}

#[cfg(test)]
fn resolve_reported_in(
    cache: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Option<CargoInvocation> {
    resolve_reported_from_home(
        cache,
        effective_cargo_home().as_deref(),
        cargo,
        arguments,
        working_dir,
        target_dir_env,
    )
}

/// The directory Cargo reads its home configuration from: `CARGO_HOME`, or
/// `.cargo` under the home directory when it is unset.
fn effective_cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".cargo")))
}

#[cfg(test)]
fn resolve_reported_from_home(
    cache: Option<&Path>,
    cargo_home: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Option<CargoInvocation> {
    try_resolve_reported_from_home(
        cache,
        cargo_home,
        cargo,
        arguments,
        working_dir,
        target_dir_env,
    )
    .ok()
}

fn try_resolve_reported_from_home(
    cache: Option<&Path>,
    cargo_home: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Result<CargoInvocation, ProbeFailure> {
    resolve_reported_with_members_from_home(
        cache,
        cargo_home,
        cargo,
        arguments,
        working_dir,
        target_dir_env,
        false,
    )
    .map(|roots| roots.into_invocation(arguments))
}

/// Resolve Cargo's roots and the manifests of its workspace members together.
///
/// This uses the same metadata probe and configuration as [`try_resolve_reported`].
/// Missing membership fields yield `None`, allowing older/custom Cargo frontends
/// to continue reporting roots without claiming workspace membership.
pub fn try_resolve_reported_with_members(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Result<(CargoInvocation, Option<Vec<PathBuf>>), ProbeFailure> {
    let mut roots = try_resolve_roots_with_members(cargo, arguments, working_dir, target_dir_env)?;
    let members = roots.workspace_members.take();
    Ok((roots.into_invocation(arguments), members))
}

/// Resolve paths for callers that compute the build identity later, at session start.
pub fn try_resolve_roots_with_members(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
) -> Result<CargoRoots, ProbeFailure> {
    resolve_reported_with_members_from_home(
        cache_root().as_deref(),
        effective_cargo_home().as_deref(),
        cargo,
        arguments,
        working_dir,
        target_dir_env,
        true,
    )
}

fn resolve_reported_with_members_from_home(
    cache: Option<&Path>,
    cargo_home: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
    require_members: bool,
) -> Result<CargoRoots, ProbeFailure> {
    let (reported, arguments) = probed_roots(
        cache,
        cargo_home,
        cargo,
        arguments,
        working_dir,
        target_dir_env.as_deref(),
        require_members,
    );
    let metadata = reported?;
    let mut roots = resolve_paths(arguments, working_dir, target_dir_env, Some(metadata.roots));
    roots.workspace_members = metadata.workspace_members;
    Ok(roots)
}

/// The workspace root, target directory, and build directory Cargo reported.
type ReportedRoots = (PathBuf, PathBuf, Option<PathBuf>);

#[derive(Debug)]
struct ReportedMetadata {
    roots: ReportedRoots,
    workspace_members: Option<Vec<PathBuf>>,
}

/// Probe the roots for `arguments`, and report which of them the answer is for.
///
/// Cargo hands everything after an external subcommand to it untouched, so
/// `cargo kani -Z autoharness` gives `-Z` to kani, not to Cargo, and a probe
/// that forwards it fails. Whether a word is an external subcommand or an alias
/// for a builtin is not known here, and flags after an alias belong to Cargo,
/// so the full command line is tried first. Only when that fails are the
/// arguments cut back to those Cargo reads, and the cut-back ones are the ones
/// every later step must read too.
fn probed_roots<'a>(
    cache: Option<&Path>,
    cargo_home: Option<&Path>,
    cargo: &OsStr,
    arguments: &'a [String],
    working_dir: &Path,
    target_dir_env: Option<&OsStr>,
    require_members: bool,
) -> (Result<ReportedMetadata, ProbeFailure>, &'a [String]) {
    let probe = |arguments: &[String]| {
        recalled_cargo_roots(
            cache,
            cargo_home,
            cargo,
            cargo_arguments(arguments),
            working_dir,
            target_dir_env,
            require_members,
        )
    };
    let full = probe(arguments);
    if full.is_ok() {
        return (full, arguments);
    }
    match owned_arguments(arguments) {
        Some(owned) => (probe(owned), owned),
        None => (full, arguments),
    }
}

/// The arguments up to and including a subcommand that is not a Cargo builtin,
/// when any follow it. `None` where nothing would be dropped.
fn owned_arguments(arguments: &[String]) -> Option<&[String]> {
    let arguments = cargo_arguments(arguments);
    let (index, command) = subcommand(arguments)?;
    (!is_builtin_command(command) && index + 1 < arguments.len()).then(|| &arguments[..=index])
}

/// Whether `command` is one of Cargo's own subcommands, which Cargo parses the
/// rest of the command line for, as opposed to an alias or an external command.
pub fn is_builtin_command(command: &str) -> bool {
    matches!(
        command,
        "build"
            | "check"
            | "test"
            | "run"
            | "bench"
            | "doc"
            | "rustc"
            | "rustdoc"
            | "fix"
            | "install"
            | "help"
            | "new"
            | "init"
            | "add"
            | "remove"
            | "update"
            | "fetch"
            | "clean"
            | "config"
            | "tree"
            | "search"
            | "info"
            | "login"
            | "logout"
            | "owner"
            | "package"
            | "publish"
            | "uninstall"
            | "yank"
            | "locate-project"
            | "metadata"
            | "generate-lockfile"
            | "pkgid"
            | "read-manifest"
            | "report"
            | "vendor"
            | "verify-project"
            | "version"
            | "git-checkout"
    )
}

fn resolve_with_reported(
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
    reported: Option<(PathBuf, PathBuf, Option<PathBuf>)>,
) -> CargoInvocation {
    resolve_paths(arguments, working_dir, target_dir_env, reported).into_invocation(arguments)
}

fn resolve_paths(
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<OsString>,
    reported: Option<ReportedRoots>,
) -> CargoRoots {
    let cargo_args = cargo_arguments(arguments);
    let install_source = path_install_dir(cargo_args, working_dir);
    let invocation_dir = if install_source.is_some() {
        directory_option_dir(cargo_args, working_dir)
    } else {
        invocation_dir(cargo_args, working_dir)
    };
    let workspace_root = reported
        .as_ref()
        .map(|roots| roots.0.clone())
        .unwrap_or_else(|| workspace_root(&invocation_dir));
    let flagged = target_dir_argument(cargo_args);
    let target_dir_requested = flagged.is_some()
        || target_dir_env
            .as_ref()
            .is_some_and(|value| !value.is_empty())
        || cargo_config_may_set_target_dir(
            cargo_args,
            install_source.as_deref().unwrap_or(&invocation_dir),
        );
    let build_dir = reported.as_ref().and_then(|roots| roots.2.clone());
    let target_dir = flagged
        .map(|value| absolute(&invocation_dir, value))
        .or_else(|| reported.map(|roots| roots.1))
        .or_else(|| {
            target_dir_env
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .map(|value| absolute(&invocation_dir, &value.to_string_lossy()))
        })
        .unwrap_or_else(|| workspace_root.join("target"));
    CargoRoots {
        workspace_members: None,
        workspace_root,
        target_dir,
        target_dir_requested,
        build_dir,
    }
}

#[derive(Serialize)]
struct ActionIdentity<'a> {
    version: u8,
    workspace: &'a str,
    os: &'static str,
    arch: &'static str,
}

/// Derive the prediction-manifest identity used by mbx for a Cargo command.
///
/// The command is accepted for API compatibility but deliberately does not
/// enter the identity. rustc invocation digests distinguish profiles,
/// features, targets, and compiler toolchains; keeping the surrounding Cargo
/// command here would prevent equivalent dependency compilations from sharing
/// predictions across `build`, `test`, and Clippy.
pub fn build_identity(workspace_root: &Path, _command: &[String]) -> String {
    identity_for_workspace(&workspace_marker(workspace_root))
}

/// The identities recorded for earlier states of this workspace's
/// `Cargo.lock`, newest first.
///
/// The identity is the lockfile's digest, so a dependency bump starts a
/// manifest with nothing in it although most of the graph is unchanged and
/// its results are already cached. Version control remembers what the lockfile
/// was before: the committed copy first, for an edit that has not been
/// committed yet, then the copy in `HEAD`'s first parent, which on a pull
/// request's merge commit is the base branch, then the copy each commit that
/// touched the file replaced. A shallow clone offers what it can reach, which
/// on a `fetch-depth: 1` checkout is nothing beyond `HEAD` itself. A checkout
/// that is not under Git, or a lockfile it does not track, has no history to
/// offer.
///
/// Releases before line endings were normalized digested the lockfile bytes
/// as they were, so a CRLF lockfile, a CRLF copy in history, or on a checkout
/// that converts line endings any earlier state as it was checked out, was
/// recorded under an identity of its own. Those identities are offered too,
/// each after the normalized one for the same state.
///
/// Every prediction a manifest holds is rehashed before it is trusted, so an
/// inherited one can only fail to match, never restore the wrong result.
pub fn previous_build_identities(workspace_root: &Path) -> Vec<String> {
    let Ok(lock) = std::fs::read(workspace_root.join("Cargo.lock")) else {
        return Vec::new();
    };
    let current = lockfile_marker(&lock);
    let checked_out = CacheDigest::blake3(&lock).hash;
    // A checkout that converted this lockfile converted the earlier ones too.
    let converts = current != checked_out;
    let mut seen = BTreeSet::from([current]);
    let mut identities = Vec::new();
    if seen.insert(checked_out.clone()) {
        identities.push(identity_for_workspace(&checked_out));
    }
    // History belongs to the tracked file. A lockfile Cargo generated after a
    // tracked one was deleted has none, whatever the deleted one's was.
    if git_output(
        workspace_root,
        &["ls-files", "--error-unmatch", "--", "Cargo.lock"],
    )
    .is_none()
    {
        return identities;
    }
    let limit = PREVIOUS_LOCKFILE_STATES.to_string();
    let Some(revisions) = git_output(
        workspace_root,
        &["rev-list", "-n", &limit, "HEAD", "--", "Cargo.lock"],
    ) else {
        return identities;
    };
    // A commit's own copy of the lockfile is what its successor replaced, so
    // the parent of each commit that touched the file is one state further
    // back; a root commit has no parent and is skipped.
    let revisions = String::from_utf8_lossy(&revisions);
    let candidates = ["HEAD", "HEAD^"].into_iter().map(str::to_string).chain(
        revisions
            .lines()
            .map(|revision| format!("{}^", revision.trim())),
    );
    let mut states = 0;
    for revision in candidates {
        let Some(lock) = git_output(
            workspace_root,
            &["show", &format!("{revision}:./Cargo.lock")],
        ) else {
            continue;
        };
        let normalized = lockfile_marker(&lock);
        let new_state = !seen.contains(&normalized);
        let mut markers = vec![normalized, CacheDigest::blake3(&lock).hash];
        if converts {
            markers.push(CacheDigest::blake3(&crlf_checkout(&lock)).hash);
        }
        for marker in markers {
            if seen.insert(marker.clone()) {
                identities.push(identity_for_workspace(&marker));
            }
        }
        states += usize::from(new_state);
        if states == PREVIOUS_LOCKFILE_STATES {
            break;
        }
    }
    identities
}

/// How many earlier lockfile states are offered as prediction sources.
///
/// Each one costs a manifest lookup per identity it offers when it is
/// consulted, which only happens once nothing was recorded under the current
/// identity, and a run of dependency bumps rarely goes deeper than this before
/// a build of the trunk records the newest state.
const PREVIOUS_LOCKFILE_STATES: usize = 8;

/// Git's standard output for a command run in `workspace_root`, or nothing
/// when Git is absent or the command fails.
fn git_output(workspace_root: &Path, arguments: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// The manifest identity for one workspace marker on this platform.
fn identity_for_workspace(workspace: &str) -> String {
    let bytes = canonical_json(&ActionIdentity {
        version: 3,
        workspace,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
    })
    .expect("Cargo build identity must serialize");
    CacheDigest::blake3(&bytes).hash
}

fn workspace_marker(workspace_root: &Path) -> String {
    std::fs::read(workspace_root.join("Cargo.lock")).map_or_else(
        |_| {
            workspace_root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        },
        |lock| lockfile_marker(&lock),
    )
}

/// The digest that names a lockfile's contents, with CRLF line endings read
/// as LF.
///
/// Git for Windows checks text files out with CRLF by default, while history
/// keeps the LF it was committed with. Digesting the bytes as they are would
/// give such a checkout an identity no earlier state of its lockfile can
/// match, so it could never inherit their predictions.
fn lockfile_marker(lock: &[u8]) -> String {
    if !lock.contains(&b'\r') {
        return CacheDigest::blake3(lock).hash;
    }
    let mut normalized = Vec::with_capacity(lock.len());
    let mut bytes = lock.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\r' || bytes.peek() != Some(&b'\n') {
            normalized.push(byte);
        }
    }
    CacheDigest::blake3(&normalized).hash
}

/// A lockfile as a checkout that converts line endings writes it.
fn crlf_checkout(lock: &[u8]) -> Vec<u8> {
    let mut converted = Vec::with_capacity(lock.len() + lock.len() / 32);
    let mut previous = None;
    for &byte in lock {
        if byte == b'\n' && previous != Some(b'\r') {
            converted.push(b'\r');
        }
        converted.push(byte);
        previous = Some(byte);
    }
    converted
}

/// Locate the global mbx configuration file.
///
/// On macOS, an absolute `XDG_CONFIG_HOME` overrides Application Support.
pub fn config_file_path() -> Option<PathBuf> {
    let xdg_config_home = if cfg!(target_os = "macos") {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    } else {
        None
    };
    xdg_config_home
        .or_else(dirs::config_dir)
        .map(|dir| dir.join("mbx").join("config.toml"))
}

/// Resolve the shared mbx cache root from the environment, machine config, or platform default.
///
/// Match `Config`'s environment layer: a Unicode value overrides the file, while a non-Unicode
/// value is skipped. An empty value overrides the file too, but names no usable directory
/// (`Config` rejects it once loaded), so it resolves no root rather than a relative path.
pub fn cache_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("MBX_CACHE_DIR").filter(|value| value.to_str().is_some()) {
        return (!root.is_empty()).then(|| PathBuf::from(root));
    }
    if let Some(config) = config_file_path()
        && let Ok(contents) = std::fs::read_to_string(config)
        && let Ok(document) = toml::from_str::<toml::Value>(&contents)
        && let Some(root) = document.get("cache_dir").and_then(toml::Value::as_str)
    {
        return Some(PathBuf::from(root));
    }
    dirs::cache_dir().map(|root| root.join("mbx"))
}

/// `cargo run` options that take no value. Every other option is taken to
/// have one, so an option this list does not know leaves more of the command
/// line to Cargo, never less.
const RUN_SWITCHES: [&str; 13] = [
    "all-features",
    "frozen",
    "help",
    "ignore-rust-version",
    "keep-going",
    "locked",
    "no-default-features",
    "offline",
    "quiet",
    "release",
    "timings",
    "unit-graph",
    "verbose",
];

/// The leading arguments Cargo reads as its own: those before `--`, and for
/// `cargo run` those before the first argument it gives the program.
///
/// `cargo run` hands the program everything from its first argument on,
/// options included. In `cargo run generate --config app.toml` the `--config`
/// is the program's, and reading it as Cargo's would name a configuration file
/// Cargo never opens.
///
/// Only the command spelled `run` is read this way. Cargo lets a configured
/// alias redefine the shorthand `r`, so what follows it is the program's only
/// once the caller has expanded aliases and found `run`.
pub fn cargo_arguments<T: AsRef<OsStr>>(arguments: &[T]) -> &[T] {
    let separator = arguments
        .iter()
        .position(|argument| argument.as_ref() == "--");
    let arguments = &arguments[..separator.unwrap_or(arguments.len())];
    let Some((command, "run")) = subcommand(arguments) else {
        return arguments;
    };
    // A lone `-` is a value, as it is for clap.
    let is_option = |argument: &T| {
        let argument = argument.as_ref().to_string_lossy();
        argument.len() > 1 && argument.starts_with('-')
    };
    let mut index = command + 1;
    while let Some(argument) = arguments.get(index) {
        if !is_option(argument) {
            return &arguments[..index];
        }
        let argument = argument.as_ref().to_string_lossy();
        let (takes_value, jobs) = match argument.strip_prefix("--") {
            Some(long) => (
                !long.contains('=') && !RUN_SWITCHES.contains(&long),
                long == "jobs",
            ),
            // Switches can share a dash with one option that takes a value,
            // which is the rest of the argument or else the next one.
            None => {
                let option = argument[1..].trim_start_matches(['v', 'q', 'h', 'r']);
                (option.chars().count() == 1, option == "j")
            }
        };
        index += 1;
        // A job count can be negative, so `--jobs` takes whatever follows it.
        // Any other option leaves a following option alone: its value is
        // optional, as for `--bin`, or Cargo refuses the command.
        if takes_value
            && arguments
                .get(index)
                .is_some_and(|value| jobs || !is_option(value))
        {
            index += 1;
        }
    }
    arguments
}

fn absolute(working_dir: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        working_dir.join(path)
    }
}

fn forwarded_flags(arguments: &[String], flags: &[&str]) -> Vec<String> {
    let mut forwarded = Vec::new();
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        if let Some((flag, value)) = argument
            .split_once('=')
            .filter(|(flag, _)| flags.contains(flag))
        {
            forwarded.extend([flag.to_string(), value.to_string()]);
        } else if flags.contains(&argument.as_str()) {
            if let Some(value) = remaining.next() {
                forwarded.extend([argument.clone(), value.clone()]);
            }
        } else if flags
            .iter()
            .any(|flag| flag.len() == 2 && argument.len() > 2 && argument.starts_with(flag))
        {
            forwarded.push(argument.clone());
        }
    }
    forwarded
}

fn invocation_dir(arguments: &[String], working_dir: &Path) -> PathBuf {
    flag_value(arguments, "-C")
        .map(|value| absolute(working_dir, value))
        .unwrap_or_else(|| working_dir.to_path_buf())
}

// Path installs change the probe's cwd, and manifest discovery starts from
// wherever Cargo was pointed, so resolve every directory-option spelling.
fn directory_option_dir(arguments: &[String], working_dir: &Path) -> PathBuf {
    flag_value(arguments, "-C")
        .or_else(|| flag_value(arguments, "--directory"))
        .or_else(|| {
            arguments
                .iter()
                .find_map(|arg| arg.strip_prefix("-C").filter(|value| !value.is_empty()))
        })
        .map(|value| absolute(working_dir, value))
        .unwrap_or_else(|| working_dir.to_path_buf())
}

/// Whether Cargo has a manifest to work from here.
///
/// Without one there is no package to compile, no target directory to place,
/// and nothing for a probe to report, so a metadata failure means only that
/// Cargo was run outside a project. Cargo's own diagnostic is then the useful
/// one, and the caller can hand the invocation straight to it.
pub fn manifest_in_scope(arguments: &[String], working_dir: &Path) -> bool {
    let arguments = cargo_arguments(arguments);
    let invocation = directory_option_dir(arguments, working_dir);
    // `install --path` compiles the manifest in the directory it names, which
    // it has even where the invocation directory has none, and does not walk
    // up to a surrounding workspace for it. Only a real install gives `--path`
    // that meaning: other subcommands use the same flag for their own
    // purposes, such as the local template `cargo generate --path` reads.
    // Callers expand aliases first, so an aliased install arrives spelled out.
    if let Some(source) = path_install_dir(arguments, working_dir) {
        return source.join("Cargo.toml").is_file();
    }
    match flag_value(arguments, "--manifest-path") {
        Some(manifest) => absolute(&invocation, manifest).is_file(),
        None => invocation
            .ancestors()
            .any(|directory| directory.join("Cargo.toml").is_file()),
    }
}

// Only a real install subcommand gives --path this meaning; option values
// and arguments after -- must not make an unrelated command look like one.
fn path_install_dir(arguments: &[String], working_dir: &Path) -> Option<PathBuf> {
    let arguments = cargo_arguments(arguments);
    let (_, command) = subcommand(arguments)?;
    (command == "install")
        .then(|| {
            flag_value(arguments, "--path")
                .map(|path| absolute(&directory_option_dir(arguments, working_dir), path))
        })
        .flatten()
}

// The first word that is neither a toolchain nor the value of a global option.
fn subcommand<T: AsRef<OsStr>>(arguments: &[T]) -> Option<(usize, &str)> {
    let mut remaining = arguments.iter().enumerate();
    while let Some((index, argument)) = remaining.next() {
        match argument.as_ref().to_str()? {
            "--color" | "--config" | "-Z" | "-C" | "--directory" => {
                remaining.next()?;
            }
            value if !value.starts_with('-') && !value.starts_with('+') => {
                return Some((index, value));
            }
            _ => {}
        }
    }
    None
}

/// Whether the arguments install a package from a registry or Git repository.
///
/// Such an install has no local manifest: Cargo downloads the source and
/// builds it in a scratch directory, so the roots a `cargo metadata` probe
/// reports describe whatever project the caller happens to stand in, if any.
/// `--list` only reads the install metadata and compiles nothing.
pub fn is_remote_install(arguments: &[String]) -> bool {
    let arguments = cargo_arguments(arguments);
    subcommand(arguments).is_some_and(|(_, command)| command == "install")
        && flag_value(arguments, "--path").is_none()
        && !arguments.iter().any(|argument| argument == "--list")
}

/// The target directory a remote install was explicitly given, by
/// `--target-dir` or `CARGO_TARGET_DIR`. Without one Cargo builds in a
/// directory it creates and deletes, which no cache key can name.
pub fn remote_install_target_dir(
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<&OsStr>,
) -> Option<PathBuf> {
    let invocation = directory_option_dir(cargo_arguments(arguments), working_dir);
    target_dir_argument(cargo_arguments(arguments))
        .map(|value| absolute(&invocation, value))
        .or_else(|| {
            target_dir_env
                .filter(|value| !value.is_empty())
                .map(|value| absolute(&invocation, &value.to_string_lossy()))
        })
}

/// A directory name for the package a remote install builds, stable across
/// repeated installs of it, so their prediction manifest is found again. The
/// install root, features, and other options do not enter it: predictions are
/// verified before they are trusted, so sharing one only costs a miss.
pub fn remote_install_name(arguments: &[String]) -> String {
    const VALUE_FLAGS: [&str; 24] = [
        "--version",
        "--git",
        "--branch",
        "--tag",
        "--rev",
        "--root",
        "--registry",
        "--index",
        "--features",
        "-F",
        "--bin",
        "--example",
        "--profile",
        "--target",
        "--target-dir",
        "-j",
        "--jobs",
        "--config",
        "-Z",
        "--color",
        "--message-format",
        "--directory",
        "-C",
        "--path",
    ];
    let arguments = cargo_arguments(arguments);
    let start = subcommand(arguments).map_or(arguments.len(), |(index, _)| index + 1);
    let mut packages = Vec::new();
    let mut remaining = arguments[start..].iter();
    while let Some(argument) = remaining.next() {
        if VALUE_FLAGS.contains(&argument.as_str()) {
            remaining.next();
        } else if !argument.starts_with('-') {
            packages.push(argument.as_str());
        }
    }
    let identity = canonical_json(&(
        &packages,
        flag_value(arguments, "--git"),
        flag_value(arguments, "--version"),
    ))
    .unwrap_or_default();
    let label: String = packages
        .first()
        .copied()
        .unwrap_or("git")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let hash = CacheDigest::blake3(&identity).hash;
    format!("{label}-{}", &hash[..12.min(hash.len())])
}

// Inline includes use cwd, unlike includes inside a config file. Rewrite the
// override itself: appending another include would concatenate array entries.
fn rebase_cli_include(value: &str, caller: &Path) -> String {
    fn rebase(value: &mut toml::Value, caller: &Path) {
        match value {
            toml::Value::String(path) => {
                *path = absolute(caller, path).to_string_lossy().into_owned();
            }
            toml::Value::Array(entries) => {
                for entry in entries {
                    rebase(entry, caller);
                }
            }
            toml::Value::Table(entry) => {
                if let Some(toml::Value::String(path)) = entry.get_mut("path") {
                    *path = absolute(caller, path).to_string_lossy().into_owned();
                }
            }
            _ => {}
        }
    }
    if let Ok(mut config) = toml::from_str::<toml::Value>(value)
        && config.as_table().is_some_and(|table| table.len() == 1)
        && let Some(include) = config.get_mut("include")
    {
        rebase(include, caller);
        return format!("include = {include}");
    }
    value.to_owned()
}

/// The roots a `cargo metadata` probe reports, remembered under `cache`.
///
/// The probe is a Cargo process per build, and it costs more than the shim
/// work around a hot compile once the rest has been trimmed. Its answer is a
/// function of things this crate can watch: the Cargo binary, the manifests
/// and configuration files Cargo reads on the way from the invocation
/// directory to the root, and the environment that selects a target
/// directory. A record stands while every one of those is as the probing
/// run saw it, including the ones that were absent; anything else, or no
/// cache to remember in, runs the probe.
fn recalled_cargo_roots(
    cache: Option<&Path>,
    cargo_home: Option<&Path>,
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<&OsStr>,
    require_members: bool,
) -> Result<ReportedMetadata, ProbeFailure> {
    if let Some(source) = path_install_dir(arguments, working_dir) {
        // `install --path` reads configuration from the source directory,
        // whereas metadata normally reads it from the caller's directory.
        // Probe there, retaining caller-relative CLI paths and target overrides.
        let caller = directory_option_dir(arguments, working_dir);
        let mut probe_args = Vec::new();
        if let Some(target) =
            std::env::var_os("CARGO_BUILD_TARGET_DIR").filter(|value| !value.is_empty())
        {
            // This environment setting outranks files but is itself overridden
            // by --config; insert it before the caller's explicit overrides.
            probe_args.extend([
                "--config".into(),
                format!(
                    "build.target-dir = {}",
                    toml::Value::String(
                        absolute(&caller, &target.to_string_lossy())
                            .to_string_lossy()
                            .into_owned()
                    )
                ),
            ]);
        }
        for value in config_arguments(arguments) {
            let value = if value.contains('=') {
                rebase_cli_include(value, &caller)
            } else {
                absolute(&caller, value).to_string_lossy().into_owned()
            };
            probe_args.extend(["--config".into(), value.clone()]);
            // Inline target paths also stay relative to the caller. Preserve
            // any other settings in this override and the order of overrides.
            if let Ok(config) = toml::from_str::<toml::Value>(&value)
                && let Some(target) = config
                    .get("build")
                    .and_then(|build| build.get("target-dir"))
                    .and_then(toml::Value::as_str)
            {
                probe_args.extend([
                    "--config".into(),
                    format!(
                        "build.target-dir = {}",
                        toml::Value::String(
                            absolute(&caller, target).to_string_lossy().into_owned()
                        )
                    ),
                ]);
            }
        }
        probe_args.extend(forwarded_flags(arguments, &["-Z"]));
        probe_args.push("build".into());
        probe_args.extend(
            arguments
                .iter()
                .filter(|arg| PROBE_MANIFEST_TOGGLES.contains(&arg.as_str()))
                .cloned(),
        );
        let target = target_dir_env
            .filter(|value| !value.is_empty())
            .map(|value| absolute(&caller, &value.to_string_lossy()).into_os_string());
        return recalled_cargo_roots(
            cache,
            cargo_home,
            cargo,
            &probe_args,
            &source,
            target.as_deref(),
            require_members,
        );
    }
    let probe = cache.and_then(|cache| {
        ProbeInputs::describe(
            cache,
            cargo_home,
            cargo,
            arguments,
            working_dir,
            target_dir_env,
        )
    });
    if let Some(recalled) = probe.as_ref().and_then(ProbeInputs::recall)
        && (!require_members || recalled.workspace_members.is_some())
    {
        return Ok(recalled);
    }
    let probe = probe.and_then(ProbeInputs::pin);
    let roots = cargo_roots(cargo, arguments, working_dir, target_dir_env)?;
    if let Some(probe) = probe {
        probe.remember(&roots);
    }
    Ok(roots)
}

/// Version 3 stopped remembering probes whose pins were taken within a
/// timestamp tick of a write; records from before may rest on such pins.
// Version 4 also records workspace membership alongside storage roots.
const PROBE_RECORD_VERSION: u8 = 4;

/// Remove remembered probe answers whose workspace is gone.
///
/// `workspace_is_live` says whether a checkout still exists; it should answer
/// `true` whenever that is uncertain. A record is dropped only when its
/// workspace root or the directory the probe ran in is reported absent, since
/// it can then never be recalled again. Unreadable records are left alone.
/// Returns how many records were removed, or would be with `dry_run`.
pub fn prune_probe_records(
    cache: &Path,
    workspace_is_live: impl Fn(&Path) -> bool,
    dry_run: bool,
) -> u64 {
    let Ok(listing) = std::fs::read_dir(cache.join("cargo-roots").join("v1")) else {
        return 0;
    };
    let mut removed = 0;
    for entry in listing.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Some(record) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ProbeRecord>(&bytes).ok())
        else {
            continue;
        };
        if record.version != PROBE_RECORD_VERSION || record.workspace_root.as_os_str().is_empty() {
            continue;
        }
        if workspace_is_live(&record.workspace_root) && workspace_is_live(&record.key.working_dir) {
            continue;
        }
        if dry_run || std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Everything a probe's answer was a function of, and the answer.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ProbeRecord {
    version: u8,
    key: ProbeKey,
    /// The files Cargo consulted, present or absent, as they were when the
    /// probe ran. The root manifest joins them once the probe has named it.
    pins: Vec<Pin>,
    #[serde(skip)]
    path: PathBuf,
    /// When the pins were taken, against which a recent write is judged.
    #[serde(skip)]
    observed_at: Option<SystemTime>,
    workspace_root: PathBuf,
    target_dir: PathBuf,
    build_dir: Option<PathBuf>,
    workspace_members: Option<Vec<PathBuf>>,
}

/// The inputs that select a record: an identical key with intact pins is
/// the same question, so it gets the same answer.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ProbeKey {
    cargo: PathBuf,
    arguments: Vec<String>,
    working_dir: PathBuf,
    target_dir_env: Option<String>,
    build_target_dir_env: Option<String>,
    build_dir_env: Option<String>,
    target_dir_argument: Option<String>,
    cargo_home: Option<String>,
}

/// A file as the probe found it: absent, or present with a length and
/// modification time. Length alone would miss an edit that kept the size.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pin {
    path: PathBuf,
    state: Option<(u64, u64, u32)>,
}

impl Pin {
    /// Describe `path`, or nothing when the filesystem cannot say enough
    /// about it to notice a change.
    fn describe(path: PathBuf) -> Option<Self> {
        let state = match std::fs::metadata(&path) {
            Ok(metadata) => {
                let modified = metadata
                    .modified()
                    .ok()?
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .ok()?;
                Some((metadata.len(), modified.as_secs(), modified.subsec_nanos()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        Some(Self { path, state })
    }

    fn holds(&self) -> bool {
        Pin::describe(self.path.clone()).as_ref() == Some(self)
    }

    /// Whether the file was written so shortly before `observed_at` that a
    /// second write could still land in the same timestamp tick, keeping its
    /// length and modification time while changing what Cargo reads. A
    /// modification time after `observed_at` counts as recent too. An absent
    /// file is never racy: creating it changes the pin.
    fn is_racy(&self, observed_at: SystemTime) -> bool {
        let Some((_, seconds, nanos)) = self.state else {
            return false;
        };
        let window = if nanos == 0 {
            COARSE_TIMESTAMP_RACE_WINDOW
        } else {
            FINE_TIMESTAMP_RACE_WINDOW
        };
        let modified = SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos);
        observed_at
            .duration_since(modified)
            .map_or(true, |age| age < window)
    }
}

/// Timestamp tick of a filesystem that keeps sub-second times: Linux stamps
/// files from a clock that advances once per scheduler tick, at most 10 ms,
/// and Windows from its 15.6 ms timer tick, both inside this window. Matches
/// the window `mbx-cache-core` applies to file digests.
const FINE_TIMESTAMP_RACE_WINDOW: std::time::Duration = std::time::Duration::from_millis(20);

/// Timestamp tick of a filesystem that keeps whole seconds (ext3, HFS+) or two
/// (FAT).
const COARSE_TIMESTAMP_RACE_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

struct ProbeInputs {
    key: ProbeKey,
    path: PathBuf,
    watched: Vec<PathBuf>,
}

impl ProbeInputs {
    fn describe(
        cache: &Path,
        cargo_home: Option<&Path>,
        cargo: &OsStr,
        arguments: &[String],
        working_dir: &Path,
        target_dir_env: Option<&OsStr>,
    ) -> Option<Self> {
        let cargo = resolve_program(cargo)?;
        let env =
            |name: &str| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        let key = ProbeKey {
            cargo: cargo.clone(),
            arguments: probe_arguments(arguments),
            working_dir: working_dir.to_path_buf(),
            target_dir_env: target_dir_env.map(|value| value.to_string_lossy().into_owned()),
            build_target_dir_env: env("CARGO_BUILD_TARGET_DIR"),
            build_dir_env: env("CARGO_BUILD_BUILD_DIR"),
            target_dir_argument: target_dir_argument(arguments).map(str::to_owned),
            // The directory itself rather than the variable: with the
            // variable unset it follows the home directory, and a record
            // made under one home must not answer under another.
            cargo_home: cargo_home.map(|home| home.to_string_lossy().into_owned()),
        };
        let invocation_dir = invocation_dir(arguments, working_dir);
        // Cargo finds the manifest nearest the invocation directory, or the
        // one named outright, and walks up from there for the workspace. Its
        // configuration it reads from every `.cargo` above the invocation
        // directory itself, wherever the manifest is, and from home last.
        let manifest_start = flag_value(arguments, "--manifest-path")
            .map(|manifest| absolute(&invocation_dir, manifest))
            .and_then(|manifest| manifest.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| invocation_dir.clone());
        let mut watched = vec![cargo];
        watched.extend(
            manifest_start
                .ancestors()
                .map(|directory| directory.join("Cargo.toml")),
        );
        for directory in invocation_dir.ancestors() {
            let dot_cargo = directory.join(".cargo");
            watched.push(dot_cargo.join("config.toml"));
            watched.push(dot_cargo.join("config"));
        }
        if let Some(home) = cargo_home {
            watched.push(home.join("config.toml"));
            watched.push(home.join("config"));
        }
        watched.extend(
            config_arguments(arguments)
                .map(|value| absolute(&invocation_dir, value))
                .filter(|path| path.is_file()),
        );
        // A configuration file may `include` others this list does not
        // name, and a command-line `include=` does the same. Their target
        // directory cannot be pinned, so it is not remembered. A `--config`
        // naming a file is on the list above and read like the rest.
        if config_arguments(arguments).any(|value| {
            value
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "include")
        }) || watched
            .iter()
            .skip(1)
            .filter(|path| path.file_name().is_some_and(|name| name != "Cargo.toml"))
            .any(|path| config_includes_files(path))
        {
            return None;
        }
        let selector = canonical_json(&key).ok()?;
        let path = cache
            .join("cargo-roots")
            .join("v1")
            .join(format!("{}.json", CacheDigest::blake3(&selector).hash));
        Some(Self { key, path, watched })
    }

    /// Take new pins just before running Cargo. A cache hit already validates
    /// the saved pins, including the workspace members discovered by Cargo.
    fn pin(self) -> Option<ProbeRecord> {
        let observed_at = SystemTime::now();
        let pins = self
            .watched
            .into_iter()
            .map(Pin::describe)
            .collect::<Option<Vec<_>>>()?;
        Some(ProbeRecord {
            version: PROBE_RECORD_VERSION,
            key: self.key,
            pins,
            path: self.path,
            observed_at: Some(observed_at),
            workspace_root: PathBuf::new(),
            target_dir: PathBuf::new(),
            build_dir: None,
            workspace_members: None,
        })
    }

    /// The answer an earlier probe left for this key, if its pins all hold.
    fn recall(&self) -> Option<ReportedMetadata> {
        let bytes = std::fs::read(&self.path).ok()?;
        let recorded: ProbeRecord = serde_json::from_slice(&bytes).ok()?;
        if recorded.version != PROBE_RECORD_VERSION
            || recorded.key != self.key
            || !recorded
                .pins
                .iter()
                .take(self.watched.len())
                .map(|pin| &pin.path)
                .eq(&self.watched)
            || !recorded.pins.iter().all(Pin::holds)
        {
            return None;
        }
        Some(ReportedMetadata {
            roots: (
                recorded.workspace_root,
                recorded.target_dir,
                recorded.build_dir,
            ),
            workspace_members: recorded.workspace_members,
        })
    }
}

impl ProbeRecord {
    /// Leave the answer behind for the next invocation. Best-effort: a
    /// record that cannot be written costs the next build a probe.
    fn remember(mut self, metadata: &ReportedMetadata) {
        let roots = &metadata.roots;
        if let Some(members) = &metadata.workspace_members {
            for manifest in members {
                if !self.pins.iter().any(|pin| pin.path == *manifest) {
                    let Some(pin) = Pin::describe(manifest.clone()) else {
                        return;
                    };
                    self.pins.push(pin);
                }
            }
        }
        // New directories can expand member globs without editing a manifest.
        // Keep caching their roots, but refresh membership on the next build.
        self.workspace_members = if workspace_has_member_globs(&roots.0) {
            None
        } else {
            metadata.workspace_members.clone()
        };
        let root_manifest = roots.0.join("Cargo.toml");
        if !self.pins.iter().any(|pin| pin.path == root_manifest) {
            let Some(pin) = Pin::describe(root_manifest) else {
                return;
            };
            self.pins.push(pin);
        }
        // A pin taken within a timestamp tick of the file's last write cannot
        // show a second write in that tick that kept the length, so a record
        // resting on it could keep answering for a file Cargo no longer reads.
        // The answer is still used; it just is not remembered.
        if let Some(observed_at) = self.observed_at
            && self.pins.iter().any(|pin| pin.is_racy(observed_at))
        {
            return;
        }
        self.workspace_root = roots.0.clone();
        self.target_dir = roots.1.clone();
        self.build_dir = roots.2.clone();
        let Ok(bytes) = serde_json::to_vec(&self) else {
            return;
        };
        let Some(directory) = self.path.parent() else {
            return;
        };
        if std::fs::create_dir_all(directory).is_err() {
            return;
        }
        let staged = directory.join(format!(
            ".{}.{}",
            self.path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        if std::fs::write(&staged, bytes).is_ok() && std::fs::rename(&staged, &self.path).is_err() {
            let _ = std::fs::remove_file(&staged);
        }
    }
}

/// Whether a Cargo configuration file names others through `include`.
///
/// A file that cannot be read or parsed is treated as though it did: the
/// question is whether the probe can be pinned, and a file this cannot see
/// into is one it cannot pin.
fn config_includes_files(path: &Path) -> bool {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    toml::from_str::<toml::Value>(&contents).is_ok_and(|config| config.get("include").is_some())
        || toml::from_str::<toml::Value>(&contents).is_err()
}

/// The probe command's arguments, in the order it runs them: Cargo's global
/// flags, then `metadata`, then the options that pick the manifest.
fn probe_arguments(arguments: &[String]) -> Vec<String> {
    let mut probe = forwarded_flags(arguments, &PROBE_GLOBAL_FLAGS);
    probe.extend(
        ["metadata", "--no-deps", "--format-version", "1"]
            .iter()
            .map(|argument| (*argument).to_string()),
    );
    if let Some(manifest) = flag_value(arguments, "--manifest-path") {
        probe.push("--manifest-path".into());
        probe.push(manifest.into());
    }
    probe.extend(
        arguments
            .iter()
            .filter(|argument| PROBE_MANIFEST_TOGGLES.contains(&argument.as_str()))
            .cloned(),
    );
    probe
}

/// Where `program` is, the way `Command::new` would find it.
fn resolve_program(program: &OsStr) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let names = if cfg!(windows) {
        vec![candidate.as_os_str().to_os_string(), {
            let mut exe = candidate.as_os_str().to_os_string();
            exe.push(".exe");
            exe
        }]
    } else {
        vec![candidate.as_os_str().to_os_string()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|path| path.is_file())
}

fn cargo_roots(
    cargo: &OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<&OsStr>,
) -> Result<ReportedMetadata, ProbeFailure> {
    let mut command = Command::new(cargo);
    match target_dir_argument(arguments)
        .map(OsStr::new)
        .or(target_dir_env)
    {
        Some(value) => command.env(CARGO_TARGET_DIR_ENV, value),
        None => command.env_remove(CARGO_TARGET_DIR_ENV),
    };
    command
        .current_dir(working_dir)
        .args(probe_arguments(arguments));
    let output = command.output().map_err(ProbeFailure::Io)?;
    log::debug!(
        "cargo metadata stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        return Err(ProbeFailure::Exit {
            status: output.status,
            stderr: stderr_tail(&output.stderr),
        });
    }
    parse_reported_metadata(&output.stdout)
}

#[cfg(test)]
fn parse_metadata(bytes: &[u8]) -> Result<ReportedRoots, ProbeFailure> {
    parse_reported_metadata(bytes).map(|metadata| metadata.roots)
}

fn parse_reported_metadata(bytes: &[u8]) -> Result<ReportedMetadata, ProbeFailure> {
    let metadata: serde_json::Value = serde_json::from_slice(bytes).map_err(ProbeFailure::Json)?;
    let required = |field: &'static str| {
        metadata
            .get(field)
            .and_then(|value| value.as_str())
            .map(PathBuf::from)
            .ok_or(ProbeFailure::Schema(field))
    };
    let roots = (
        required("workspace_root")?,
        required("target_directory")?,
        metadata
            .get("build_directory")
            .and_then(|value| value.as_str())
            .map(PathBuf::from),
    );
    let workspace_members = (|| -> Option<Vec<PathBuf>> {
        let ids: BTreeSet<_> = metadata
            .get("workspace_members")?
            .as_array()?
            .iter()
            .map(|id| id.as_str())
            .collect::<Option<_>>()?;
        let members: Vec<_> = metadata
            .get("packages")?
            .as_array()?
            .iter()
            .filter(|package| {
                package
                    .get("id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| ids.contains(id))
            })
            .map(|package| package.get("manifest_path")?.as_str().map(PathBuf::from))
            .collect::<Option<_>>()?;
        (members.len() == ids.len()).then_some(members)
    })();
    Ok(ReportedMetadata {
        roots,
        workspace_members,
    })
}

fn workspace_has_member_globs(root: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(root.join("Cargo.toml")) else {
        return true;
    };
    let Ok(manifest) = toml::from_str::<toml::Value>(&contents) else {
        return true;
    };
    manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
        .is_some_and(|members| {
            members
                .iter()
                .filter_map(toml::Value::as_str)
                .any(|member| member.contains(['*', '?', '[']))
        })
}

fn stderr_tail(bytes: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(bytes);
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(5)
        .collect();
    let tail = lines.into_iter().rev().collect::<Vec<_>>().join("\n");
    let mut start = tail.len().saturating_sub(1024);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    tail[start..].to_owned()
}

fn target_dir_argument(arguments: &[String]) -> Option<&str> {
    flag_value(arguments, "--target-dir")
}

fn cargo_config_may_set_target_dir(arguments: &[String], invocation_dir: &Path) -> bool {
    if std::env::var_os("CARGO_BUILD_TARGET_DIR").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    if config_arguments(arguments).any(|value| {
        value
            .split_once('=')
            .is_none_or(|(key, _)| matches!(key.trim(), "build.target-dir" | "include"))
    }) {
        return true;
    }
    let project = invocation_dir.ancestors().flat_map(|directory| {
        let cargo = directory.join(".cargo");
        [cargo.join("config.toml"), cargo.join("config")]
    });
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|root| root.join(".cargo")))
        .into_iter()
        .flat_map(|cargo| [cargo.join("config.toml"), cargo.join("config")]);
    project.chain(home).any(|path| config_may_set_target(&path))
}

fn config_arguments(arguments: &[String]) -> impl Iterator<Item = &str> {
    let mut values = Vec::new();
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        if let Some(value) = argument.strip_prefix("--config=") {
            values.push(value);
        } else if argument == "--config"
            && let Some(value) = remaining.next()
        {
            values.push(value);
        }
    }
    values.into_iter()
}

fn config_may_set_target(path: &Path) -> bool {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let Ok(config) = toml::from_str::<toml::Value>(&contents) else {
        return true;
    };
    config
        .get("build")
        .and_then(|build| build.get("target-dir"))
        .is_some()
        || config.get("include").is_some()
}

fn flag_value<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
    let joined = format!("{flag}=");
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if let Some(value) = argument.strip_prefix(&joined) {
            return Some(value);
        }
        if argument == flag {
            return arguments.next().map(String::as_str);
        }
    }
    None
}

fn workspace_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|directory| directory.join("Cargo.toml").is_file())
        .unwrap_or(start)
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cargo_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(directory.path().join("src")).unwrap();
        std::fs::write(directory.path().join("src/lib.rs"), "").unwrap();
        directory
    }

    fn fixture_root(path: &Path) -> PathBuf {
        // Cargo omits Windows verbatim prefixes; Unix may have aliases (/var).
        if cfg!(windows) {
            path.to_path_buf()
        } else {
            path.canonicalize().unwrap()
        }
    }

    #[test]
    fn a_manifest_is_in_scope_only_where_cargo_would_read_one() {
        let outside = tempfile::tempdir().unwrap();
        let outside = outside.path();
        let arguments = |value: &str| {
            value
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert!(!manifest_in_scope(&arguments("binstall"), outside));
        assert!(!manifest_in_scope(&arguments("build"), outside));

        let project = cargo_fixture();
        let project = project.path();
        let nested = project.join("src");
        assert!(manifest_in_scope(&arguments("binstall"), project));
        // Cargo walks up for the nearest manifest, so a subdirectory of a
        // package is inside it.
        assert!(manifest_in_scope(&arguments("binstall"), &nested));

        // A directory option moves the search, either way.
        assert!(manifest_in_scope(
            &[
                "-C".into(),
                project.to_string_lossy().into_owned(),
                "binstall".into()
            ],
            outside
        ));
        assert!(!manifest_in_scope(
            &[
                "--directory".into(),
                outside.to_string_lossy().into_owned(),
                "binstall".into()
            ],
            project
        ));

        // `--manifest-path` names the manifest outright rather than starting
        // a search, so a missing one is out of scope even inside a package.
        assert!(manifest_in_scope(
            &[
                "binstall".into(),
                "--manifest-path".into(),
                "Cargo.toml".into()
            ],
            project
        ));
        assert!(!manifest_in_scope(
            &["binstall".into(), "--manifest-path=src/Cargo.toml".into()],
            project
        ));

        // `install --path` names a manifest the invocation directory does not
        // have. Callers expand aliases before asking, so only a real install
        // gives `--path` that meaning here; other subcommands spend the same
        // flag on their own arguments and must not be read as path installs.
        assert!(manifest_in_scope(
            &[
                "install".into(),
                "--path".into(),
                project.to_string_lossy().into_owned()
            ],
            outside
        ));
        assert!(!manifest_in_scope(
            &[
                "generate".into(),
                "--path".into(),
                project.to_string_lossy().into_owned()
            ],
            outside
        ));
        assert!(!manifest_in_scope(
            &[
                "install".into(),
                "--path".into(),
                outside.join("absent").to_string_lossy().into_owned()
            ],
            outside
        ));
        // Arguments after `--` belong to the built program, not to Cargo.
        assert!(!manifest_in_scope(
            &[
                "run".into(),
                "--".into(),
                "--path".into(),
                project.to_string_lossy().into_owned()
            ],
            outside
        ));
    }

    #[test]
    fn lockfile_makes_identity_independent_of_checkout_path() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        std::fs::write(left.path().join("Cargo.lock"), "same").unwrap();
        std::fs::write(right.path().join("Cargo.lock"), "same").unwrap();
        let command = vec!["build".to_string(), "--workspace".to_string()];
        assert_eq!(
            build_identity(left.path(), &command),
            build_identity(right.path(), &command)
        );
    }

    #[test]
    fn cargo_commands_and_toolchain_selectors_share_predictions() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("Cargo.lock"), "same").unwrap();

        let build = vec!["build".to_string()];
        let test = vec!["test".to_string(), "--workspace".to_string()];
        let msrv = vec!["+1.91".to_string(), "check".to_string()];

        assert_eq!(
            build_identity(project.path(), &build),
            build_identity(project.path(), &test),
        );
        assert_eq!(
            build_identity(project.path(), &build),
            build_identity(project.path(), &msrv),
        );
    }

    #[test]
    fn rustc_flags_after_separator_are_not_cargo_globals() {
        let args = vec![
            "rustc".into(),
            "--".into(),
            "-C".into(),
            "opt-level=3".into(),
        ];
        assert_eq!(
            invocation_dir(cargo_arguments(&args), Path::new("/work")),
            PathBuf::from("/work")
        );
    }

    #[test]
    fn a_run_programs_arguments_are_not_cargo_arguments() {
        let own = |line: &str| {
            let arguments: Vec<String> = line.split(' ').map(str::to_owned).collect();
            cargo_arguments(&arguments).join(" ")
        };
        // Everything from the program's first argument on is the program's.
        assert_eq!(
            own("run --bin tool --features cli generate --config app.toml"),
            "run --bin tool --features cli"
        );
        assert_eq!(
            own("run -rp tool -j4 generate -C elsewhere"),
            "run -rp tool -j4"
        );
        // A job count can be negative, and is still the option's value.
        assert_eq!(own("run -j -1 generate --config app.toml"), "run -j -1");
        assert_eq!(
            own("run --jobs -1 -qj -2 generate --release"),
            "run --jobs -1 -qj -2"
        );
        assert_eq!(
            own("+nightly --color always run --release - --help"),
            "+nightly --color always run --release"
        );
        // Cargo's own options come before it, whether or not they have a value.
        assert_eq!(
            own("run --config app.toml --bin --offline generate"),
            "run --config app.toml --bin --offline"
        );
        assert_eq!(
            own("run --target=wasm32-wasip1 -- --config app.toml"),
            "run --target=wasm32-wasip1"
        );
        // An option not known to stand alone keeps what follows it with Cargo.
        let unknown = "run --new-switch generate --config app.toml";
        assert_eq!(own(unknown), unknown);
        // Other commands read options after their positional arguments, and
        // an alias can make `r` one of them.
        for other in [
            "test filter --config app.toml",
            "r filter --config app.toml",
        ] {
            assert_eq!(own(other), other);
        }
        assert_eq!(own("build -- run generate"), "build");
    }

    #[test]
    fn target_directory_flags_and_environment_are_recorded_as_explicit() {
        let directory = cargo_fixture();
        let root = directory.path();
        let cargo = OsStr::new("cargo-that-does-not-exist");
        let plain = ["build".to_string()];

        let default = resolve(cargo, &plain, root, None);
        assert_eq!(default.target_dir, root.join("target"));
        assert!(!default.target_dir_requested);

        for arguments in [
            vec!["build".into(), "--target-dir=target".into()],
            vec!["build".into(), "--target-dir".into(), "target".into()],
        ] {
            let resolved = resolve(cargo, &arguments, root, None);
            assert_eq!(resolved.target_dir, root.join("target"));
            assert!(resolved.target_dir_requested);
        }

        let from_environment = resolve(cargo, &plain, root, Some("elsewhere".into()));
        assert_eq!(from_environment.target_dir, root.join("elsewhere"));
        assert!(from_environment.target_dir_requested);

        let empty_environment = resolve(cargo, &plain, root, Some("".into()));
        assert!(!empty_environment.target_dir_requested);

        let dangling = ["build".into(), "--target-dir".into()];
        assert!(!resolve(cargo, &dangling, root, None).target_dir_requested);
    }

    #[test]
    fn project_config_that_names_the_default_target_is_still_explicit() {
        let directory = cargo_fixture();
        let root = directory.path();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"target\"\n",
        )
        .unwrap();

        let resolved = resolve(
            OsStr::new("cargo-that-does-not-exist"),
            &["build".into()],
            root,
            None,
        );

        assert_eq!(resolved.target_dir, root.join("target"));
        assert!(resolved.target_dir_requested);
    }

    #[test]
    fn command_line_config_include_may_set_the_target_directory() {
        let directory = cargo_fixture();
        let arguments = [
            "build".into(),
            "--config".into(),
            "include='target-config.toml'".into(),
        ];

        let resolved = resolve(
            OsStr::new("cargo-that-does-not-exist"),
            &arguments,
            directory.path(),
            None,
        );

        assert!(resolved.target_dir_requested);
    }

    #[test]
    fn command_line_target_config_reaches_the_cargo_probe() {
        let directory = cargo_fixture();
        let root = directory.path();
        let configured = root.join("configured-target");
        let arguments = [
            "build".into(),
            "--offline".into(),
            "--manifest-path".into(),
            root.join("Cargo.toml").display().to_string(),
            "--config".into(),
            format!("build.target-dir='{}'", configured.display()),
        ];

        let resolved =
            resolve_reported_in(None, OsStr::new("cargo"), &arguments, root, None).unwrap();

        assert_eq!(resolved.target_dir, configured);
        assert!(resolved.target_dir_requested);
    }

    #[test]
    fn remote_installs_are_installs_without_a_path_or_listing() {
        let remote = |words: &[&str]| {
            is_remote_install(
                &words
                    .iter()
                    .map(|word| word.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        assert!(remote(&["install", "ripgrep"]));
        assert!(remote(&[
            "+stable",
            "install",
            "--git",
            "https://example.com/r"
        ]));
        assert!(remote(&[
            "--color",
            "always",
            "install",
            "--version",
            "1.0.0",
            "x"
        ]));
        assert!(!remote(&["install", "--path", "."]));
        assert!(!remote(&["install", "--path=."]));
        assert!(!remote(&["install", "--list"]));
        assert!(!remote(&["build"]));
        assert!(!remote(&["-C", "install", "build"]));
        assert!(!remote(&["run", "--", "install", "x"]));
    }

    #[test]
    fn remote_install_target_is_the_one_the_caller_named() {
        let words = |words: &[&str]| {
            words
                .iter()
                .map(|word| word.to_string())
                .collect::<Vec<_>>()
        };
        let cwd = Path::new("/work");
        assert_eq!(
            remote_install_target_dir(&words(&["install", "x"]), cwd, None),
            None
        );
        assert_eq!(
            remote_install_target_dir(&words(&["install", "x", "--target-dir", "out"]), cwd, None),
            Some(PathBuf::from("/work/out"))
        );
        assert_eq!(
            remote_install_target_dir(&words(&["install", "x"]), cwd, Some(OsStr::new("/env"))),
            Some(PathBuf::from("/env"))
        );
        assert_eq!(
            remote_install_target_dir(
                &words(&["install", "x", "--target-dir=flag"]),
                cwd,
                Some(OsStr::new("/env"))
            ),
            Some(PathBuf::from("/work/flag"))
        );
        assert_eq!(
            remote_install_target_dir(&words(&["install", "x"]), cwd, Some(OsStr::new(""))),
            None
        );
    }

    #[test]
    fn remote_install_name_ignores_options_that_do_not_change_the_package() {
        let name = |words: &[&str]| {
            remote_install_name(
                &words
                    .iter()
                    .map(|word| word.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        let plain = name(&["install", "helloworld-rs"]);
        assert!(plain.starts_with("helloworld-rs-"));
        assert_eq!(
            plain,
            name(&[
                "install",
                "--root",
                "out",
                "--force",
                "helloworld-rs",
                "--locked"
            ])
        );
        assert_ne!(plain, name(&["install", "helloworld-rs", "--version", "2"]));
        assert_ne!(plain, name(&["install", "other"]));
        assert!(name(&["install", "--git", "https://example.com/r"]).starts_with("git-"));
        assert_ne!(
            name(&["install", "--git", "https://example.com/a"]),
            name(&["install", "--git", "https://example.com/b"])
        );
        assert!(!name(&["install", "../evil/x"]).contains('/'));
    }

    #[test]
    fn path_install_probes_source_config_and_preserves_caller_relative_targets() {
        let source = cargo_fixture();
        let caller = cargo_fixture();
        let source_root = fixture_root(source.path());
        let caller_root = fixture_root(caller.path());
        for (root, target) in [
            (source_root.as_path(), "source-target"),
            (caller_root.as_path(), "caller-target"),
        ] {
            std::fs::create_dir_all(root.join(".cargo")).unwrap();
            std::fs::write(
                root.join(".cargo/config.toml"),
                format!("[build]\ntarget-dir = '{target}'\n"),
            )
            .unwrap();
        }
        let arguments = vec![
            "install".into(),
            format!("--path={}", source_root.as_path().display()),
            "--offline".into(),
        ];
        let cache = tempfile::tempdir().unwrap();
        let resolve = |args: &[String], target| {
            resolve_reported_in(
                Some(cache.path()),
                OsStr::new("cargo"),
                args,
                caller_root.as_path(),
                target,
            )
            .unwrap()
        };
        let roots = resolve(&arguments, None);
        assert_eq!(roots.workspace_root, source_root.as_path());
        assert_eq!(
            roots.target_dir,
            source_root.as_path().join("source-target")
        );
        assert!(roots.target_dir_requested);

        let mut flagged = arguments.clone();
        flagged.extend(["--target-dir".into(), "flag-target".into()]);
        assert_eq!(
            resolve(&flagged, None).target_dir,
            caller_root.as_path().join("flag-target")
        );
        assert_eq!(
            resolve(&arguments, Some("env-target".into())).target_dir,
            caller_root.as_path().join("env-target")
        );
        let mut configured = arguments.clone();
        configured.extend(["--config".into(), "build.target-dir='cli-target'".into()]);
        assert_eq!(
            resolve(&configured, None).target_dir,
            caller_root.as_path().join("cli-target")
        );

        // A warm metadata cache must watch the installed source's config.
        std::fs::write(
            source_root.as_path().join(".cargo/config.toml"),
            "[build]\ntarget-dir = 'changed-source-target'\n",
        )
        .unwrap();
        assert_eq!(
            resolve(&arguments, None).target_dir,
            source_root.as_path().join("changed-source-target")
        );
    }

    #[test]
    fn path_install_directory_flags_rebase_the_source_and_target() {
        let source = cargo_fixture();
        let source_root = fixture_root(source.path());
        let caller = source_root.parent().unwrap();
        let directory = source_root.file_name().unwrap().to_str().unwrap();
        for flags in [
            vec!["--directory".into(), directory.into()],
            vec![format!("--directory={directory}")],
            vec!["-C".into(), directory.into()],
            vec![format!("-C{directory}")],
        ] {
            let mut arguments = flags;
            arguments.extend(
                [
                    "install",
                    "--path",
                    ".",
                    "--target-dir",
                    "shared",
                    "--offline",
                ]
                .map(str::to_owned),
            );
            let roots =
                resolve_reported_in(None, OsStr::new("cargo"), &arguments, caller, None).unwrap();
            assert_eq!(roots.workspace_root, source_root);
            assert_eq!(roots.target_dir, source_root.join("shared"));
            assert!(roots.target_dir_requested);
        }
    }

    #[test]
    fn path_install_cli_includes_keep_caller_paths_and_override_order() {
        let source = cargo_fixture();
        let caller = cargo_fixture();
        let source_root = fixture_root(source.path());
        let caller_root = fixture_root(caller.path());
        for (root, target) in [
            (&caller_root, "caller-target"),
            (&source_root, "wrong-target"),
        ] {
            std::fs::create_dir_all(root.join(".config")).unwrap();
            std::fs::write(
                root.join(".config/extra.toml"),
                format!("[build]\ntarget-dir = '{target}'\n"),
            )
            .unwrap();
        }
        let resolve = |overrides: &[&str]| {
            let mut args = vec![
                "install".into(),
                "--path".into(),
                source_root.display().to_string(),
                "--offline".into(),
            ];
            for value in overrides {
                args.extend(["--config".into(), (*value).into()]);
            }
            resolve_reported_in(None, OsStr::new("cargo"), &args, &caller_root, None)
        };
        for include in [
            "include=['.config/extra.toml']",
            "include=[{path='.config/extra.toml'}, {path='.config/missing.toml', optional=true}]",
        ] {
            assert_eq!(
                resolve(&[include]).unwrap().target_dir,
                caller_root.join("caller-target")
            );
            assert_eq!(
                resolve(&[include, "build.target-dir='override'"])
                    .unwrap()
                    .target_dir,
                caller_root.join("override")
            );
        }
        let absolute_include = format!(
            "include=[{}]",
            toml::Value::String(caller_root.join(".config/extra.toml").display().to_string())
        );
        assert_eq!(
            resolve(&[&absolute_include]).unwrap().target_dir,
            caller_root.join("caller-target")
        );
        assert!(resolve(&["include=['.config/missing.toml']"]).is_none());

        // Keep unsupported Cargo values invalid instead of repairing them.
        assert!(resolve(&["include=42"]).is_none());
    }

    /// A stand-in Cargo that answers `metadata` and logs every call.
    #[cfg(unix)]
    fn logging_cargo(directory: &Path, project: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let script = directory.join("cargo");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \" $* \" in *' metadata '*) printf '{{\"workspace_root\":\"{root}\",\"target_directory\":\"{root}/target\",\"packages\":[]}}';; esac\n",
                log = log.display(),
                root = project.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A stand-in Cargo whose reported directories follow what it is given,
    /// so a record recalled for the wrong inputs is visibly wrong rather than
    /// accidentally right.
    #[cfg(unix)]
    fn build_dir_cargo(directory: &Path, project: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let script = directory.join("cargo");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \" $* \" in *' metadata '*) target=\"${{CARGO_TARGET_DIR:-{root}/target}}\"; build=\"${{CARGO_BUILD_BUILD_DIR:-$target/build-dir}}\"; printf '{{\"workspace_root\":\"{root}\",\"target_directory\":\"%s\",\"build_directory\":\"%s\",\"packages\":[]}}' \"$target\" \"$build\";; esac\n",
                log = log.display(),
                root = project.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn probes(log: &Path) -> usize {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("metadata"))
            .count()
    }

    /// Wait out the timestamp tick of the files just written, so a probe
    /// taken next is old enough to be remembered. The fixtures live in the
    /// temporary directory, so a file written there shows which window a
    /// pin taken from them falls under.
    fn settle() {
        let probe = tempfile::NamedTempFile::new().unwrap();
        let coarse = probe
            .as_file()
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
            .is_none_or(|since| since.subsec_nanos() == 0);
        std::thread::sleep(if coarse {
            COARSE_TIMESTAMP_RACE_WINDOW + FINE_TIMESTAMP_RACE_WINDOW
        } else {
            FINE_TIMESTAMP_RACE_WINDOW * 2
        });
    }

    /// A stand-in Cargo that, like the real one for `metadata`, refuses the
    /// unstable `-Z` and `-C` flags it was not told to expect.
    #[cfg(unix)]
    fn stable_cargo(directory: &Path, project: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let script = directory.join("cargo");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \" $* \" in *' -Z'*|*' -C'*) exit 101;; esac\ncase \" $* \" in *' metadata '*) printf '{{\"workspace_root\":\"{root}\",\"target_directory\":\"{root}/target\",\"packages\":[]}}';; esac\n",
                log = log.display(),
                root = project.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[test]
    #[cfg(unix)]
    fn flags_after_an_external_subcommand_stay_out_of_the_probe() {
        let directory = cargo_fixture();
        let root = directory.path();
        let scratch = tempfile::tempdir().unwrap();
        let log = scratch.path().join("log");
        let cargo = stable_cargo(scratch.path(), root, &log);
        let resolve = |words: &[&str]| {
            let arguments = words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>();
            resolve_reported_in(None, cargo.as_os_str(), &arguments, root, None)
        };

        for words in [
            &["foo", "-Z", "x"][..],
            &["foo", "-Zx"],
            &["foo", "-C", "dir"],
            &["foo", "autoharness", "-Z", "autoharness"],
            &["+stable", "foo", "-Z", "x"],
        ] {
            let resolved = resolve(words).unwrap_or_else(|| panic!("{words:?} was refused"));
            assert_eq!(resolved.workspace_root, root, "{words:?}");
            // The directory option is the plugin's, so it moves nothing.
            assert_eq!(resolved.target_dir, root.join("target"), "{words:?}");
        }

        // Cargo's own flags, before the subcommand, still reach the probe, and a
        // failure there is not retried into success.
        assert!(resolve(&["-Z", "x", "foo"]).is_none());
        // A builtin parses its whole command line: a bad flag is Cargo's to report.
        assert!(resolve(&["build", "-Z", "x"]).is_none());
        assert!(resolve(&["build", "-C", "dir"]).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn flags_after_an_alias_or_external_subcommand_still_reach_a_probe_that_accepts_them() {
        let directory = cargo_fixture();
        let root = directory.path();
        let scratch = tempfile::tempdir().unwrap();
        let log = scratch.path().join("log");
        let cargo = logging_cargo(scratch.path(), root, &log);
        let arguments = ["b", "--config", "net.offline=true"].map(str::to_owned);
        resolve_reported_in(None, cargo.as_os_str(), &arguments, root, None).unwrap();
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(
            logged.contains("--config net.offline=true"),
            "an alias is Cargo's to parse: {logged}"
        );
        assert_eq!(probes(&log), 1, "{logged}");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_members_reuse_the_probe_and_watch_member_manifests() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = cargo_fixture();
        let root = fixture_root(directory.path());
        let cache = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let member = root.join("member/Cargo.toml");
        std::fs::create_dir_all(member.parent().unwrap()).unwrap();
        std::fs::write(&member, "[package]\nname='member'\nversion='0.1.0'\n").unwrap();
        let cargo = scratch.path().join("cargo");
        let log = scratch.path().join("log");
        std::fs::write(&cargo, "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$dir/log\"\ncat \"$dir/metadata.json\"\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            scratch.path().join("metadata.json"),
            serde_json::to_vec(&serde_json::json!({
                "workspace_root": root, "target_directory": root.join("target"),
                "workspace_members": ["member"],
                "packages": [{"id":"member", "manifest_path":member}]
            }))
            .unwrap(),
        )
        .unwrap();
        settle();
        let args = ["build", "--config=net.offline=true", "-Zbindeps"].map(String::from);
        let resolve = || {
            resolve_reported_with_members_from_home(
                Some(cache.path()),
                None,
                cargo.as_os_str(),
                &args,
                &root,
                None,
                true,
            )
            .unwrap()
        };
        for _ in 0..2 {
            assert_eq!(resolve().workspace_members, Some(vec![member.clone()]));
        }
        assert_eq!(probes(&log), 1);
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(
            logged.contains("--config net.offline=true -Zbindeps metadata"),
            "{logged}"
        );
        std::fs::write(
            &member,
            "[package]\nname='member'\nversion='0.1.1'\n# changed\n",
        )
        .unwrap();
        resolve();
        assert_eq!(
            probes(&log),
            2,
            "a member manifest edit must invalidate membership"
        );
    }

    #[cfg(unix)]
    #[test]
    fn glob_workspaces_refresh_members_without_discarding_cached_roots() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = cargo_fixture();
        let root = fixture_root(directory.path());
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['crates/*']\n",
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let cargo = scratch.path().join("cargo");
        let log = scratch.path().join("log");
        std::fs::write(&cargo, "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$dir/log\"\ncat \"$dir/metadata.json\"\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = ["build".to_owned()];
        for count in 1..=2 {
            let mut packages = Vec::new();
            let mut ids = Vec::new();
            for n in 0..count {
                let manifest = root.join(format!("crates/member{n}/Cargo.toml"));
                if !manifest.exists() {
                    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
                    std::fs::write(&manifest, "[package]\nname='member'\nversion='0.1.0'\n")
                        .unwrap();
                }
                let id = format!("member{n}");
                packages.push(serde_json::json!({"id":id, "manifest_path":manifest}));
                ids.push(id);
            }
            std::fs::write(
                scratch.path().join("metadata.json"),
                serde_json::to_vec(&serde_json::json!({
                    "workspace_root":root, "target_directory":root.join("target"),
                    "workspace_members":ids, "packages":packages
                }))
                .unwrap(),
            )
            .unwrap();
            settle();
            let roots = resolve_reported_with_members_from_home(
                Some(cache.path()),
                None,
                cargo.as_os_str(),
                &args,
                &root,
                None,
                true,
            )
            .unwrap();
            assert_eq!(roots.workspace_members.unwrap().len(), count);
            assert_eq!(probes(&log), count);
            resolve_reported_from_home(
                Some(cache.path()),
                None,
                cargo.as_os_str(),
                &args,
                &root,
                None,
            )
            .unwrap();
            assert_eq!(
                probes(&log),
                count,
                "root-only callers can still reuse the record"
            );
        }
    }

    #[test]
    fn metadata_selects_only_workspace_members_and_rejects_incomplete_membership() {
        let metadata = serde_json::json!({
            "workspace_root":"/project", "target_directory":"/project/target",
            "workspace_members":["member"],
            "packages":[
                {"id":"member", "manifest_path":"/project/member/Cargo.toml"},
                {"id":"vendor", "manifest_path":"/project/vendor/dep/Cargo.toml"}
            ]
        });
        let parsed = parse_reported_metadata(&serde_json::to_vec(&metadata).unwrap()).unwrap();
        assert_eq!(
            parsed.workspace_members,
            Some(vec![PathBuf::from("/project/member/Cargo.toml")])
        );
        let mut incomplete = metadata;
        incomplete["workspace_members"] = serde_json::json!(["missing"]);
        assert!(
            parse_reported_metadata(&serde_json::to_vec(&incomplete).unwrap())
                .unwrap()
                .workspace_members
                .is_none()
        );
    }

    #[test]
    fn reported_intermediates_survive_resolution_and_cached_records() {
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let arguments = ["build".to_owned()];
        let roots = (
            root.to_path_buf(),
            root.join("target"),
            Some(root.join("intermediates")),
        );
        let resolved = resolve_with_reported(&arguments, root, None, Some(roots.clone()));
        assert_eq!(resolved.build_dir, roots.2);
        let describe = || {
            ProbeInputs::describe(
                cache.path(),
                None,
                OsStr::new("cargo"),
                &arguments,
                root,
                None,
            )
            .unwrap()
        };
        settle();
        describe().pin().unwrap().remember(&ReportedMetadata {
            roots: roots.clone(),
            workspace_members: None,
        });
        assert_eq!(
            describe().recall().map(|metadata| metadata.roots),
            Some(roots.clone())
        );
        let mut changed = describe();
        changed.watched.push(root.join("new-config.toml"));
        assert!(changed.recall().is_none());
        let old_cargo =
            resolve_with_reported(&arguments, root, None, Some((roots.0, roots.1, None)));
        assert_eq!(old_cargo.build_dir, None);
    }

    /// The environment variable that names the child run of the test below.
    #[cfg(unix)]
    const BUILD_DIR_PROBE_CHILD: &str = "MBX_CARGO_BUILD_DIR_PROBE_CHILD";

    /// Take a reported build directory through the whole probe path: Cargo
    /// reports it, resolution carries it, and the record answers for it. The
    /// sibling test above hands the roots in by hand, so it cannot tell
    /// whether `cargo metadata` output is read at all, nor whether the
    /// inputs that select a build directory select a record. Here the
    /// stand-in Cargo derives what it reports from `CARGO_BUILD_BUILD_DIR`
    /// and `CARGO_TARGET_DIR`, so a record recalled for the wrong inputs
    /// reports the wrong directory instead of the right one by chance. The
    /// body runs in a child copy of the test binary because it sets process
    /// environment, which is not safe beside tests reading it in parallel.
    #[test]
    #[cfg(unix)]
    fn a_probed_build_directory_is_parsed_recalled_and_rekeyed() {
        if std::env::var_os(BUILD_DIR_PROBE_CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                    "tests::a_probed_build_directory_is_parsed_recalled_and_rekeyed",
                ])
                .env(BUILD_DIR_PROBE_CHILD, "1")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET_DIR")
                .status()
                .unwrap();
            assert!(status.success(), "the child run of this test failed");
            return;
        }

        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let log = root.join("cargo.log");
        let cargo = build_dir_cargo(root, root, &log);
        let home = root.join("cargo-home");
        let resolve = |arguments: &[String]| {
            resolve_reported_from_home(
                Some(cache.path()),
                Some(&home),
                cargo.as_os_str(),
                arguments,
                root,
                None,
            )
            .unwrap()
        };
        let build = ["build".to_string()];
        settle();

        // What Cargo reported is what resolution carries.
        let first = resolve(&build);
        assert_eq!(first.build_dir, Some(root.join("target/build-dir")));
        assert_eq!(probes(&log), 1);

        // The same question again is answered from the record, not Cargo.
        assert_eq!(resolve(&build).build_dir, first.build_dir);
        assert_eq!(probes(&log), 1);

        // The environment that selects a build directory is part of the key.
        let elsewhere = root.join("elsewhere");
        // SAFETY: this child process runs this test and no other.
        unsafe { std::env::set_var("CARGO_BUILD_BUILD_DIR", &elsewhere) };
        assert_eq!(resolve(&build).build_dir, Some(elsewhere));
        assert_eq!(probes(&log), 2);
        // SAFETY: as above.
        unsafe { std::env::remove_var("CARGO_BUILD_BUILD_DIR") };
        assert_eq!(resolve(&build).build_dir, first.build_dir);
        assert_eq!(probes(&log), 2);

        // So is a target directory named on the command line, which the
        // probe never sees among its own arguments.
        let other_target = root.join("other-target");
        let targeted = [
            "build".to_string(),
            "--target-dir".to_string(),
            other_target.display().to_string(),
        ];
        let with_target = resolve(&targeted);
        assert_eq!(with_target.build_dir, Some(other_target.join("build-dir")));
        assert_eq!(probes(&log), 3);
        assert_eq!(resolve(&targeted).build_dir, with_target.build_dir);
        assert_eq!(resolve(&build).build_dir, first.build_dir);
        assert_eq!(probes(&log), 3);
    }

    #[test]
    #[cfg(unix)]
    fn a_probe_is_remembered_while_what_cargo_read_stands() {
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let log = root.join("cargo.log");
        let cargo = logging_cargo(root, root, &log);
        let arguments = ["build".to_string(), "--locked".to_string()];
        let home = root.join("cargo-home");
        let resolve = |target_dir_env: Option<&str>| {
            resolve_reported_from_home(
                Some(cache.path()),
                Some(&home),
                cargo.as_os_str(),
                &arguments,
                root,
                target_dir_env.map(OsString::from),
            )
            .unwrap()
        };
        settle();

        let first = resolve(None);
        assert_eq!(first.workspace_root, root);
        assert_eq!(probes(&log), 1);
        // The same question again is answered from the record.
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 1);

        // An edit to a manifest Cargo read runs the probe again.
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        settle();
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 2);
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 2);

        // So does a configuration file appearing where Cargo would look.
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join(".cargo/config.toml"), "[build]\njobs = 2\n").unwrap();
        settle();
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 3);

        // The environment that selects a target directory is part of the key.
        assert!(resolve(Some("elsewhere")).target_dir_requested);
        assert_eq!(probes(&log), 4);
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 4);

        // So is the Cargo home, which follows HOME when CARGO_HOME is unset,
        // and whose configuration is watched like the project's.
        let other_home = root.join("other-home");
        let from_other_home = resolve_reported_from_home(
            Some(cache.path()),
            Some(&other_home),
            cargo.as_os_str(),
            &arguments,
            root,
            None,
        )
        .unwrap();
        assert_eq!(from_other_home.workspace_root, first.workspace_root);
        assert_eq!(probes(&log), 5);
        std::fs::create_dir_all(&other_home).unwrap();
        std::fs::write(other_home.join("config.toml"), "[build]\njobs = 4\n").unwrap();
        resolve_reported_from_home(
            Some(cache.path()),
            Some(&other_home),
            cargo.as_os_str(),
            &arguments,
            root,
            None,
        )
        .unwrap();
        assert_eq!(probes(&log), 6);
        assert_eq!(resolve(None), first);
        assert_eq!(probes(&log), 6);

        // A configuration that includes files this cannot see is never
        // remembered: every build probes.
        std::fs::write(
            root.join(".cargo/config.toml"),
            "include = \"other.toml\"\n",
        )
        .unwrap();
        settle();
        assert_eq!(resolve(None).workspace_root, first.workspace_root);
        assert_eq!(resolve(None).workspace_root, first.workspace_root);
        assert_eq!(probes(&log), 8);
    }

    #[test]
    #[cfg(unix)]
    fn a_config_file_named_on_the_command_line_is_pinned() {
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let log = root.join("cargo.log");
        let cargo = logging_cargo(root, root, &log);
        let extra = root.join("extra.toml");
        std::fs::write(&extra, "[build]\njobs = 2\n").unwrap();
        let arguments = [
            "build".to_string(),
            "--config".to_string(),
            extra.display().to_string(),
        ];
        let resolve = || {
            resolve_reported_in(
                Some(cache.path()),
                cargo.as_os_str(),
                &arguments,
                root,
                None,
            )
            .unwrap()
        };
        settle();

        let first = resolve();
        assert_eq!(resolve(), first);
        assert_eq!(probes(&log), 1);
        // The file is watched like any other configuration.
        std::fs::write(&extra, "[build]\njobs = 3\n").unwrap();
        settle();
        assert_eq!(resolve(), first);
        assert_eq!(resolve(), first);
        assert_eq!(probes(&log), 2);
        // Until it includes something that cannot be.
        std::fs::write(&extra, "include = \"more.toml\"\n").unwrap();
        settle();
        resolve();
        resolve();
        assert_eq!(probes(&log), 4);
    }

    /// A second write in the timestamp tick of the first keeps the file's
    /// length and modification time, so nothing a pin records can show it.
    /// The record must not be left behind in the first place. The test
    /// stands for that second write by putting the first one's time back.
    #[test]
    #[cfg(unix)]
    fn a_probe_taken_within_a_timestamp_tick_of_a_write_is_not_remembered() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let log = root.join("cargo.log");
        let extra = root.join("extra.toml");
        // A stand-in Cargo whose target directory is the one the file names,
        // so a record that outlived an edit reports the old directory.
        let cargo = root.join("cargo");
        std::fs::write(
            &cargo,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \" $* \" in *' metadata '*) target=$(sed -n 's/^target-dir = \"\\(.*\\)\"$/\\1/p' {extra}); printf '{{\"workspace_root\":\"{root}\",\"target_directory\":\"%s\",\"packages\":[]}}' \"$target\";; esac\n",
                log = log.display(),
                extra = extra.display(),
                root = root.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = |target: &Path| format!("[build]\ntarget-dir = \"{}\"\n", target.display());
        let (before, after) = (root.join("aaa"), root.join("bbb"));
        let arguments = [
            "build".to_string(),
            "--config".to_string(),
            extra.display().to_string(),
        ];
        let resolve = || {
            resolve_reported_in(
                Some(cache.path()),
                cargo.as_os_str(),
                &arguments,
                root,
                None,
            )
            .unwrap()
            .target_dir
        };
        let stamp = |at: SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(&extra)
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        // A modification time ahead of the clock is racy however slowly the
        // test runs.
        let ahead = SystemTime::now() + std::time::Duration::from_secs(3600);
        settle();

        std::fs::write(&extra, config(&before)).unwrap();
        stamp(ahead);
        assert_eq!(resolve(), before);
        std::fs::write(&extra, config(&after)).unwrap();
        stamp(ahead);
        assert_eq!(resolve(), after);
        assert_eq!(probes(&log), 2);

        // Once the write is older than a tick, the probe is remembered.
        stamp(SystemTime::now() - std::time::Duration::from_secs(3600));
        assert_eq!(resolve(), after);
        assert_eq!(resolve(), after);
        assert_eq!(probes(&log), 3);
    }

    #[test]
    fn probe_records_of_missing_workspaces_are_pruned() {
        let cache = tempfile::tempdir().unwrap();
        let directory = cache.path().join("cargo-roots").join("v1");
        std::fs::create_dir_all(&directory).unwrap();
        let write = |name: &str, root: &str| {
            let record = ProbeRecord {
                version: PROBE_RECORD_VERSION,
                key: ProbeKey {
                    cargo: "cargo".into(),
                    arguments: Vec::new(),
                    working_dir: root.into(),
                    target_dir_env: None,
                    build_target_dir_env: None,
                    build_dir_env: None,
                    target_dir_argument: None,
                    cargo_home: None,
                },
                pins: Vec::new(),
                path: PathBuf::new(),
                observed_at: None,
                workspace_root: root.into(),
                target_dir: PathBuf::new(),
                build_dir: None,
                workspace_members: None,
            };
            let path = directory.join(name);
            std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            path
        };
        let gone = write("gone.json", "/gone");
        let kept = write("kept.json", "/kept");
        let foreign = directory.join("foreign.json");
        std::fs::write(&foreign, b"not a record").unwrap();
        let live = |path: &Path| path != Path::new("/gone");

        assert_eq!(prune_probe_records(cache.path(), live, true), 1);
        assert!(gone.exists(), "a dry run removes nothing");
        assert_eq!(prune_probe_records(cache.path(), live, false), 1);
        assert!(!gone.exists());
        assert!(kept.exists());
        assert!(foreign.exists(), "files mbx cannot read are left alone");
    }

    #[test]
    fn a_pin_is_racy_within_its_filesystems_timestamp_tick() {
        let at = |seconds, nanos| SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos);
        let pin = |seconds, nanos| Pin {
            path: PathBuf::new(),
            state: Some((0, seconds, nanos)),
        };
        let now = at(1_000, 500_000_000);
        assert!(pin(1_000, 495_000_000).is_racy(now));
        assert!(!pin(1_000, 470_000_000).is_racy(now));
        // A modification time after the observation is racy too.
        assert!(pin(1_000, 600_000_000).is_racy(now));
        // Whole-second times leave a whole tick of doubt.
        assert!(pin(999, 0).is_racy(now));
        assert!(!pin(998, 0).is_racy(now));
        // An absent file has no timestamp to share.
        assert!(
            !Pin {
                path: PathBuf::new(),
                state: None,
            }
            .is_racy(now)
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_failed_probe_is_not_remembered() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let script = root.join("cargo");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let arguments = ["build".to_string()];

        assert!(
            resolve_reported_in(
                Some(cache.path()),
                script.as_os_str(),
                &arguments,
                root,
                None
            )
            .is_none()
        );
        assert!(!cache.path().join("cargo-roots").exists());
    }

    #[test]
    fn reported_resolution_requires_a_successful_metadata_probe() {
        let directory = cargo_fixture();
        assert!(
            resolve_reported(
                OsStr::new("cargo-that-does-not-exist"),
                &["build".into()],
                directory.path(),
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn missing_cargo_reports_the_io_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-cargo");
        let error = try_resolve_reported(
            missing.as_os_str(),
            &["build".into()],
            directory.path(),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, ProbeFailure::Io(_)));
        assert!(error.to_string().contains("I/O error"));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn invalid_metadata_reports_the_json_error() {
        let error = parse_metadata(b"not json").unwrap_err();
        assert!(matches!(error, ProbeFailure::Json(_)));
        assert!(error.to_string().contains("invalid cargo metadata JSON"));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn metadata_requires_string_roots() {
        for (metadata, field) in [
            (r#"{}"#, "workspace_root"),
            (r#"{"workspace_root":3}"#, "workspace_root"),
            (r#"{"workspace_root":"/project"}"#, "target_directory"),
            (
                r#"{"workspace_root":"/project","target_directory":null}"#,
                "target_directory",
            ),
        ] {
            let error = parse_metadata(metadata.as_bytes()).unwrap_err();
            assert!(matches!(error, ProbeFailure::Schema(name) if name == field));
            assert!(
                error
                    .to_string()
                    .contains(&format!("{field} missing or not a string"))
            );
        }
    }

    #[test]
    fn stderr_tail_is_bounded_and_skips_empty_lines() {
        assert_eq!(
            stderr_tail(b"one\n\ntwo\nthree\nfour\n  \nfive\nsix\n"),
            "two\nthree\nfour\nfive\nsix"
        );
        let text = "é".repeat(2000);
        let tail = stderr_tail(text.as_bytes());
        assert!(tail.len() <= 1024);
        assert!(text.ends_with(&tail));
        assert_eq!(stderr_tail(b"\n \n"), "");
        assert!(stderr_tail(b"invalid \xff").contains('�'));
    }

    #[test]
    #[cfg(unix)]
    fn unsuccessful_cargo_reports_status_and_stderr_without_caching_failure() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = cargo_fixture();
        let root = directory.path();
        let cache = tempfile::tempdir().unwrap();
        let script = root.join("cargo");
        let log = root.join("probes");
        std::fs::write(&script, format!("#!/bin/sh\necho metadata >> '{}'\nprintf 'old\\n1\\n2\\n3\\n4\\n\\ncomponent download failed\\n' >&2\nexit 17\n", log.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..2 {
            let error = try_resolve_reported_from_home(
                Some(cache.path()),
                None,
                script.as_os_str(),
                &["build".into()],
                root,
                None,
            )
            .unwrap_err();
            assert!(matches!(error, ProbeFailure::Exit { .. }));
            let message = error.to_string();
            assert!(message.contains("exit status: 17"), "{message}");
            assert!(message.contains("component download failed"), "{message}");
            assert!(!message.contains("old"), "{message}");
        }
        assert_eq!(probes(&log), 2);
        assert!(!cache.path().join("cargo-roots").exists());
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(["-c", "commit.gpgsign=false", "-c", "user.name=t"])
            .args(["-c", "user.email=t@example.com"])
            .args(arguments)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {arguments:?} failed");
    }

    #[test]
    fn earlier_lockfile_states_are_offered_newest_first() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let command = Vec::new();
        git(root, &["init", "-q"]);
        let mut committed = Vec::new();
        for state in ["one", "two", "three"] {
            std::fs::write(root.join("Cargo.lock"), state).unwrap();
            committed.push(build_identity(root, &command));
            git(root, &["add", "Cargo.lock"]);
            git(root, &["commit", "-q", "-m", state]);
        }
        committed.reverse();

        // An uncommitted edit: the committed copy is the nearest earlier state.
        std::fs::write(root.join("Cargo.lock"), "four").unwrap();
        assert!(!committed.contains(&build_identity(root, &command)));
        assert_eq!(previous_build_identities(root), committed);

        // Once committed, the working copy matches HEAD and is not offered as
        // its own fallback.
        git(root, &["commit", "-q", "-am", "four"]);
        assert_eq!(previous_build_identities(root), committed);
    }

    #[test]
    fn a_crlf_checkout_matches_the_lf_states_in_history() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let command = Vec::new();
        git(root, &["init", "-q"]);
        let mut committed = Vec::new();
        for state in ["one\n", "two\n"] {
            std::fs::write(root.join("Cargo.lock"), state).unwrap();
            committed.push(build_identity(root, &command));
            git(root, &["add", "Cargo.lock"]);
            git(root, &["commit", "-q", "-m", state]);
        }
        // What Git for Windows writes for the committed "two".
        std::fs::write(root.join("Cargo.lock"), "two\r\n").unwrap();
        assert_eq!(build_identity(root, &command), committed[1]);
        // The identity earlier releases gave these bytes comes first, then
        // each earlier state, followed by the identity they gave it as this
        // checkout wrote it.
        let raw = |state: &[u8]| identity_for_workspace(&CacheDigest::blake3(state).hash);
        assert_eq!(
            previous_build_identities(root),
            vec![raw(b"two\r\n"), committed[0].clone(), raw(b"one\r\n")]
        );
    }

    #[test]
    fn crlf_states_in_history_also_offer_their_earlier_identity() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let command = Vec::new();
        git(root, &["init", "-q"]);
        git(root, &["config", "core.autocrlf", "false"]);
        // Commit the CRLF bytes even where global attributes say otherwise.
        std::fs::write(root.join(".gitattributes"), "Cargo.lock -text\n").unwrap();
        for state in ["one\r\n", "two\r\n"] {
            std::fs::write(root.join("Cargo.lock"), state).unwrap();
            git(root, &["add", "Cargo.lock"]);
            git(root, &["commit", "-q", "-m", state]);
        }
        let raw = |state: &[u8]| identity_for_workspace(&CacheDigest::blake3(state).hash);
        // "two" as checked out is the current state, so only its raw identity
        // is offered; "one" offers its normalized identity, then its raw one.
        std::fs::write(root.join("Cargo.lock"), "one\n").unwrap();
        let one = build_identity(root, &command);
        std::fs::write(root.join("Cargo.lock"), "two\r\n").unwrap();
        assert_eq!(
            previous_build_identities(root),
            vec![raw(b"two\r\n"), one, raw(b"one\r\n")]
        );
    }

    #[test]
    fn lockfile_markers_ignore_only_crlf_line_endings() {
        assert_eq!(lockfile_marker(b"a\r\nb\r\n"), lockfile_marker(b"a\nb\n"));
        assert_ne!(lockfile_marker(b"a\rb"), lockfile_marker(b"ab"));
        assert_eq!(lockfile_marker(b"a\nb"), CacheDigest::blake3(b"a\nb").hash);
        assert_eq!(crlf_checkout(b"a\nb\r\nc\n"), b"a\r\nb\r\nc\r\n");
    }

    #[test]
    fn a_shallow_clone_offers_the_states_it_can_reach() {
        let origin = tempfile::tempdir().unwrap();
        let root = origin.path();
        let command = Vec::new();
        git(root, &["init", "-q"]);
        let mut committed = Vec::new();
        for state in ["one", "two", "three", "four"] {
            std::fs::write(root.join("Cargo.lock"), state).unwrap();
            committed.push(build_identity(root, &command));
            git(root, &["add", "Cargo.lock"]);
            git(root, &["commit", "-q", "-m", state]);
        }
        let clones = tempfile::tempdir().unwrap();
        let shallow = clones.path().join("shallow");
        git(
            clones.path(),
            &[
                "clone",
                "-q",
                "--depth",
                "2",
                &format!("file://{}", root.display()),
                shallow.to_str().unwrap(),
            ],
        );
        // HEAD holds "four"; its parent "three" was fetched and "two" was not.
        assert_eq!(
            previous_build_identities(&shallow),
            vec![committed[2].clone()]
        );
    }

    #[test]
    fn an_untracked_lockfile_has_no_history_to_borrow_from() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("Cargo.lock"), "tracked").unwrap();
        git(root, &["add", "Cargo.lock"]);
        git(root, &["commit", "-q", "-m", "tracked"]);
        git(root, &["rm", "-q", "Cargo.lock"]);
        git(root, &["commit", "-q", "-m", "removed"]);
        // Cargo generated a replacement nobody tracks.
        std::fs::write(root.join("Cargo.lock"), "generated").unwrap();
        assert!(previous_build_identities(root).is_empty());
    }

    #[test]
    fn a_workspace_outside_version_control_has_no_earlier_states() {
        let directory = cargo_fixture();
        std::fs::write(directory.path().join("Cargo.lock"), "one").unwrap();
        assert!(previous_build_identities(directory.path()).is_empty());
        // Only the identity earlier releases gave a CRLF lockfile's bytes.
        std::fs::write(directory.path().join("Cargo.lock"), "one\r\n").unwrap();
        assert_eq!(
            previous_build_identities(directory.path()),
            vec![identity_for_workspace(
                &CacheDigest::blake3(b"one\r\n").hash
            )]
        );
    }
}
