//! Hand whole Cargo commands to another machine while this one is busy.
//!
//! mbx knows nothing about the other machine. The `elsewhere.command` setting
//! names a runner, any program that runs the command it is given somewhere
//! else, in a copy of this checkout. mbx puts it in front of
//! `mbx run-received ... -- <cargo arguments>`, and the mbx over there checks
//! that it has the same compiler before it starts Cargo.
//!
//! Only one thing makes mbx run a handed-over command here after all: proof
//! that Cargo never started over there. That is exit code [`NOT_STARTED`], from
//! the runner or from `run-received`, or a runner that cannot be launched. Any
//! other ending is the result, because a command that may have started must not
//! run twice. `run-received` keeps a command's own exit code from being
//! mistaken for one of those.

use super::cargo::{Roots, exit_code};
use crate::config::{Config, ElsewhereSettings};
use jdx_err::{Context as _, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::time::{Duration, Instant};

/// `EX_TEMPFAIL` in `sysexits.h`: nothing ran, so the caller may run it.
const NOT_STARTED: i32 = 75;

/// Exit codes that say something about a runner. 125 to 127 are what programs
/// that run other programs, such as `env` and `nohup`, use for their own
/// failures.
const RUNNER_CODES: [i32; 4] = [NOT_STARTED, 125, 126, 127];

/// What a received command that ended with one of [`RUNNER_CODES`] reports
/// instead. It is what Cargo itself uses for a failure.
const FAILURE: u8 = 101;

/// The switch that a command mbx runs is given, so that Cargo commands inside
/// of it, in tests for example, stay where they are.
pub(crate) const SWITCH_ENV: &str = "MBX_ELSEWHERE";

const DIRECTORY: &str = "elsewhere";

fn say(message: &str) {
    eprintln!("mbx[elsewhere]: {message}");
}

/// What became of a command that could go elsewhere.
pub(super) enum Outcome {
    /// It ran elsewhere, and this is its result.
    Ran(ExitCode),
    /// It has to run here. The history, if there is one, wants to know how
    /// long that takes.
    Here(Option<History>),
}

/// Run the command elsewhere if it should be and can be.
///
/// `arguments` have their aliases expanded, since the other machine may not
/// have the configuration that defines them.
pub(super) fn offer(
    config: &Config,
    cargo: &OsStr,
    arguments: &[String],
    roots: &Roots,
) -> Result<Outcome> {
    let settings = &config.elsewhere;
    if !cfg!(unix) || !settings.configured() || crate::scheduler::covered_by_enclosing_reservation()
    {
        return Ok(Outcome::Here(None));
    }
    let working_dir = std::env::current_dir()?;
    let Some(kind) = kind(arguments) else {
        return Ok(Outcome::Here(None));
    };
    let mut environment = Vec::new();
    for (name, value) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if value.to_str().is_none() && (is_build_option(&name) || settings.env.contains(&name)) {
            log::debug!("not handing over cargo {kind}: {name} is not text");
            return Ok(Outcome::Here(None));
        }
        // What is left of other values is enough to decide, and is not sent.
        environment.push((name, value.to_string_lossy().into_owned()));
    }
    // What is named on purpose is often read by something else afterwards.
    if roots.target_dir_requested {
        log::debug!("not handing over cargo {kind}: a target directory is chosen for it");
        return Ok(Outcome::Here(None));
    }
    if super::cargo::build_rustc_configured(&working_dir, arguments) {
        log::debug!("not handing over cargo {kind}: Cargo's configuration names a compiler");
        return Ok(Outcome::Here(None));
    }
    // The other machine may not have it, and would not miss it.
    let wrappers = super::launch::configured_wrappers(
        &super::cargo::invocation_dir(&working_dir, arguments),
        arguments,
        &Default::default(),
    );
    if !wrappers.is_some_and(|wrappers| wrappers.rustc.is_none() && wrappers.workspace.is_none()) {
        log::debug!(
            "not handing over cargo {kind}: Cargo's configuration names a compiler wrapper"
        );
        return Ok(Outcome::Here(None));
    }
    let directory = super::cargo::invocation_dir(&working_dir, arguments);
    if let Some(path) = personal_configuration(&directory) {
        log::debug!(
            "not handing over cargo {kind}: {} may change the build from outside the checkout",
            path.display()
        );
        return Ok(Outcome::Here(None));
    }
    if let Some(reason) =
        needs_this_machine(arguments, &environment, &working_dir, &roots.workspace_root)
    {
        log::debug!("not handing over cargo {kind}: {reason}");
        return Ok(Outcome::Here(None));
    }
    let directory = config.cache_dir.join(DIRECTORY);
    let history = History::new(&directory, &roots.workspace_root, kind);
    if let Some(took) = history.last()
        && took < settings.min_duration
    {
        log::debug!("not handing over cargo {kind}: it last took {took:.1?} here");
        return Ok(Outcome::Here(Some(history)));
    }
    let cpus = crate::util::machine_cpus();
    let Some(load) = load().filter(|load| *load >= settings.min_load * cpus as f64) else {
        return Ok(Outcome::Here(Some(history)));
    };
    let origin = origin(&roots.workspace_root);
    if !origin
        .as_ref()
        .is_some_and(|origin| settings.projects.iter().any(|p| glob(p, origin)))
    {
        log::debug!(
            "not handing over cargo {kind}: elsewhere.projects does not name {}",
            origin.as_deref().unwrap_or("a repository without a remote")
        );
        return Ok(Outcome::Here(Some(history)));
    }
    let Some(_slot) = slot(&directory, settings.max_jobs)? else {
        log::debug!("not handing over cargo {kind}: elsewhere.max_jobs commands are away already");
        return Ok(Outcome::Here(Some(history)));
    };
    // What the other machine has to have as well. Without an answer there is
    // nothing to compare, and Cargo is about to report the same problem.
    let Some(rustc) = compiler(cargo, arguments) else {
        return Ok(Outcome::Here(Some(history)));
    };

    let runner = &settings.command[0];
    let mut command = Command::new(runner);
    command
        .args(&settings.command[1..])
        .args(["mbx", "run-received", "--rustc", &rustc]);
    for (name, value) in &environment {
        if is_build_option(name) || settings.env.contains(name) {
            command.args(["--env", &format!("{name}={value}")]);
        }
    }
    command.arg("--").args(arguments);
    say(&format!(
        "the load is {load:.0} on {cpus} CPUs, so `{runner}` runs this cargo {kind} \
         ({SWITCH_ENV}=0 keeps it here)"
    ));
    let why = match wait_for(command, Whom::Program) {
        Err(error) => format!("`{runner}` could not be started: {error}"),
        Ok(Ended::Interrupted(code)) => return Ok(Outcome::Ran(code)),
        Ok(Ended::Unknown(error)) => {
            say(&format!(
                "how `{runner}` ended is unknown ({error}), so this cargo {kind} has no result. \
                 It may have run, so it was not run again"
            ));
            return Ok(Outcome::Ran(ExitCode::FAILURE));
        }
        Ok(Ended::By(status)) if status.code() == Some(NOT_STARTED) => {
            format!("`{runner}` did not start it")
        }
        Ok(Ended::By(status)) => {
            if let Some(code) = status.code()
                && RUNNER_CODES.contains(&code)
            {
                // Never one of the command's own, so it has no result. It may
                // have run for a while all the same.
                say(&format!(
                    "`{runner}` failed with exit code {code}, so this cargo {kind} has no result. \
                     It may have started, so it was not run again. {SWITCH_ENV}=0 runs it here"
                ));
            }
            return Ok(Outcome::Ran(exit_code(status)));
        }
    };
    // Its profile may ask for fewer, which the variable would override.
    let nextest = |cpus| {
        super::nextest_width::test_threads(
            arguments,
            &super::nextest_width::Environment::current(),
            &roots.workspace_root,
            cpus,
        )
    };
    let limit = limit_cpus(settings.local_cpus, nextest);
    say(&format!("{why}; running it here {limit}"));
    Ok(Outcome::Here(Some(history)))
}

