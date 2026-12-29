//! Installation and connectivity diagnostics.

use crate::config::Config;
use jdx_err::{Context, Result};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct Check {
    severity: Severity,
    name: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<FailureReason>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureReason {
    Throttled,
}

impl Check {
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            severity: Severity::Pass,
            name,
            detail: detail.into(),
            reason: None,
        }
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warn,
            name,
            detail: detail.into(),
            reason: None,
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            severity: Severity::Fail,
            name,
            detail: detail.into(),
            reason: None,
        }
    }

    /// Answer a failed clone probe with what a restore will fall back to.
    ///
    /// A hard link works wherever the store and the target directory share a
    /// filesystem, which covers most machines that cannot clone at all --
    /// notably every ext4 one. It is a narrower arrangement than a clone, so
    /// the report says which of the two this location gets, and says plainly
    /// when it gets neither.
    fn and_then_link(self, cache_dir: &Path, target_dir: &Path, hardlink: bool) -> Self {
        self.and_then_link_on(cache_dir, target_dir, hardlink, cfg!(windows))
    }

    /// [`Self::and_then_link`] with the platform passed in, so the Windows
    /// answer can be tested anywhere.
    ///
    /// Windows never hard links a restored output, so a successful link probe
    /// there says nothing about what a restore does: it copies.
    fn and_then_link_on(
        self,
        cache_dir: &Path,
        target_dir: &Path,
        hardlink: bool,
        windows: bool,
    ) -> Self {
        if self.severity == Severity::Pass {
            return self;
        }
        let layout = format!("{} -> {}", cache_dir.display(), target_dir.display());
        if windows {
            return Check::warn(
                "restore",
                format!(
                    "{layout}: cannot clone, and Windows never hard links restores; every restored byte is copied (the clone probe said: {})",
                    self.detail
                ),
            );
        }
        if !hardlink {
            return Check::warn(
                "restore",
                format!(
                    "{layout}: cannot clone and restore_hardlink is off; every restored byte is copied"
                ),
            );
        }
        if hardlink_probe(cache_dir, target_dir).severity == Severity::Pass {
            return Check::pass(
                "restore",
                format!("{layout}: cannot clone; restores hard link the cached object instead"),
            );
        }
        Check::warn(
            "restore",
            format!("{layout}: cannot clone or link; every restored byte is copied"),
        )
    }
}

/// Run all diagnostics and fail only when mbx cannot operate as configured.
pub fn run(config: &Config) -> Result<ExitCode> {
    run_formatted(
        config,
        &crate::config::RetentionSettings::default(),
        false,
        None,
    )
}

/// Run every check, with the collection settings `retention`.
pub(crate) fn run_formatted(
    config: &Config,
    retention: &crate::config::RetentionSettings,
    json: bool,
    toolchain: Option<&str>,
) -> Result<ExitCode> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut checks = runtime.block_on(check(config, toolchain));
    checks.extend(build_server_check(
        &config.cache_dir,
        retention.build_server_max_bytes,
    ));
    checks.extend(
        crate::shared_disk::root().and_then(|root| shared_disk_check(&root, config, retention)),
    );
    render(&checks, json)
}

fn render(checks: &[Check], json: bool) -> Result<ExitCode> {
    let failures = checks
        .iter()
        .filter(|check| check.severity == Severity::Fail)
        .count();
    let warnings = checks
        .iter()
        .filter(|check| check.severity == Severity::Warn)
        .count();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&DoctorReport {
                version: 1,
                checks,
                failures,
                warnings,
            })?
        );
    } else {
        for check in checks {
            let marker = match check.severity {
                Severity::Pass => "ok",
                Severity::Warn => "warn",
                Severity::Fail => "FAIL",
            };
            println!("{marker:>4}  {:<12} {}", check.name, check.detail);
        }
        println!("\n{failures} failures, {warnings} warnings");
    }
    Ok(if failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn run_loaded(
    config: Result<(Config, crate::config::CliSettings)>,
    json: bool,
    toolchain: Option<&str>,
) -> Result<ExitCode> {
    match config {
        Ok((config, settings)) => run_formatted(&config, &settings.retention, json, toolchain),
        Err(error) => render(&[Check::fail("config", format!("{error:#}"))], json),
    }
}

#[derive(serde::Serialize)]
struct DoctorReport<'a> {
    version: u8,
    checks: &'a [Check],
    failures: usize,
    warnings: usize,
}

async fn check(config: &Config, toolchain: Option<&str>) -> Vec<Check> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let mut checks = vec![
        command_check("cargo", &cargo, toolchain),
        command_check("rustc", &rustc, toolchain),
    ];
    checks.push(cache_check(&config.cache_dir));
    checks.push(store_use_check(&config.store_dir()));
    if config.target.views {
        checks.push(atime_check(
            &crate::target::views_root(&config.target.root),
            "cleanup rules that go by when a unit was last used are skipped",
        ));
    }
    #[cfg(unix)]
    checks.push(session_check());
    checks.push(Check::pass(
        "config",
        format!(
            "{} budget, automatic gc {}, managed targets {} at {}; `mbx settings ls` shows every setting",
            bytesize::ByteSize::b(config.gc.max_bytes).display().iec(),
            enabled(config.gc.auto),
            enabled(config.target.views),
            config.target.root.display(),
        ),
    ));
    for destination in restore_destinations(config, &cargo, toolchain) {
        checks.push(restore_check(
            &config.cache_dir,
            &destination,
            config.restore_hardlink,
        ));
    }
    checks.push(archive_check(config));
    checks.push(setup_check());
    checks.extend(remote_checks(config).await);
    checks
}

