//! Append-only cache progress for pipes and agents using a terminal.
use crate::session;
use crate::util::{format_clock, format_duration};
use jdx_err::{Context, Result};
use mbx_cache_core::AgentStats;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[cfg(unix)]
pub(super) mod compact;
#[cfg(unix)]
mod linker;

const MAX_SCAN_LINE_BYTES: usize = 4096;
/// Upper bound on bytes forwarded after Cargo exits, well above any OS pipe
/// buffer + channel queue Cargo could leave behind, so a slow consumer never
/// loses Cargo's final diagnostics while a flooding grandchild cannot hang mbx.
const MAX_POST_EXIT_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn eligible(arguments: &[String], progress: Option<&str>, quiet: bool) -> bool {
    !quiet
        && progress != Some("never")
        && matches!(
            super::launch::cargo_subcommand(arguments),
            Some("build" | "b" | "check" | "c" | "clippy" | "run" | "r" | "test" | "t")
        )
        && !mbx_cache_cargo::cargo_arguments(arguments)
            .iter()
            .any(|arg| {
                matches!(
                    arg.as_str(),
                    "--quiet" | "--verbose" | "--help" | "--version" | "--message-format"
                ) || arg.starts_with("--message-format=")
                    || (arg.starts_with('-') && !arg.starts_with("--") && short_opt_out(&arg[1..]))
            })
}

pub(super) fn cargo_term_quiet(
    cwd: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> bool {
    let mut quiet = super::launch::load_invocation_config(cwd, arguments, environment)
        .ok()
        .and_then(|config| config.term.quiet)
        .unwrap_or(false);
    apply_term_config_overrides(cwd, arguments, Some(&mut quiet), None);
    quiet
}

fn runs_tests(arguments: &[String]) -> bool {
    matches!(
        super::launch::cargo_subcommand(arguments),
        Some("test" | "t")
    ) && !mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|arg| arg == "--no-run")
}

fn short_opt_out(flags: &str) -> bool {
    for flag in flags.chars() {
        match flag {
            'q' | 'v' | 'h' | 'V' => return true,
            // Everything after a value-taking flag is its attached value.
            'j' | 'p' | 'F' | 'Z' | 'C' => return false,
            _ => {}
        }
    }
    false
}