/// The command's name if it is one whose whole result is its output and its
/// exit code. Files that a command writes elsewhere do not come back.
pub(super) fn kind(arguments: &[String]) -> Option<&'static str> {
    let (index, command) = super::launch::cargo_subcommand_at(arguments)?;
    match command {
        "test" | "t" => Some("test"),
        "check" | "c" => Some("check"),
        "clippy" => Some("clippy"),
        // Named right after `nextest`, or it is not worth telling apart.
        "nextest" => matches!(arguments.get(index + 1)?.as_str(), "run" | "r").then_some("nextest"),
        _ => None,
    }
}

/// Why the command cannot run elsewhere, if there is a reason.
fn needs_this_machine(
    arguments: &[String],
    environment: &[(String, String)],
    working_dir: &Path,
    workspace_root: &Path,
) -> Option<String> {
    /// They write files that somebody wants, print paths for another program
    /// to open, or attach to this terminal.
    const OPTIONS: [&str; 20] = [
        "--fix",
        "--no-run",
        "--message-format",
        "--cargo-message-format",
        "--target-dir",
        "--artifact-dir",
        "--out-dir",
        "--build-dir",
        "--lockfile-path",
        "--timings",
        "--unit-graph",
        "--archive-file",
        "--binaries-metadata",
        "--debugger",
        "--tracer",
        "--interactive",
        "--help",
        "-h",
        "--version",
        "-Z",
    ];
    /// They make tests update the files they compare with.
    const UPDATES: [&str; 7] = [
        "BLESS",
        "INSTA_FORCE_UPDATE",
        "INSTA_UPDATE",
        "SNAPSHOTS",
        "TRYBUILD",
        "TRYCMD",
        "UPDATE_EXPECT",
    ];
    for argument in mbx_cache_cargo::cargo_arguments(arguments) {
        let name = argument.split('=').next().unwrap_or_default();
        if OPTIONS.contains(&name) || (argument.starts_with("-Z") && argument.len() > 2) {
            return Some(format!("{name} needs this machine"));
        }
    }
    for argument in arguments {
        let value = argument
            .split_once('=')
            .map_or(argument.as_str(), |(_, v)| v);
        if Path::new(value).is_absolute() {
            return Some(format!("{value} may not exist elsewhere"));
        }
    }
    for (name, value) in environment {
        if UPDATES.contains(&name.as_str()) && !["", "0", "no"].contains(&value.as_str()) {
            return Some(format!("{name} makes tests write files"));
        }
        if names_program(name) && !value.is_empty() {
            return Some(format!("{name} names a program of this machine"));
        }
    }
    (!working_dir.starts_with(workspace_root))
        .then(|| "the current directory is outside the workspace".to_owned())
}