/// How much this machine keeps of what other machines sent it as a build
/// server, against its budget. Nothing on a machine that has never served.
fn build_server_check(cache_dir: &Path, budget: Option<u64>) -> Option<Check> {
    let state = crate::build_server::inputs::state_dir(cache_dir);
    if !state.is_dir() {
        return None;
    }
    let size = |bytes| bytesize::ByteSize::b(bytes).display().iec().to_string();
    let Some(stats) = crate::build_server::inputs::stats(&state) else {
        return Some(Check::warn(
            "build server",
            format!(
                "received inputs under {} could not be listed",
                state.display()
            ),
        ));
    };
    let held = format!(
        "{} received inputs ({}) under {}",
        stats.remaining_inputs,
        size(stats.remaining_bytes),
        state.display()
    );
    Some(match budget {
        Some(budget) if stats.remaining_bytes > budget => Check::warn(
            "build server",
            format!(
                "{held}, past the {} `gc.build_server_max_size` budget; the next compilation served here or `mbx gc` collects them",
                size(budget)
            ),
        ),
        Some(budget) => Check::pass(
            "build server",
            format!(
                "{held}, within the {} `gc.build_server_max_size` budget",
                size(budget)
            ),
        ),
        None => Check::pass(
            "build server",
            format!("{held}, with no size budget (`gc.build_server_max_size`)"),
        ),
    })
}

/// Other accounts' mbx caches on the disks this one uses, which only those
/// accounts can collect. Nothing when there are none.
fn shared_disk_check(
    root: &Path,
    config: &Config,
    retention: &crate::config::RetentionSettings,
) -> Option<Check> {
    let mut disks = vec![config.cache_dir.as_path()];
    if !crate::util::same_disk(&config.cache_dir, &config.target.root) {
        disks.push(&config.target.root);
    }
    let mut neighbors = Vec::new();
    for disk in &disks {
        for neighbor in crate::shared_disk::neighbors(root, disk) {
            if !neighbors.contains(&neighbor) {
                neighbors.push(neighbor);
            }
        }
    }
    let named = crate::shared_disk::describe(&neighbors, std::time::SystemTime::now())?;
    let short = disks.iter().any(|disk| {
        retention
            .min_free
            .zip(crate::util::disk_space(disk))
            .is_some_and(|(min_free, space)| space.available < min_free.bytes(space.total))
    });
    Some(if short {
        Check::warn(
            "shared disk",
            format!(
                "the disk is under `gc.min_free_size`, and this account's collections cannot free {named}"
            ),
        )
    } else {
        Check::pass("shared disk", named)
    })
}

/// Probe the transport every orchestrated build needs in this environment.
///
/// This creates its directory exactly as a real session does, so the socket
/// path it binds has the same length. Sandboxes can permit both creating the
/// directory and opening an AF_UNIX socket while still rejecting `bind`, so no
/// filesystem-only check can answer this.
#[cfg(unix)]
fn session_check() -> Check {
    let directory = match crate::session::create_session_dir() {
        Ok(directory) => directory,
        Err(error) => {
            return Check::warn(
                "session",
                format!(
                    "listener was not tested because a temporary directory could not be created: {error}"
                ),
            );
        }
    };
    let socket = directory.path().join(crate::session::SOCKET_FILE);
    let socket_probe = std::os::unix::net::UnixListener::bind(&socket).map(drop);
    session_check_from(socket_probe, || {
        crate::session::create_fifo(&directory.path().join("cache-agent.fifo"))
    })
}

/// Turn transport probe results into the diagnostic shown by `mbx doctor`.
#[cfg(unix)]
fn session_check_from(
    socket_probe: std::io::Result<()>,
    fifo_probe: impl FnOnce() -> std::io::Result<()>,
) -> Check {
    match socket_probe {
        Ok(()) => Check::pass("session", "Unix-domain listeners are available"),
        // Builds fall back to FIFOs only for these errors; any other bind
        // failure stops the session from starting.
        Err(socket_error) if !crate::session::socket_bind_unavailable(&socket_error) => {
            Check::warn(
                "session",
                format!(
                    "Unix-domain listener failed ({socket_error}); builds will fail to start a cache session"
                ),
            )
        }
        Err(socket_error) => match fifo_probe() {
            Ok(()) => Check::warn(
                "session",
                format!(
                    "Unix-domain listener unavailable ({socket_error}); builds will use FIFO transport"
                ),
            ),
            Err(fifo_error) => Check::warn(
                "session",
                format!(
                    "Unix-domain listener unavailable ({socket_error}) and FIFO unavailable ({fifo_error}); builds will run without mbx caching"
                ),
            ),
        },
    }
}

fn enabled(value: bool) -> &'static str {
    if value { "enabled" } else { "disabled" }
}

/// The arguments that ask a command for its version, under a toolchain when one
/// was named.
///
/// `mbx +1.91 doctor` is a question about 1.91, so the answer has to come from
/// 1.91's compiler rather than from whichever one the shim resolves by default.
/// A `CARGO` or `RUSTC` that is not a rustup shim rejects the `+`, and the
/// check reports that failure rather than quietly describing another toolchain.
fn version_arguments(toolchain: Option<&str>) -> Vec<String> {
    match toolchain {
        Some(toolchain) => vec![format!("+{toolchain}"), "--version".into()],
        None => vec!["--version".into()],
    }
}

fn command_check(name: &'static str, command: &OsStr, toolchain: Option<&str>) -> Check {
    let arguments = version_arguments(toolchain);
    match Command::new(command).args(&arguments).output() {
        Ok(output) if output.status.success() => Check::pass(
            name,
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ),
        Ok(output) => Check::fail(
            name,
            failure_detail(&arguments, output.status, &output.stderr),
        ),
        Err(error) => Check::fail(
            name,
            format!("could not execute {}: {error}", command.to_string_lossy()),
        ),
    }
}

/// Why a version query failed, in one line.
///
/// The arguments are named because a named toolchain is among them, and the
/// reason a toolchain query fails — most often that the toolchain is not
/// installed — is on stderr. Reporting the exit status alone leaves the reader
/// with a diagnostic that diagnoses nothing.
///
/// The status is taken as anything printable rather than as an `ExitStatus`,
/// which has no portable constructor: a test would otherwise have to spawn a
/// process that fails on every platform this runs on to reach one line of
/// formatting.
fn failure_detail(arguments: &[String], status: impl std::fmt::Display, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let reason = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let arguments = arguments.join(" ");
    if reason.is_empty() {
        format!("{arguments} exited with {status}")
    } else {
        format!("{arguments} exited with {status}: {reason}")
    }
}

