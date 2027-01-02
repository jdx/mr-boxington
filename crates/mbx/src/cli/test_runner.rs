//! Test binaries under the machine-wide permit pool.
//!
//! The pool paces compilers, but test commands spend much of their time running
//! test binaries, and libtest sizes itself to the whole machine. Three
//! worktrees testing at once are three suites each starting a thread per CPU.
//! With `scheduler.tests`, mbx installs itself as Cargo's target runner for
//! `cargo test` and `cargo nextest`; each test binary then waits for permits
//! like a compiler does, and chains to whatever runner was configured before.
//!
//! Work a test starts is charged to the test's own permits: its children see
//! scheduling turned off. Otherwise a test that builds something -- trybuild,
//! compile-fail suites, mbx's own integration tests -- would hold permits
//! while its compilers waited for more, and two of them could hold the whole
//! pool between them and wait on each other forever.
use crate::scheduler::Selection;
use jdx_err::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const SHIM: &str = "mbx-test-runner";
/// Shortest run whose CPU use is worth measuring. Below this, start-up
/// dominates the average, so the run is remembered as one core.
const MIN_CPU_SAMPLE: std::time::Duration = std::time::Duration::from_secs(1);
/// The [`Overlay`] the shim reads back.
const RUNNERS: &str = "MBX_TEST_RUNNERS";
/// The directory a nextest run's shims use to reach the process that holds the
/// run's reservation. Set only for `cargo nextest run`.
const RUN_DIR: &str = "MBX_NEXTEST_RUN";
/// Prefix of the file each listing shim writes, naming the binary it is
/// listing. Removed once the run's reservation allows for that binary.
const RUN_REQUEST: &str = "request-";
/// The one request file an mbx before [`RUN_EACH_BINARY`] writes and reads.
/// Replacing mbx during a run leaves its shims and its holder on different
/// versions.
const RUN_FIRST_REQUEST: &str = "request";
/// Present when the holder answers a request for each binary. Without it, the
/// holder is an older mbx that makes one reservation for the first.
const RUN_EACH_BINARY: &str = "each-binary";
/// How long a run whose binaries so far have no history waits for nextest to
/// list one that does, before it reserves on a guess.
const RUN_SETTLE: std::time::Duration = std::time::Duration::from_millis(200);
/// Written once the run holds its reservation: its tests need no permits.
const RUN_GRANTED: &str = "granted";
/// Written when the reservation could not be made: tests ask for permits one
/// at a time instead.
const RUN_DECLINED: &str = "declined";
/// Locked by the process that answers requests, for as long as it can.
const RUN_ALIVE: &str = "alive.lock";

/// What the shim needs from the command that installed it.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Overlay {
    /// The runner each target had before this one, by target triple.
    runners: BTreeMap<String, Option<Runner>>,
    /// The caller's value of each runner key this overlay replaced, handed
    /// back to the test so a Cargo command it runs finds its own runners
    /// rather than a shim its `PATH` may no longer reach.
    restore: BTreeMap<String, Option<String>>,
    /// The repository the tests belong to, as [`repository_identity`] names
    /// it, so unrelated projects keep separate history.
    #[serde(default)]
    project: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Runner {
    path: PathBuf,
    args: Vec<OsString>,
}

pub(super) struct TestRunner {
    /// Runner environment keys, each paired with the triple it names.
    keys: Vec<(String, String)>,
    runners: BTreeMap<String, Option<Runner>>,
    project: Option<String>,
    shim: PathBuf,
    /// The nextest run's reservation, held until this value is dropped.
    reservation: Option<RunReservation>,
}

impl TestRunner {
    /// Wrap this command's test binaries when scheduling them is on. `None`
    /// leaves Cargo's runners alone.
    pub(super) fn prepare(
        config: &crate::config::Config,
        arguments: &[String],
        workspace_root: &Path,
        directory: &Path,
    ) -> Result<Option<Self>> {
        if !config.scheduler.enabled || !config.scheduler.tests {
            return Ok(None);
        }
        // What Cargo will run, not what was typed: an alias such as
        // `nt = "nextest run"` runs tests as surely as the command it names.
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let expanded = super::cargo_invocation::expanded_arguments(&cargo, arguments);
        let arguments = expanded.as_deref().unwrap_or(arguments);
        if !wraps(arguments) {
            return Ok(None);
        }
        // Resolution is best-effort, like the pool itself: a configuration
        // mbx cannot read runs the tests unscheduled rather than failing.
        let resolved = (|| -> Result<_> {
            let cargo = super::launch::load_cargo_config()?;
            let inherited = inherited_overlay().runners;
            let mut keys = Vec::new();
            let mut runners = BTreeMap::new();
            let mut targets = super::launch::requested_targets(&cargo, arguments)?;
            let host = cargo.host_triple()?.to_owned();
            if !targets
                .iter()
                .any(|target| target.triple() == host.as_str())
            {
                targets.extend(cargo.build_target_for_config([host])?);
            }
            for target in targets {
                let triple = target.triple().to_owned();
                let runner = cargo.runner(&target)?.map(|runner| Runner {
                    path: runner.path,
                    args: runner.args,
                });
                // A nested mbx sees the outer one's shim as the configured
                // runner. Chaining to it would loop; chain to what it wraps.
                // Only when there is an outer overlay for this target, though:
                // otherwise the runner merely shares the shim's name.
                let runner = match (runner, inherited.get(&triple)) {
                    (Some(runner), Some(wrapped)) if is_shim(&runner.path) => wrapped.clone(),
                    (runner, _) => runner,
                };
                keys.push((super::launch::runner_key(&target), triple.clone()));
                runners.insert(triple, runner);
            }
            Ok((keys, runners))
        })();
        let (keys, runners) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                log::debug!("running tests without machine-wide permits: {error:#}");
                return Ok(None);
            }
        };
        let shim = crate::session::install_shim_named(
            &std::env::current_exe()?,
            directory,
            SHIM,
            crate::session::ShimLink::Tracking,
        )?;
        let reservation = RunReservation::start(config, arguments, workspace_root, directory);
        Ok(Some(Self {
            keys,
            runners,
            project: repository_identity(workspace_root),
            shim,
            reservation,
        }))
    }

    pub(super) fn environment(&self, environment: &mut BTreeMap<String, String>) -> Result<()> {
        // Cargo splits a runner from the environment on whitespace, so the
        // shim is named through PATH, as `cargo run`'s launch shim is, and
        // the triple rides along as its first argument.
        let path = environment
            .get("PATH")
            .map(OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.shim.parent().unwrap().to_path_buf())
                .chain(std::env::split_paths(&path)),
        )?;
        environment.insert("PATH".into(), path.to_string_lossy().into_owned());
        let mut restore = BTreeMap::new();
        for (key, triple) in &self.keys {
            restore.insert(key.clone(), std::env::var(key).ok());
            environment.insert(key.clone(), format!("{SHIM} {triple}"));
        }
        let overlay = Overlay {
            runners: self.runners.clone(),
            restore,
            project: self.project.clone(),
        };
        environment.insert(RUNNERS.into(), serde_json::to_string(&overlay)?);
        // Stated even when empty, so a run without a reservation never
        // inherits an outer run's and posts its listings there.
        environment.insert(
            RUN_DIR.into(),
            self.reservation
                .as_ref()
                .map(|reservation| reservation.dir.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        Ok(())
    }
}

