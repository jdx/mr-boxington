use super::cargo::{CARGO_TARGET_DIR_ENV, cargo_roots, exit_code};
use crate::config::Config;
use jdx_err::{Context, Result};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::OnceLock;

const CARGO_SHIM_STEM: &str = "cargo";
const CARGO_SHIM_MODE_ENV: &str = "MBX_CARGO_SHIM_MODE";
const CARGO_SHIM_PATH_ENV: &str = "MBX_CARGO_SHIM_PATH";
pub(super) const CARGO_SHIM_DEPTH_ENV: &str = "MBX_CARGO_SHIM_DEPTH";
pub(super) const CARGO_SHIM_CHAIN_ENV: &str = "MBX_CARGO_SHIM_CHAIN";
/// Build scripts and Cargo subcommands legitimately reach mbx again, so a
/// repeat is not proof of a cycle. A real wrapper loop never stops, so a depth
/// far beyond any plausible nesting is.
const MAX_CARGO_SHIM_DEPTH: usize = 12;
const MAX_CARGO_LOOP_RETRIES: usize = 128;
pub(super) const CARGO_SHIM_NOTE_ENV: &str = "MBX_CARGO_SHIM_NOTE";
const CARGO_SHIM_PROBES_ENV: &str = "MBX_CARGO_SHIM_PROBES";
pub(super) const CARGO_GUARD_ENV: [&str; 4] = [
    CARGO_SHIM_DEPTH_ENV,
    CARGO_SHIM_CHAIN_ENV,
    CARGO_SHIM_NOTE_ENV,
    CARGO_SHIM_PROBES_ENV,
];
static PATH_BEFORE_SHIM_EXCLUSION: OnceLock<OsString> = OnceLock::new();

/// The outermost Cargo selection owns the invocation's retry counter and
/// fallback diagnosis, independently of individual metadata probes.
pub(super) struct CargoSelection {
    note: Option<PathBuf>,
}

impl Drop for CargoSelection {
    fn drop(&mut self) {
        if let Some(path) = &self.note {
            remove_loop_note(path);
        }
    }
}

/// Whether this process was installed under Cargo's name by `mbx setup`.
pub fn is_cargo_shim() -> bool {
    match std::env::var_os(CARGO_SHIM_MODE_ENV).as_deref() {
        // Internal commands must remain mbx commands even when current_exe()
        // points at an installation hardlinked or copied under Cargo's name.
        Some(value) if value == "0" => false,
        Some(value) if value == "1" => true,
        _ => invoked_as_cargo(),
    }
}

fn invoked_as_cargo() -> bool {
    std::env::args_os()
        .next()
        .as_deref()
        .is_some_and(is_cargo_shim_path)
}

fn is_cargo_shim_path(path: &OsStr) -> bool {
    Path::new(path).file_stem().is_some_and(|stem| {
        if cfg!(windows) {
            stem.to_string_lossy().eq_ignore_ascii_case(CARGO_SHIM_STEM)
        } else {
            stem == OsStr::new(CARGO_SHIM_STEM)
        }
    })
}

/// Run an invocation received through the persistent Cargo shim.
pub fn run_cargo_shim() -> Result<ExitCode> {
    let reported_shim = std::env::var_os(CARGO_SHIM_PATH_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            invoked_as_cargo()
                .then(|| std::env::current_exe().ok())
                .flatten()
        });
    // mise removes its wrapper directory before launching mbx, so there is no
    // shim path to exclude. Treating the first remaining Cargo as a shim would
    // instead remove the real tool from PATH.
    let invoked_via_mise_wrapper = !invoked_as_cargo() && reported_shim.is_none();
    // The Windows launcher uses this only to select dispatch in the target mbx.
    // Do not leak it into Cargo, build scripts, or nested mbx commands.
    unsafe { std::env::remove_var(CARGO_SHIM_MODE_ENV) };
    unsafe { std::env::remove_var(CARGO_SHIM_PATH_ENV) };
    #[cfg(windows)]
    if invoked_as_cargo()
        && let Some(code) = forward_to_current_mbx(reported_shim.as_deref())?
    {
        return Ok(code);
    }
    let shim_dir = super::setup_install_dir()
        .ok_or_else(|| jdx_err::err!("the platform data directory could not be located"))?;
    let configured_shim = shim_dir.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
    let configured_cargo = std::env::var_os("CARGO");
    // What blaze is given as its Cargo, so that the builds it hands to Cargo
    // come back here. mise's wrapper has no path of its own to give, so only
    // an installed shim can stand in for it.
    let blaze_shim;
    let real_cargo = if invoked_via_mise_wrapper {
        blaze_shim = super::blaze::is_executable(&configured_shim).then(|| configured_shim.clone());
        selected_cargo(&configured_shim)?
    } else {
        let shim = resolve_active_cargo_shim(
            &configured_shim,
            reported_shim.as_deref().map(Path::as_os_str),
            std::env::var_os("PATH").as_deref(),
        );
        exclude_shim_from_path(&shim)?;
        let real_cargo = selected_cargo(&shim)?;
        blaze_shim = Some(shim);
        real_cargo
    };
    let _selection = record_cargo_selection(&real_cargo, configured_cargo.as_deref())?;
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if mbx_disabled() {
        return run_real_cargo(&real_cargo, &arguments);
    }
    if enclosing_session(
        std::env::var_os(crate::session::SOCKET_ENV).as_deref(),
        std::env::var_os(crate::session::EXEC_SESSION_ENV).as_deref(),
    ) || cargo_proxy_passthrough(&arguments)
    {
        if super::launch::cargo_subcommand(&arguments) == Some("clean") {
            drop_dangling_managed_link(&real_cargo, &arguments);
        }
        return run_real_cargo(&real_cargo, &arguments);
    }
    let Ok(string_arguments) = super::strings(&arguments) else {
        return run_real_cargo(&real_cargo, &arguments);
    };
    // Read the settings early only for a command blaze could take, so that
    // every other one still reaches its passthrough without them.
    let mut loaded = None;
    if super::blaze::wanted(&string_arguments) {
        let (config, settings) = Config::load_for_cli()?;
        if let Some(result) = super::blaze::route(
            settings.blaze,
            &string_arguments,
            blaze_shim.as_deref(),
            &real_cargo,
        ) {
            return result;
        }
        loaded = Some((config, settings));
    }
    // The roots probe can persist metadata under the cache root. Reject its
    // placement before probing, but only after passthrough decisions above.
    if let Some(root) = mbx_cache_cargo::cache_root() {
        crate::storage::require_local(&root, "mbx cache directory", "MBX_CACHE_DIR")?;
        crate::storage::require_local(
            &root.join("cargo-roots"),
            "mbx cache directory",
            "MBX_CACHE_DIR",
        )?;
    }
    let target_dir_env = std::env::var_os(CARGO_TARGET_DIR_ENV);
    let roots = match super::cargo::cargo_roots_reported(
        &real_cargo,
        &string_arguments,
        target_dir_env.as_deref(),
    ) {
        Ok(roots) => roots,
        Err(reason) => match failed_probe(&real_cargo, &arguments, target_dir_env.as_deref())? {
            FailedProbe::Roots(roots) => *roots,
            FailedProbe::Passthrough => return run_real_cargo(&real_cargo, &arguments),
            FailedProbe::Reject(retry_reason) => {
                let reason = probe_failure_reason(reason, retry_reason);
                jdx_err::bail!(
                    "could not verify Cargo build storage: metadata probing failed; run cargo metadata --no-deps --format-version 1 with the same manifest and configuration options to diagnose it: {reason}"
                )
            }
        },
    };
    // Every probe and the final child must name Cargo directly.
    unsafe { std::env::set_var("CARGO", &real_cargo) };
    let (config, settings) = match loaded {
        Some(loaded) => loaded,
        None => Config::load_for_cli()?,
    };
    super::cargo::run_with_roots(&config, &settings, &string_arguments, roots)
}