/// Whether a variable chooses a program that builds or runs the tests.
fn names_program(name: &str) -> bool {
    // Cargo has two names for each.
    [
        "RUSTC",
        "RUSTDOC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
    ]
    .contains(&name.strip_prefix("CARGO_BUILD_").unwrap_or(name))
        || (name.starts_with("CARGO_TARGET_")
            && (name.ends_with("_RUNNER") || name.ends_with("_LINKER")))
}

/// A Cargo configuration file outside the checkout that can change a build:
/// its flags, its compiler, or how tests run. It stays on its machine, while
/// one in the checkout goes along with the project. A worktree inside another
/// checkout also gets that one's file, which says nothing new if it is the same:
/// Cargo then only repeats the flags in it.
/// A file in the checkout counts too if it includes others.
fn personal_configuration(directory: &Path) -> Option<PathBuf> {
    // Not `source` and `registries`: without them, the other machine may not
    // find a dependency.
    const HARMLESS: [&str; 11] = [
        "alias",
        "cache",
        "cargo-new",
        "credential-alias",
        "doc",
        "future-incompat-report",
        "http",
        "install",
        "net",
        "registry",
        "term",
    ];
    let harmless = |config: &toml::Table| {
        config.iter().all(|(name, value)| match value.as_table() {
            Some(build) if name == "build" => build.keys().all(|key| key == "jobs"),
            _ => HARMLESS.contains(&name.as_str()),
        })
    };
    let checkout = directory
        .ancestors()
        .find(|parent| parent.join(".git").exists())
        .unwrap_or(directory);
    let read = |path: &PathBuf| std::fs::read_to_string(path).ok()?.parse().ok();
    let (ours, others): (Vec<_>, Vec<_>) =
        cargo_config2::Walk::new(directory).partition(|path| path.starts_with(checkout));
    // An included file can be anywhere, so it may stay behind.
    let including = |path: &&PathBuf| {
        read(path).is_some_and(|config: toml::Table| config.contains_key("include"))
    };
    if let Some(path) = ours.iter().find(including) {
        return Some(path.clone());
    }
    let ours: Vec<toml::Table> = ours.iter().filter_map(read).collect();
    others.into_iter().find(|path| {
        !read(path).is_some_and(|config: toml::Table| ours.contains(&config) || harmless(&config))
    })
}