/// Cores held for one `cargo nextest run`, so its tests never wait for permits.
///
/// nextest starts a test's `slow-timeout` clock when it starts the runner, and
/// nothing a runner does pauses it, so a test that waits for a permit can be
/// timed out before it starts. nextest lists every test binary, untimed,
/// before it runs any test. Each listing shim therefore asks this process,
/// which holds the reservation for the rest of the run, and waits until the
/// reservation is made and is large enough for the binary it lists.
/// Tests then run inside the reservation without asking for permits of their
/// own.
struct RunReservation {
    dir: PathBuf,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl RunReservation {
    /// `None` unless this is `cargo nextest run` with a pool to draw from.
    ///
    /// Inside an enclosing reservation the run takes nothing: that lease
    /// already pays for its tests, and asking the pool again would wait for
    /// capacity the enclosing reservation holds.
    fn start(
        config: &crate::config::Config,
        arguments: &[String],
        workspace_root: &Path,
        session: &Path,
    ) -> Option<Self> {
        if !is_nextest_run(arguments) || crate::scheduler::covered_by_enclosing_reservation() {
            return None;
        }
        let pool = crate::scheduler::reservation_pool(config, config.scheduler.priority)?;
        let dir = session.join("nextest-run");
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(dir.join(RUN_EACH_BINARY), "").ok()?;
        let cpus = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
        let threads = super::nextest_width::test_threads(
            arguments,
            &super::nextest_width::Environment::current(),
            workspace_root,
            cpus,
        );
        // Held for as long as the thread can still answer, so a shim waiting
        // for it can tell when no answer is coming.
        let mut alive = fslock::LockFile::open(&dir.join(RUN_ALIVE)).ok()?;
        alive.lock().ok()?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_dir = dir.clone();
        let thread_stop = stop.clone();
        std::thread::Builder::new()
            .name("mbx-nextest-reservation".into())
            .spawn(move || {
                hold_run_reservation(&pool, &thread_dir, threads, &thread_stop);
                drop(alive);
            })
            .ok()?;
        Some(Self { dir, stop })
    }
}

impl Drop for RunReservation {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The binaries a run's listing shims have asked about, in order, and the
/// requests not answered yet.
#[derive(Default)]
struct RunRequests {
    binaries: Vec<String>,
    unanswered: std::collections::BTreeSet<PathBuf>,
}

impl RunRequests {
    /// Read requests posted since the last call.
    fn collect(&mut self, dir: &Path) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with(RUN_REQUEST) || name == RUN_FIRST_REQUEST)
                || self.unanswered.contains(&path)
            {
                continue;
            }
            if let Ok(binary) = std::fs::read_to_string(&path) {
                if !self.binaries.contains(&binary) {
                    self.binaries.push(binary);
                }
                self.unanswered.insert(path);
            }
        }
    }

    /// Whether a shim is waiting for its answer, which keeps nextest listing
    /// and so from starting any test. An older mbx's shim waits only until
    /// there is a grant, so its request says nothing.
    fn hold_listing(&self) -> bool {
        self.unanswered
            .iter()
            .any(|path| path.file_name() != Some(OsStr::new(RUN_FIRST_REQUEST)))
    }

    /// Let every shim read so far go on to list its tests.
    fn answer(&mut self) {
        self.unanswered
            .retain(|path| std::fs::remove_file(path).is_err());
    }
}

fn hold_run_reservation(
    pool: &crate::scheduler::Pool,
    dir: &Path,
    threads: u64,
    stop: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut requests = RunRequests::default();
    let mut asked = None;
    loop {
        if stop.load(SeqCst) {
            return;
        }
        requests.collect(dir);
        if !requests.binaries.is_empty() {
            // nextest lists several binaries at once, and any one of them may
            // have no history, or no tests to ever give it one.
            let asked = asked.get_or_insert_with(std::time::Instant::now);
            let guessing = pool
                .nextest_run_reservation(&requests.binaries, threads)
                .memory
                .is_some_and(|memory| !memory.measured);
            if !guessing || asked.elapsed() >= RUN_SETTLE {
                break;
            }
        }
        std::thread::sleep(RUN_POLL);
    }
    // Each pass holds one reservation. A binary listed later whose tests need
    // more starts another: the smaller reservation is released first,
    // so the run never waits for capacity it holds. No test has started then,
    // because nextest is still listing that binary.
    loop {
        let sized =
            |requests: &RunRequests| pool.nextest_run_reservation(&requests.binaries, threads);
        let size = sized(&requests);
        let total = size.memory.map(|memory| memory.total);
        let permit = reserve_run(pool, size.cpus, total);
        requests.collect(dir);
        // Once, so that the allowance published is one this lease was checked
        // against: another run can record a larger peak at any time.
        let wanted = sized(&requests);
        if permit.is_ok() && !stop.load(SeqCst) && wanted.outgrows(&size) {
            continue;
        }
        let outcome = match &permit {
            Ok(_) if !stop.load(SeqCst) => RUN_GRANTED,
            _ => RUN_DECLINED,
        };
        if let Err(error) = &permit {
            log::debug!("nextest tests will ask for permits one at a time: {error:#}");
        }
        // From every request so far: one read since the reservation was sized
        // can have the run's first measurement.
        let mut per_test = wanted.memory.map(|memory| memory.per_test);
        let publish = |per_test: Option<u64>| {
            let staged = dir.join(format!("{outcome}.tmp"));
            let answer = format!(
                "{} {} {}",
                size.cpus,
                total.unwrap_or(0),
                per_test.unwrap_or(0)
            );
            std::fs::write(&staged, answer).is_ok()
                && std::fs::rename(&staged, dir.join(outcome)).is_ok()
        };
        let published = publish(per_test);
        // Nobody can be told about a reservation they will not use, so give it
        // back rather than hold it until the command ends. A shim still waiting
        // sees the lock go and runs its tests unreserved.
        if outcome != RUN_GRANTED || !published {
            return;
        }
        requests.answer();
        // Only Linux tests follow their own cores, so elsewhere what they
        // hold never falls and the run keeps its reservation. Windows also
        // refuses a write to a lease file another handle has locked.
        let mut following = permit
            .as_ref()
            .ok()
            .filter(|_| cfg!(target_os = "linux"))
            .and_then(|permit| Some((permit, permit.granted_cpu()?)))
            .map(|(permit, granted)| RunFollower {
                permit,
                slice: pool.within_reservation(
                    dir.join("pool"),
                    size.cpus,
                    total.filter(|memory| *memory > 0),
                ),
                follower: crate::elastic::Follower::new(granted),
                tests_started: false,
            });
        let mut sampled = std::time::Instant::now();
        loop {
            if stop.load(SeqCst) {
                return;
            }
            std::thread::sleep(RUN_POLL);
            requests.collect(dir);
            if !requests.unanswered.is_empty() {
                let wanted = sized(&requests);
                // Tests trust the grant for as long as it can be read, so it
                // goes before the reservation does. One that cannot be
                // removed keeps its reservation, small as it is. So does a
                // run whose tests may already have started.
                if wanted.outgrows(&size)
                    && requests.hold_listing()
                    && std::fs::remove_file(dir.join(RUN_GRANTED)).is_ok()
                {
                    break;
                }
                // The reservation is large enough, but a guess made before
                // any binary had history can now be a measurement.
                let measured = wanted.memory.map(|memory| memory.per_test);
                if measured != per_test && !wanted.outgrows(&size) && publish(measured) {
                    per_test = measured;
                }
                requests.answer();
            }
            if sampled.elapsed() >= crate::elastic::INTERVAL {
                sampled = std::time::Instant::now();
                if following.as_mut().is_some_and(|run| !run.sample()) {
                    following = None;
                }
            }
        }
    }
}