/// Fail promptly when the "real" Cargo mbx selected leads back into mbx,
/// as a custom wrapper script that execs mbx does. Each Cargo entry
/// exports its depth and the Cargo it selected so the next one can see them.
fn record_cargo_selection(
    real_cargo: &OsStr,
    configured: Option<&OsStr>,
) -> Result<CargoSelection> {
    let owns_note = std::env::var_os(CARGO_SHIM_NOTE_ENV).is_none();
    let depth = std::env::var(CARGO_SHIM_DEPTH_ENV).ok();
    let inherited_depth = depth
        .as_deref()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if inherited_depth > 0 {
        // Establish writable shared state before another Cargo child can run.
        // Its budget activates only once a depth limit is actually reached.
        charge_loop_retry(inherited_depth >= MAX_CARGO_SHIM_DEPTH)
            .wrap_err("could not maintain Cargo recursion guard state")?;
    }
    let chain = std::env::var_os(CARGO_SHIM_CHAIN_ENV);
    let (depth, chain) =
        match next_cargo_selection(depth.as_deref(), chain.as_deref(), real_cargo, configured) {
            Ok(selection) => selection,
            Err(error) => {
                leave_loop_note(&format!("{error}"));
                return Err(error);
            }
        };
    // SAFETY: CLI dispatch is single-threaded here, before any child process
    // or cache session has started.
    unsafe { std::env::set_var(CARGO_SHIM_DEPTH_ENV, depth.to_string()) };
    if let Some(chain) = chain {
        unsafe { std::env::set_var(CARGO_SHIM_CHAIN_ENV, chain) };
    }
    let note = owns_note.then(|| {
        let path = loop_note_path();
        unsafe { std::env::set_var(CARGO_SHIM_NOTE_ENV, &path) };
        // Only the owner creates the counter. Direct Cargo queries can run
        // even if this fails, but a nested entry must open the existing state
        // successfully before it can spawn another child.
        let _ = initialize_loop_retries(&path);
        path
    });
    Ok(CargoSelection { note })
}

/// Where a re-entered shim leaves its diagnosis for the outermost one. The
/// roots probe discards its child's stderr, and asking a rejected Cargo to run
/// again just to read the answer would launch it when nothing was verified.
fn loop_note_path() -> PathBuf {
    // Passthrough commands must not touch configured cache storage, which may
    // be unavailable. The note is ephemeral coordination between children.
    let root = std::env::temp_dir();
    // A wrapper may change directories before re-entering mbx.
    let root = std::path::absolute(&root).unwrap_or_else(|_| std::env::temp_dir());
    root
        // Containers sharing the cache can have identical process IDs. The
        // inherited random name identifies this selection tree across them.
        .join(format!(
            "cargo-shim-loop-{}-{:032x}",
            std::process::id(),
            rand::random::<u128>()
        ))
}

fn read_loop_note_at(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|note| note.contains("re-entered its Cargo shim"))
}

fn leave_loop_note(message: &str) {
    let mut paths = cargo_chain(std::env::var_os(CARGO_SHIM_PROBES_ENV).as_deref());
    if let Some(path) = std::env::var_os(CARGO_SHIM_NOTE_ENV) {
        paths.push(PathBuf::from(path));
    }
    for path in paths {
        write_loop_note(&path, message);
    }
}

fn write_loop_note(path: &Path, message: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = std::io::Write::write_all(&mut file, message.as_bytes());
    }
}

/// Each roots probe owns its diagnosis. Children report to every active
/// ancestor probe, while a successful or unrelated sibling only drops its own
/// note. The invocation-wide retry counter is independent of these notes.
pub(super) struct CargoProbe {
    previous: Option<OsString>,
    note: PathBuf,
}

#[derive(Debug)]
struct ProbeLoop(String);

impl std::fmt::Display for ProbeLoop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProbeLoop {}

impl CargoProbe {
    pub(super) fn new() -> Result<Self> {
        let previous = std::env::var_os(CARGO_SHIM_PROBES_ENV);
        let mut probes = cargo_chain(previous.as_deref());
        let note = loop_note_path();
        probes.push(note.clone());
        let encoded =
            serde_json::to_string(&probes.iter().map(|p| p.as_os_str()).collect::<Vec<_>>())?;
        // CLI probing is single-threaded, before a cache session starts.
        unsafe { std::env::set_var(CARGO_SHIM_PROBES_ENV, encoded) };
        Ok(Self { previous, note })
    }

    pub(super) fn finish<T>(self, result: Result<T>) -> Result<T> {
        match result {
            Err(error) => Err(read_loop_note_at(&self.note)
                .map_or(error, |note| jdx_err::Report::new(ProbeLoop(note)))),
            result => result,
        }
    }
}

impl Drop for CargoProbe {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(previous) => std::env::set_var(CARGO_SHIM_PROBES_ENV, previous),
                None => std::env::remove_var(CARGO_SHIM_PROBES_ENV),
            }
        }
        let _ = std::fs::remove_file(&self.note);
    }
}

fn retry_counter_path(note: &Path) -> PathBuf {
    let mut path = note.as_os_str().to_owned();
    path.push(".retries");
    PathBuf::from(path)
}

fn remove_loop_note(note: &Path) {
    let _ = std::fs::remove_file(note);
    let _ = std::fs::remove_file(retry_counter_path(note));
}

/// Nested entries verify shared state is writable. Once a loop is detected,
/// the counter bounds siblings even when a wrapper changes PATH every time.
fn charge_loop_retry(activate: bool) -> Result<()> {
    let Some(note) = std::env::var_os(CARGO_SHIM_NOTE_ENV) else {
        return Ok(());
    };
    charge_loop_retry_at(Path::new(&note), activate)
}

fn initialize_loop_retries(note: &Path) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(retry_counter_path(note))?
        .write_all(&0_u64.to_le_bytes())?;
    Ok(())
}

fn charge_loop_retry_at(note: &Path, activate: bool) -> Result<()> {
    use std::io::{Read, Seek, Write};
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(retry_counter_path(note))?;
    file.lock()?;
    let mut bytes = [0; 8];
    let state = match file.metadata()?.len() {
        8 => {
            file.read_exact(&mut bytes)?;
            u64::from_le_bytes(bytes)
        }
        _ => jdx_err::bail!("invalid Cargo recursion guard state"),
    };
    let active = activate || state & (1 << 63) != 0;
    let count = (state & !(1 << 63)) as usize;
    if count >= MAX_CARGO_LOOP_RETRIES {
        let diagnosis = read_loop_note_at(note).unwrap_or_default();
        jdx_err::bail!(
            "mbx re-entered its Cargo shim too many times: stopped after {count} retries in a failed invocation tree. {diagnosis}"
        );
    }
    file.rewind()?;
    // Always rewrite the fixed-size state, including inactive state, so an
    // unwritable/full temporary filesystem fails before spawning a child.
    let state = if active {
        (1 << 63) | (count + 1) as u64
    } else {
        0
    };
    file.write_all(&state.to_le_bytes())?;
    Ok(())
}