/// Whether a variable changes what Cargo, the compiler or a test runner does.
/// These go along, because leaving `RUSTFLAGS="-D warnings"` behind would turn
/// a failure into a success. Others may be credentials.
fn is_build_option(name: &str) -> bool {
    const NAMES: [&str; 23] = [
        "CARGO_BUILD_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_INCREMENTAL",
        "CARGO_TERM_COLOR",
        "CI",
        "CLIPPY_ARGS",
        "INSTA_UPDATE",
        "NEXTEST_PROFILE",
        "NEXTEST_RETRIES",
        "NEXTEST_TEST_THREADS",
        "RUSTC_BOOTSTRAP",
        "RUSTDOCFLAGS",
        "RUSTFLAGS",
        "RUSTUP_TOOLCHAIN",
        "RUST_BACKTRACE",
        "RUST_LIB_BACKTRACE",
        "RUST_LOG",
        "RUST_MIN_STACK",
        "RUST_TEST_SHUFFLE",
        "RUST_TEST_THREADS",
    ];
    NAMES.contains(&name)
        || name.starts_with("CARGO_PROFILE_")
        || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))
}

/// Where the project comes from, as `host/owner/name`.
fn origin(directory: &Path) -> Option<String> {
    let mut directory = directory.to_path_buf();
    // A clone of a clone names a directory of this machine.
    for _ in 0..3 {
        let output = Command::new("git")
            .arg("-C")
            .arg(&directory)
            .args(["config", "--get", "remote.origin.url"])
            .output()
            .ok()?;
        let url = String::from_utf8(output.stdout).ok()?;
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        let path = url.strip_prefix("file://").unwrap_or(url);
        if !Path::new(path).is_absolute() {
            return Some(normalized(url));
        }
        directory = PathBuf::from(path);
    }
    None
}

/// `https://user@Host/owner/name.git` and `git@host:owner/name` are the same
/// project.
fn normalized(url: &str) -> String {
    let url = match url.split_once("://") {
        Some((_, rest)) => rest.to_owned(),
        None => url.replacen(':', "/", 1),
    };
    let (host, path) = url.split_once('/').unwrap_or((&url, ""));
    let host = host.rsplit('@').next().unwrap_or_default();
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{host}/{path}").to_lowercase()
}