/// Wait for a run's reservation, saying so when the wait is noticeable.
fn reserve_run(
    pool: &crate::scheduler::Pool,
    cpus: u64,
    memory: Option<u64>,
) -> Result<crate::scheduler::Permit> {
    let (admitted, wait) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(WAIT_NOTICE)
            {
                eprintln!(
                    "mbx: waiting for machine-wide scheduler capacity before running tests; nextest does not time this wait{}",
                    held_by(pool)
                );
            }
        });
        let permit = pool.reserve(Some(cpus), memory);
        drop(admitted);
        permit
    })
}

/// A run's reservation, charged for what its tests hold or wait for.
///
/// Its tests each follow the cores they keep busy, and the run follows their
/// total. Near the end of a run, when fewer tests are left than it runs at
/// once, the cores the finished ones held go back to the machine. Nothing is
/// given back before the first test starts, while nextest is still listing.
struct RunFollower<'a> {
    permit: &'a crate::scheduler::Permit,
    /// The pool the run's tests draw from, as their shims build it.
    slice: crate::scheduler::Pool,
    follower: crate::elastic::Follower,
    tests_started: bool,
}

impl RunFollower<'_> {
    /// Charge the reservation for what its tests use now. `false` once it
    /// cannot be charged, which leaves it at its last charge.
    fn sample(&mut self) -> bool {
        let demand = match self.slice.demand() {
            Ok(demand) => demand,
            Err(error) => {
                log::debug!("this run's reservation keeps its cores: {error:#}");
                return false;
            }
        };
        self.tests_started |= demand > 0;
        if !self.tests_started {
            return true;
        }
        let observed = self.follower.observe(demand as f64);
        match observed.or_else(|| self.follower.renewal()) {
            Some(charge) => match self.permit.charge_cpu(charge) {
                Ok(()) => true,
                Err(error) => {
                    log::debug!("this run's reservation keeps its cores: {error:#}");
                    false
                }
            },
            None => true,
        }
    }
}

/// Wait, while nextest lists tests and times nothing, until the run's
/// reservation is made with room for `binary`'s tests. Returns at once when
/// there is nobody to ask.
fn await_run_reservation(dir: &Path, binary: &str) {
    let staged = dir.join(format!("staged-{}", std::process::id()));
    let each = dir.join(RUN_EACH_BINARY).exists();
    let request = if each {
        dir.join(format!("{RUN_REQUEST}{}", std::process::id()))
    } else {
        dir.join(RUN_FIRST_REQUEST)
    };
    if std::fs::write(&staged, binary).is_err() || std::fs::rename(&staged, &request).is_err() {
        return;
    }
    // The directory goes with the command's session, and the lock with the
    // thread that answers, so either gone means nobody is left to answer.
    let Ok(mut alive) = fslock::LockFile::open(&dir.join(RUN_ALIVE)) else {
        return;
    };
    let answered = || {
        if each {
            !request.exists()
        } else {
            dir.join(RUN_GRANTED).exists()
        }
    };
    while dir.is_dir() && !answered() && !dir.join(RUN_DECLINED).exists() {
        if alive.try_lock().unwrap_or(true) {
            return;
        }
        std::thread::sleep(RUN_POLL);
    }
}

/// The cores and memory the run reserved, once it holds them, and the memory
/// that allows each test.
fn reserved_capacity(dir: &Path) -> Option<(u64, Option<u64>, Option<u64>)> {
    let answer = std::fs::read_to_string(dir.join(RUN_GRANTED)).ok()?;
    let mut fields = answer.split_whitespace();
    let cores = fields.next()?.parse().ok()?;
    let memory: u64 = fields.next()?.parse().ok()?;
    // An mbx that made one reservation for the first binary does not say.
    let per_test: u64 = fields.next().map_or(Some(0), |field| field.parse().ok())?;
    let scheduled = |bytes: u64| (bytes > 0).then_some(bytes);
    Some((cores, scheduled(memory), scheduled(per_test)))
}

const RUN_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Whether the command is `cargo nextest run`, which lists before it runs.
fn is_nextest_run(arguments: &[String]) -> bool {
    // Global options may precede the subcommand, and some take a separate
    // value (`--profile ci run`), which must not be mistaken for it.
    const VALUED: [&str; 6] = [
        "--manifest-path",
        "--config-file",
        "--tool-config-file",
        "--color",
        "--profile",
        "-P",
    ];
    let mut arguments = arguments
        .iter()
        .map(String::as_str)
        .take_while(|argument| *argument != "--")
        .skip_while(|argument| *argument != "nextest")
        .skip(1);
    while let Some(argument) = arguments.next() {
        if VALUED.contains(&argument) {
            arguments.next();
        } else if !argument.starts_with('-') {
            return matches!(argument, "run" | "r");
        }
    }
    false
}