fn cache_check(cache_dir: &Path) -> Check {
    if let Err(error) = std::fs::create_dir_all(cache_dir) {
        return Check::fail("cache", format!("{}: {error}", cache_dir.display()));
    }
    match tempfile::NamedTempFile::new_in(cache_dir) {
        Ok(_) => Check::pass("cache", format!("{} is writable", cache_dir.display())),
        Err(error) => Check::fail(
            "cache",
            format!("{} is not writable: {error}", cache_dir.display()),
        ),
    }
}

/// Whether mbx can record a use in the action store.
///
/// Builds write the store's access times themselves, so whether reads refresh
/// them does not matter there; whether the explicit write works does.
fn store_use_check(store: &Path) -> Check {
    store_use_check_with(store, probe_use_records)
}

fn store_use_check_with(store: &Path, probe: impl FnOnce(&Path) -> std::io::Result<()>) -> Check {
    let location = store.display();
    match existing_ancestor(store).and_then(|parent| probe(&parent)) {
        Ok(()) => Check::pass("atime", format!("{location}: mbx records use times itself")),
        Err(error) => Check::warn(
            "atime",
            format!(
                "{location}: mbx could not record a use time ({error}); cache eviction cannot tell recently used objects from unused ones"
            ),
        ),
    }
}

/// Record a use of a temporary file last used long ago, as a hit does for the
/// objects it restores, and confirm the access time moved and nothing else.
fn probe_use_records(directory: &Path) -> std::io::Result<()> {
    let file = tempfile::NamedTempFile::new_in(directory)?;
    let past = std::time::SystemTime::now() - 2 * mbx_cache_core::USE_REFRESH;
    file.as_file().set_times(
        std::fs::FileTimes::new()
            .set_accessed(past)
            .set_modified(past),
    )?;
    mbx_cache_core::record_file_use(file.path(), std::time::SystemTime::now())?;
    let metadata = std::fs::metadata(file.path())?;
    if metadata.accessed()? <= past + mbx_cache_core::USE_REFRESH {
        return Err(std::io::Error::other("the access time did not change"));
    }
    if metadata.modified()? > past + mbx_cache_core::USE_REFRESH {
        return Err(std::io::Error::other("the modification time changed too"));
    }
    Ok(())
}

fn atime_check(directory: &Path, impact: &str) -> Check {
    atime_check_with(directory, impact, crate::target_units::probe_access_times)
}

fn atime_check_with(
    directory: &Path,
    impact: &str,
    probe: impl FnOnce(&Path) -> std::io::Result<bool>,
) -> Check {
    let location = directory.display();
    match existing_ancestor(directory).and_then(|parent| probe(&parent)) {
        Ok(true) => Check::pass("atime", format!("{location}: reads refresh access times")),
        Ok(false) => Check::warn(
            "atime",
            format!(
                "{location}: reads do not refresh access times; {impact}; {}",
                if cfg!(target_os = "linux") {
                    "enable atime with relatime or strictatime instead of noatime; on ZFS set atime=on and relatime=on"
                } else {
                    "enable access-time updates in the filesystem settings"
                }
            ),
        ),
        Err(error) => Check::warn(
            "atime",
            format!(
                "{location}: could not probe access times ({error}); {impact} if reads do not refresh them"
            ),
        ),
    }
}

/// Inspect the destination filesystem without creating missing directories.
fn existing_ancestor(directory: &Path) -> std::io::Result<PathBuf> {
    std::path::absolute(directory)?
        .ancestors()
        .find(|path| path.exists())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no directory ancestor exists")
        })
}

/// Probe both the managed root and Cargo's resolved output location. An existing
/// target or an explicit Cargo target setting can keep a build outside the
/// managed root, even when managed views are enabled.
fn restore_destinations(config: &Config, cargo: &OsStr, toolchain: Option<&str>) -> Vec<PathBuf> {
    let mut destinations = Vec::new();
    if config.target.views {
        destinations.push(config.target.root.clone());
    }
    let mut command = Command::new(cargo);
    if let Some(toolchain) = toolchain {
        command.arg(format!("+{toolchain}"));
    }
    let target = command
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
            "--locked",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
        .and_then(|value| value.get("target_directory")?.as_str().map(PathBuf::from))
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from));
    if let Some(target) = target {
        destinations.push(target);
    } else if !config.target.views
        && let Ok(cwd) = std::env::current_dir()
    {
        destinations.push(cwd.join("target"));
    }
    destinations.sort();
    destinations.dedup();
    destinations
}

/// Say how a restore to this location will actually put bytes there.
///
/// The mechanism decides what a cache hit costs. A clone or a link writes
/// nothing; a copy writes every restored byte, which on a warm build of a
/// mid-size workspace is gigabytes. Which one applies is a property of the
/// filesystem under the target directory and of whether it is the same
/// filesystem the store is on, so it is worth probing rather than assuming --
/// and worth reporting, because a run that quietly copies looks exactly like
/// one that does not.
fn restore_check(cache_dir: &Path, target_dir: &Path, hardlink: bool) -> Check {
    reflink_check_with(cache_dir, target_dir, |source, destination| {
        reflink_copy::reflink(source, destination)
    })
    .and_then_link(cache_dir, target_dir, hardlink)
}

fn hardlink_probe(cache_dir: &Path, target_dir: &Path) -> Check {
    reflink_check_with(cache_dir, target_dir, |source, destination| {
        std::fs::hard_link(source, destination)
    })
}