/// The Cargo paths inherited from earlier selections in this invocation tree.
fn cargo_chain(chain: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(chain) = chain else {
        return Vec::new();
    };
    if let Some(value) = chain.to_str()
        && let Ok(paths) = serde_json::from_str::<Vec<OsString>>(value)
    {
        return paths.into_iter().map(PathBuf::from).collect();
    }
    // Accept diagnostic history from an older launcher in the same tree.
    chain
        .to_string_lossy()
        .split('\n')
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// The depth and chain to export, given those this shim inherited.
fn next_cargo_selection(
    depth: Option<&str>,
    chain: Option<&OsStr>,
    real_cargo: &OsStr,
    configured: Option<&OsStr>,
) -> Result<(usize, Option<OsString>)> {
    let depth = depth
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut selected = cargo_chain(chain);
    selected.push(PathBuf::from(real_cargo));
    if depth >= MAX_CARGO_SHIM_DEPTH {
        let source = if configured == Some(real_cargo) {
            "the CARGO environment variable"
        } else {
            "PATH"
        };
        let chain = selected
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        jdx_err::bail!(
            "mbx re-entered its Cargo shim {depth} times: the Cargo it selected from {source} ({}) runs mbx again. Selected so far: {chain}. Set CARGO in the outer wrapper to the real Cargo, or remove the wrapper that runs mbx from PATH",
            Path::new(real_cargo).display()
        );
    }
    // OsString serialization preserves non-UTF-8 bytes and newline-containing
    // paths, while the error above still presents a human-readable chain.
    let chain = serde_json::to_string(
        &selected
            .iter()
            .map(|path| path.as_os_str())
            .collect::<Vec<_>>(),
    )?;
    Ok((depth + 1, Some(OsString::from(chain))))
}

/// Collection removes a managed target but leaves the checkout's `target` link
/// dangling until the next build places it again. Cargo cannot create a
/// directory through that link, so `cargo clean -p` would fail on a checkout
/// that has nothing left to clean. Dropping the link first lets Cargo report
/// the clean it would have done. Best effort: any failure leaves Cargo to run
/// against the checkout as it is.
fn drop_dangling_managed_link(real_cargo: &OsStr, arguments: &[OsString]) {
    let Ok(string_arguments) = super::strings(arguments) else {
        return;
    };
    let target_dir_env = std::env::var_os(CARGO_TARGET_DIR_ENV);
    let Some(roots) = cargo_roots(real_cargo, &string_arguments, target_dir_env.as_deref()) else {
        return;
    };
    if roots.target_dir != roots.workspace_root.join("target")
        || !std::fs::symlink_metadata(&roots.target_dir)
            .is_ok_and(|metadata| crate::target::is_directory_link(&roots.target_dir, &metadata))
    {
        return;
    }
    let Ok((config, _)) = Config::load_for_cli() else {
        return;
    };
    if let Err(error) =
        crate::target::remove_dangling_link(&config.target.root, &roots.workspace_root)
    {
        log::warn!("could not remove the dangling managed target link: {error:#}");
    }
}

fn resolve_active_cargo_shim(
    configured: &Path,
    reported: Option<&OsStr>,
    path: Option<&OsStr>,
) -> PathBuf {
    reported
        .map(Path::new)
        .filter(|shim| is_cargo_shim_path(shim.as_os_str()) && shim.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
            std::env::split_paths(path?)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| configured.to_path_buf())
}

#[cfg(windows)]
fn forward_to_current_mbx(reported_shim: Option<&Path>) -> Result<Option<ExitCode>> {
    let Some(install_dir) = super::setup_install_dir() else {
        return Ok(None);
    };
    let Some(target) = super::setup::cargo_shim_target(&install_dir) else {
        return Ok(None);
    };
    let mut command = Command::new(&target);
    command
        .args(std::env::args_os().skip(1))
        .env(CARGO_SHIM_MODE_ENV, "1");
    if let Some(reported_shim) = reported_shim {
        command.env(CARGO_SHIM_PATH_ENV, reported_shim);
    }
    let status = command
        .status()
        .wrap_err_with(|| format!("failed to run the current mbx at {}", target.display()))?;
    Ok(Some(exit_code(status)))
}

fn mbx_disabled() -> bool {
    mbx_disabled_value(std::env::var_os("MBX_DISABLE").as_deref())
}

fn mbx_disabled_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| {
        let value = value.to_string_lossy();
        value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

fn enclosing_session(session_socket: Option<&OsStr>, exec_session: Option<&OsStr>) -> bool {
    // Cargo subcommands such as watch and nextest can invoke Cargo again. The
    // outer session's compiler wrapper and agent socket are already inherited,
    // so starting another session here would pay the setup cost for every
    // nested invocation and replace the long-lived watch session's context.
    //
    // `mbx exec` hands its commands a socket but no rustc wrapper, so a Cargo
    // run by CMake or maturin there would compile every crate uncached.
    // It gets a session of its own, as it would run directly.
    session_socket.is_some_and(|socket| !socket.is_empty()) && exec_session != Some(OsStr::new("1"))
}

pub(super) fn cargo_proxy_passthrough(arguments: &[OsString]) -> bool {
    let cargo_arguments = mbx_cache_cargo::cargo_arguments(arguments);
    let command = super::launch::cargo_subcommand(arguments);
    if cargo_arguments.iter().any(|argument| {
        matches!(argument.to_str(), Some("-V" | "--help" | "-h"))
            // For install, --version selects a package version.
            || (argument.as_os_str() == "--version" && command != Some("install"))
    }) {
        return true;
    }
    if command == Some("install") {
        // Registry and Git installs compile in a scratch directory with no
        // local manifest, and run in a session of their own (see
        // `remote_install_roots`). Only the metadata query compiles nothing.
        return cargo_arguments
            .iter()
            .any(|argument| argument.as_os_str() == "--list");
    }
    command.is_none()
        || matches!(
            command,
            Some(
                "help"
                    | "new"
                    | "init"
                    | "add"
                    | "remove"
                    | "update"
                    | "fetch"
                    | "clean"
                    | "config"
                    | "fmt"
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
        )
}

/// What to do with an invocation whose roots probe failed.
pub(super) enum FailedProbe {
    /// Roots recovered from the expanded invocation: manage the build.
    Roots(Box<super::cargo::Roots>),
    /// Hand the invocation to Cargo as it was typed.
    Passthrough,
    /// Refuse it, carrying the expanded probe's failure if it was retried.
    Reject(Option<jdx_err::Report>),
}

pub(super) fn probe_failure_reason(
    original: jdx_err::Report,
    retry: Option<jdx_err::Report>,
) -> jdx_err::Report {
    match retry {
        Some(retry) if original.is::<ProbeLoop>() => {
            jdx_err::err!("{original:#}\nExpanded alias metadata also failed: {retry:#}")
        }
        Some(retry) => retry,
        None => original,
    }
}

/// Decide what a failed roots probe leaves the caller able to do.
///
/// Resolve once, then use the same arguments for root recovery and the
/// decision to allow a manifest-less invocation.
pub(super) fn failed_probe(
    cargo: &OsStr,
    arguments: &[OsString],
    target_dir_env: Option<&OsStr>,
) -> Result<FailedProbe> {
    // An alias can name a manifest that the command line does not, so expand
    // it before reading the invocation: `i = "install --path /project"`
    // compiles a local package from a directory that has none of its own.
    let invocation = super::cargo_invocation::resolve(cargo, arguments);
    // The first probe asked about the alias's own name and got nothing back.
    // Ask again as Cargo will read it: the roots belong to the package the
    // expansion names, though the child still receives the command line as it
    // was typed, since Cargo expands the alias itself.
    let mut retry_reason = None;
    if let Some(resolved) = &invocation
        && resolved.arguments != arguments
        && let Ok(expanded) = super::strings(&resolved.arguments)
    {
        // A different manifest gives this probe a distinct invocation key.
        // Preserve failures from earlier probes so recovery cannot restart
        // their loops; the cumulative depth limit still applies.
        match super::cargo::cargo_roots_reported(cargo, &expanded, target_dir_env) {
            Ok(roots) => return Ok(FailedProbe::Roots(Box::new(roots))),
            Err(reason) => retry_reason = Some(reason),
        }
    }
    if metadata_failure_passthrough(invocation.as_ref()) {
        note_uncached_passthrough(invocation.as_ref());
        return Ok(FailedProbe::Passthrough);
    }
    Ok(FailedProbe::Reject(retry_reason))
}

/// Say that a command is running without a cache session. An external
/// subcommand may create the workspace itself, as `cargo chef cook` does in an
/// empty directory, and the builds it starts through `$CARGO` then never reach
/// mbx; without a message that looks like a slow build. Other commands outside
/// a project are routine, so they only log at debug level.
fn note_uncached_passthrough(invocation: Option<&super::cargo_invocation::Invocation>) {
    let Some(invocation) = invocation else {
        return;
    };
    let Some((position, command)) = super::launch::cargo_subcommand_at(&invocation.arguments)
    else {
        return;
    };
    // Cargo's own quiet flag precedes the subcommand; anything after it belongs
    // to the subcommand.
    let quiet = invocation.arguments[..position]
        .iter()
        .any(|argument| argument == "-q" || argument == "--quiet");
    if matches!(invocation.kind, super::cargo_invocation::Kind::External) && !quiet {
        log::info!(
            "no Cargo manifest in scope; running `cargo {command}` without the cache. If it builds a workspace it creates, write the manifest first so the build runs inside an mbx session"
        );
    } else {
        log::debug!("no Cargo manifest in scope; running `cargo {command}` without the cache");
    }
}

/// Preserve invocations outside a project, non-build aliases, and
/// unknown-command diagnostics without allowing failed metadata to launch a
/// build alias or an external Cargo command inside one.
fn metadata_failure_passthrough(invocation: Option<&super::cargo_invocation::Invocation>) -> bool {
    let Some(invocation) = invocation else {
        return false;
    };
    // Only losslessly resolved invocations reach this point. No manifest
    // means Cargo has no local package whose storage needs verification.
    if let Ok(strings) = super::strings(&invocation.arguments)
        && let Ok(working_dir) = std::env::current_dir()
        && !mbx_cache_cargo::manifest_in_scope(
            // External commands own their flags. A missing --manifest-path
            // must not disguise the project the invocation runs inside.
            if matches!(invocation.kind, super::cargo_invocation::Kind::External) {
                &[]
            } else {
                &strings
            },
            &working_dir,
        )
    {
        return true;
    }
    matches!(
        invocation.kind,
        super::cargo_invocation::Kind::Unknown | super::cargo_invocation::Kind::Proxy
    )
}

fn same_path(left: &Path, right: &Path) -> bool {
    let (left, right) = match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => (left, right),
        _ => (left.to_path_buf(), right.to_path_buf()),
    };
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Explicit commands need the same recursion guard as shim entries: a custom
/// Cargo wrapper on PATH or in CARGO can exec `mbx` without entering shim mode.
pub(super) fn prepare_explicit_cargo() -> Result<CargoSelection> {
    let configured = std::env::var_os("CARGO");
    prepare_explicit_cargo_environment()?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    record_cargo_selection(&cargo, configured.as_deref())
}

/// Keep explicit `mbx build`-style commands from rediscovering a persistent
/// Cargo shim, mise command wrapper, or a mise Cargo shim that proxies back to
/// mbx on PATH.
fn prepare_explicit_cargo_environment() -> Result<()> {
    let standalone_shim = super::setup_install_dir()
        .map(|directory| directory.join(if cfg!(windows) { "cargo.exe" } else { "cargo" }))
        .filter(|shim| shim.is_file());
    let original = std::env::var_os("PATH");
    let configured = std::env::var_os("CARGO");
    let scan = match &original {
        Some(path) => path_without_cargo_proxies(path, standalone_shim.as_deref())?,
        None => CargoProxyScan {
            path: OsString::new(),
            first_proxy: None,
            first_mise_shim: None,
        },
    };
    let configured_is_mise_shim = configured
        .as_deref()
        .map(Path::new)
        .is_some_and(|candidate| {
            !is_mise_command_wrapper_path(candidate) && is_mise_cargo_proxy_path(candidate)
        });
    let (proxy, skip_mise_shims) = if let Some(proxy) = scan.first_proxy {
        // Only skip `mise/shims/cargo` when mise's active configuration maps
        // `wrappers.cargo` to mbx — a non-mbx command wrapper or plain
        // mise-managed Rust toolchain must not have its shim skipped.
        let skip = (scan.first_mise_shim.is_some() || configured_is_mise_shim)
            && mise_cargo_wrapper_configured_in_env();
        (Some(proxy), skip)
    } else if let Some(mise_shim) = scan.first_mise_shim
        && mise_cargo_wrapper_configured_in_env()
    {
        (Some(mise_shim), true)
    } else {
        (None, false)
    };
    let Some(proxy) = proxy else {
        // No shim to step around. When nothing on PATH is Cargo, still start
        // rustup's instead of failing to spawn `cargo`.
        if configured.is_none()
            && !original.as_deref().is_some_and(path_has_cargo)
            && let Some(cargo) =
                explicit_rustup_cargo(None, standalone_shim.as_deref(), rustup_cargo().as_deref())
        {
            // SAFETY: CLI dispatch is single-threaded here, before the cache
            // session or any child process has started.
            unsafe { std::env::set_var("CARGO", cargo) };
        }
        return Ok(());
    };
    let cargo = resolve_explicit_cargo(
        &proxy,
        standalone_shim.as_deref(),
        configured.as_deref(),
        &scan.path,
        rustup_cargo().as_deref(),
        skip_mise_shims,
    )?;
    PATH_BEFORE_SHIM_EXCLUSION.get_or_init(|| std::env::var_os("PATH").unwrap_or_default());
    // SAFETY: CLI dispatch is single-threaded here, before the cache session
    // or any child process has started.
    unsafe {
        std::env::set_var("PATH", scan.path);
        std::env::set_var("CARGO", cargo);
    }
    Ok(())
}

struct CargoProxyScan {
    path: OsString,
    first_proxy: Option<PathBuf>,
    first_mise_shim: Option<PathBuf>,
}

fn path_without_cargo_proxies(
    path: &OsStr,
    standalone_shim: Option<&Path>,
) -> Result<CargoProxyScan> {
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    let mut first_proxy = None;
    let mut first_mise_shim = None;
    let directories = std::env::split_paths(path).filter(|directory| {
        let candidate = directory.join(name);
        // Without an installed shim, only mise wrapper/shim paths need a
        // filesystem probe. PATH can include slow mounts even after the real
        // Cargo.
        if is_mise_command_wrapper_path(&candidate) {
            if candidate.is_file() {
                first_proxy.get_or_insert(candidate);
                return false;
            }
            return true;
        }
        if standalone_shim.is_some_and(|shim| candidate.is_file() && same_path(&candidate, shim)) {
            first_proxy.get_or_insert(candidate);
            return false;
        }
        // Keep mise's shims directory on child PATH because it also serves
        // unrelated tools, but record a `cargo` shim there so explicit Cargo
        // resolution can skip it when mise wraps Cargo to mbx.
        if first_mise_shim.is_none() && is_mise_shim_path(&candidate) && candidate.is_file() {
            first_mise_shim = Some(candidate);
        }
        true
    });
    Ok(CargoProxyScan {
        path: std::env::join_paths(directories)?,
        first_proxy,
        first_mise_shim,
    })
}

/// Whether mise's active configuration on disk maps `wrappers.cargo` to mbx.
///
/// Consulted only when a `mise/shims/cargo` entry is encountered, so
/// mise-managed Rust shims and non-mbx cargo wrappers continue to resolve
/// through mise.
fn mise_cargo_wrapper_configured_in_env() -> bool {
    let cwd = std::env::current_dir().ok();
    let home = dirs::home_dir();
    let files = mise_config_files_in(cwd.as_deref(), home.as_deref(), |name| {
        std::env::var_os(name)
    });
    super::setup::mise_wrapper_is_configured_in_files(files.iter().map(PathBuf::as_path))
}

/// Candidate mise configuration files from lowest to highest precedence.
fn mise_config_files_in(
    cwd: Option<&Path>,
    home: Option<&Path>,
    env_get: impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mise_envs: Vec<String> = env_get("MISE_ENV")
        .and_then(|value| value.into_string().ok())
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|env| !env.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut global_overrides = Vec::new();
    if let Some(global) = env_get("MISE_GLOBAL_CONFIG_FILE").filter(|value| !value.is_empty()) {
        files.push(PathBuf::from(global));
    } else {
        let global_dir = env_get("MISE_CONFIG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env_get("XDG_CONFIG_HOME")
                    .filter(|value| !value.is_empty())
                    .map(|dir| PathBuf::from(dir).join("mise"))
            })
            .or_else(|| home.map(|home| home.join(".config").join("mise")));
        if let Some(global_dir) = global_dir {
            files.push(global_dir.join("config.toml"));
            if let Ok(entries) = std::fs::read_dir(global_dir.join("conf.d")) {
                let mut conf_d: Vec<PathBuf> = entries
                    .filter_map(std::result::Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
                    .collect();
                conf_d.sort();
                files.extend(conf_d);
            }
            for env in &mise_envs {
                files.push(global_dir.join(format!("config.{env}.toml")));
            }
            files.push(global_dir.join("config.local.toml"));
            for env in &mise_envs {
                files.push(global_dir.join(format!("config.{env}.local.toml")));
            }
            global_overrides.push(global_dir.join("config.override.toml"));
            for env in &mise_envs {
                global_overrides.push(global_dir.join(format!("config.{env}.override.toml")));
            }
        }
    }
    if let Some(cwd) = cwd {
        let default_name =
            env_get("MISE_DEFAULT_CONFIG_FILENAME").filter(|value| !value.is_empty());
        let ancestors: Vec<&Path> = cwd.ancestors().collect();
        for directory in ancestors.into_iter().rev() {
            files.push(directory.join(".mise").join("config.toml"));
            files.push(directory.join("mise.toml"));
            files.push(directory.join(".mise.toml"));
            if let Some(name) = &default_name {
                files.push(directory.join(name));
            }
            for env in &mise_envs {
                files.push(directory.join(".mise").join(format!("config.{env}.toml")));
                files.push(directory.join(format!("mise.{env}.toml")));
                files.push(directory.join(format!(".mise.{env}.toml")));
            }
            files.push(directory.join(".mise").join("config.local.toml"));
            files.push(directory.join("mise.local.toml"));
            files.push(directory.join(".mise.local.toml"));
            for env in &mise_envs {
                files.push(
                    directory
                        .join(".mise")
                        .join(format!("config.{env}.local.toml")),
                );
                files.push(directory.join(format!("mise.{env}.local.toml")));
                files.push(directory.join(format!(".mise.{env}.local.toml")));
            }
            files.push(directory.join(".mise").join("config.override.toml"));
            files.push(directory.join("mise.override.toml"));
            files.push(directory.join(".mise.override.toml"));
            for env in &mise_envs {
                files.push(
                    directory
                        .join(".mise")
                        .join(format!("config.{env}.override.toml")),
                );
                files.push(directory.join(format!("mise.{env}.override.toml")));
                files.push(directory.join(format!(".mise.{env}.override.toml")));
            }
        }
    }
    // Global override files outrank project configs in mise.
    files.extend(global_overrides);
    if let Some(explicit) = env_get("MISE_CONFIG_FILE").filter(|value| !value.is_empty()) {
        files.push(PathBuf::from(explicit));
    }
    files
}

/// Resolve Cargo for an explicit command without accepting its standalone shim
/// or a mise Cargo proxy.
fn resolve_explicit_cargo(
    proxy: &Path,
    standalone_shim: Option<&Path>,
    configured: Option<&OsStr>,
    path: &OsStr,
    rustup: Option<&Path>,
    skip_mise_shims: bool,
) -> Result<OsString> {
    if let Some(configured) = configured.map(Path::new).filter(|candidate| {
        candidate.is_absolute()
            && candidate.is_file()
            && !is_mise_command_wrapper_path(candidate)
            && !(skip_mise_shims && is_mise_cargo_proxy_path(candidate))
            && standalone_shim.is_none_or(|shim| !same_path(candidate, shim))
    }) {
        return Ok(configured.as_os_str().to_owned());
    }
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    for directory in std::env::split_paths(path) {
        let candidate = directory.join(name);
        if candidate.is_file() && !(skip_mise_shims && is_mise_cargo_proxy_path(&candidate)) {
            return Ok(candidate.into_os_string());
        }
    }
    if let Some(cargo) = explicit_rustup_cargo(Some(proxy), standalone_shim, rustup) {
        return Ok(cargo);
    }
    missing_real_cargo(proxy, rustup)
}

fn path_has_cargo(path: &OsStr) -> bool {
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    std::env::split_paths(path).any(|directory| directory.join(name).is_file())
}

/// Rustup's Cargo for an explicit command, unless it is a shim or mise proxy.
fn explicit_rustup_cargo(
    proxy: Option<&Path>,
    standalone_shim: Option<&Path>,
    rustup: Option<&Path>,
) -> Option<OsString> {
    rustup
        .filter(|candidate| {
            candidate.is_file()
                && !is_mise_cargo_proxy_path(candidate)
                && [proxy, standalone_shim]
                    .into_iter()
                    .flatten()
                    .all(|shim| !same_path(candidate, shim))
        })
        .map(|candidate| candidate.as_os_str().to_owned())
}

/// Rustup's Cargo for the running shim, unless it is that shim, sits beside
/// it, or is a mise proxy.
fn shim_rustup_cargo(current: &Path, rustup: Option<&Path>) -> Option<OsString> {
    let current_dir = current.parent();
    rustup
        .filter(|candidate| {
            candidate.is_file()
                && !is_mise_cargo_proxy_path(candidate)
                && !same_path(candidate, current)
                && current_dir.is_none_or(|current_dir| {
                    candidate
                        .parent()
                        .is_some_and(|parent| !same_path(parent, current_dir))
                })
        })
        .map(|candidate| candidate.as_os_str().to_owned())
}

/// Rustup's default Cargo. A non-interactive login, such as a command over
/// ssh, often starts without `~/.cargo/bin` on PATH even though Rust is
/// installed there.
fn rustup_cargo() -> Option<PathBuf> {
    rustup_cargo_in(
        std::env::var_os("CARGO_HOME").as_deref(),
        dirs::home_dir().as_deref(),
    )
}

fn rustup_cargo_in(cargo_home: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let cargo_home = match cargo_home.filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => home?.join(".cargo"),
    };
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    Some(cargo_home.join("bin").join(name)).filter(|candidate| candidate.is_absolute())
}

fn missing_real_cargo(excluded: &Path, rustup: Option<&Path>) -> Result<OsString> {
    let checked = rustup.map_or_else(String::new, |candidate| {
        format!(" or at {}", candidate.display())
    });
    jdx_err::bail!(
        "could not find the real Cargo on PATH{checked} after excluding {}. Add the directory holding Cargo to PATH, or set CARGO to its absolute path",
        excluded.display()
    )
}

fn exclude_shim_from_path(shim: &Path) -> Result<()> {
    let Some(path) = std::env::var_os("PATH") else {
        return Ok(());
    };
    PATH_BEFORE_SHIM_EXCLUSION.get_or_init(|| path.clone());
    let path = path_without_shim(shim, &path)?;
    // SAFETY: CLI dispatch is single-threaded here, before any child process
    // or cache session has started.
    unsafe { std::env::set_var("PATH", path) };
    Ok(())
}

pub(super) fn activation_path() -> Option<OsString> {
    PATH_BEFORE_SHIM_EXCLUSION
        .get()
        .cloned()
        .or_else(|| std::env::var_os("PATH"))
}

fn path_without_shim(shim: &Path, path: &OsStr) -> Result<OsString> {
    let Some(shim_dir) = shim.parent() else {
        return Ok(path.to_owned());
    };
    // Canonicalizing each PATH component crosses the mount boundary repeatedly
    // on WSL. Only an alias of the shim directory can have the same file ID.
    #[cfg(unix)]
    let shim_metadata = shim_dir.metadata().ok();
    std::env::join_paths(crate::util::filter_paths(
        std::env::split_paths(path),
        |directory| {
            if directory == shim_dir {
                return false;
            }
            #[cfg(unix)]
            if let Some(shim) = &shim_metadata {
                use std::os::unix::fs::MetadataExt;
                let Ok(entry) = directory.metadata() else {
                    return true;
                };
                if (entry.dev(), entry.ino()) != (shim.dev(), shim.ino()) {
                    return true;
                }
            }
            !same_path(directory, shim_dir)
        },
    ))
    .map_err(Into::into)
}

/// The Cargo this shim runs: the one it selected before handing the command to
/// blaze, when this is blaze's call coming back, else the real one.
fn selected_cargo(current: &Path) -> Result<OsString> {
    match super::blaze::returning_cargo(current) {
        Some(cargo) => Ok(cargo),
        None => resolve_real_cargo(current),
    }
}

fn resolve_real_cargo(current: &Path) -> Result<OsString> {
    let configured = std::env::var_os("CARGO");
    if let Some(cargo) = configured_real_cargo(current, configured.as_deref()) {
        return Ok(cargo);
    }
    let rustup = rustup_cargo();
    let Some(path) = std::env::var_os("PATH") else {
        // Nothing to search: an empty PATH entry would mean the working
        // directory, so only rustup's Cargo is a candidate.
        return match shim_rustup_cargo(current, rustup.as_deref()) {
            Some(cargo) => Ok(cargo),
            None => missing_real_cargo(current, rustup.as_deref()),
        };
    };
    resolve_real_cargo_from(current, None, &path, rustup.as_deref())
}

fn configured_real_cargo(current: &Path, configured: Option<&OsStr>) -> Option<OsString> {
    let configured = Path::new(configured?);
    let current_dir = current.parent();
    (configured.is_absolute()
        && configured.is_file()
        && !is_mise_cargo_proxy_path(configured)
        && current_dir.is_none_or(|current_dir| {
            configured
                .parent()
                .is_some_and(|parent| !same_path(parent, current_dir))
        }))
    .then(|| configured.as_os_str().to_owned())
}

pub(crate) fn is_mise_command_wrapper_path(path: &Path) -> bool {
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    path.ends_with(Path::new("command-wrappers").join("bin").join(name))
}

fn is_mise_cargo_proxy_path(path: &Path) -> bool {
    if is_mise_command_wrapper_path(path) {
        return true;
    }
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    path.file_name() == Some(OsStr::new(name)) && is_mise_shim_path(path)
}

/// Whether `path` is in mise's shims directory. A mise shim runs its tool only
/// where mise config enables it and fails everywhere else.
pub(crate) fn is_mise_shim_path(path: &Path) -> bool {
    is_mise_shim_path_in(
        path,
        std::env::var_os("MISE_SHIMS_DIR").as_deref(),
        std::env::var_os("MISE_DATA_DIR").as_deref(),
    )
}

/// `shims_dir` and `data_dir` are mise's `MISE_SHIMS_DIR` and `MISE_DATA_DIR`.
/// A `shims_dir` set only in mise's global config is not visible here.
fn is_mise_shim_path_in(path: &Path, shims_dir: Option<&OsStr>, data_dir: Option<&OsStr>) -> bool {
    let Some(directory) = path.parent() else {
        return false;
    };
    if shims_dir.is_some_and(|configured| same_path(directory, Path::new(configured))) {
        return true;
    }
    if !directory
        .file_name()
        .is_some_and(|name| file_name_is(name, "shims"))
    {
        return false;
    }
    let Some(parent) = directory.parent() else {
        return false;
    };
    parent
        .file_name()
        .is_some_and(|name| file_name_is(name, "mise"))
        || data_dir.is_some_and(|configured| same_path(parent, Path::new(configured)))
}

/// Windows compares file names without regard to case.
fn file_name_is(name: &OsStr, expected: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case(expected)
    } else {
        name == expected
    }
}

fn resolve_real_cargo_from(
    current: &Path,
    configured: Option<&OsStr>,
    path: &OsStr,
    rustup: Option<&Path>,
) -> Result<OsString> {
    let current_dir = current.parent();
    if let Some(cargo) = configured_real_cargo(current, configured) {
        return Ok(cargo);
    }
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    for directory in std::env::split_paths(path) {
        let candidate = directory.join(name);
        if candidate.is_file()
            && current_dir.is_none_or(|current_dir| !same_path(&directory, current_dir))
            && !is_mise_cargo_proxy_path(&candidate)
        {
            return Ok(candidate.into_os_string());
        }
    }
    if let Some(cargo) = shim_rustup_cargo(current, rustup) {
        return Ok(cargo);
    }
    missing_real_cargo(current, rustup)
}

fn run_real_cargo(cargo: &OsStr, arguments: &[OsString]) -> Result<ExitCode> {
    let mut command = Command::new(cargo);
    command.args(arguments);
    super::launch::forward_cargo_environment(&mut command)?;
    let status = command
        .status()
        .wrap_err_with(|| format!("failed to run {}", cargo.to_string_lossy()))?;
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_selections_with_the_same_pid_have_distinct_loop_notes() {
        assert_ne!(loop_note_path(), loop_note_path());
    }

    #[test]
    fn a_missing_or_truncated_counter_cannot_restart_a_failed_tree() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note");
        initialize_loop_retries(&note).unwrap();
        for _ in 0..MAX_CARGO_LOOP_RETRIES {
            charge_loop_retry_at(&note, true).unwrap();
        }
        assert!(charge_loop_retry_at(&note, true).is_err());
        let counter = retry_counter_path(&note);
        std::fs::remove_file(&counter).unwrap();
        assert!(charge_loop_retry_at(&note, false).is_err());
        assert!(!counter.exists(), "a missing counter must not be recreated");
        std::fs::write(&counter, b"").unwrap();
        assert!(charge_loop_retry_at(&note, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cargo_chain_preserves_non_utf8_paths() {
        use std::os::unix::ffi::OsStringExt;
        let cargo = OsString::from_vec(b"/tool-\xff/cargo".to_vec());
        let (_, chain) = next_cargo_selection(None, None, &cargo, None).unwrap();
        assert_eq!(cargo_chain(chain.as_deref()), vec![PathBuf::from(cargo)]);
    }

    #[test]
    fn repeated_cargo_shim_entry_fails_with_the_selected_cargo() {
        let cargo = OsStr::new("/usr/local/bin/cargo");
        let error = next_cargo_selection(
            Some(&MAX_CARGO_SHIM_DEPTH.to_string()),
            Some(cargo),
            cargo,
            Some(cargo),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("CARGO environment variable"), "{error}");
        assert!(error.contains("/usr/local/bin/cargo"), "{error}");

        let (depth, chain) =
            next_cargo_selection(Some("2"), None, OsStr::new("/usr/bin/cargo"), None).unwrap();
        assert_eq!(depth, 3);
        assert_eq!(
            cargo_chain(chain.as_deref()),
            vec![PathBuf::from("/usr/bin/cargo")]
        );
    }

    #[test]
    fn cargo_shim_chain_keeps_paths_containing_the_path_separator() {
        let first = OsStr::new("/tmp/rust:nightly/cargo");
        let (_, chain) = next_cargo_selection(None, None, first, None).unwrap();
        let error = next_cargo_selection(
            Some(&MAX_CARGO_SHIM_DEPTH.to_string()),
            chain.as_deref(),
            OsStr::new("/usr/bin/cargo"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("/tmp/rust:nightly/cargo -> /usr/bin/cargo"),
            "{error}"
        );
    }

    #[test]
    fn first_cargo_shim_entry_starts_the_chain_without_an_empty_entry() {
        let error = next_cargo_selection(
            Some(&MAX_CARGO_SHIM_DEPTH.to_string()),
            None,
            OsStr::new("/usr/bin/cargo"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("Selected so far: /usr/bin/cargo."),
            "{error}"
        );
    }

    #[test]
    fn cargo_shim_passthrough_preserves_cargo_namespace_and_toolchains() {
        assert!(cargo_proxy_passthrough(&[]));
        assert!(cargo_proxy_passthrough(&["--verbose".into()]));
        assert!(cargo_proxy_passthrough(&[
            "--color".into(),
            "always".into()
        ]));
        assert!(!cargo_proxy_passthrough(&[
            "--color".into(),
            "always".into(),
            "build".into()
        ]));
        assert!(cargo_proxy_passthrough(&[
            "-C".into(),
            "project".into(),
            "clean".into()
        ]));
        assert!(!cargo_proxy_passthrough(&["cache".into(), "stats".into()]));
        assert!(!cargo_proxy_passthrough(&[
            "install".into(),
            "ripgrep".into()
        ]));
        assert!(cargo_proxy_passthrough(&[
            "+nightly".into(),
            "--version".into()
        ]));
        assert!(!cargo_proxy_passthrough(&[
            "+nightly".into(),
            "build".into()
        ]));
        assert!(!cargo_proxy_passthrough(&[
            "test".into(),
            "--workspace".into()
        ]));
        assert!(!cargo_proxy_passthrough(&[
            "run".into(),
            "--".into(),
            "--help".into()
        ]));
        for command in [
            "clean",
            "config",
            "fmt",
            "pkgid",
            "read-manifest",
            "report",
            "vendor",
            "verify-project",
        ] {
            assert!(
                cargo_proxy_passthrough(&[command.into()]),
                "{command} should not start an mbx session"
            );
        }
        for command in [
            "build", "check", "test", "bench", "run", "rustc", "rustdoc", "doc", "clippy", "fix",
        ] {
            assert!(
                !cargo_proxy_passthrough(&[command.into()]),
                "{command} should start an mbx session"
            );
        }
    }

    #[test]
    fn cargo_shim_wraps_every_install_but_not_queries() {
        for args in [
            vec!["install", "--path", "."],
            vec!["install", "--path", ".", "--version", "0.1.0"],
            vec![
                "install",
                "--locked",
                "--path=foo",
                "--target-dir",
                "target",
            ],
            vec!["+stable", "--color", "always", "install", "--path", "foo"],
            vec!["install", "ripgrep"],
            vec!["install", "helloworld-rs", "--root", "out", "--force"],
            vec!["install", "--git", "https://example.com/repo"],
            vec!["install", "--version", "1.0.0", "ripgrep"],
            vec!["install", "--", "--path", "."],
        ] {
            let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
            assert!(!cargo_proxy_passthrough(&args), "{args:?}");
        }
        for args in [
            vec!["install", "--list"],
            vec!["install", "--path", ".", "--help"],
            vec!["install", "--list", "--path", "."],
        ] {
            let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
            assert!(cargo_proxy_passthrough(&args), "{args:?}");
        }
    }

    #[test]
    fn cargo_shim_reuses_an_enclosing_session() {
        let socket = Some(OsStr::new("session-socket"));
        assert!(enclosing_session(socket, None));
        assert!(enclosing_session(socket, Some(OsStr::new("0"))));
        assert!(!enclosing_session(Some(OsStr::new("")), None));
        assert!(!enclosing_session(None, None));
    }

    #[test]
    fn cargo_shim_starts_its_own_session_under_mbx_exec() {
        let socket = Some(OsStr::new("session-socket"));
        assert!(!enclosing_session(socket, Some(OsStr::new("1"))));
    }

    #[test]
    fn cargo_shim_identification_and_disable_values_are_explicit() {
        assert!(is_cargo_shim_path(OsStr::new("/tmp/cargo")));
        assert!(is_cargo_shim_path(OsStr::new("cargo.exe")));
        assert!(!is_cargo_shim_path(OsStr::new("/tmp/mbx")));
        assert!(mbx_disabled_value(Some(OsStr::new("1"))));
        assert!(!mbx_disabled_value(Some(OsStr::new("0"))));
        assert!(!mbx_disabled_value(Some(OsStr::new("false"))));
        assert!(!mbx_disabled_value(None));
    }

    #[cfg(windows)]
    #[test]
    fn cargo_shim_paths_are_case_insensitive_on_windows() {
        assert!(is_cargo_shim_path(OsStr::new(r"C:\Tools\CARGO.EXE")));
        assert!(same_path(
            Path::new(r"C:\Users\Example\mbx\bin"),
            Path::new(r"c:\users\example\MBX\BIN")
        ));
    }

    #[test]
    fn cargo_resolution_excludes_the_shim_directory_and_prevents_recursion() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let real = real_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

        assert_eq!(
            resolve_real_cargo_from(&shim, Some(shim.as_os_str()), &path, None).unwrap(),
            real.into_os_string()
        );
    }

    #[test]
    fn cargo_resolution_uses_the_active_shim_when_the_configured_home_changed() {
        let directory = tempfile::tempdir().unwrap();
        let configured = directory.path().join("new-home/bin/cargo");
        let shim_dir = directory.path().join("original-home/bin");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let real = real_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

        let active = resolve_active_cargo_shim(&configured, None, Some(&path));
        assert_eq!(active, shim);
        let path = path_without_shim(&active, &path).unwrap();
        assert_eq!(
            resolve_real_cargo_from(&active, None, &path, None).unwrap(),
            real.into_os_string()
        );
    }

    #[cfg(windows)]
    #[test]
    fn reported_windows_shim_wins_when_real_cargo_precedes_it_on_path() {
        let directory = tempfile::tempdir().unwrap();
        let configured = directory.path().join("new-home/bin/cargo.exe");
        let shim_dir = directory.path().join("shim");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let shim = shim_dir.join("cargo.exe");
        let real = real_dir.join("cargo.exe");
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([&real_dir, &shim_dir]).unwrap();

        let active = resolve_active_cargo_shim(&configured, Some(shim.as_os_str()), Some(&path));
        assert_eq!(active, shim);
        let path = path_without_shim(&active, &path).unwrap();
        assert_eq!(
            resolve_real_cargo_from(&active, None, &path, None).unwrap(),
            real.into_os_string()
        );
    }

    #[test]
    fn configured_real_cargo_does_not_need_a_path_search() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let real = real_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&real, b"real").unwrap();

        assert_eq!(
            configured_real_cargo(&shim, Some(real.as_os_str())),
            Some(real.into_os_string())
        );
    }

    #[test]
    fn cargo_resolution_rejects_mise_proxies_as_the_real_cargo() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let wrapper_dir = directory.path().join("command-wrappers/bin");
        let mise_shims_dir = directory.path().join("mise/shims");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        std::fs::create_dir_all(&mise_shims_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let wrapper = wrapper_dir.join(name);
        let mise_shim = mise_shims_dir.join(name);
        let real = real_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&wrapper, b"wrapper").unwrap();
        std::fs::write(&mise_shim, b"mise shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([&wrapper_dir, &mise_shims_dir, &real_dir]).unwrap();

        assert_eq!(
            configured_real_cargo(&shim, Some(wrapper.as_os_str())),
            None
        );
        assert_eq!(
            configured_real_cargo(&shim, Some(mise_shim.as_os_str())),
            None
        );
        assert_eq!(
            resolve_real_cargo_from(&shim, Some(mise_shim.as_os_str()), &path, None).unwrap(),
            real.into_os_string()
        );
    }

    #[test]
    fn cargo_resolution_removes_the_shim_directory_from_child_path() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let path = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

        assert_eq!(
            std::env::split_paths(&path_without_shim(&shim, &path).unwrap()).collect::<Vec<_>>(),
            vec![real_dir]
        );
    }

    #[test]
    fn explicit_cargo_without_a_shim_still_excludes_late_mise_wrappers() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        let empty = directory.path().join("empty/command-wrappers/bin");
        let wrapper = directory.path().join("mise/command-wrappers/bin");
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        for dir in [&real, &wrapper] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(name), b"cargo").unwrap();
        }
        let path = std::env::join_paths([&real, &empty, &wrapper]).unwrap();
        let scan = path_without_cargo_proxies(&path, None).unwrap();
        assert_eq!(scan.path, std::env::join_paths([real, empty]).unwrap());
        assert_eq!(scan.first_proxy, Some(wrapper.join(name)));
        assert_eq!(scan.first_mise_shim, None);
    }

    #[test]
    fn explicit_cargo_excludes_mise_wrapper_from_child_path_and_skips_wrapping_mise_shim() {
        let directory = tempfile::tempdir().unwrap();
        let wrapper_dir = directory.path().join("command-wrappers/bin");
        let shim_dir = directory.path().join("mbx/bin");
        let mise_shims_dir = directory.path().join("mise/shims");
        let tool_dir = directory.path().join("tool/bin");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&mise_shims_dir).unwrap();
        std::fs::create_dir_all(&tool_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let wrapper = wrapper_dir.join(name);
        let shim = shim_dir.join(name);
        let mise_shim = mise_shims_dir.join(name);
        let real = real_dir.join(name);
        std::fs::write(&wrapper, b"mise wrapper").unwrap();
        std::fs::write(&shim, b"mbx shim").unwrap();
        std::fs::write(&mise_shim, b"mise shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([
            &wrapper_dir,
            &shim_dir,
            &mise_shims_dir,
            &tool_dir,
            &real_dir,
        ])
        .unwrap();

        let scan = path_without_cargo_proxies(&path, Some(&shim)).unwrap();

        assert_eq!(scan.first_proxy, Some(wrapper.clone()));
        assert_eq!(scan.first_mise_shim, Some(mise_shim.clone()));
        // Keep mise/shims on PATH so unrelated mise-shimmed tools keep working.
        assert_eq!(
            std::env::split_paths(&scan.path).collect::<Vec<_>>(),
            vec![mise_shims_dir, tool_dir, real_dir]
        );
        // When mise wraps cargo to mbx, skip mise/shims/cargo to avoid a double-hop.
        assert_eq!(
            resolve_explicit_cargo(
                &wrapper,
                Some(&shim),
                Some(shim.as_os_str()),
                &scan.path,
                None,
                true,
            )
            .unwrap(),
            real.clone().into_os_string()
        );
        // Also reject CARGO=mise/shims/cargo when mise wraps cargo.
        assert_eq!(
            resolve_explicit_cargo(
                &wrapper,
                Some(&shim),
                Some(mise_shim.as_os_str()),
                &scan.path,
                None,
                true,
            )
            .unwrap(),
            real.into_os_string()
        );
    }

    #[test]
    fn explicit_cargo_keeps_mise_shim_when_mise_does_not_wrap_cargo() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("mbx/bin");
        let mise_shims_dir = directory.path().join("mise/shims");
        let system_dir = directory.path().join("system/bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&mise_shims_dir).unwrap();
        std::fs::create_dir_all(&system_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let mise_shim = mise_shims_dir.join(name);
        let system_cargo = system_dir.join(name);
        std::fs::write(&shim, b"mbx shim").unwrap();
        std::fs::write(&mise_shim, b"mise rust shim").unwrap();
        std::fs::write(&system_cargo, b"system cargo").unwrap();

        // Both with another cargo later on PATH and when mise/shims/cargo is
        // the only cargo on PATH, mise-managed Rust must not be skipped.
        let path_with_system =
            std::env::join_paths([&shim_dir, &mise_shims_dir, &system_dir]).unwrap();
        let scan = path_without_cargo_proxies(&path_with_system, Some(&shim)).unwrap();
        assert_eq!(scan.first_mise_shim, Some(mise_shim.clone()));
        assert_eq!(
            resolve_explicit_cargo(&shim, Some(&shim), None, &scan.path, None, false).unwrap(),
            mise_shim.clone().into_os_string()
        );

        let path_only_mise = std::env::join_paths([&shim_dir, &mise_shims_dir]).unwrap();
        let scan = path_without_cargo_proxies(&path_only_mise, Some(&shim)).unwrap();
        assert_eq!(
            resolve_explicit_cargo(&shim, Some(&shim), None, &scan.path, None, false).unwrap(),
            mise_shim.clone().into_os_string()
        );
        assert_eq!(
            resolve_explicit_cargo(
                &shim,
                Some(&shim),
                Some(mise_shim.as_os_str()),
                &scan.path,
                None,
                false,
            )
            .unwrap(),
            mise_shim.into_os_string()
        );
    }

    #[test]
    fn mise_config_file_discovery_tracks_wrapper_precedence() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let global_dir = home.join(".config/mise");
        let project = directory.path().join("workspace/sub");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        // No wrapper configured anywhere -> false.
        let files = mise_config_files_in(Some(&project), Some(&home), |_| None);
        assert!(!super::super::setup::mise_wrapper_is_configured_in_files(
            files.iter().map(PathBuf::as_path)
        ));

        // Global config enables the mbx wrapper -> true.
        std::fs::write(
            global_dir.join("config.toml"),
            "wrappers = { cargo = { command = \"mbx\", env = { MBX_CARGO_SHIM_MODE = \"1\" } } }\n",
        )
        .unwrap();
        let files = mise_config_files_in(Some(&project), Some(&home), |_| None);
        assert!(super::super::setup::mise_wrapper_is_configured_in_files(
            files.iter().map(PathBuf::as_path)
        ));

        // Project mise.toml overrides wrappers.cargo to another command -> false.
        std::fs::write(
            directory.path().join("workspace/mise.toml"),
            "[wrappers.cargo]\ncommand = \"other\"\n",
        )
        .unwrap();
        let files = mise_config_files_in(Some(&project), Some(&home), |_| None);
        assert!(!super::super::setup::mise_wrapper_is_configured_in_files(
            files.iter().map(PathBuf::as_path)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn cargo_resolution_excludes_a_symlink_to_the_shim_directory() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let shim_link = directory.path().join("linked-shim");
        let real_dir = directory.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        symlink(&shim_dir, &shim_link).unwrap();
        let shim = shim_dir.join("cargo");
        let real = real_dir.join("cargo");
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&real, b"real").unwrap();
        let path = std::env::join_paths([&shim_link, &real_dir]).unwrap();

        let missing = directory.path().join("missing");
        let mixed = std::env::join_paths([&shim_link, &missing, &shim_dir, &real_dir]).unwrap();
        assert_eq!(
            std::env::split_paths(&path_without_shim(&shim, &mixed).unwrap()).collect::<Vec<_>>(),
            [missing, real_dir]
        );
        assert_eq!(
            resolve_real_cargo_from(&shim, None, &path, None).unwrap(),
            real.into_os_string()
        );
    }

    #[test]
    fn cargo_resolution_falls_back_to_rustup_when_path_has_only_the_shim() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let rustup_dir = directory.path().join("cargo-home/bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&rustup_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        let rustup = rustup_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        std::fs::write(&rustup, b"real").unwrap();
        let path = path_without_shim(&shim, &std::env::join_paths([&shim_dir]).unwrap()).unwrap();

        assert_eq!(
            resolve_real_cargo_from(&shim, None, &path, Some(&rustup)).unwrap(),
            rustup.clone().into_os_string()
        );
        assert_eq!(
            resolve_explicit_cargo(&shim, Some(&shim), None, &path, Some(&rustup), false).unwrap(),
            rustup.into_os_string()
        );
    }

    #[test]
    fn rustup_fallback_never_selects_the_shim() {
        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("cargo-home/bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let shim = shim_dir.join(name);
        std::fs::write(&shim, b"shim").unwrap();
        let path = std::env::join_paths([directory.path().join("empty")]).unwrap();

        let error = resolve_real_cargo_from(&shim, None, &path, Some(&shim))
            .unwrap_err()
            .to_string();
        assert!(error.contains("set CARGO"), "{error}");
        assert!(error.contains(&shim.display().to_string()), "{error}");
        assert!(
            resolve_explicit_cargo(&shim, Some(&shim), None, &path, Some(&shim), false).is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rustup_fallback_rejects_a_link_to_the_active_shim() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let shim_dir = directory.path().join("shim");
        let rustup_dir = directory.path().join("cargo-home/bin");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&rustup_dir).unwrap();
        let shim = shim_dir.join("cargo");
        let rustup = rustup_dir.join("cargo");
        std::fs::write(&shim, b"shim").unwrap();
        symlink(&shim, &rustup).unwrap();
        let path = std::env::join_paths([directory.path().join("empty")]).unwrap();

        assert_eq!(shim_rustup_cargo(&shim, Some(&rustup)), None);
        assert!(resolve_real_cargo_from(&shim, None, &path, Some(&rustup)).is_err());
        assert_eq!(
            explicit_rustup_cargo(Some(&shim), None, Some(&rustup)),
            None
        );
    }

    #[test]
    fn rustup_fallback_rejects_a_mise_shim() {
        let directory = tempfile::tempdir().unwrap();
        let shims = directory.path().join("mise/shims");
        std::fs::create_dir_all(&shims).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let mise_shim = shims.join(name);
        std::fs::write(&mise_shim, b"mise").unwrap();
        let shim = directory.path().join("shim").join(name);

        assert_eq!(explicit_rustup_cargo(None, None, Some(&mise_shim)), None);
        assert_eq!(shim_rustup_cargo(&shim, Some(&mise_shim)), None);
    }

    #[test]
    fn path_has_cargo_finds_only_an_existing_cargo() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("empty");
        let tools = directory.path().join("tools");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        assert!(!path_has_cargo(
            &std::env::join_paths([&empty, &tools]).unwrap()
        ));
        std::fs::write(tools.join(name), b"real").unwrap();
        assert!(path_has_cargo(
            &std::env::join_paths([&empty, &tools]).unwrap()
        ));
    }

    #[test]
    fn rustup_cargo_prefers_cargo_home_over_the_home_directory() {
        let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let cargo_home = directory.path().join("cargo-home");
        assert_eq!(
            rustup_cargo_in(Some(cargo_home.as_os_str()), Some(&home)),
            Some(cargo_home.join("bin").join(name))
        );
        assert_eq!(
            rustup_cargo_in(Some(OsStr::new("")), Some(&home)),
            Some(home.join(".cargo/bin").join(name))
        );
        assert_eq!(rustup_cargo_in(None, None), None);
        assert_eq!(rustup_cargo_in(Some(OsStr::new("relative")), None), None);
    }

    #[test]
    fn mise_shims_are_recognized_in_configured_and_default_directories() {
        let directory = tempfile::tempdir().unwrap();
        let custom = directory.path().join("tools/bin");
        std::fs::create_dir_all(&custom).unwrap();
        let shim = custom.join("mbx");
        assert!(!is_mise_shim_path_in(&shim, None, None));
        assert!(is_mise_shim_path_in(&shim, Some(custom.as_os_str()), None));

        let data = directory.path().join("data");
        assert!(is_mise_shim_path_in(
            &data.join("shims/mbx"),
            None,
            Some(data.as_os_str())
        ));
        assert!(is_mise_shim_path_in(
            &directory.path().join("mise/shims/mbx"),
            None,
            None
        ));
        assert!(!is_mise_shim_path_in(
            &directory.path().join("other/shims/mbx"),
            None,
            None
        ));
    }
}