/// Whether a Cargo command line runs test binaries mbx can wrap.
///
/// Configuration overrides on the command line are out of reach for the same
/// reason as in `cargo run`'s launch: cargo-config2 cannot resolve them, and
/// an unknown runner must never be replaced. A directory change is one too:
/// Cargo reads configuration from the new directory, cargo-config2 from this
/// one.
fn wraps(arguments: &[String]) -> bool {
    let args: Vec<_> = arguments
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .collect();
    matches!(
        super::launch::cargo_subcommand(arguments),
        Some("test" | "t" | "nextest")
    ) && !args.iter().any(|arg| {
        arg.starts_with('+')
            || arg.starts_with("-C")
            || matches!(
                arg.as_str(),
                "--config" | "--directory" | "--help" | "-h" | "--no-run"
            )
            || arg.starts_with("--config=")
            || arg.starts_with("--directory=")
    })
}

fn is_shim(path: &Path) -> bool {
    path.file_stem() == Some(OsStr::new(SHIM))
}

fn inherited_overlay() -> Overlay {
    std::env::var(RUNNERS)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

/// Run one test binary once the pool has room for it.
pub fn dispatch() -> Option<ExitCode> {
    let mut arguments = std::env::args_os();
    if arguments.next().is_none_or(|arg| !is_shim(Path::new(&arg))) {
        return None;
    }
    let result = (|| -> Result<ExitCode> {
        let triple = arguments
            .next()
            .ok_or_else(|| jdx_err::err!("missing target triple"))?;
        let executable = arguments
            .next()
            .ok_or_else(|| jdx_err::err!("Cargo supplied no test binary"))?;
        let rest: Vec<OsString> = arguments.collect();
        let mut overlay = inherited_overlay();
        let runner = overlay.runners.remove(&*triple.to_string_lossy()).flatten();
        let mut command = match &runner {
            Some(runner) => {
                let mut command = Command::new(&runner.path);
                command.args(&runner.args).arg(&executable);
                command
            }
            None => Command::new(&executable),
        };
        command
            .args(&rest)
            // Explicitly off for shims the test's own builds run, and for any
            // mbx command it starts: that work is charged to this permit.
            .env(crate::scheduler::SCHED_DIR_ENV, "")
            .env("MBX_SCHEDULER", "0")
            .env("MBX_CONTROL_CHILD", "1")
            .env_remove(RUNNERS);
        for (key, value) in &overlay.restore {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let package = std::env::var("CARGO_PKG_NAME").ok();
        let nextest_phase = std::env::var("NEXTEST_TEST_PHASE").ok();
        let nextest_identity = nextest_test_identity(NextestIdentityInput {
            phase: nextest_phase.as_deref(),
            execution_mode: std::env::var("NEXTEST_EXECUTION_MODE").ok().as_deref(),
            binary_id: std::env::var("NEXTEST_BINARY_ID").ok().as_deref(),
            test_name: std::env::var("NEXTEST_TEST_NAME").ok().as_deref(),
            package: package.as_deref(),
            project: overlay.project.as_deref(),
            executable: Path::new(&executable),
            arguments: &rest,
        });
        // Cargo names its test binaries with a metadata hash. Rustdoc runs
        // each doctest through the same runner, from a temporary binary with
        // no hash, and those run unscheduled: a permit per doctest would
        // serialize a crate's doc examples behind half the pool apiece.
        let suite_demand = test_binary_name(Path::new(&executable)).map(|name| {
            crate::scheduler::Demand::test(
                &ledger_name(overlay.project.as_deref(), package.as_deref(), &name),
                test_threads(&rest, std::env::var("RUST_TEST_THREADS").ok().as_deref()),
            )
            .selecting(selection(&rest))
        });
        let demand = nextest_identity
            .as_ref()
            .map_or(suite_demand, |(binary, test)| {
                Some(crate::scheduler::Demand::nextest(binary, test))
            });
        // nextest does not time a listing, so the wait for the run's
        // reservation belongs here rather than in a test's own clock.
        let run_dir = std::env::var_os(RUN_DIR)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        if nextest_phase.as_deref() == Some("list")
            && let Some(dir) = &run_dir
            && let Some(binary) = nextest_binary(
                std::env::var("NEXTEST_BINARY_ID").ok().as_deref(),
                overlay.project.as_deref(),
                package.as_deref(),
                Path::new(&executable),
            )
        {
            await_run_reservation(dir, &binary);
        }
        // A test the run's reservation pays for draws from it instead of the
        // machine, and waits only for the run's own other tests.
        let reserved = run_dir
            .as_deref()
            .filter(|_| nextest_identity.is_some())
            .and_then(|dir| Some((dir.join("pool"), reserved_capacity(dir)?)));
        // Listing a suite starts no tests and costs nothing worth waiting for.
        let permit = demand
            .as_ref()
            .filter(|_| !lists_tests(&rest) && nextest_phase.as_deref() != Some("list"))
            .and_then(|demand| {
                let pool = crate::scheduler::pool()?;
                let permit = if let Some((scope, (cores, memory, per_test))) = reserved {
                    let slice = pool
                        .within_reservation(scope, cores, memory)
                        .guessing_tests_at(per_test);
                    admit_nextest(&slice, demand, "this run's reserved scheduler capacity")
                } else if nextest_identity.is_some() {
                    admit_nextest(pool, demand, "machine-wide scheduler capacity")
                } else {
                    admit_test(pool, demand)
                }?;
                Some((demand, permit))
            });
        let started = std::time::Instant::now();
        let status = command
            .spawn()
            .and_then(|child| {
                crate::scheduler::measure_child(&child);
                wait_following(child, permit.as_ref().map(|(_, permit)| permit))
            })
            .wrap_err_with(|| format!("failed to run {}", Path::new(&executable).display()))?;
        let wall = started.elapsed();
        if let Some((demand, permit)) = permit {
            // A run that exited on its own, failing tests included, ran all
            // the tests it was asked for; one a signal stopped says little
            // about what they cost. A narrowed run is remembered as what it
            // selected, never as the whole suite.
            //
            // A suite this quick cannot keep cores busy long enough to
            // matter, but unrecorded it would ask for half the pool on every
            // run. Weigh it one core; a longer run raises that. Where CPU
            // time cannot be measured nothing could raise it, so nothing is
            // recorded.
            let cores = status
                .code()
                .and_then(|_| crate::scheduler::child_cpu_time())
                .map(|cpu| {
                    if wall < MIN_CPU_SAMPLE {
                        1
                    } else {
                        crate::scheduler::average_cores(cpu, wall)
                    }
                });
            crate::scheduler::record_test_run(demand, &status, cores);
            drop(permit);
        }
        Ok(super::cargo::exit_code(status))
    })();
    Some(result.unwrap_or_else(|error| {
        eprintln!("mbx[error]: failed to run test binary: {error:#}");
        ExitCode::FAILURE
    }))
}

/// A Cargo test binary's name without the metadata hash Cargo appends to it,
/// so its memory history survives the hash changing. `None` for anything
/// without that hash, which is not a binary Cargo built.
fn test_binary_name(executable: &Path) -> Option<String> {
    let stem = executable.file_stem()?.to_str()?;
    let (name, hash) = stem.rsplit_once('-')?;
    (!name.is_empty() && hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| name.to_owned())
}

/// What a test binary's history is remembered under.
///
/// The ledger is shared by every project on the machine, and both package and
/// test names repeat across projects -- `server`, `tests/integration.rs` -- so
/// the repository and the package Cargo is testing are part of the name.
/// Neither a package name nor a binary name can hold a `/`.
fn ledger_name(project: Option<&str>, package: Option<&str>, binary: &str) -> String {
    [project, package, Some(binary)]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// A short name for the Git repository `workspace_root` is in, the same for
/// each of its worktrees and different for any other repository.
///
/// Not the checkout path, which would keep a project's worktrees from sharing
/// what one of them measured: a linked worktree's `.git` file points into the
/// main repository, whose directory every worktree shares. Read from the files
/// rather than asked of `git`, which is not guaranteed to be installed.
/// `None` outside Git, where history falls back to package and binary names.
fn repository_identity(workspace_root: &Path) -> Option<String> {
    use sha2::Digest as _;
    let checkout = workspace_root
        .ancestors()
        .find(|directory| directory.join(".git").exists())?;
    let dot_git = checkout.join(".git");
    let common = if dot_git.is_dir() {
        dot_git
    } else {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let git_dir = checkout.join(pointer.strip_prefix("gitdir:")?.trim());
        match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(common) => git_dir.join(common.trim()),
            // A submodule's directory is its own repository.
            Err(_) => git_dir,
        }
    };
    let common = common.canonicalize().ok()?;
    let digest = sha2::Sha256::digest(common.as_os_str().as_encoded_bytes());
    Some(hex::encode(&digest[..6]))
}

/// The thread count libtest will use, when the command or environment says.
fn test_threads(arguments: &[OsString], environment: Option<&str>) -> Option<u64> {
    let mut arguments = arguments.iter().filter_map(|arg| arg.to_str());
    let mut stated = None;
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }
        if argument == "--test-threads" {
            stated = arguments.next().and_then(|value| value.parse().ok());
        } else if let Some(value) = argument.strip_prefix("--test-threads=") {
            stated = value.parse().ok();
        }
    }
    stated.or_else(|| environment?.parse().ok())
}