// A host owns the display. Cargo retains its normal streams and exit status.
// Sample aggregate counters only, never Cargo arguments, paths or stderr.
#[cfg(unix)]
pub(super) fn hosted<T>(
    job: &clx_protocol::Activity,
    stats: impl Fn() -> AgentStats + Sync,
    run: impl FnOnce() -> T,
) -> T {
    std::thread::scope(|scope| {
        let (stop, rx) = mpsc::channel::<()>();
        let stats = &stats;
        let _worker = std::thread::Builder::new()
            .name("mbx-clx".into())
            .spawn_scoped(scope, move || {
                while matches!(
                    rx.recv_timeout(Duration::from_millis(500)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    sample(job, &stats());
                }
            });
        let result = run();
        drop(stop);
        result
    })
}

#[cfg(unix)]
pub(super) fn sample(job: &clx_protocol::Activity, stats: &AgentStats) {
    let misses = session::cache_misses(stats);
    let _ = job.report(
        &format!("{} hits · {misses} misses", stats.hits),
        metrics(stats),
    );
}

#[cfg(unix)]
fn metrics(stats: &AgentStats) -> clx_protocol::Metrics {
    let misses = session::cache_misses(stats);
    [
        ("hits".into(), stats.hits),
        ("misses".into(), misses),
        ("bypassed".into(), session::unexpected_bypasses(stats)),
        ("unconsulted".into(), stats.unconsulted),
        ("remote_hits".into(), stats.remote_hits.hits),
        ("downloaded_bytes".into(), stats.downloaded_bytes),
        ("uploaded_bytes".into(), stats.uploaded_bytes),
        (
            "saved_ms".into(),
            stats.avoided_compiler_duration_ns / 1_000_000,
        ),
    ]
    .into()
}

pub(super) fn run(
    cargo: &OsStr,
    cwd: &Path,
    arguments: &[String],
    expanded: &[String],
    environment: BTreeMap<String, String>,
    stats: impl Fn() -> AgentStats + Sync,
) -> Result<ExitCode> {
    // Inspect the resolved alias but let Cargo execute the original invocation.
    let watch_stderr = runs_tests(expanded);
    with_progress(
        cadence,
        stats,
        |line| crate::logging::note(&line),
        |stop_progress| {
            if watch_stderr {
                run_cargo_watching_stderr(
                    cargo,
                    cwd,
                    arguments,
                    expanded,
                    environment,
                    stop_progress,
                )
            } else {
                super::cargo::run_cargo(cargo, arguments, environment)
            }
        },
    )
}

#[derive(Clone)]
struct ProgressStop {
    flag: Arc<AtomicBool>,
    gate: Arc<Mutex<()>>,
    signal: mpsc::Sender<()>,
}

impl ProgressStop {
    fn stop(&self) {
        self.flag.store(true, Ordering::Release);
        drop(
            self.gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let _ = self.signal.send(());
    }
}

struct StopOnDrop(ProgressStop);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn run_cargo_watching_stderr(
    cargo: &OsStr,
    cwd: &Path,
    arguments: &[String],
    expanded: &[String],
    mut environment: BTreeMap<String, String>,
    stop_progress: ProgressStop,
) -> Result<ExitCode> {
    if super::cargo::interrupted() {
        return Ok(ExitCode::from(super::cargo::INTERRUPTED_EXIT_CODE));
    }
    // Preserve Cargo's automatic stderr colors when piping stderr from a real
    // terminal, without overriding explicit color settings or Cargo config.
    if should_preserve_terminal_color(cwd, expanded, &environment) {
        environment.insert("CARGO_TERM_COLOR".into(), "always".into());
    }
    let mut out = std::io::stderr();
    stream_stderr(
        cargo,
        arguments,
        environment,
        Some(stop_progress),
        |_, bytes| {
            if !bytes.is_empty() {
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
        },
    )
}

// The callback also receives empty ticks while Cargo is quiet. Both displays
// share the same post-exit limits for descendants that retain stderr.
fn stream_stderr(
    cargo: &OsStr,
    arguments: &[String],
    environment: BTreeMap<String, String>,
    stop_progress: Option<ProgressStop>,
    mut consume: impl FnMut(u32, &[u8]),
) -> Result<ExitCode> {
    let mut command = Command::new(cargo);
    command.args(arguments);
    command.envs(environment);
    command.stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .wrap_err_with(|| format!("failed to run {}", cargo.to_string_lossy()))?;
    let (chunks_tx, chunks_rx) = mpsc::sync_channel::<Vec<u8>>(32);
    if let Some(mut stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            let mut scanner = BuildPhaseScanner::default();
            let mut stop = stop_progress;
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buffer[..n];
                        if stop.is_some()
                            && scanner.feed(chunk)
                            && let Some(handle) = stop.take()
                        {
                            handle.stop();
                        }
                        if chunks_tx.send(chunk.to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
    } else {
        drop(chunks_tx);
    }

    let pid = child.id();
    let mut exit_status = None;
    let mut post_exit_idle = Duration::ZERO;
    let mut post_exit_wait = Duration::ZERO;
    let mut post_exit_bytes = 0usize;
    loop {
        if exit_status.is_none()
            && let Some(status) = child
                .try_wait()
                .wrap_err_with(|| format!("failed to wait for {}", cargo.to_string_lossy()))?
        {
            exit_status = Some(status);
        }
        let wait_started = Instant::now();
        match chunks_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(chunk) => {
                // Only count wait time and post-exit volume, never time spent
                // writing already-buffered output to a slow stderr consumer.
                if exit_status.is_some() {
                    post_exit_wait += wait_started.elapsed();
                    post_exit_idle = Duration::ZERO;
                    post_exit_bytes = post_exit_bytes.saturating_add(chunk.len());
                }
                consume(pid, &chunk);
                if exit_status.is_some()
                    && (post_exit_wait >= Duration::from_secs(5)
                        || post_exit_bytes >= MAX_POST_EXIT_BYTES)
                {
                    for _ in 0..32 {
                        let Ok(queued) = chunks_rx.try_recv() else {
                            break;
                        };
                        consume(pid, &queued);
                    }
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                consume(pid, &[]);
                if exit_status.is_some() {
                    let waited = wait_started.elapsed();
                    post_exit_idle += waited;
                    post_exit_wait += waited;
                    // Cap both idle silence and continuous logging from
                    // detached grandchildren holding stderr open.
                    if post_exit_idle >= Duration::from_secs(1)
                        || post_exit_wait >= Duration::from_secs(5)
                    {
                        break;
                    }
                }
            }
        }
    }
    let status = match exit_status {
        Some(status) => status,
        None => child
            .wait()
            .wrap_err_with(|| format!("failed to wait for {}", cargo.to_string_lossy()))?,
    };
    Ok(super::cargo::exit_code(status))
}

fn apply_term_config_overrides(
    cwd: &Path,
    arguments: &[String],
    mut quiet: Option<&mut bool>,
    mut color: Option<&mut Option<cargo_config2::Color>>,
) {
    let mut iter = mbx_cache_cargo::cargo_arguments(arguments).iter();
    while let Some(arg) = iter.next() {
        let value = if let Some(value) = arg.strip_prefix("--config=") {
            Some(value)
        } else if arg == "--config" {
            iter.next().map(String::as_str)
        } else {
            None
        };
        let Some(value) = value else { continue };
        let parsed = if value.contains('=') {
            value.parse::<toml_edit::DocumentMut>().ok()
        } else {
            let path = Path::new(value);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        };
        let Some(term) = parsed
            .as_ref()
            .and_then(|doc| doc.get("term"))
            .and_then(toml_edit::Item::as_table_like)
        else {
            continue;
        };
        if let Some(quiet_slot) = quiet.as_deref_mut()
            && let Some(value) = term.get("quiet").and_then(toml_edit::Item::as_bool)
        {
            *quiet_slot = value;
        }
        if let Some(color_slot) = color.as_deref_mut()
            && let Some(value) = term.get("color").and_then(toml_edit::Item::as_str)
        {
            *color_slot = match value {
                "auto" => Some(cargo_config2::Color::Auto),
                "always" => Some(cargo_config2::Color::Always),
                "never" => Some(cargo_config2::Color::Never),
                _ => *color_slot,
            };
        }
    }
}

fn should_preserve_terminal_color(
    cwd: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> bool {
    if !std::io::stderr().is_terminal()
        || environment.contains_key("CARGO_TERM_COLOR")
        || std::env::var_os("CARGO_TERM_COLOR").is_some()
        || std::env::var_os("NO_COLOR").is_some()
        || std::env::var("TERM").as_deref() == Ok("dumb")
        || mbx_cache_cargo::cargo_arguments(arguments)
            .iter()
            .any(|arg| arg == "--color" || arg.starts_with("--color="))
    {
        return false;
    }
    let Ok(config) = super::launch::load_invocation_config(cwd, arguments, environment) else {
        return false;
    };
    let mut color = config.term.color;
    apply_term_config_overrides(cwd, arguments, None, Some(&mut color));
    matches!(color, None | Some(cargo_config2::Color::Auto))
}

#[derive(Default)]
struct BuildPhaseScanner {
    line: Vec<u8>,
    overflow: bool,
}

impl BuildPhaseScanner {
    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            if byte == b'\n' || byte == b'\r' {
                let finished = !self.overflow
                    && std::str::from_utf8(&self.line).ok().is_some_and(|line| {
                        is_build_finished_line(&super::pretty::strip_ansi(line))
                    });
                self.line.clear();
                self.overflow = false;
                if finished {
                    return true;
                }
            } else if !self.overflow {
                if self.line.len() < MAX_SCAN_LINE_BYTES {
                    self.line.push(byte);
                } else {
                    self.line.clear();
                    self.overflow = true;
                }
            }
        }
        false
    }
}

fn is_build_finished_line(line: &str) -> bool {
    (line.starts_with("    Finished ") && line.contains(" target(s) in "))
        || line.starts_with("     Running ")
        || line.starts_with("   Doc-tests ")
}

/// How long to wait for the next progress line, given the time already spent.
///
/// The opening minutes are when somebody is still deciding whether to wait for
/// this build, so the line comes often. After that it has less and less to add
/// by saying the same thing again, and the gap widens: a three-hour build
/// reports 34 times rather than the 720 a fixed cadence would produce. That
/// keeps the tail of a long log readable, and keeps a build that is watched by
/// an agent or piped into a file from burying its own result.
fn cadence(elapsed: Duration) -> Duration {
    const LADDER: [(Duration, Duration); 3] = [
        (Duration::from_secs(2 * 60), Duration::from_secs(15)),
        (Duration::from_secs(10 * 60), Duration::from_secs(60)),
        (Duration::from_secs(60 * 60), Duration::from_secs(5 * 60)),
    ];
    LADDER
        .into_iter()
        .find(|(until, _)| elapsed < *until)
        .map_or(Duration::from_secs(15 * 60), |(_, gap)| gap)
}

fn with_progress<T>(
    cadence: impl Fn(Duration) -> Duration + Send,
    stats: impl Fn() -> AgentStats + Sync,
    report: impl Fn(String) + Sync,
    operation: impl FnOnce(ProgressStop) -> T,
) -> T {
    std::thread::scope(|scope| {
        let (signal, stopped) = mpsc::channel::<()>();
        let flag = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(Mutex::new(()));
        let stop = ProgressStop {
            flag: Arc::clone(&flag),
            gate: Arc::clone(&gate),
            signal,
        };
        let stats = &stats;
        let report = &report;
        let flag_for_thread = Arc::clone(&flag);
        let gate_for_thread = Arc::clone(&gate);
        scope.spawn(move || {
            let started = Instant::now();
            // The gap is measured from what the build has already spent, so a
            // report that arrives after a widening never lands on the old beat.
            while matches!(
                stopped.recv_timeout(cadence(started.elapsed())),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let _turn = gate_for_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if flag_for_thread.load(Ordering::Acquire) {
                    break;
                }
                report(line(started.elapsed(), &stats()));
            }
        });
        // Stopping on drop interrupts the wait on both normal return and
        // unwind, even if a clone of the handle outlives operation.
        let _guard = StopOnDrop(stop.clone());
        operation(stop)
    })
}

/// Elapsed time here is a clock reading rather than a measurement: the line
/// repeats for as long as the build runs, so by the time anyone cares about it,
/// it is reporting a quarter of an hour. That reads "13m 33s", not "813s".
fn line(elapsed: Duration, stats: &AgentStats) -> String {
    format!(
        "mbx[progress]: {} elapsed; {} hits, {} misses, {} bypassed, {} not looked up; ~{} compiler work saved",
        format_clock(elapsed),
        stats.hits,
        session::cache_misses(stats),
        session::unexpected_bypasses(stats),
        stats.unconsulted,
        format_duration(Duration::from_nanos(stats.avoided_compiler_duration_ns)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn hosted_counters_keep_their_names_and_units() {
        let mut stats = AgentStats::default();
        stats.hits = 11;
        stats
            .compiler
            .insert("miss".into(), mbx_cache_core::CompilerStats::new(7, 0));
        stats.bypasses.insert("unsupported".into(), 5);
        stats.unconsulted = 3;
        stats.remote_hits.hits = 2;
        stats.downloaded_bytes = 1024;
        stats.uploaded_bytes = 2048;
        stats.avoided_compiler_duration_ns = 1_234_567_890;
        assert_eq!(
            metrics(&stats),
            [
                ("hits".into(), 11),
                ("misses".into(), 7),
                ("bypassed".into(), 5),
                ("unconsulted".into(), 3),
                ("remote_hits".into(), 2),
                ("downloaded_bytes".into(), 1024),
                ("uploaded_bytes".into(), 2048),
                ("saved_ms".into(), 1234),
            ]
            .into()
        );
    }

    #[test]
    fn long_commands_report_without_changing_the_result_or_using_terminal_controls() {
        let (send, receive) = mpsc::channel();
        let result = with_progress(
            |_| Duration::from_millis(5),
            || {
                let mut stats = AgentStats::default();
                stats.hits = 1;
                stats.lookups = 3;
                stats.compiler = std::collections::BTreeMap::from([(
                    "miss".into(),
                    mbx_cache_core::CompilerStats::new(2, 0),
                )]);
                stats.avoided_compiler_duration_ns = 1_500_000_000;
                stats
            },
            |line| send.send(line).unwrap(),
            |_| {
                let line = receive.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(line.contains("1 hits, 2 misses"));
                assert!(line.contains("~1.50s compiler work saved"));
                assert!(!line.contains(['\r', '\x1b']));
                101
            },
        );
        assert_eq!(result, 101);
    }

    #[test]
    fn a_long_build_reports_its_time_as_a_clock_reading() {
        let mut stats = AgentStats::default();
        stats.avoided_compiler_duration_ns = 1_840_000_000_000;
        let reported = line(Duration::from_secs(813), &stats);
        assert!(reported.contains("13m 33s elapsed"), "{reported}");
        assert!(
            reported.contains("~30m 40s compiler work saved"),
            "{reported}"
        );
    }

    #[test]
    fn a_long_build_reports_less_and_less_often() {
        // Fifteen seconds while the build is still young enough to abandon.
        assert_eq!(cadence(Duration::ZERO), Duration::from_secs(15));
        assert_eq!(cadence(Duration::from_secs(119)), Duration::from_secs(15));
        // Then a minute, then five, then a quarter of an hour for as long as it
        // takes. Each step is a round number so the log reads as a cadence.
        assert_eq!(cadence(Duration::from_secs(120)), Duration::from_secs(60));
        assert_eq!(cadence(Duration::from_secs(599)), Duration::from_secs(60));
        assert_eq!(cadence(Duration::from_secs(600)), Duration::from_secs(300));
        assert_eq!(
            cadence(Duration::from_secs(3_599)),
            Duration::from_secs(300)
        );
        assert_eq!(
            cadence(Duration::from_secs(3_600)),
            Duration::from_secs(900)
        );
        assert_eq!(
            cadence(Duration::from_secs(12 * 3_600)),
            Duration::from_secs(900)
        );

        let mut elapsed = Duration::ZERO;
        let mut reports = 0;
        while elapsed < Duration::from_secs(3 * 3_600) {
            elapsed += cadence(elapsed);
            reports += 1;
        }
        // A fixed fifteen seconds would have said it 720 times.
        assert_eq!(reports, 34, "reports during a three-hour build");
    }

    #[test]
    fn short_commands_stop_reporting_immediately() {
        let started = Instant::now();
        with_progress(
            |_| Duration::from_secs(60),
            AgentStats::default,
            |_| panic!("short command reported"),
            |_| (),
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn progress_stops_early_and_never_hangs_when_a_stop_handle_is_retained() {
        let (send, receive) = mpsc::channel();
        with_progress(
            |_| Duration::from_millis(5),
            AgentStats::default,
            |line| {
                let _ = send.send(line);
            },
            |stop_progress| {
                let _ = receive.recv_timeout(Duration::from_secs(2)).unwrap();
                stop_progress.stop();
                std::thread::sleep(Duration::from_millis(30));
                while receive.try_recv().is_ok() {}
                std::thread::sleep(Duration::from_millis(30));
                assert!(
                    receive.try_recv().is_err(),
                    "progress continued after stop signal"
                );
            },
        );

        let started = Instant::now();
        let retained = with_progress(
            |_| Duration::from_secs(60),
            AgentStats::default,
            |_| panic!("short command reported"),
            |stop_progress| stop_progress,
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(retained);
    }

    #[test]
    fn build_phase_scanner_detects_cargo_transition_to_tests() {
        let mut scanner = BuildPhaseScanner::default();
        assert!(!scanner.feed(b"   Compiling mbx v2.4.0 (/repo)\n"));
        assert!(!scanner.feed(b"warning: unused variable\n"));
        assert!(scanner.feed(
            b"\x1b[1m\x1b[32m    Finished\x1b[0m `test` profile [unoptimized + debuginfo] target(s) in 0.12s\n"
        ));

        let mut scanner = BuildPhaseScanner::default();
        assert!(scanner.feed(
            b"    Building [===>] 1/2\r     Running unittests src/lib.rs (target/debug/deps/mbx)\r\n"
        ));

        let mut scanner = BuildPhaseScanner::default();
        assert!(scanner.feed(b"   Doc-tests mbx\n"));

        let mut scanner = BuildPhaseScanner::default();
        assert!(!scanner.feed(&vec![b'x'; MAX_SCAN_LINE_BYTES + 32]));
        assert!(!scanner.feed(b"\n"));
        assert!(scanner.feed(b"    Finished test [unoptimized + debuginfo] target(s) in 1.00s\n"));
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn plain_progress_honors_opt_out_and_allows_cargo_presentation_flags() {
        let args = ["build", "--color=always", "--config", "build.jobs=2"].map(str::to_string);
        assert!(eligible(&args, None, false));
        assert!(!eligible(&args, Some("never"), false));
        assert!(!eligible(&args, None, true));
        assert!(!eligible(
            &["build".into(), "--message-format=json".into()],
            None,
            false
        ));
        assert!(!eligible(&["build".into(), "-q".into()], None, false));
        assert!(eligible(
            &["run".into(), "--".into(), "--quiet".into()],
            None,
            false
        ));
        assert!(eligible(&["test".into()], None, false));
        assert!(runs_tests(&["test".into()]));
        assert!(runs_tests(&["t".into(), "--lib".into()]));
        assert!(runs_tests(&["test".into(), "--".into(), "--no-run".into()]));
        assert!(!runs_tests(&["test".into(), "--no-run".into()]));
        assert!(!runs_tests(&["build".into()]));

        let cwd = Path::new(".");
        let mut quiet = true;
        let mut color = None;
        apply_term_config_overrides(
            cwd,
            &[
                "test".into(),
                "--config".into(),
                "build.jobs=2".into(),
                "--config=build.target-dir=\"/tmp/term/target\"".into(),
                "--config".into(),
                "term.quiet=false".into(),
            ],
            Some(&mut quiet),
            Some(&mut color),
        );
        assert!(!quiet);
        assert_eq!(color, None);

        apply_term_config_overrides(
            cwd,
            &[
                "test".into(),
                "--config".into(),
                "term.color='never'".into(),
            ],
            None,
            Some(&mut color),
        );
        assert_eq!(color, Some(cargo_config2::Color::Never));
    }
}

#[cfg(test)]
mod argument_tests {
    use super::*;
    #[test]
    fn global_options_and_attached_values_keep_progress() {
        for arguments in [
            vec!["--color", "always", "build"],
            vec!["+nightly", "--config", "build.jobs=2", "check"],
            vec!["--config=build.jobs=2", "build", "-Zunstable-options"],
            vec!["build", "-Fchrono", "-pwhatever"],
        ] {
            assert!(eligible(
                &arguments.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                None,
                false
            ));
        }
        for flag in ["-q", "-vv", "-vq", "-vFchrono", "--verbose"] {
            assert!(!eligible(&["build".into(), flag.into()], None, false));
        }
    }
}