fn reflink_check_with(
    cache_dir: &Path,
    target_dir: &Path,
    clone: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Check {
    let layout = format!("{} -> {}", cache_dir.display(), target_dir.display());
    let probe = || -> std::io::Result<()> {
        let source_dir = tempfile::Builder::new()
            .prefix("mbx-reflink-")
            .tempdir_in(cache_dir)?;
        // Avoid creating target directories just to inspect them. The closest
        // existing ancestor uses the destination filesystem; an existing target
        // symlink is followed by tempdir_in, just as a real restore follows it.
        let parent = existing_ancestor(target_dir)?;
        let destination_dir = tempfile::Builder::new()
            .prefix("mbx-reflink-")
            .tempdir_in(parent)?;
        let source = source_dir.path().join("source");
        let destination = destination_dir.path().join("destination");
        std::fs::write(&source, b"mbx reflink probe")?;
        clone(&source, &destination)
    };
    match probe() {
        Ok(()) => Check::pass("restore", format!("{layout}: cloning is supported")),
        Err(error) => {
            let reason = match error.kind() {
                std::io::ErrorKind::CrossesDevices => "different filesystems",
                std::io::ErrorKind::PermissionDenied => "permission denied",
                std::io::ErrorKind::Unsupported => "cloning unsupported",
                _ => "clone probe failed",
            };
            Check::warn(
                "restore",
                format!(
                    "{layout}: {reason} ({error}); restores to this location may require copying"
                ),
            )
        }
    }
}

/// Report whether native archives will carry a timestamp that moves their
/// digest between otherwise identical builds.
///
/// A stamping toolchain is not itself a problem; it becomes one when mbx is not
/// normalizing it, because then every rebuild of a CMake-style native
/// dependency republishes the same archive under a new digest and misses every
/// cached action downstream of it. So the probe's answer is only worth a
/// warning when the configured policy leaves this build unnormalized.
///
/// MSVC hosts are not probed: they archive with `lib.exe`, which the Unix tools
/// the probe runs say nothing about and `ZERO_AR_DATE` does not reach.
fn archive_check(config: &Config) -> Check {
    archive_check_with(config, cfg!(target_env = "msvc"), crate::ar::probe)
}

fn archive_check_with(
    config: &Config,
    msvc: bool,
    probe: impl FnOnce() -> crate::ar::Probe,
) -> Check {
    if msvc {
        return Check::pass(
            "archives",
            "not applicable: MSVC builds archive with lib.exe, which ZERO_AR_DATE does not affect",
        );
    }
    let mode = crate::ar::ArDeterminism::parse(&config.ar_determinism);
    match probe() {
        crate::ar::Probe::Deterministic => Check::pass(
            "archives",
            "the archive tools already produce identical bytes for identical input",
        ),
        // Warned rather than passed: the probe did not assess anything, and a
        // green line would read as "archives are fine" when what happened is
        // that nobody looked. The other probes here report the same way.
        crate::ar::Probe::Unavailable(reason) => Check::warn(
            "archives",
            format!("archive determinism could not be probed ({reason})"),
        ),
        crate::ar::Probe::Stamps => {
            // The probe says what the tools do; the policy says what mbx will
            // do about it. `release` under `auto` is a deliberate choice rather
            // than an oversight, so it is reported without alarm.
            let normalized_here = crate::ar::normalizes(mode, Some("debug"), false);
            let normalized_release = crate::ar::normalizes(mode, Some("release"), false);
            if normalized_here {
                let release = if normalized_release {
                    "release included"
                } else {
                    "release left as the toolchain makes it"
                };
                Check::pass(
                    "archives",
                    format!(
                        "the archive tools stamp a timestamp; mbx sets ZERO_AR_DATE for build \
                         scripts ({release})"
                    ),
                )
            } else {
                Check::warn(
                    "archives",
                    format!(
                        "the archive tools stamp a timestamp and ar_determinism is \"{}\"; \
                         native archives may change digest between identical builds and miss \
                         cached actions downstream",
                        mode.as_str()
                    ),
                )
            }
        }
    }
}

/// Report the persistent Cargo shim installed by `mbx setup`.
fn setup_check() -> Check {
    let Some(expected_shim) = setup_path() else {
        return Check::warn(
            "setup",
            "the platform data directory could not be determined",
        );
    };
    let Ok(executable) = std::env::current_exe() else {
        return Check::warn("setup", "could not locate the running mbx executable");
    };
    setup_check_at(
        &executable,
        &expected_shim,
        crate::cli::cargo_activation_path().as_deref(),
        mise_cargo_wrapper_is_configured(),
    )
}

fn setup_check_at(
    executable: &Path,
    expected_shim: &Path,
    path: Option<&OsStr>,
    mise_wrapper_configured: bool,
) -> Check {
    if !expected_shim.is_file() {
        return Check::warn(
            "setup",
            "Cargo shim is not installed; plain Cargo bypasses mbx, while explicit `mbx <cargo-command>` still works",
        );
    }
    match crate::cli::cargo_shim_is_current(executable, expected_shim) {
        Ok(false) => {
            return Check::warn("setup", "Cargo shim is outdated; run `mbx setup`");
        }
        Err(error) => {
            return Check::warn("setup", format!("Cargo shim could not be checked: {error}"));
        }
        Ok(true) => {}
    }

    let active_cargo = path.and_then(cargo_on_path);
    if mise_wrapper_configured
        && active_cargo
            .as_deref()
            .is_some_and(crate::cli::is_mise_command_wrapper_path)
    {
        return Check::pass(
            "setup",
            format!(
                "mise Cargo wrapper is active and the fallback shim is current at {}",
                expected_shim.display()
            ),
        );
    }
    if active_cargo
        .as_deref()
        .is_none_or(|cargo| !same_path(cargo, expected_shim))
    {
        let resolved = active_cargo
            .as_deref()
            .map(|cargo| cargo.display().to_string())
            .unwrap_or_else(|| "nothing".into());
        return Check::warn(
            "setup",
            format!(
                "Cargo shim is current but not active; PATH resolves cargo to {resolved}; prepend {} to PATH",
                expected_shim.parent().unwrap_or(expected_shim).display()
            ),
        );
    }

    Check::pass(
        "setup",
        format!(
            "Cargo shim is active and current at {}",
            expected_shim.display()
        ),
    )
}

/// Whether any config file mise loads from the current directory configures
/// the mbx wrapper. `mise config get` reads only the nearest file, so it misses
/// a global wrapper whenever the project has its own `mise.toml`.
fn mise_cargo_wrapper_is_configured() -> bool {
    let Some(output) = Command::new("mise")
        .args(["config", "ls", "--json"])
        .output()
        .ok()
        .filter(|output| output.status.success())
    else {
        return false;
    };
    let files = mise_config_paths(&output.stdout);
    crate::cli::mise_wrapper_is_configured_in_files(files.iter().map(PathBuf::as_path))
}

/// Config file paths from `mise config ls --json`, reordered from lowest to
/// highest precedence. The JSON lists the highest-precedence file first, unlike
/// the table output.
fn mise_config_paths(listing: &[u8]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = serde_json::from_slice::<serde_json::Value>(listing)
        .ok()
        .and_then(|value| {
            value.as_array().map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.get("path")?.as_str().map(PathBuf::from))
                    .collect()
            })
        })
        .unwrap_or_default();
    paths.reverse();
    paths
}