/// The tests the harness arguments select, or `None` for the whole suite.
///
/// Arguments that change only how tests run or print are left out, so the same
/// filter with and without `--nocapture` is one selection. libtest runs a test
/// that any filter matches, so neither their order nor repeats matter.
fn selection(arguments: &[OsString]) -> Option<Selection> {
    let all: Vec<String> = arguments
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut selectors = Vec::new();
    let (mut exact, mut ignored) = (false, false);
    let mut arguments = all.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        let (option, value) = match argument.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value)),
            _ => (argument, None),
        };
        match option {
            "--" => selectors.extend(arguments.by_ref().map(|name| format!("run {name}"))),
            "--skip" => {
                let name = value.or_else(|| arguments.next()).unwrap_or_default();
                selectors.push(format!("skip {name}"));
            }
            "--exact" => exact = true,
            "--ignored" | "--include-ignored" => {
                ignored = true;
                selectors.push(option.to_owned());
            }
            // libtest's options that take a value and select nothing.
            "--test-threads" | "--format" | "--logfile" | "--color" | "--shuffle-seed" | "-Z" => {
                if value.is_none() {
                    arguments.next();
                }
            }
            "--nocapture" | "--no-capture" | "--show-output" | "--quiet" | "-q" | "--shuffle"
            | "--report-time" | "--test" => {}
            _ if !argument.starts_with('-') => selectors.push(format!("run {argument}")),
            _ if argument.starts_with("-Z") => {}
            // An option of a newer libtest or another harness can select
            // anything, and its value cannot be told from a name.
            _ => return Some(Selection::new(&all, false)),
        }
    }
    if selectors.is_empty() {
        return None;
    }
    if exact {
        selectors.push("--exact".to_owned());
    }
    selectors.sort_unstable();
    selectors.dedup();
    Some(Selection::new(&selectors, !ignored))
}

fn lists_tests(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .take_while(|arg| arg.as_os_str() != "--")
        .any(|arg| arg == "--list")
}

/// The nextest test this runner invocation is starting, when its environment
/// and arguments identify one.
struct NextestIdentityInput<'a> {
    phase: Option<&'a str>,
    execution_mode: Option<&'a str>,
    binary_id: Option<&'a str>,
    test_name: Option<&'a str>,
    package: Option<&'a str>,
    project: Option<&'a str>,
    executable: &'a Path,
    arguments: &'a [OsString],
}

fn nextest_test_identity(input: NextestIdentityInput<'_>) -> Option<(String, String)> {
    if input.phase == Some("list") || lists_tests(input.arguments) {
        return None;
    }
    let running = input.phase == Some("run")
        || (input.phase.is_none() && input.execution_mode == Some("process-per-test"));
    if !running {
        return None;
    }
    let test = input
        .test_name
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| exact_test_name(input.arguments))?;
    let binary = nextest_binary(
        input.binary_id,
        input.project,
        input.package,
        input.executable,
    )?;
    Some((binary, test))
}

/// What a nextest test binary's history is remembered under.
fn nextest_binary(
    binary_id: Option<&str>,
    project: Option<&str>,
    package: Option<&str>,
    executable: &Path,
) -> Option<String> {
    binary_id
        .filter(|id| !id.is_empty())
        .map(|id| ledger_name(project, None, id))
        .or_else(|| {
            let name = test_binary_name(executable)?;
            Some(ledger_name(project, package, &name))
        })
}

fn exact_test_name(arguments: &[OsString]) -> Option<String> {
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            return None;
        }
        if argument == "--exact" {
            return arguments.next().map(str::to_owned);
        }
        if let Some(name) = argument.strip_prefix("--exact=") {
            return (!name.is_empty()).then(|| name.to_owned());
        }
    }
    None
}

/// How long a nextest test waits for permits before saying so.
const WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(1);