/// Whether `text` matches `pattern`, in which `*` stands for anything.
fn glob(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.collect::<Vec<_>>();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

/// How long a kind of command last took here, for one workspace.
pub(super) struct History {
    file: PathBuf,
}

impl History {
    fn new(directory: &Path, workspace: &Path, kind: &str) -> Self {
        let name = blake3::hash(workspace.as_os_str().as_encoded_bytes()).to_hex();
        Self {
            file: directory
                .join("took")
                .join(format!("{}-{kind}", &name[..16])),
        }
    }

    fn last(&self) -> Option<Duration> {
        let text = std::fs::read_to_string(&self.file).ok()?;
        Duration::try_from_secs_f64(text.trim().parse().ok()?).ok()
    }

    /// A command that failed may have ended early, so it only counts when it
    /// took longer than what is known.
    pub(super) fn record(&self, took: Duration, succeeded: bool) {
        if !succeeded && self.last().is_none_or(|last| took <= last) {
            return;
        }
        let write = || -> std::io::Result<()> {
            let directory = self.file.parent().expect("it is in a directory");
            std::fs::create_dir_all(directory)?;
            std::fs::write(&self.file, format!("{:.3}\n", took.as_secs_f64()))?;
            // Most of what nobody used for a month belongs to worktrees that
            // are gone.
            for entry in std::fs::read_dir(directory)?.flatten() {
                let changed = entry.metadata().and_then(|metadata| metadata.modified());
                let age = changed.ok().and_then(|time| time.elapsed().ok());
                if age.is_some_and(|age| age > Duration::from_secs(30 * 24 * 3600)) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            Ok(())
        };
        if let Err(error) = write() {
            log::debug!("could not note how long the command took: {error}");
        }
    }
}

/// Run the command here, and note how long that takes.
pub(super) fn timed(
    history: Option<History>,
    run: impl FnOnce() -> Result<ExitCode>,
) -> Result<ExitCode> {
    let begin = Instant::now();
    let result = run();
    if let (Some(history), Ok(code)) = (history, &result) {
        history.record(begin.elapsed(), *code == ExitCode::SUCCESS);
    }
    result
}

/// One of the places for commands that are away, or none if all are taken.
fn slot(directory: &Path, count: u64) -> Result<Option<fslock::LockFile>> {
    std::fs::create_dir_all(directory)
        .wrap_err_with(|| format!("failed to create {}", directory.display()))?;
    for index in 0..count {
        let mut lock =
            mbx_cache_core::open_shared_lock(&directory.join(format!("slot-{index}.lock")))?;
        if lock.try_lock()? {
            return Ok(Some(lock));
        }
    }
    Ok(None)
}

/// The compiler that Cargo uses in this directory: its version, commit and
/// host.
fn compiler(cargo: &OsStr, arguments: &[String]) -> Option<String> {
    let mut command = match super::cargo::selected_compiler(cargo, arguments) {
        Some(rustc) => Command::new(rustc),
        None => Command::new("rustc"),
    };
    // Only rustup understands it, and only in front.
    if let Some(toolchain) = arguments.first().filter(|first| first.starts_with('+')) {
        command.arg(toolchain);
    }
    let output = command.arg("-vV").output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let version = text.lines().next()?;
    let host = text.lines().find_map(|line| line.strip_prefix("host: "))?;
    output.status.success().then(|| format!("{version} {host}"))
}

#[cfg(unix)]
fn load() -> Option<f64> {
    let mut load = [0.0];
    // SAFETY: `load` has room for the one value that is asked for.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

#[cfg(not(unix))]
fn load() -> Option<f64> {
    None
}

/// Keep this process, and what it starts, to some of the CPUs. Returns what
/// that came to, in words.
fn limit_cpus(wanted: u64, nextest: impl Fn(u64) -> u64) -> String {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: an all-zero set is a valid, empty one, the sizes are those of
        // the sets, and the indexes come from a set of the same size.
        unsafe {
            let mut allowed: libc::cpu_set_t = std::mem::zeroed();
            let size = std::mem::size_of::<libc::cpu_set_t>();
            if libc::sched_getaffinity(0, size, &mut allowed) == 0 {
                let all = (0..libc::CPU_SETSIZE as usize)
                    .filter(|cpu| libc::CPU_ISSET(*cpu, &allowed))
                    .collect::<Vec<_>>();
                let count = (wanted as usize).clamp(1, all.len().max(1));
                // Several of these can run at the same time, and should not
                // all choose the same CPUs.
                let start = std::process::id() as usize;
                let mut chosen: libc::cpu_set_t = std::mem::zeroed();
                for index in 0..count.min(all.len()) {
                    libc::CPU_SET(all[(start + index) % all.len()], &mut chosen);
                }
                if libc::sched_setaffinity(0, size, &chosen) == 0 {
                    return format!("on {count} CPUs");
                }
            }
        }
    }
    // Where there is no such limit, tell those that ask. The caller's own
    // settings and options come first.
    let available = std::thread::available_parallelism().map_or(1, |cpus| cpus.get() as u64);
    let count = wanted.clamp(1, available);
    for (name, count) in [
        ("CARGO_BUILD_JOBS", count),
        ("RUST_TEST_THREADS", count),
        ("NEXTEST_TEST_THREADS", nextest(available).min(count)),
    ] {
        if std::env::var_os(name).is_none() {
            // SAFETY: no other thread of this process has started yet.
            unsafe { std::env::set_var(name, count.to_string()) };
        }
    }
    format!("with {count} jobs by default")
}

enum Ended {
    By(ExitStatus),
    /// It started, so it must not run here either.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unknown(std::io::Error),
    /// Somebody stopped it, so it must not run here either.
    #[cfg_attr(not(unix), allow(dead_code))]
    Interrupted(ExitCode),
}

#[cfg(not(unix))]
fn wait_for(mut command: Command, _whom: Whom) -> std::io::Result<Ended> {
    command.status().map(Ended::By)
}

/// Who gets the signals that [`wait_for`] passes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Whom {
    /// The runner, which knows what to do with them.
    Program,
    /// Everything the command started. Cargo does not stop the tests that it
    /// runs when it is stopped itself.
    Tree,
}

/// Run a command to its end, and pass on signals that only reached this
/// process. A runner needs them to stop the command on the other machine.
#[cfg(unix)]
fn wait_for(mut command: Command, whom: Whom) -> std::io::Result<Ended> {
    use std::sync::atomic::{AtomicI32, Ordering};
    static RECEIVED: AtomicI32 = AtomicI32::new(0);
    /// A process, or a group of them if negative, as `kill` takes it.
    static TARGET: AtomicI32 = AtomicI32::new(0);

    extern "C" fn pass_on(
        signal: libc::c_int,
        info: *mut libc::siginfo_t,
        _context: *mut libc::c_void,
    ) {
        RECEIVED.store(signal, Ordering::SeqCst);
        let target = TARGET.load(Ordering::SeqCst);
        // SAFETY: the kernel passes a valid `info`, and `kill` is
        // async-signal-safe.
        unsafe {
            // A terminal signals the whole group, the runner included, and Linux
            // says that the kernel is the sender then. Nothing tells whether
            // the runner got any other signal too. One that it gets twice still
            // stops the command, and one that it never gets does not.
            let from_terminal = cfg!(target_os = "linux") && (*info).si_code > 0;
            if target < 0 || (target > 0 && !from_terminal) {
                libc::kill(target, signal);
            }
        }
    }

    const SIGNALS: [libc::c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];
    let mut previous = Vec::new();
    for signal in SIGNALS {
        // SAFETY: plain calls on zeroed structs, and the handler only does what
        // a signal handler may.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            // `nohup` and background jobs ignore some, and that has to stay so.
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0
                || old.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = pass_on
                as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
                as libc::sighandler_t;
            new.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut new.sa_mask);
            if libc::sigaction(signal, &new, std::ptr::null_mut()) == 0 {
                previous.push((signal, old));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt as _;
        // Nobody can pass on a SIGKILL, so the kernel tells the runner.
        // SAFETY: `prctl` with these arguments is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
    }
    if whom == Whom::Tree {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let status = command.spawn().map(|mut child| {
        let id = child.id() as i32;
        let target = if whom == Whom::Tree { -id } else { id };
        TARGET.store(target, Ordering::SeqCst);
        let early = RECEIVED.load(Ordering::SeqCst);
        if early != 0 {
            // It came before the handler knew whom to tell.
            // SAFETY: the child has not been waited for, so the number is its.
            unsafe { libc::kill(target, early) };
        }
        let status = child.wait();
        TARGET.store(0, Ordering::SeqCst);
        status
    });
    for (signal, old) in previous {
        // SAFETY: puts back what was there.
        unsafe { libc::sigaction(signal, &old, std::ptr::null_mut()) };
    }
    let received = RECEIVED.load(Ordering::SeqCst);
    match status {
        // The command may handle the signal and end as it likes.
        Ok(Ok(status)) if received != 0 && status.code() != Some(NOT_STARTED) => {
            Ok(Ended::Interrupted(exit_code(status)))
        }
        _ if received != 0 => Ok(Ended::Interrupted(ExitCode::from(128 + received as u8))),
        Ok(Ok(status)) => Ok(Ended::By(status)),
        Ok(Err(error)) => Ok(Ended::Unknown(error)),
        Err(error) => Err(error),
    }
}

#[derive(usage_rs::Args)]
pub(super) struct ReceivedArgs {
    /// Compiler that the command needs, as the sending mbx describes it.
    #[usage(long, value_name = "VERSION")]
    rustc: String,
    /// Environment variable to run the command with.
    #[usage(long, value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// The Cargo command's arguments.
    #[usage(value_name = "ARGUMENT", required = true, double_dash = "required")]
    pub(super) arguments: Vec<String>,
}

/// Run a command that another machine handed over.
pub(super) fn receive(args: &ReceivedArgs) -> Result<ExitCode> {
    // First, because `RUSTUP_TOOLCHAIN` is among them.
    for variable in &args.env {
        let Some((name, value)) = variable.split_once('=') else {
            jdx_err::bail!("--env needs NAME=VALUE");
        };
        // SAFETY: no other thread of this process has started yet.
        unsafe { std::env::set_var(name, value) };
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // The other machine only looked at its own settings, and would not know
    // what these do to the command.
    let chosen = std::env::vars_os()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .find(|name| names_program(name))
        .or_else(|| {
            let directory = std::env::current_dir().ok()?;
            let directory = super::cargo::invocation_dir(&directory, &args.arguments);
            personal_configuration(&directory).map(|path| path.display().to_string())
        });
    if let Some(chosen) = chosen {
        say(&format!("this machine's own {chosen} may change the build"));
        return Ok(ExitCode::from(NOT_STARTED as u8));
    }
    let ours = compiler(&cargo, &args.arguments);
    if ours.as_deref() != Some(args.rustc.as_str()) {
        let ours = ours.unwrap_or_else(|| "no rustc that works".into());
        say(&format!(
            "this machine has {ours}, and the command needs {}",
            args.rustc
        ));
        return Ok(ExitCode::from(NOT_STARTED as u8));
    }
    let mbx = std::env::current_exe().wrap_err("failed to find the mbx executable")?;
    let mut command = Command::new(mbx);
    command
        .args(&args.arguments)
        // It arrived here, so it stays here.
        .env(SWITCH_ENV, "0");
    // A runner may stop only this process, and Cargo has to stop with it. With
    // a terminal, only its foreground group may read, and that group gets the
    // terminal's signals.
    let whom = if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        Whom::Program
    } else {
        Whom::Tree
    };
    let status = match wait_for(command, whom).wrap_err("failed to run mbx")? {
        Ended::By(status) => status,
        Ended::Interrupted(code) => return Ok(code),
        Ended::Unknown(error) => return Err(error).wrap_err("failed to wait for mbx"),
    };
    if let Some(code) = status.code()
        && RUNNER_CODES.contains(&code)
    {
        say(&format!(
            "the command ended with exit code {code}, reported as {FAILURE} because {code} \
             would mean that the runner failed"
        ));
        return Ok(ExitCode::from(FAILURE));
    }
    Ok(exit_code(status))
}

impl ElsewhereSettings {
    /// Whether a command may leave this machine at all, before anything is
    /// looked at.
    pub(super) fn configured(&self) -> bool {
        self.enabled && !self.command.is_empty()
    }
}

// Nothing leaves a Windows machine.
#[cfg(all(test, unix))]
#[path = "elsewhere_tests.rs"]
mod tests;