fn cargo_on_path(path: &OsStr) -> Option<PathBuf> {
    let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    std::env::split_paths(path)
        .map(|directory| directory.join(name))
        .find(|candidate| is_executable_file(candidate))
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && has_execute_bit(&metadata))
}

#[cfg(unix)]
fn has_execute_bit(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_bit(_metadata: &std::fs::Metadata) -> bool {
    true
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => {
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
        _ => false,
    }
}

fn setup_path() -> Option<PathBuf> {
    Some(crate::cli::setup_install_dir()?.join(if cfg!(windows) { "cargo.exe" } else { "cargo" }))
}

async fn remote_checks(config: &Config) -> Vec<Check> {
    remote_checks_with_policy(config, config.remote.effective_mode()).await
}

async fn remote_checks_with_policy(
    config: &Config,
    effective_mode: Option<mbx_cache_core::RemoteCacheMode>,
) -> Vec<Check> {
    let Some(base_url) = config
        .remote
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return vec![Check::pass(
            "remote",
            "not configured; using the local cache",
        )];
    };
    let effective = effective_mode.map_or_else(
        || "disabled by cache write policy".to_string(),
        |mode| mode.to_string(),
    );
    let policy = Check::pass(
        "policy",
        format!("configured {}, effective {effective}", config.remote.mode),
    );
    if effective_mode.is_none() {
        return vec![
            policy,
            Check::pass("remote", "probe skipped because remote caching is disabled"),
        ];
    }
    let namespace = config
        .remote
        .namespace
        .as_deref()
        .unwrap_or_default()
        .trim();
    // The build builds its client the same way, so a configuration it would
    // refuse is reported here rather than discovered mid-compilation.
    let (client, credentials) = match crate::remote::connect(config).await {
        Ok(Some(remote)) => (remote.client, remote.credentials),
        Ok(None) => {
            return vec![
                policy,
                Check::pass("remote", "not configured; using the local cache"),
            ];
        }
        Err(error) => return vec![policy, Check::fail("remote", format!("{error:#}"))],
    };
    let remote = match client
        .check_connection()
        .await
        .wrap_err("connection check failed")
    {
        Ok(()) => Check::pass(
            "remote",
            format!(
                "{} ({namespace}) is compatible",
                crate::remote::printable_url_text(base_url)
            ),
        ),
        Err(error) => {
            let mut check = Check::fail("remote", format!("{error:#}"));
            if mbx_cache_core::is_remote_throttled(&error) {
                check.reason = Some(FailureReason::Throttled);
            }
            check
        }
    };
    let compatible = remote.severity == Severity::Pass;
    let mut checks = vec![policy];
    checks.extend(credentials.map(|origin| Check::pass("credentials", origin.describe())));
    checks.push(remote);
    // Only an upload can be refused for its schema; a read of an older
    // schema is simply a miss.
    if compatible && effective_mode.is_some_and(|mode| mode.writes()) {
        match client.action_schemas().await {
            Ok(advertised) => checks.extend(action_schema_check(&advertised)),
            Err(error) => checks.push(Check::warn(
                "action schemas",
                format!("could not read the server's action schemas: {error:#}"),
            )),
        }
    }
    checks
}