/// Admit one nextest test, saying so on stderr when it has to wait.
///
/// This is the fallback for a run without a reservation (see
/// [`RunReservation`]): nextest starts a test's slow-timeout and
/// terminate-after clocks when it starts this shim, so the wait for permits
/// counts as test time, and nothing a runner can do pauses those clocks. nextest captures the test's stderr
/// and shows it beside a SLOW, TIMEOUT or failure report, so a test killed
/// while it was still queued says so instead of looking like it hung. The
/// notice is printed while the wait is still going, because the kill
/// arrives before admission would have returned.
fn admit_nextest(
    pool: &crate::scheduler::Pool,
    demand: &crate::scheduler::Demand,
    capacity: &str,
) -> Option<crate::scheduler::Permit> {
    let (admitted, wait) = std::sync::mpsc::channel::<()>();
    let started = std::time::Instant::now();
    let permit = std::thread::scope(|scope| {
        scope.spawn(move || {
            // Admission ends the wait by dropping the sender, which disconnects.
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(WAIT_NOTICE)
            {
                eprintln!(
                    "mbx: waiting for {capacity} before starting this test; nextest counts this wait toward its slow-timeout{}",
                    held_by(pool)
                );
            }
        });
        let permit = pool.admit(demand);
        drop(admitted);
        permit
    });
    let waited = started.elapsed();
    if permit.is_some() && waited >= WAIT_NOTICE {
        eprintln!(
            "mbx: test started after waiting {:.1}s for scheduler capacity",
            waited.as_secs_f64()
        );
    }
    permit
}

/// How long a Cargo test binary waits for permits before saying who holds
/// them. Longer than nextest's notice, because nothing times this wait.
const TEST_WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(10);

/// Admit one Cargo test binary. Once it has waited `TEST_WAIT_NOTICE`, say on
/// stderr who holds the pool, so a suite that seems stuck after Cargo prints
/// its `Running` line says what it is waiting for.
fn admit_test(
    pool: &crate::scheduler::Pool,
    demand: &crate::scheduler::Demand,
) -> Option<crate::scheduler::Permit> {
    let (admitted, wait) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                wait.recv_timeout(TEST_WAIT_NOTICE)
            {
                eprintln!(
                    "mbx: this test binary has waited {}s for scheduler capacity{}",
                    TEST_WAIT_NOTICE.as_secs(),
                    held_by(pool)
                );
            }
        });
        let permit = pool.admit(demand);
        drop(admitted);
        permit
    })
}

/// `"; held by ..."` naming the pool's busiest holders, or nothing when the
/// pool cannot be read.
fn held_by(pool: &crate::scheduler::Pool) -> String {
    match pool.holders() {
        Ok(holders) if !holders.is_empty() => format!("; held by {}", describe_holders(&holders)),
        _ => String::new(),
    }
}

/// The first few holders by name and cores, then how many more there are.
fn describe_holders(holders: &[crate::scheduler::Holder]) -> String {
    const SHOWN: usize = 4;
    let mut parts: Vec<String> = holders
        .iter()
        .take(SHOWN)
        .map(|holder| {
            let cores = match holder.cpu {
                1 => "1 core".to_owned(),
                cpu => format!("{cpu} cores"),
            };
            match (holder.name.as_deref(), holder.leases) {
                (Some(name), 1) => format!("{name} ({cores})"),
                (Some(name), leases) => format!("{name} ({leases} at once, {cores})"),
                (None, 1) => format!("a reservation ({cores})"),
                (None, leases) => format!("{leases} reservations ({cores})"),
            }
        })
        .collect();
    if holders.len() > SHOWN {
        parts.push(format!("{} more", holders.len() - SHOWN));
    }
    parts.join(", ")
}

/// Wait for a test binary to exit. On Linux, keep its permit charged for the
/// cores it and the processes it starts keep busy meanwhile; see
/// `crate::elastic`.
fn wait_following(
    mut child: std::process::Child,
    permit: Option<&crate::scheduler::Permit>,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(target_os = "linux")]
    if let Some(permit) = permit {
        let pid = child.id();
        let (finished, done) = std::sync::mpsc::channel::<()>();
        return std::thread::scope(|scope| {
            scope.spawn(move || {
                crate::elastic::follow(permit, || crate::elastic::tree_cpu(pid), &done);
            });
            let status = child.wait();
            drop(finished);
            status
        });
    }
    let _ = permit;
    child.wait()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_wait_notice_names_the_busiest_holders() {
        use crate::scheduler::Holder;
        let holder = |name: Option<&str>, cpu, leases| Holder {
            name: name.map(str::to_owned),
            cpu,
            leases,
        };
        assert_eq!(
            describe_holders(&[
                holder(Some("app [test]"), 8, 1),
                holder(None, 4, 2),
                holder(Some("serde"), 3, 3),
                holder(None, 1, 1),
                holder(Some("syn"), 1, 1),
                holder(Some("quote"), 1, 1),
            ]),
            "app [test] (8 cores), 2 reservations (4 cores), serde (3 at once, 3 cores), a reservation (1 core), 2 more"
        );
    }

    /// A run directory with a live holder that is not this thread.
    fn held_run_directory() -> (tempfile::TempDir, fslock::LockFile) {
        let dir = tempfile::tempdir().unwrap();
        let mut alive = fslock::LockFile::open(&dir.path().join(RUN_ALIVE)).unwrap();
        alive.lock().unwrap();
        (dir, alive)
    }

    #[test]
    fn a_listing_shim_understands_a_holder_from_before_an_upgrade() {
        let (dir, _alive) = held_run_directory();
        std::thread::scope(|scope| {
            let shim = scope.spawn(|| await_run_reservation(dir.path(), "app"));
            let request = dir.path().join(RUN_FIRST_REQUEST);
            let started = std::time::Instant::now();
            while !request.exists() && started.elapsed().as_secs() < 10 {
                std::thread::sleep(RUN_POLL);
            }
            assert_eq!(std::fs::read_to_string(&request).unwrap(), "app");
            // It answers with the grant alone and leaves the request there.
            std::fs::write(dir.path().join(RUN_GRANTED), "4 1024").unwrap();
            shim.join().unwrap();
        });
        assert_eq!(reserved_capacity(dir.path()), Some((4, Some(1024), None)));
    }

    #[test]
    fn a_holder_reads_requests_from_before_and_after_an_upgrade() {
        let (dir, _alive) = held_run_directory();
        for (name, binary) in [
            ("request", "old"),
            ("request-7", "new"),
            // An older shim stages its request under this name.
            ("request.8", "partial"),
        ] {
            std::fs::write(dir.path().join(name), binary).unwrap();
        }
        let mut requests = RunRequests::default();
        requests.collect(dir.path());
        requests.binaries.sort();
        assert_eq!(requests.binaries, ["new", "old"]);
        requests.answer();
        assert!(requests.unanswered.is_empty());
        assert!(!dir.path().join("request-7").exists());
    }

    #[test]
    fn a_larger_binary_grows_the_reservation_before_its_listing_goes_on() {
        let (dir, _alive) = held_run_directory();
        let run = dir.path();
        std::fs::write(run.join(RUN_EACH_BINARY), "").unwrap();
        let pools = tempfile::tempdir().unwrap();
        let pool = crate::scheduler::Pool::new(
            pools.path().to_path_buf(),
            2,
            0,
            crate::config::SchedulerPriority::Normal,
        );
        for (binary, cores) in [("narrow", 1), ("wide", 2)] {
            pool.record_test_history(binary, "case", None, Some(cores))
                .unwrap();
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| hold_run_reservation(&pool, run, 1, &stop));
            await_run_reservation(run, "narrow");
            let narrow = reserved_capacity(run);
            await_run_reservation(run, "wide");
            let wide = reserved_capacity(run);
            let held: u64 = pool.holders().unwrap().iter().map(|held| held.cpu).sum();
            // Before any assertion, which would otherwise leave the scope
            // waiting for the holder.
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(narrow, Some((1, None, None)));
            // A one-core machine has no more to give.
            let most = std::thread::available_parallelism().map_or(1, |count| count.get());
            assert_eq!(wide, Some((most.min(2) as u64, None, None)));
            assert_eq!(held, most.min(2) as u64, "the smaller lease is gone");
        });
    }

    #[test]
    fn a_granted_reservation_grows_only_while_a_listing_waits() {
        let (dir, _alive) = held_run_directory();
        let run = dir.path();
        std::fs::write(run.join(RUN_EACH_BINARY), "").unwrap();
        let pools = tempfile::tempdir().unwrap();
        let pool = crate::scheduler::Pool::new(
            pools.path().to_path_buf(),
            2,
            0,
            crate::config::SchedulerPriority::Normal,
        );
        for (binary, cores) in [("narrow", 1), ("wide", 2)] {
            pool.record_test_history(binary, "case", None, Some(cores))
                .unwrap();
        }
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| hold_run_reservation(&pool, run, 1, &stop));
            await_run_reservation(run, "narrow");
            // It finds the grant and goes on without waiting for an answer.
            let request = run.join(RUN_FIRST_REQUEST);
            std::fs::write(run.join("request.8"), "wide").unwrap();
            std::fs::rename(run.join("request.8"), &request).unwrap();
            let started = std::time::Instant::now();
            while request.exists() && started.elapsed().as_secs() < 10 {
                std::thread::sleep(RUN_POLL);
            }
            let answered = !request.exists();
            let granted = reserved_capacity(run);
            // A shim that waits holds nextest back, so now it can grow.
            await_run_reservation(run, "wide");
            let grown = reserved_capacity(run);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(answered);
            assert_eq!(granted, Some((1, None, None)));
            let most = std::thread::available_parallelism().map_or(1, |count| count.get());
            assert_eq!(grown, Some((most.min(2) as u64, None, None)));
        });
    }

    #[test]
    fn only_nextest_run_holds_a_reservation() {
        assert!(is_nextest_run(&strings(&["nextest", "run"])));
        assert!(is_nextest_run(&strings(&[
            "nextest",
            "r",
            "--no-fail-fast"
        ])));
        assert!(is_nextest_run(&strings(&[
            "--color", "always", "nextest", "run"
        ])));
        assert!(is_nextest_run(&strings(&[
            "nextest",
            "--verbose",
            "run",
            "--",
            "run"
        ])));
        assert!(is_nextest_run(&strings(&[
            "nextest",
            "--profile",
            "ci",
            "--manifest-path",
            "Cargo.toml",
            "run"
        ])));
        assert!(!is_nextest_run(&strings(&["nextest", "--profile", "run"])));
        assert!(!is_nextest_run(&strings(&["nextest", "list"])));
        assert!(!is_nextest_run(&strings(&["nextest"])));
        assert!(!is_nextest_run(&strings(&["test"])));
        assert!(!is_nextest_run(&strings(&["nextest", "list", "--", "run"])));
    }

    #[test]
    fn cargo_test_and_nextest_commands_are_wrapped() {
        assert!(wraps(&strings(&["test"])));
        assert!(wraps(&strings(&["t", "--workspace"])));
        assert!(wraps(&strings(&["nextest", "run"])));
        assert!(wraps(&strings(&["nextest", "r"])));
        assert!(wraps(&strings(&["nextest", "list"])));
        assert!(wraps(&strings(&["--color", "always", "test"])));
        assert!(wraps(&strings(&["test", "--", "--config"])));
        assert!(!wraps(&strings(&["build"])));
        assert!(!wraps(&strings(&["run", "--", "test"])));
        assert!(!wraps(&strings(&["test", "--no-run"])));
        assert!(!wraps(&strings(&["nextest", "run", "--no-run"])));
        assert!(!wraps(&strings(&["+nightly", "test"])));
        assert!(!wraps(&strings(&["test", "--config", "a.toml"])));
        assert!(!wraps(&strings(&["test", "--config=a.toml"])));
        assert!(!wraps(&strings(&["-C", "other", "test"])));
        assert!(!wraps(&strings(&["-Cother", "test"])));
        assert!(!wraps(&strings(&["--directory", "other", "test"])));
        assert!(!wraps(&strings(&["--directory=other", "test"])));
    }

    #[test]
    fn nextest_identity_uses_phase_environment_and_exact_filter() {
        let executable = Path::new("target/debug/deps/mbx-0123456789abcdef");
        let args = os(&["--exact", "suite::case", "--nocapture"]);
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: Some("run"),
                execution_mode: Some("process-per-test"),
                binary_id: Some("mbx::integration"),
                test_name: Some("suite::case"),
                package: Some("mbx"),
                project: Some("ab12"),
                executable,
                arguments: &args,
            }),
            Some(("ab12/mbx::integration".into(), "suite::case".into()))
        );
        let args = os(&["--exact=suite::case", "--nocapture"]);
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: None,
                execution_mode: Some("process-per-test"),
                binary_id: None,
                test_name: None,
                package: Some("mbx"),
                project: Some("ab12"),
                executable,
                arguments: &args,
            }),
            Some(("ab12/mbx/mbx".into(), "suite::case".into()))
        );
        let args = os(&["--exact", "suite::case"]);
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: Some("run"),
                execution_mode: None,
                binary_id: Some("mbx"),
                test_name: None,
                package: None,
                project: None,
                executable,
                arguments: &args,
            }),
            Some(("mbx".into(), "suite::case".into()))
        );
    }

    #[test]
    fn nextest_listing_and_unknown_runs_have_no_test_identity() {
        let executable = Path::new("target/debug/deps/mbx-0123456789abcdef");
        let args = os(&["--exact", "suite::case"]);
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: Some("list"),
                execution_mode: Some("process-per-test"),
                binary_id: Some("mbx"),
                test_name: Some("suite::case"),
                package: None,
                project: None,
                executable,
                arguments: &args,
            }),
            None
        );
        let list_args = os(&["--list"]);
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: Some("run"),
                execution_mode: None,
                binary_id: Some("mbx"),
                test_name: Some("suite::case"),
                package: None,
                project: None,
                executable,
                arguments: &list_args,
            }),
            None
        );
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: None,
                execution_mode: None,
                binary_id: Some("mbx"),
                test_name: Some("suite::case"),
                package: None,
                project: None,
                executable,
                arguments: &args,
            }),
            None
        );
        let doctest = Path::new("doctest-temp");
        assert_eq!(
            nextest_test_identity(NextestIdentityInput {
                phase: Some("run"),
                execution_mode: None,
                binary_id: None,
                test_name: None,
                package: None,
                project: None,
                executable: doctest,
                arguments: &args,
            }),
            None
        );
    }

    #[test]
    fn only_hashed_cargo_binaries_are_test_binaries() {
        assert_eq!(
            test_binary_name(Path::new("target/debug/deps/mbx-0123456789abcdef")).as_deref(),
            Some("mbx")
        );
        assert_eq!(
            test_binary_name(Path::new("deps/cache_tests-fedcba9876543210.exe")).as_deref(),
            Some("cache_tests")
        );
        assert_eq!(test_binary_name(Path::new("deps/my-tool")), None);
        assert_eq!(test_binary_name(Path::new("deps/-0123456789abcdef")), None);
        // Rustdoc's doctest binaries.
        assert_eq!(
            test_binary_name(Path::new("/tmp/rustdoctestAbC/rust_out")),
            None
        );
    }

    #[test]
    fn history_is_kept_per_repository_and_package() {
        assert_eq!(
            ledger_name(Some("ab12"), Some("parser"), "it"),
            "ab12/parser/it"
        );
        assert_ne!(
            ledger_name(Some("ab12"), Some("server"), "it"),
            ledger_name(Some("cd34"), Some("server"), "it")
        );
        assert_eq!(ledger_name(None, Some("parser"), "it"), "parser/it");
        assert_eq!(ledger_name(None, None, "it"), "it");
        assert_eq!(ledger_name(Some(""), Some(""), "it"), "it");
    }

    #[test]
    fn worktrees_share_a_repository_identity_and_other_repositories_do_not() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(main.join("crates/app")).unwrap();
        std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        // Linked worktrees, pointing into the main repository relatively
        // from one checkout and absolutely from another.
        let feature = root.path().join("feature");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(
            feature.join(".git"),
            "gitdir: ../main/.git/worktrees/feature\n",
        )
        .unwrap();
        let other_feature = root.path().join("other-feature");
        std::fs::create_dir_all(&other_feature).unwrap();
        std::fs::write(
            other_feature.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/feature").display()
            ),
        )
        .unwrap();
        let unrelated = root.path().join("unrelated");
        std::fs::create_dir_all(unrelated.join(".git")).unwrap();

        let identity = repository_identity(&main).expect("a repository has an identity");
        assert_eq!(identity.len(), 12);
        assert_eq!(
            repository_identity(&main.join("crates/app")),
            Some(identity.clone())
        );
        assert_eq!(repository_identity(&feature), Some(identity.clone()));
        assert_eq!(repository_identity(&other_feature), Some(identity.clone()));
        assert_ne!(repository_identity(&unrelated), Some(identity));
    }

    #[test]
    fn thread_counts_come_from_arguments_before_the_environment() {
        assert_eq!(test_threads(&os(&[]), None), None);
        assert_eq!(test_threads(&os(&[]), Some("3")), Some(3));
        assert_eq!(
            test_threads(&os(&["--test-threads", "2"]), Some("3")),
            Some(2)
        );
        assert_eq!(test_threads(&os(&["--test-threads=5"]), None), Some(5));
        assert_eq!(test_threads(&os(&["--", "--test-threads=5"]), None), None);
        assert_eq!(test_threads(&os(&[]), Some("many")), None);
    }

    #[test]
    fn narrowed_runs_are_recognised() {
        let selection = |args: &[&str]| selection(&os(args));
        for whole in [
            &[][..],
            &["--test-threads", "4", "--nocapture"],
            &["--test-threads=4", "--format=json", "-q"],
            &["--format", "json", "--show-output"],
            &["--exact"],
        ] {
            assert_eq!(selection(whole), None, "{whole:?}");
        }
        for part in [
            &["parser"][..],
            &["--exact", "parser::tokens"],
            &["--skip", "slow"],
            &["--skip=slow"],
            &["--", "parser"],
        ] {
            assert!(selection(part).unwrap().within_suite(), "{part:?}");
        }
        // A complete run leaves these out, or nothing is known about them.
        for other in [
            &["--ignored"][..],
            &["--include-ignored"],
            &["parser", "--ignored"],
            &["--sample-size", "10"],
        ] {
            assert!(!selection(other).unwrap().within_suite(), "{other:?}");
        }
    }

    #[test]
    fn a_selection_is_the_tests_it_runs() {
        let selection = |args: &[&str]| selection(&os(args));
        for (left, right) in [
            (&["a", "b"][..], &["b", "a", "a"][..]),
            (&["a"], &["--nocapture", "a", "--test-threads", "2"]),
            (&["a"], &["--", "a"]),
            (&["--skip", "a"], &["--skip=a"]),
        ] {
            assert_eq!(selection(left), selection(right), "{left:?} {right:?}");
        }
        let different = [
            &["a"][..],
            &["b"],
            &["a", "b"],
            &["a b"],
            &["--exact", "a"],
            &["--skip", "a"],
            &["--ignored", "a"],
            &["--include-ignored", "a"],
            &["a", "--skip", "b"],
            &["--other", "a"],
        ];
        for (index, left) in different.iter().enumerate() {
            for right in &different[index + 1..] {
                assert_ne!(selection(left), selection(right), "{left:?} {right:?}");
            }
        }
    }

    #[test]
    fn listing_is_recognised() {
        assert!(lists_tests(&os(&["--list", "--format", "terse"])));
        assert!(!lists_tests(&os(&["--exact", "list"])));
    }

    #[test]
    fn nested_shims_are_recognised_by_name() {
        assert!(is_shim(Path::new("/tmp/mbx-session-x/mbx-test-runner")));
        assert!(is_shim(Path::new("mbx-test-runner.exe")));
        assert!(!is_shim(Path::new("/usr/bin/qemu-aarch64")));
    }
}