/// The action descriptor schema this client writes for each kind it publishes.
fn client_action_schemas() -> [(&'static str, u8); 3] {
    [
        (
            crate::build_script::ADAPTER,
            crate::build_script::ACTION_SCHEMA_VERSION,
        ),
        ("cc", mbx_cache_cc::ACTION_SCHEMA_VERSION),
        ("rustc", mbx_cache_rustc::ACTION_SCHEMA_VERSION),
    ]
}

/// A warning naming each action kind whose schema the server predates.
///
/// Builds skip uploads of those kinds, so their results are never shared until
/// the server is upgraded. A kind the server does not advertise is not judged.
fn action_schema_check(advertised: &BTreeMap<String, u8>) -> Option<Check> {
    let outdated: Vec<String> = client_action_schemas()
        .into_iter()
        .filter_map(|(kind, schema)| {
            let accepted = *advertised.get(kind)?;
            (schema > accepted).then(|| {
                format!(
                    "{kind} (mbx writes schema {schema}, the server accepts at most {accepted})"
                )
            })
        })
        .collect();
    (!outdated.is_empty()).then(|| {
        Check::warn(
            "action schemas",
            format!(
                "uploads skipped for {}; upgrade the cache server to share these results",
                outdated.join(", ")
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_cache_passes_and_leaves_no_probe() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(cache_check(directory.path()).severity, Severity::Pass);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn access_times_are_advisory_and_disabled_reads_explain_the_remedy() {
        let directory = tempfile::tempdir().unwrap();
        for tracked in [true, false] {
            let check = atime_check_with(directory.path(), "eviction loses recent use", |_| {
                Ok(tracked)
            });
            assert_eq!(check.name, "atime");
            assert!(
                check
                    .detail
                    .contains(&directory.path().display().to_string())
            );
            if tracked {
                assert_eq!(check.severity, Severity::Pass);
                assert!(check.detail.contains("reads refresh access times"));
            } else {
                assert_eq!(check.severity, Severity::Warn);
                assert!(check.detail.contains("eviction loses recent use"));
                if cfg!(target_os = "linux") {
                    assert!(check.detail.contains("relatime or strictatime"));
                    assert!(check.detail.contains("atime=on and relatime=on"));
                } else {
                    assert!(check.detail.contains("filesystem settings"));
                }
                let json = serde_json::to_value(&check).unwrap();
                assert_eq!(json["severity"], "warn");
            }
        }
    }

    #[test]
    fn the_store_passes_where_mbx_can_record_a_use_and_leaves_no_probe() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("not-created/actions");

        let check = store_use_check(&store);

        assert_eq!(check.name, "atime");
        assert_eq!(check.severity, Severity::Pass, "{}", check.detail);
        assert!(check.detail.contains("mbx records use times itself"));
        assert!(check.detail.contains(&store.display().to_string()));
        assert!(!check.detail.contains("reads"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_store_where_mbx_cannot_record_a_use_warns_about_eviction() {
        let directory = tempfile::tempdir().unwrap();
        let check = store_use_check_with(directory.path(), |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });

        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("could not record a use time"));
        assert!(check.detail.contains("cache eviction cannot tell"));
    }

    #[test]
    fn an_access_time_probe_error_is_not_reported_as_disabled_atime() {
        let directory = tempfile::tempdir().unwrap();
        let check = atime_check_with(directory.path(), "collection is skipped", |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("could not probe access times"));
        assert!(!check.detail.contains("reads do not refresh access times"));
    }

    #[test]
    fn missing_atime_destinations_use_the_existing_ancestor_without_creating_them() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("not-created/targets");
        let check = atime_check_with(&missing, "collection is skipped", |parent| {
            assert_eq!(parent, directory.path());
            crate::target_units::probe_access_times(parent)
        });
        assert!(check.detail.contains(&missing.display().to_string()));
        assert!(
            !check.detail.contains("could not probe"),
            "{}",
            check.detail
        );
        assert!(!missing.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn atime_probes_follow_existing_directory_symlinks() {
        let workspace = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let link = workspace.path().join("targets");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let check = atime_check_with(&link, "collection is skipped", |parent| {
            assert_eq!(parent.canonicalize()?, target.path().canonicalize()?);
            crate::target_units::probe_access_times(parent)
        });
        assert!(
            !check.detail.contains("could not probe"),
            "{}",
            check.detail
        );
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_build_session_transport_is_probed() {
        let check = session_check();
        assert_eq!(check.name, "session");
        match check.severity {
            Severity::Pass => assert!(check.detail.contains("Unix-domain")),
            Severity::Warn => assert!(
                check.detail.contains("FIFO transport")
                    || check.detail.contains("without mbx caching")
                    || check.detail.contains("fail to start")
            ),
            Severity::Fail => panic!("session transport probes are advisory"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_blocked_listener_reports_the_fifo_fallback() {
        let check = session_check_from(
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            || Ok(()),
        );
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("builds will use FIFO transport"));
    }

    #[cfg(unix)]
    #[test]
    fn an_overlong_socket_path_reports_the_fifo_fallback() {
        let socket_error = std::os::unix::net::UnixListener::bind(
            std::path::Path::new("/tmp").join("x".repeat(200)),
        )
        .map(drop);
        let check = session_check_from(socket_error, || Ok(()));
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("builds will use FIFO transport"));
    }

    #[cfg(unix)]
    #[test]
    fn a_bind_error_without_a_fallback_reports_that_builds_fail() {
        let check = session_check_from(
            Err(std::io::Error::from(std::io::ErrorKind::AddrInUse)),
            || panic!("builds do not try FIFOs after this error"),
        );
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("builds will fail to start"));
    }

    #[cfg(unix)]
    #[test]
    fn blocked_socket_and_fifo_report_the_uncached_fallback() {
        let check = session_check_from(
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            || Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        );
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("builds will run without mbx caching"));
    }

    #[test]
    fn a_named_toolchain_is_the_one_the_version_checks_ask() {
        assert_eq!(version_arguments(None), ["--version"]);
        assert_eq!(version_arguments(Some("1.91")), ["+1.91", "--version"]);
    }

    #[test]
    fn a_failed_version_query_reports_what_it_asked_and_why_it_failed() {
        let arguments = version_arguments(Some("1.91"));
        let status = "exit status: 1";

        let detail = failure_detail(
            &arguments,
            status,
            b"error: toolchain '1.91' is not installed\nnote: run rustup\n",
        );

        assert_eq!(
            detail,
            "+1.91 --version exited with exit status: 1: error: toolchain '1.91' is not installed"
        );
        // Nothing on stderr leaves the status to end the line, rather than a
        // dangling separator.
        assert_eq!(
            failure_detail(&arguments, status, b"  \n"),
            "+1.91 --version exited with exit status: 1"
        );
    }

    #[test]
    fn setup_requires_a_current_shim_that_wins_path_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("mbx");
        let shim_dir = directory.path().join("shim");
        let shim = shim_dir.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        let real_dir = directory.path().join("real");
        let real_cargo = real_dir.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(&executable, b"current mbx").unwrap();
        make_executable(&executable);
        std::fs::write(&real_cargo, b"real cargo").unwrap();
        make_executable(&real_cargo);

        let real_first = std::env::join_paths([&real_dir, &shim_dir]).unwrap();
        assert_eq!(
            setup_check_at(&executable, &shim, Some(&real_first), false).detail,
            "Cargo shim is not installed; plain Cargo bypasses mbx, while explicit `mbx <cargo-command>` still works"
        );

        std::fs::write(&shim, b"old mbx").unwrap();
        assert_eq!(
            setup_check_at(&executable, &shim, Some(&real_first), false).detail,
            "Cargo shim is outdated; run `mbx setup`"
        );

        assert_eq!(
            crate::cli::doctor_setup_at_action(
                &executable,
                &shim_dir,
                &crate::cli::DoctorMiseScope::None,
                crate::cli::DoctorSetupAction::Install,
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        let inactive = setup_check_at(&executable, &shim, Some(&real_first), false);
        assert_eq!(inactive.severity, Severity::Warn);
        assert!(inactive.detail.contains("current but not active"));
        assert!(inactive.detail.contains(&real_cargo.display().to_string()));

        let shim_first = std::env::join_paths([&shim_dir, &real_dir]).unwrap();
        let active = setup_check_at(&executable, &shim, Some(&shim_first), false);
        assert_eq!(active.severity, Severity::Pass);
        assert!(active.detail.contains("active and current"));

        let wrapper_dir = directory.path().join("command-wrappers/bin");
        let wrapper = wrapper_dir.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        std::fs::write(&wrapper, b"mise wrapper").unwrap();
        make_executable(&wrapper);
        let wrapper_first = std::env::join_paths([&wrapper_dir, &real_dir]).unwrap();
        let active = setup_check_at(&executable, &shim, Some(&wrapper_first), true);
        assert_eq!(active.severity, Severity::Pass);
        assert!(active.detail.contains("mise Cargo wrapper is active"));
    }

    #[test]
    fn mise_wrapper_is_found_in_any_loaded_config_file() {
        let directory = tempfile::tempdir().unwrap();
        let global = directory.path().join("config.toml");
        let project = directory.path().join("mise.toml");
        std::fs::write(
            &global,
            "[wrappers]\ncargo = { command = \"mbx\", env = { MBX_CARGO_SHIM_MODE = \"1\" } }\n",
        )
        .unwrap();
        std::fs::write(&project, "[tools]\nnode = \"22\"\n").unwrap();
        let listing = serde_json::json!([{ "path": &project }, { "path": &global }]).to_string();
        let files = mise_config_paths(listing.as_bytes());
        assert_eq!(files, vec![global.clone(), project.clone()]);
        assert!(crate::cli::mise_wrapper_is_configured_in_files(
            files.iter().map(PathBuf::as_path)
        ));
        assert!(!crate::cli::mise_wrapper_is_configured_in_files([
            project.as_path()
        ]));
        assert!(mise_config_paths(b"not json").is_empty());

        let other = directory.path().join("other.toml");
        std::fs::write(&other, "[wrappers]\ncargo = \"something-else\"\n").unwrap();
        assert!(!crate::cli::mise_wrapper_is_configured_in_files([
            global.as_path(),
            other.as_path()
        ]));
        assert!(crate::cli::mise_wrapper_is_configured_in_files([
            other.as_path(),
            global.as_path()
        ]));
    }

    #[cfg(unix)]
    #[test]
    fn setup_warns_when_the_shim_target_was_removed() {
        let directory = tempfile::tempdir().unwrap();
        let removed = directory.path().join("removed/mbx");
        let executable = directory.path().join("mbx");
        let shim_dir = directory.path().join("shim");
        let shim = shim_dir.join("cargo");
        std::fs::create_dir_all(removed.parent().unwrap()).unwrap();
        std::fs::write(&removed, b"old mbx").unwrap();
        make_executable(&removed);
        std::fs::write(&executable, b"current mbx").unwrap();
        make_executable(&executable);
        assert_eq!(
            crate::cli::doctor_setup_at_action(
                &removed,
                &shim_dir,
                &crate::cli::DoctorMiseScope::None,
                crate::cli::DoctorSetupAction::Install,
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        std::fs::remove_dir_all(removed.parent().unwrap()).unwrap();

        let check = setup_check_at(&executable, &shim, Some(shim_dir.as_os_str()), false);
        assert_eq!(check.severity, Severity::Warn);
        assert_eq!(check.detail, "Cargo shim is outdated; run `mbx setup`");
    }

    #[cfg(unix)]
    #[test]
    fn setup_warns_when_the_shim_is_not_executable() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("mbx");
        let shim_dir = directory.path().join("shim");
        let shim = shim_dir.join("cargo");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::write(&executable, b"current mbx").unwrap();
        make_executable(&executable);
        std::fs::write(&shim, crate::cli::DOCTOR_CARGO_SHIM_LAUNCHER).unwrap();
        std::fs::write(
            shim_dir.join("mbx-target"),
            format!("{}\n", executable.display()),
        )
        .unwrap();

        let check = setup_check_at(&executable, &shim, Some(shim_dir.as_os_str()), false);
        assert_eq!(check.severity, Severity::Warn);
        assert!(check.detail.contains("current but not active"));
        assert!(check.detail.contains("PATH resolves cargo to nothing"));
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = path.metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &Path) {}

    #[test]
    fn an_older_server_action_schema_warns_for_that_kind_only() {
        let current = BTreeMap::from(
            client_action_schemas().map(|(kind, schema)| (kind.to_string(), schema)),
        );
        assert!(action_schema_check(&current).is_none());
        assert!(action_schema_check(&BTreeMap::new()).is_none());

        let mut older = current;
        older.insert(
            crate::build_script::ADAPTER.into(),
            crate::build_script::ACTION_SCHEMA_VERSION - 1,
        );
        let check = action_schema_check(&older).expect("an older schema should warn");
        assert_eq!(check.severity, Severity::Warn);
        assert_eq!(check.name, "action schemas");
        let expected = format!(
            "build-script (mbx writes schema {}, the server accepts at most {})",
            crate::build_script::ACTION_SCHEMA_VERSION,
            crate::build_script::ACTION_SCHEMA_VERSION - 1,
        );
        assert!(check.detail.contains(&expected), "{}", check.detail);
        assert!(check.detail.contains("upgrade the cache server"));
        assert!(!check.detail.contains("rustc"));
    }

    #[test]
    fn msvc_hosts_are_not_probed_for_unix_archive_tools() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::for_test(directory.path());

        let check = archive_check_with(&config, true, || panic!("MSVC must not probe"));
        assert_eq!(check.severity, Severity::Pass);
        assert!(check.detail.starts_with("not applicable"));

        let check = archive_check_with(&config, false, || {
            crate::ar::Probe::Unavailable("neither ar nor llvm-ar was found".into())
        });
        assert_eq!(check.severity, Severity::Warn);
    }

    #[test]
    fn missing_remote_namespace_fails() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config {
            cache_dir: directory.path().to_path_buf(),
            shims_dir: directory.path().join("shims"),
            stats_report: None,
            ar_determinism: "auto".into(),
            verify: false,
            verify_sample_rate: 0,
            incremental: false,
            eager_incremental: false,
            shared_incremental: None,
            shared_incremental_any_path: false,
            compiler_warm: None,
            share_out_dir: false,
            restore_hardlink: true,
            build_servers: Vec::new(),
            elsewhere: Default::default(),
            store_hardlink: None,
            share_workspace_root: false,
            build_script_execution: false,
            events: false,
            cc: false,
            cc_store_path_specific: true,
            forward_compiler_notifications: true,
            wrap_existing_wrapper: false,
            remote: Default::default(),
            http: Default::default(),
            gc: Default::default(),
            scheduler: Default::default(),
            linker: Default::default(),
            target: crate::config::TargetSettings {
                views: true,
                lanes: true,
                seed: false,
                root: directory.path().join("targets"),
            },
        };
        config.remote.url = Some("https://cache.example".into());
        config.remote.mode = mbx_cache_core::RemoteCacheMode::ReadWrite;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let checks = runtime.block_on(remote_checks_with_policy(
            &config,
            Some(mbx_cache_core::RemoteCacheMode::ReadOnly),
        ));
        let failure = checks
            .iter()
            .find(|check| check.severity == Severity::Fail)
            .expect("the missing namespace should fail");
        assert!(failure.detail.contains("namespace"));
    }

    #[test]
    fn disabled_remote_does_not_require_a_namespace_or_client() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config {
            cache_dir: directory.path().to_path_buf(),
            shims_dir: directory.path().join("shims"),
            stats_report: None,
            ar_determinism: "auto".into(),
            verify: false,
            verify_sample_rate: 0,
            incremental: false,
            eager_incremental: false,
            shared_incremental: None,
            shared_incremental_any_path: false,
            compiler_warm: None,
            share_out_dir: false,
            restore_hardlink: true,
            build_servers: Vec::new(),
            elsewhere: Default::default(),
            store_hardlink: None,
            share_workspace_root: false,
            build_script_execution: false,
            events: false,
            cc: false,
            cc_store_path_specific: true,
            forward_compiler_notifications: true,
            wrap_existing_wrapper: false,
            remote: Default::default(),
            http: Default::default(),
            gc: Default::default(),
            scheduler: Default::default(),
            linker: Default::default(),
            target: crate::config::TargetSettings {
                views: true,
                lanes: true,
                seed: false,
                root: directory.path().join("targets"),
            },
        };
        config.remote.url = Some("not a URL".into());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let checks = runtime.block_on(remote_checks_with_policy(&config, None));

        assert!(checks.iter().all(|check| check.severity == Severity::Pass));
        assert!(checks.iter().any(|check| {
            check.name == "policy" && check.detail.contains("disabled by cache write policy")
        }));
        assert!(
            checks
                .iter()
                .any(|check| { check.name == "remote" && check.detail.contains("probe skipped") })
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn windows_warns_that_restores_copy_when_cloning_fails() {
        let cache = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        for hardlink in [true, false] {
            let failed = reflink_check_with(cache.path(), target.path(), |_, _| {
                Err(std::io::ErrorKind::PermissionDenied.into())
            });
            let result = failed.and_then_link_on(cache.path(), target.path(), hardlink, true);
            assert_eq!(result.severity, Severity::Warn);
            assert!(result.detail.contains("Windows never hard links"));
            assert!(result.detail.contains("every restored byte is copied"));
            assert!(result.detail.contains("permission denied"));
        }
        let passed = Check::pass("restore", "cloning is supported");
        let result = passed.and_then_link_on(cache.path(), target.path(), true, true);
        assert_eq!(result.severity, Severity::Pass);
    }

    #[test]
    fn probe_crosses_from_cache_into_target_and_cleans_up() {
        let cache = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let missing = target.path().join("not-created/deps");
        let result = reflink_check_with(cache.path(), &missing, |source, destination| {
            assert!(source.starts_with(cache.path()));
            assert!(destination.starts_with(target.path()));
            assert_eq!(std::fs::read(source).unwrap(), b"mbx reflink probe");
            std::fs::copy(source, destination).map(|_| ())
        });
        assert_eq!(result.severity, Severity::Pass);
        assert!(result.detail.contains(&missing.display().to_string()));
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[test]
    fn cross_device_and_permission_failures_name_both_locations() {
        let cache = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        for (kind, reason) in [
            (std::io::ErrorKind::CrossesDevices, "different filesystems"),
            (std::io::ErrorKind::PermissionDenied, "permission denied"),
            (std::io::ErrorKind::Unsupported, "cloning unsupported"),
        ] {
            let result = reflink_check_with(cache.path(), target.path(), |_, _| Err(kind.into()));
            assert_eq!(result.severity, Severity::Warn);
            assert!(result.detail.contains(reason));
            assert!(result.detail.contains(&cache.path().display().to_string()));
            assert!(result.detail.contains(&target.path().display().to_string()));
        }
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn existing_target_symlink_is_probed_on_its_destination() {
        let cache = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let link = workspace.path().join("target");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let result = reflink_check_with(cache.path(), &link, |_, destination| {
            assert!(
                destination
                    .parent()
                    .unwrap()
                    .canonicalize()
                    .unwrap()
                    .starts_with(target.path().canonicalize().unwrap())
            );
            Ok(())
        });
        assert_eq!(result.severity, Severity::Pass);
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_cross_device_probe_warns() {
        use std::os::unix::fs::MetadataExt;
        let cache = tempfile::tempdir().unwrap();
        let Ok(target) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if cache.path().metadata().unwrap().dev() == target.path().metadata().unwrap().dev() {
            return;
        }
        let result = restore_check(cache.path(), target.path(), true);
        assert_eq!(result.severity, Severity::Warn);
        assert!(result.detail.contains("copied"), "{}", result.detail);
    }
}
