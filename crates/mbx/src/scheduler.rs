//! Machine-wide scheduling of real compiler processes.
//!
//! Cargo plans one build at a time: three simultaneous worktree builds each
//! believe they own the machine and multiply `-j`. The shims sit in front of
//! every expensive process across all of those builds at once, so this module
//! coordinates what Cargo cannot -- a permit pool under the cache directory
//! that real compilations draw from. Cache hits never touch it, and Cargo
//! keeps its own dependency scheduling; only the processes that actually cost
//! CPU and memory wait their turn. With `scheduler.tests`, the test binaries
//! `cargo test` and `cargo nextest` run draw from the same pool (see
//! `cli::test_runner`).
//!
//! The pool is a directory of *lease* files, one per admitted compilation,
//! each held under an OS file lock for the life of the compile. The kernel
//! releases those locks when their holder dies, so a killed shim can never
//! leak capacity; a lease whose lock can be taken is stale and is reclaimed
//! by the next admission scan. Admission itself serializes on one registrar
//! lock, held only long enough to scan and grant.
//!
//! CPU cores and predicted memory bytes are independent budgets. A request
//! must fit both, with an empty-scope exception on each dimension so oversize
//! work can make progress. Peak-RSS history supplies the memory prediction;
//! unmeasured work keeps the original permit-based memory guess. The legacy
//! weight and permit size remain in records for older wrappers.
//!
//! Concurrent sessions may be configured with different capacities; each
//! enforces its own bound against the same leases, so the loosest
//! configuration wins and nothing deadlocks. Every failure here degrades to
//! compiling without a permit -- the pool is a courtesy, never a dependency.
//!
//! This sits above Cargo's jobserver rather than beside it. A shim waiting
//! for a permit is holding the implicit jobserver token Cargo gave it, so the
//! two systems do hold each other's resources -- but they cannot deadlock,
//! because rustc never needs a *second* token to finish: it keeps the
//! implicit one and falls back to compiling its codegen units on fewer
//! threads. The worst case is a permit holder running single-threaded, which
//! costs time and always ends.
//!
//! Beside the pool live the *flights*: one lock per invocation identity, so
//! concurrent builds that reach the same compilation deduplicate it instead
//! of merely pacing it -- see [`Flight`]. The lock ordering between the two
//! is fixed and acyclic: a flight is joined before its permit is requested,
//! never around the other way, and a waiter blocked on a flight holds no
//! permit.

#[path = "scheduler_accuracy.rs"]
mod accuracy;
#[path = "scheduler_decisions.rs"]
mod decisions;
#[path = "scheduler_memory.rs"]
mod memory;
#[path = "scheduler_suites.rs"]
mod suites;
pub(crate) use suites::Selection;

use crate::config::{Config, SchedulerPriority};
use jdx_err::{Context, Result};
use log::debug;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Directory under the cache root holding the pool.
const SCHEDULER_DIR: &str = "scheduler";
/// Subdirectory holding one locked lease file per admitted compilation.
const LEASES_DIR: &str = "leases";
const WAITERS_DIR: &str = "waiters";
/// Subdirectory holding what each running test's lease is charged for now,
/// one file per lease, named after it. Kept out of `leases`, where a file
/// nobody holds a lock on is a dead holder's lease.
const CHARGES_DIR: &str = "charges";
/// How long a charge counts without being written again. Its follower writes
/// it every second, so one it can no longer write -- a failed write, a stuck
/// or dead follower -- lapses, and the lease counts its full grant again.
const CHARGE_LAPSE: Duration = Duration::from_secs(10);
/// How far ahead of the clock a charge may be dated and still count, for a
/// file system whose clock runs a little ahead. A charge counts for at most
/// `CHARGE_LAPSE` after it was written, however it is dated within this.
const CHARGE_SKEW: Duration = Duration::from_secs(1);
/// Subdirectory holding one locked flight file per compiling invocation.
const INFLIGHT_DIR: &str = "inflight";
/// Registrar lock serializing admission scans.
const POOL_LOCK: &str = "pool.lock";
/// Stamp a waiting normal-priority build touches so low-priority builds yield.
const PRIORITY_WAIT_STAMP: &str = "priority-wait";
const PRIORITY_DOMAINS_DIR: &str = "priority-domains";
/// Ledger of peak compiler RSS by crate name.
const LEDGER_FILE: &str = "memory.json";
/// Lock serializing ledger updates.
const LEDGER_LOCK: &str = "memory.lock";
/// Per-test history, kept apart from the shared suite ledger.
const TEST_HISTORY_DIR: &str = "tests";
/// Magic and version for the compact per-test history format.
const TEST_HISTORY_MAGIC: &[u8; 8] = b"mbxtest\x01";
/// Bytes in a per-test history header.
const TEST_HISTORY_HEADER_LEN: u64 = 32;
/// Bytes in one per-test history record.
const TEST_HISTORY_RECORD_LEN: u64 = 24;
/// Lock serializing per-test history updates, for every binary at once.
///
/// One lock rather than one per history file, because a lock file can never
/// be removed safely: a writer already waiting on the removed file would lock
/// it while a newcomer locks its replacement. Writes are rare -- a test's
/// history changes only when a measurement exceeds it -- so they can share.
const TEST_HISTORY_LOCK: &str = "tests.lock";

/// Where the pool lives; empty means the session turned scheduling off.
pub(crate) const SCHED_DIR_ENV: &str = "MBX_SCHED_DIR";
/// Keep scheduler shims off for work already covered by an outer reservation.
///
/// A nested `mbx` command otherwise constructs a new session and re-resolves
/// configuration, which would replace an inherited empty `MBX_SCHED_DIR`.
pub(crate) const SCHED_DISABLE_ENV: &str = "MBX_SCHED_DISABLE";

/// Whether an enclosing reservation, such as `mbx reserve`, already pays for
/// this process's work, so nothing it does on a Cargo command's behalf should
/// take capacity of its own. The marker is trusted whatever its value.
pub(crate) fn covered_by_enclosing_reservation() -> bool {
    std::env::var_os(SCHED_DISABLE_ENV).is_some()
}
/// Machine-wide CPU budget after reserving cores for other work.
pub(crate) const SCHED_SLOTS_ENV: &str = "MBX_SCHED_SLOTS";
/// Configured CPU count before reserve_cpus, for the local CPU ceiling.
const SCHED_CPUS_ENV: &str = "MBX_SCHED_CPUS";
/// Exact memory budget, independent of legacy permit rounding.
const SCHED_MEMORY_BYTES_ENV: &str = "MBX_SCHED_MEMORY_BYTES";
/// `1` when the memory budget is the machine default rather than configured.
const SCHED_MEMORY_DEFAULT_ENV: &str = "MBX_SCHED_MEMORY_DEFAULT";
/// Legacy memory share; zero disables memory predictions.
pub(crate) const SCHED_SLOT_BYTES_ENV: &str = "MBX_SCHED_SLOT_BYTES";
/// Permit priority of this build's compilations.
pub(crate) const SCHED_PRIORITY_ENV: &str = "MBX_SCHED_PRIORITY";
/// Identity shared by every compiler shim in one Cargo build.
const SCHED_PRESSURE_ENV: &str = "MBX_SCHED_PRESSURE";
/// The session's resolved events gate, including workspace overrides.
const SCHED_EVENTS_ENV: &str = "MBX_SCHED_EVENTS";
const SCHED_BUILD_ID_ENV: &str = "MBX_SCHED_BUILD_ID";
/// Whether compiler supervision may move compilers into their own cgroups.
const SCHED_SUSPEND_ENV: &str = "MBX_SCHED_SUSPEND";
/// Names the build whose permit an ancestor compiler process already holds.
/// A wrapper such as `cargo-llvm-cov` can run another `mbx-rustc` beneath the
/// one that holds a permit; asking for a second permit there deadlocks once
/// every slot is held by a parent waiting on its own child.
const SCHED_PERMIT_HELD_ENV: &str = "MBX_SCHED_PERMIT_HELD";
/// Most CPU cores one Cargo build may hold at once.
const SCHED_BUILD_SLOTS_ENV: &str = "MBX_SCHED_BUILD_SLOTS";

/// Schema version of one lease record.
const LEASE_VERSION: u8 = 1;
/// Schema version of one flight record.
const FLIGHT_VERSION: u8 = 1;
/// Largest prediction one finished compilation leaves behind for the next.
///
/// A payload is one crate's input list, tens of kilobytes for anything real;
/// this cap is not a budget but a refusal to persist something that has
/// plainly stopped being that.
const MAX_FLIGHT_PAYLOAD: usize = 4 * 1024 * 1024;
/// Schema version of the peak-RSS ledger.
const LEDGER_VERSION: u8 = 1;
/// Most crates the ledger retains; the smallest are dropped first.
const MAX_LEDGER_ENTRIES: usize = 1024;

/// A compile shorter than this is too brief for its CPU time over its wall
/// time to say how many cores it keeps busy: process start-up and the final
/// write dominate it.
const MIN_COMPILER_CPU_SAMPLE: Duration = Duration::from_secs(2);
/// Link measurements the window keeps, newest last.
///
/// Small on purpose: it stands for what *this* machine's links cost lately,
/// and a window long enough to remember a toolchain ago would keep quoting a
/// number nothing here produces any more.
const MAX_LINK_SAMPLES: usize = 16;
/// Trust threshold used only by the independent old-reader test reference.
#[cfg(test)]
const MIN_LINK_SAMPLES: usize = 3;
/// Permits a native link costs before it has ever been measured.
///
/// Links are the out-of-memory class -- rust-lang/cargo#12912 is about little
/// else -- so they start heavy rather than waiting for history to say so.
const LINK_WEIGHT: u64 = 2;
/// Permits an unmeasured test starts with when memory scheduling is on.
///
/// Tests can allocate most of their working set at runtime, so allowing many
/// cold tests to start together can exhaust memory before history is learned.
const UNMEASURED_TEST_WEIGHT: u64 = 2;
/// How old a history file's timestamp may get before a reader refreshes it.
///
/// History is written only when a measurement rises, so a binary whose tests
/// run every day at the same cost would otherwise look unused to `mbx gc`.
/// Refreshing at most once a day keeps that one metadata write per binary
/// per day, rather than one per test.
const TEST_HISTORY_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
/// Most test names retained for one nextest binary.
const MAX_TEST_HISTORY_ENTRIES: usize = 16_384;
/// First delay after a refused admission.
const POLL_INITIAL: Duration = Duration::from_millis(2);
/// Longest delay between admission attempts of a request with nothing older
/// in its way.
///
/// A permit is released the instant its compiler exits, and this bounds how
/// long a core then sits idle with that request queued for it when nothing
/// else prompts an attempt. Kept short for that reason.
///
/// A short queue can afford every request attempting at this rate, and that
/// is all there was once. Waking waiters on the release itself -- watching
/// the leases directory, so the wait ends when a lease disappears -- was
/// built and measured on one build and did not pay. Measured on hk, with
/// permits deliberately scarce so the pool really was the constraint:
///
/// - at the default permit count, the whole build spends 0.2 s waiting for
///   permits across ten admissions, so nothing was worth reaching for;
/// - at two permits, where admissions wait 1100 s in aggregate, cutting this
///   interval by twelve and a half times -- to 2 ms, past what any wake could
///   save -- moved the build from 62.5 s to 63.0 s, and the aggregate wait
///   from 1105 s to 1073 s. Both are inside the run-to-run spread.
///
/// With one build that aggregate wait is capacity that genuinely was not
/// free: waiters poll at independent jittered phases, so a released permit is
/// found by whichever of them wakes first.
///
/// A long queue is different, and that measurement did not have one. An
/// attempt holds the registrar lock while it reads leases and queue records,
/// and read every record in the queue: 8 microseconds each, so 2 ms with 250
/// queued. Eight builds at once queue about that many, and their attempts
/// then keep the lock held all the time, while only the few requests at the
/// front can be admitted. Those wait their turn for the lock behind the rest.
/// Measured with 256 requests for 56 ms of work each contending for 32
/// permits: the lock was held 99% of the time, an attempt waited half a
/// second for it, and 7 permits were in use on average. So a queued request
/// no longer attempts at this rate; see `Pacing`, which with the same load
/// keeps 30 in use.
const POLL_MAX: Duration = Duration::from_millis(25);
/// How many older requests in its way a waiting request counts. With fewer it
/// is near the front and watches for releases; with this many it stops
/// counting and sleeps until the one that many places ahead leaves.
const QUEUE_FRONT: usize = 8;
/// How long a request with `QUEUE_FRONT` requests in its way goes without
/// attempting, for each request in the queue: a quarter of a second with 64
/// queued, a second with 250, and each wait up to half as long again so
/// that requests do not all come back together. It is woken when its turn
/// nears, so this only bounds what that wake cannot report: a pass that has
/// become safe while the requests in its way stay where they are, or older
/// requests that stopped being in its way because their own build or
/// container filled up.
/// Scaling by the length of the queue keeps the attempts it makes on this
/// timer, each of which lists all of it, near 200 a second however long it
/// gets. With six queued or fewer it is `POLL_MAX`.
const POLL_QUEUED: Duration = Duration::from_millis(4);
/// Longest `POLL_QUEUED` grows to, which makes the longest wait twelve
/// seconds. A waiting request also owes a progress notice every minute,
/// which it can only send between waits.
const POLL_QUEUED_MAX: Duration = Duration::from_secs(8);
/// How many queued requests it takes to halve how often one far back looks
/// whether the requests in its way are still queued.
const QUEUE_DEPTH: u32 = 64;
/// How many of the requests far back that might pass attempt, on average,
/// when a lease is released; see `Outlook::passes`. Every one of them
/// attempting finds the most passes, and is what a queue no longer than
/// this does. A long one gets by with a few: measured with eight requests
/// for more memory than was free at the front and requests that could pass
/// them behind, 3 and 48 of 200 found the same number of passes, while 6 of
/// 40 found three fifths and 12 of 40 three quarters of what all 40 did.
/// Each attempt holds the registrar lock for a third of a millisecond, so
/// this many for every release leaves the lock free half the time at 200
/// releases a second, which sixteen builds at once pass only in their
/// busiest seconds.
const QUEUE_PASSES: u32 = 8;
/// How often a request near the front of the queue lists the leases
/// directory to see whether leases were released.
const RELEASE_WATCH: Duration = POLL_INITIAL;
/// Older requests one decision reads first; it reads twice as many each time
/// they do not settle it.
const QUEUE_READ: usize = 4;
/// First delay before a queued request is offered to its spill target again.
const SPILL_RETRY_INITIAL: Duration = Duration::from_millis(250);
/// Longest delay between such offers. An offer costs a round trip to another
/// machine, so a request that keeps being declined asks less and less often.
const SPILL_RETRY_MAX: Duration = Duration::from_secs(2);
/// A request that another machine could take is offered there before it
/// takes a local slot that would leave less than this share of the machine's
/// cores free: a quarter, for compilations that cannot run elsewhere, such as
/// links and incremental compilations.
const OFFLOAD_RESERVE_DIVISOR: u64 = 4;
/// How recently the stamp must have been touched to hold low priority back.
const PRIORITY_WAIT_FRESHNESS: Duration = Duration::from_secs(2);
/// How often one waiter refreshes that stamp, well inside its freshness.
const PRIORITY_STAMP_INTERVAL: Duration = Duration::from_millis(500);
/// How often a blocked compilation reports its wait status.
const SLOW_WAIT_NOTICE: Duration = Duration::from_secs(60);
/// How long a reservation holds a compilation back before it says so.
const RESERVATION_NOTICE: Duration = Duration::from_secs(10);
/// Why a second copy of an unmeasured program waits, as reported.
const FIRST_LINK_GATE: &str = "first-link-measurement";

/// How long the available-memory gate may defer one compilation.
///
/// The gate exists to avoid piling predicted-heavy work onto a machine that is
/// already short, but a machine that stays short must not starve a build
/// forever: past this deadline the permit arithmetic alone decides.
const GATE_DEADLINE: Duration = Duration::from_secs(120);

/// The lease this process was granted most recently in each pool; see
/// `relocate_lease`.
static LAST_GRANT: std::sync::Mutex<BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Distinguishes leases created by one process, which may hold several.
static LEASE_NONCE: AtomicU64 = AtomicU64::new(0);

fn next_lease_nonce() -> u64 {
    LEASE_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// Names tried before giving up on finding an unused one.
///
/// A collision needs two processes to draw the same token, so one retry
/// already makes it vanishingly unlikely; the rest are for the pathological
/// case where the token source is not what it claims to be.
const LEASE_NAME_ATTEMPTS: usize = 8;

/// A token drawn once, distinguishing this process from one that shares its
/// pid in another namespace.
fn process_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| crate::util::random_string(8))
}

/// What one compilation, test suite, or nextest test asks the pool for.
pub(crate) struct Demand {
    /// Demand name, also keying compiler and suite history.
    name: String,
    /// Whether the invocation links a native program.
    links: bool,
    /// Whether that link is an executable other than a libtest harness, which
    /// is not charged below the link floor on the strength of other links.
    executable: bool,
    /// Cargo's build scripts share one crate name across packages.
    build_script: bool,
    /// Permits the process's threads need whatever its memory, or `None` for
    /// half the pool: a test harness sized to the machine that has not said
    /// how many threads it will really use.
    threads: Option<u64>,
    /// Whether the ledger's record of cores this process kept busy replaces
    /// `threads`, which test binaries state loosely or not at all. A compiler
    /// starts at one thread and is charged more once it has been measured
    /// keeping more busy; see [`Demand::cpu_key`].
    learns_cpu: bool,
    /// The code-generation settings of a link, which key its window of recent
    /// measurements: a release link's peaks must not stand in for a dev
    /// link that has none of its own yet.
    profile: Option<String>,
    /// A nextest test whose measurements belong in its separate history file.
    per_test: Option<TestIdentity>,
    /// The tests a `cargo test` binary was narrowed to; `None` for its suite.
    selection: Option<Selection>,
    /// The most tests a `cargo test` binary runs at once.
    width: u64,
    compile_mode: Option<String>,
    /// Another wrapper may have returned a cache hit without running rustc.
    count_compile_samples: bool,
    observation: std::cell::Cell<Option<accuracy::Admission>>,
    /// Refreshed while waiting, then retained for completion calibration.
    memory_features: std::cell::Cell<Option<memory::Features>>,
    /// Frozen only for sibling-sourced admissions; never own-window features.
    sibling_features: std::cell::Cell<Option<memory::Features>>,
}

#[derive(Debug, Clone)]
struct TestIdentity {
    binary: String,
    test: String,
    /// What history said about this test when it was planned, so a finished
    /// test whose measurements raise nothing records without taking the
    /// history lock or reading the file again. `None` until planned.
    known: std::cell::Cell<Option<TestMeasurement>>,
}

impl Demand {
    pub(crate) fn new(name: &str, links: bool) -> Self {
        Self {
            name: name.to_string(),
            links,
            executable: false,
            build_script: false,
            threads: Some(1),
            learns_cpu: false,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: None,
            selection: None,
            width: 1,
        }
    }

    /// Remember links by code-generation profile and non-links by compile mode.
    ///
    /// A release build with fat LTO and one codegen unit peaks several times
    /// higher than a dev link of the same binary, and the ledger never lowers
    /// a recorded peak, so without this one release build would charge every
    /// later dev link its memory. Read from the rustc flags rather than the
    /// profile name, since a custom profile inherits from `release`.
    pub(crate) fn with_link_profile(mut self, arguments: &[std::ffi::OsString]) -> Self {
        if self.links {
            self.executable = builds_executable(arguments);
            self.build_script = crate::rustc::compiler_unit_kind(arguments, &self.name).as_deref()
                == Some("build-script");
            let profile = link_profile(arguments);
            // A library can share its program's crate name, and its peak says
            // nothing about the program's. A harness stays with its crate.
            let library = !self.executable && !arguments.iter().any(|arg| arg == "--test");
            let kind = if library { " (library)" } else { "" };
            self.name = format!("{}{kind} [{profile}]", self.name);
            self.profile = Some(profile);
        } else {
            self.compile_mode = Some(format!(
                "{} [compile {}]",
                self.name,
                compile_profile(arguments)
            ));
        }
        self
    }

    /// Build the mode from the effective compiler flags, including a private
    /// flag appended by mbx after argument parsing. Wrapper RSS can raise a
    /// peak, but cannot establish a successful real-compiler sample.
    pub(crate) fn with_compiler_execution(
        mut self,
        arguments: &[std::ffi::OsString],
        appended_flag: Option<&std::ffi::OsStr>,
        wrapped: bool,
        clippy: bool,
    ) -> Self {
        let mut effective = arguments.to_vec();
        effective.extend(appended_flag.map(std::ffi::OsStr::to_os_string));
        self.count_compile_samples = !wrapped;
        let mut demand = self.with_link_profile(&effective);
        // Clippy runs lint passes a plain check does not, so it learns its own
        // estimate rather than borrowing one from `cargo check`.
        if clippy && demand.compile_mode.is_some() {
            demand.compile_mode = Some(format!(
                "{} [compile clippy {}]",
                demand.name,
                compile_profile(&effective)
            ));
        }
        demand
    }

    /// The history key of an executable whose link charge, from `source`, is
    /// still a guess: only one copy of it runs until one has been measured.
    /// Concurrent builds of one program would otherwise all be admitted on
    /// the same low guess. `None` for a build script.
    /// What a link's outcome says about its program: `Some(false)` when the
    /// compile failed, perhaps before reaching the linker. A harness shares
    /// its program's history, so its failure counts too.
    fn link_outcome(&self, linked: bool) -> Option<bool> {
        if linked {
            Some(true)
        } else {
            (!self.build_script && !self.name.contains(" (library) [")).then_some(false)
        }
    }

    fn unmeasured_program(&self, source: &str) -> Option<String> {
        (self.executable && matches!(source, "link-window" | "link-floor") && !self.build_script)
            .then(|| ledger_key(&self.name, true))
    }

    /// What a compiler's measured cores are remembered under: its compile
    /// mode, or for a link its link profile. `None` for a test binary, which
    /// is remembered under its name instead.
    ///
    /// rustc compiles a crate's codegen units on as many threads as Cargo's
    /// jobserver hands it, and each build has a jobserver of its own, so one
    /// large crate can keep many cores busy while the pool counts one.
    fn cpu_key(&self) -> Option<String> {
        if self.learns_cpu {
            return None;
        }
        match &self.compile_mode {
            Some(mode) => Some(mode.clone()),
            None => self.links.then(|| ledger_key(&self.name, true)),
        }
    }

    #[cfg(test)]
    pub(crate) fn compile_mode_key(&self) -> Option<&str> {
        self.compile_mode.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn counts_compile_samples(&self) -> bool {
        self.count_compile_samples
    }

    /// A test binary, remembered apart from the crate that compiled it.
    ///
    /// Half the pool by default rather than all of it. libtest starts a
    /// thread per CPU, but most suites spend much of their time waiting, and
    /// a demand for the whole pool is admitted only once the pool is idle --
    /// which a stream of other builds' compilations can postpone
    /// indefinitely. Half still keeps two suites from each running at full
    /// width beside a third build's compiles.
    ///
    /// A binary run with a stated thread count is remembered apart from the
    /// same binary at its default width: the two keep different numbers of
    /// cores busy.
    pub(crate) fn test(name: &str, threads: Option<u64>) -> Self {
        Self {
            // The suffix cannot collide with a crate name, for the reason
            // `ledger_key` gives.
            name: match threads {
                Some(threads) => format!("{name} [test, {threads} threads]"),
                None => format!("{name} [test]"),
            },
            links: false,
            executable: false,
            build_script: false,
            threads,
            learns_cpu: true,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: None,
            selection: None,
            width: threads
                .or_else(|| {
                    // What libtest itself defaults to.
                    std::thread::available_parallelism()
                        .ok()
                        .map(|threads| threads.get() as u64)
                })
                .unwrap_or(1)
                .max(1),
        }
    }

    /// One nextest test, remembered apart from its binary's other tests.
    pub(crate) fn nextest(binary: &str, test: &str) -> Self {
        Self {
            name: format!("{binary} {test} [nextest]"),
            links: false,
            executable: false,
            build_script: false,
            threads: Some(1),
            learns_cpu: true,
            profile: None,
            compile_mode: None,
            count_compile_samples: true,
            observation: std::cell::Cell::new(None),
            memory_features: std::cell::Cell::new(None),
            sibling_features: std::cell::Cell::new(None),
            per_test: Some(TestIdentity {
                binary: binary.to_owned(),
                test: test.to_owned(),
                known: std::cell::Cell::new(None),
            }),
            selection: None,
            width: 1,
        }
    }

    /// Plan and remember this `cargo test` binary as only the tests its
    /// arguments select, when they narrow it.
    pub(crate) fn selecting(mut self, selection: Option<Selection>) -> Self {
        self.selection = selection;
        self
    }
}

/// One admitted compilation's capacity, released on drop or process death.
pub(crate) struct Permit {
    /// Taken before the file is removed. Windows refuses to delete a file
    /// anyone still holds open, so closing the handle -- not merely unlocking
    /// it -- is what lets the lease go away rather than accumulate.
    lock: Option<fslock::LockFile>,
    path: PathBuf,
    /// The build whose permit this is, when children should be told so.
    held_for_build: Option<String>,
    /// The cores this permit was admitted for; `None` for a waiter's record.
    granted_cpu: Option<u64>,
}

/// Leases of one name, and the cores they are charged for together.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Holder {
    /// The demand's name, or `None` for a reservation, which has none.
    pub(crate) name: Option<String>,
    pub(crate) cpu: u64,
    pub(crate) leases: usize,
}

impl Permit {
    /// The cores this permit was admitted for, which `charge_cpu` never
    /// exceeds.
    pub(crate) fn granted_cpu(&self) -> Option<u64> {
        self.granted_cpu
    }

    /// Charge this permit for `cpu` cores from now on, never more than it was
    /// admitted for. Its memory charge stays as admitted.
    ///
    /// A running test that keeps fewer cores busy than it was admitted for
    /// gives the rest back this way, and takes them again when it needs them.
    /// One that keeps none busy, such as a test waiting on a lock, gives back
    /// all of them.
    /// The lease record is never rewritten: the charge goes in a file of its
    /// own, replaced whole by a rename, so a scan reads either the old charge
    /// or the new one. A charge below the grant lapses unless it is written
    /// again within `CHARGE_LAPSE`, so one that can no longer be written gives
    /// way to the full grant. When the charge cannot be written, it is also
    /// removed, which restores the full grant at once.
    pub(crate) fn charge_cpu(&self, cpu: u64) -> Result<()> {
        let granted = self
            .granted_cpu
            .ok_or_else(|| jdx_err::err!("only an admitted permit can be charged"))?;
        let cpu = cpu.min(granted.max(1));
        let (charge, staged) = charge_paths(&self.path)
            .ok_or_else(|| jdx_err::err!("{} is not in a pool", self.path.display()))?;
        if cpu == granted.max(1) {
            // No charge is the full grant.
            return match std::fs::remove_file(&charge) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error).wrap_err_with(|| format!("failed to remove {}", charge.display()))
                }
                _ => Ok(()),
            };
        }
        let written = charge
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&staged, cpu.to_string()))
            .and_then(|()| std::fs::rename(&staged, &charge));
        written.or_else(|error| {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(&charge);
            Err(error).wrap_err_with(|| format!("failed to write {}", charge.display()))
        })
    }

    /// Tell a compiler this permit pays for that it need not ask for another.
    /// A wrapper such as `cargo-llvm-cov` can run a second `mbx-rustc` beneath
    /// it; that process does the same work, so it must not wait for a slot
    /// its own parent holds.
    pub(crate) fn mark_held(&self, command: &mut std::process::Command) {
        if let Some(build) = &self.held_for_build {
            command.env(SCHED_PERMIT_HELD_ENV, build);
        }
    }
}

/// Where a request that could also run elsewhere ended up.
pub(crate) enum Admission<S> {
    /// It runs here. `None` is the unscheduled case of [`Pool::admit`].
    Local(Option<Permit>),
    /// The caller's spill target took it, and it holds no local capacity.
    Spilled(S),
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Unlocking and closing makes the lease stale to anyone scanning,
        // which is exactly what it is: its holder has finished. The worst a
        // concurrent scan does is remove it first.
        // The charge goes first: a scan that still finds the lease then
        // counts all it was admitted for, never a charge left by nobody.
        if self.granted_cpu.is_some() {
            remove_charge(&self.path);
        }
        drop(self.lock.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One lease record, stored beside the lock that proves its holder is alive.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lease {
    version: u8,
    /// Set for `mbx reserve` and nextest run reservations. Unset in leases
    /// from older versions and unreadable ones, which are charged in full.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reservation: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode_key: Option<String>,
    /// The holder links a program, not a library that may share its name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    executable: bool,
    weight: u64,
    #[serde(default)]
    cpu: Option<u64>,
    #[serde(default)]
    memory_bytes: Option<u64>,
    priority: String,
    #[serde(default)]
    build_id: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    /// The memory cgroups the holder sits in, named as in
    /// `cgroup::identities`. `None` for older leases and holders whose
    /// cgroups were not visible, which may sit anywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cgroups: Option<Vec<String>>,
    #[serde(default)]
    bytes_per_permit: u64,
    /// When the holder recorded `cgroups`; `None` in leases from older
    /// versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written: Option<crate::util::Stamp>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Waiting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_arrival_ms: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode_key: Option<String>,
    ticket: u64,
    weight: u64,
    #[serde(default)]
    cpu: Option<u64>,
    #[serde(default)]
    memory_bytes: Option<u64>,
    priority: String,
    domain: String,
    domain_capacity: u64,
    #[serde(default)]
    global_capacity: Option<u64>,
    #[serde(default)]
    cpu_cap: Option<u64>,
    #[serde(default)]
    mem_cap: Option<u64>,
    #[serde(default)]
    domain_memory_cap: Option<u64>,
    #[serde(default)]
    domain_cpu_cap: Option<u64>,
    /// The cores of this waiter's domain that its affinity excludes; see
    /// [`Pool::cpus_outside_affinity`].
    #[serde(default)]
    cpus_outside_affinity: u64,
    bytes_per_permit: u64,
    build: Option<(String, u64)>,
}

struct QueueEntry {
    record: Option<Waiting>,
    ticket: u64,
    serialized_record: Vec<u8>,
    _guard: Permit,
}

impl QueueEntry {
    fn mark_released(&self) {
        // fslock unlocks before truncating. Empty the record while we still
        // hold its lock so a graceful release cannot look like a dead holder.
        // On Windows fslock locks a range far beyond the record's bytes, so
        // truncating through another handle should work there too, but that is
        // untested. If truncation fails, the old classification race remains.
        if let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .open(&self._guard.path)
        {
            let _ = file.set_len(0);
        }
    }
}

impl Drop for QueueEntry {
    fn drop(&mut self) {
        self.mark_released();
        #[cfg(test)]
        decisions::after_queue_release(self);
    }
}

struct AdmissionState {
    queued: Option<QueueEntry>,
    first_arrival_ms: u64,
    last_gate: Option<&'static str>,
    feedback_due: bool,
    feedback: Option<WaitSnapshot>,
    /// Set when reservations alone keep the request from fitting its domain.
    held_back_by_reservation: Option<HeldBack>,
    /// What the last attempt learned about when to try again; `None` when
    /// it was not the queue or a full pool that refused it.
    outlook: Option<Outlook>,
    /// Whether an admission must leave a quarter of the budget free, or be
    /// refused with `kept_free` set so that it can be offered elsewhere first.
    keep_room: bool,
    kept_free: bool,
    /// Whether this is a reservation, which does not wait at the
    /// available-memory gate for memory no compilation can return.
    reservation: bool,
    /// See [`Demand::unmeasured_program`].
    unmeasured_program: Option<String>,
    /// The history as of an attempt to admit that program.
    current_history: Option<LedgerCache>,
}

impl AdmissionState {
    fn new(first_arrival_ms: u64) -> Self {
        Self {
            queued: None,
            first_arrival_ms,
            last_gate: None,
            feedback_due: false,
            feedback: None,
            held_back_by_reservation: None,
            outlook: None,
            keep_room: false,
            kept_free: false,
            reservation: false,
            unmeasured_program: None,
            current_history: None,
        }
    }
}

/// Where a refused request stands, as its attempt saw it under the lock.
struct Outlook {
    /// Older requests in its way, counted up to `QUEUE_FRONT`.
    ahead: usize,
    /// With `QUEUE_FRONT` of them: their records, nearest first. Each stays
    /// in the queue, locked, for as long as its request waits.
    blockers: Vec<PathBuf>,
    /// Every request in the queue, older or younger, in its way or not.
    queued: usize,
    /// Whether it fit in what was free while the oldest request in its way
    /// did not. It was then refused because passing that request was not
    /// safe, which the next release can change, and no request in its way
    /// has to leave first.
    passes: bool,
    /// How many requests of its size the free capacity had room for. The
    /// requests in its way are taken to be about its size, which is only a
    /// guess at when to look again.
    room: usize,
    leases: PathBuf,
    /// The leases held at the time, by file name.
    held: Vec<std::ffi::OsString>,
}

/// Waits between admission attempts, for as long as the request's place in
/// the queue calls for.
///
/// Every attempt holds the registrar lock while it reads leases and queue
/// records, and only the requests at the front of the queue can be admitted
/// by the next release. A few hundred requests each attempting forty times a
/// second keep the lock busy all the time, the requests at the front wait
/// their turn for it behind all the others, and cores sit idle with work
/// queued. So attempts are made when they are likely to succeed:
///
/// - a request near the front watches the leases directory, which costs no
///   lock, and attempts once as many leases have been released as it needs;
/// - a request further back sleeps until the request `QUEUE_FRONT` places
///   ahead of it leaves, which it learns by waiting for the lock on that
///   request's record (on Windows, by looking for the record), and meanwhile
///   looks now and then whether the nearer ones are still queued: one
///   admitted out of turn, past a request too large for what is free, brings
///   it nearer the front as well.
///
/// Both still attempt on a timer, because neither signal sees everything: a
/// lease whose holder died stays in the directory, a running test's charge
/// shrinks without its lease going away, and a pass can become safe.
struct Pacing {
    delay: Duration,
    /// Kept until it reports, whichever record a later attempt names and
    /// whatever the request waits for meanwhile: the request it watches is
    /// still ahead for as long as it waits, and its thread cannot be stopped,
    /// so one for each record ever named would pile up.
    watch: Option<Watch>,
    /// Set once a record could not be watched; the record is then looked
    /// for instead.
    unwatchable: bool,
    /// Whether the last wait ended because leases were released.
    released: bool,
    /// Attempts in a row that releases prompted and that were refused. A
    /// request too large for what is being released would otherwise attempt
    /// on every release.
    refused: u32,
}

/// A thread waiting for the lock on another request's record.
struct Watch {
    /// The record whose lock it waits for.
    record: PathBuf,
    /// `true` when the lock was taken, so the record's holder let go of it.
    released: std::sync::mpsc::Receiver<bool>,
}

impl Watch {
    /// `None` when the record cannot be watched, and always on Windows.
    /// Windows keeps the name of a removed file, and refuses to open it,
    /// until every handle on it is closed. A watch has the record open at
    /// the moment its holder removes it, and a scan by a version of mbx
    /// from before `being_removed` that meets the record then fails. So a
    /// request there looks for the record instead, which opens nothing.
    fn start(path: &Path) -> Option<Self> {
        if cfg!(windows) {
            return None;
        }
        let (sender, released) = std::sync::mpsc::channel();
        let watched = path.to_path_buf();
        std::thread::Builder::new()
            .name("mbx-queue-watch".into())
            // It makes two system calls and sends one value.
            .stack_size(64 * 1024)
            .spawn(move || {
                // A send fails only when the request stopped waiting for it.
                let _ = sender.send(wait_for_release(&watched));
            })
            .ok()?;
        Some(Self {
            record: path.to_path_buf(),
            released,
        })
    }
}

/// Blocks until nobody holds the lock on `path`; `false` when that could not
/// be waited for.
///
/// Opened without creating it, so a record already removed stays removed, and
/// locked shared, so every request watching one record wakes together. The
/// lock is dropped at once: a scan that finds it held in that instant reads
/// an emptied record, or counts a dead request as waiting for one more
/// attempt.
fn wait_for_release(path: &Path) -> bool {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return error.kind() == std::io::ErrorKind::NotFound || being_removed(path);
        }
    };
    loop {
        match file.lock_shared() {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// The names in a directory of leases or queue records, read without the
/// registrar lock.
fn names_in(directory: &Path) -> Option<std::collections::HashSet<std::ffi::OsString>> {
    std::fs::read_dir(directory)
        .ok()?
        .map(|entry| entry.map(|entry| entry.file_name()).ok())
        .collect()
}

/// Says of each record in `queue` whether it has left, as of now.
///
/// By asking for the file, except on Windows, where asking opens it and
/// `Watch::start` says what an open record costs: there the directory is
/// listed once. A directory that cannot be listed says nothing has left, and
/// the timer covers it.
fn departures(queue: Option<&Path>) -> impl Fn(&Path) -> bool {
    let listed = cfg!(windows).then(|| queue.and_then(names_in));
    move |record| match &listed {
        Some(names) => names
            .as_ref()
            .is_some_and(|names| record.file_name().is_some_and(|name| !names.contains(name))),
        None => !record.exists(),
    }
}

/// When a waiting compilation next has something to do besides attempting:
/// its next offer to another machine at `next_spill`, or the warning owed
/// once a reservation has held it back since `held_since` for
/// `RESERVATION_NOTICE`, unless it has `warned` already.
fn next_due(
    next_spill: Option<Instant>,
    held_since: Option<Instant>,
    warned: bool,
) -> Option<Instant> {
    let warning = held_since
        .filter(|_| !warned)
        .map(|since| since + RESERVATION_NOTICE);
    match (next_spill, warning) {
        (Some(spill), Some(warning)) => Some(spill.min(warning)),
        (spill, warning) => spill.or(warning),
    }
}

/// Why a wait between two attempts ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    /// Nothing was seen to change in the time the wait allows.
    Timer,
    /// As many leases were released as the request waited for.
    Released,
    /// A request counted in its way has left the queue out of turn, or a
    /// release may have made passing the ones in its way safe.
    Nearer,
    /// The request `QUEUE_FRONT` places ahead has left, which puts this one
    /// near the front.
    Front,
}

impl Pacing {
    fn new() -> Self {
        Self {
            delay: POLL_INITIAL,
            watch: None,
            unwatchable: false,
            released: false,
            refused: 0,
        }
    }

    /// Sleep until the next attempt is worth making.
    ///
    /// `waiting` is called at least every `PRIORITY_STAMP_INTERVAL` of a
    /// wait longer than that. A request far back in a long queue attempts
    /// seconds apart, and what it has to keep saying meanwhile, that a
    /// normal-priority request is waiting, cannot wait for its next attempt.
    ///
    /// `until` is when the caller has something else due, and the wait ends
    /// then at the latest, however far back in the queue the request is and
    /// however long it would otherwise go without attempting. A request that
    /// another machine could take is offered there every `SPILL_RETRY_MAX`
    /// at most, and one that a reservation holds back says so when it has
    /// for `RESERVATION_NOTICE`.
    fn wait(
        &mut self,
        outlook: Option<&Outlook>,
        until: Option<Instant>,
        waiting: &mut dyn FnMut(),
    ) -> Wake {
        use rand::RngExt as _;
        let within = |timeout: Duration| {
            until.map_or(timeout, |until| {
                timeout.min(until.saturating_duration_since(Instant::now()))
            })
        };
        // The attempt between two waits was refused, or there would be no
        // second wait.
        self.refused = if self.released {
            self.refused.saturating_add(1)
        } else {
            0
        };
        self.released = false;
        let Some(outlook) = outlook else {
            std::thread::sleep(within(jittered(self.delay)));
            self.delay = (self.delay * 2).min(POLL_MAX);
            return Wake::Timer;
        };
        if outlook.ahead < QUEUE_FRONT {
            let ahead = u32::try_from(outlook.ahead).unwrap_or(u32::MAX);
            let timeout = within(jittered(self.delay.max(POLL_MAX.saturating_mul(ahead))));
            // One release for each request in the way that the free capacity
            // did not already cover, and one for this request.
            let releases = if outlook.passes {
                1
            } else {
                (outlook.ahead + 1).saturating_sub(outlook.room).max(1)
            };
            return self.watch_leases(&outlook.leases, &outlook.held, releases, timeout);
        }
        let queued = u32::try_from(outlook.queued).unwrap_or(u32::MAX);
        let timeout = within(jittered(
            POLL_QUEUED
                .saturating_mul(queued)
                .clamp(POLL_MAX, POLL_QUEUED_MAX),
        ));
        // An attempt that counted `QUEUE_FRONT` requests in the way names
        // them, so this is every such wait.
        let (behind, nearer) = match outlook.blockers.split_last() {
            Some((behind, nearer)) => (Some(behind), nearer),
            None => (None, &[][..]),
        };
        self.watch_record(behind);
        // Each look also says that the request still waits, so with its
        // jitter one is never further off than that has to be said.
        let look = POLL_MAX
            .saturating_mul((queued / QUEUE_DEPTH).max(1))
            .min(PRIORITY_STAMP_INTERVAL * 2 / 3);
        let started = Instant::now();
        let mut released = 0;
        let left = loop {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Wake::Timer;
            }
            waiting();
            let look = jittered(look).min(timeout - elapsed);
            let report = match &self.watch {
                Some(watch) => Some(watch.released.recv_timeout(look)),
                None => {
                    std::thread::sleep(look);
                    None
                }
            };
            match report {
                Some(Ok(true)) => {
                    // The watch is kept from one wait to the next, so the
                    // record it reports may be one an earlier attempt named
                    // and this one counts nearer, or not at all.
                    let left = self.watch.take().map(|watch| watch.record);
                    if left.as_ref() == behind {
                        break true;
                    }
                    if left.is_some_and(|record| nearer.contains(&record)) {
                        break false;
                    }
                    self.watch_record(behind);
                }
                Some(Err(std::sync::mpsc::RecvTimeoutError::Timeout)) | None => {}
                Some(Ok(false) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected)) => {
                    self.watch = None;
                    self.unwatchable = true;
                }
            }
            // Looking for a record misses a request that died, whose record
            // stays until a scan reclaims it. The lock reports that for the
            // one furthest ahead where it can be waited for, and the timer
            // covers the rest.
            let departed = departures(behind.and_then(|record| record.parent()));
            if behind.is_some_and(|record| departed(record)) {
                break true;
            }
            if nearer.iter().any(|record| departed(record)) {
                break false;
            }
            // A request that might pass has nobody to wait for: any release
            // may let it in. Every such request attempting on every release
            // is what a long queue cannot afford, so each release prompts
            // `QUEUE_PASSES` of the queue, whoever they turn out to be.
            if outlook.passes {
                let gone = names_in(&outlook.leases).map_or(0, |names| {
                    outlook
                        .held
                        .iter()
                        .filter(|name| !names.contains(*name))
                        .count()
                });
                let fresh = u32::try_from(gone.saturating_sub(released)).unwrap_or(u32::MAX);
                released = gone;
                if fresh > 0
                    && rand::rng().random_range(0..queued.max(1))
                        < QUEUE_PASSES.saturating_mul(fresh)
                {
                    break false;
                }
            }
        };
        if !left {
            // Fewer are in the way than the attempt counted, or a pass may
            // have become safe, and which takes an attempt to say.
            return Wake::Nearer;
        }
        // With the request `QUEUE_FRONT` places ahead gone, this one is near
        // the front. Rather than take the lock to hear so, watch from here as
        // if an attempt had said it: its turn comes after one release for
        // each of those places that the free capacity does not cover. How
        // much is free is judged by how many leases there are now, against
        // how many there were when the attempt found room for `room` more.
        self.delay = POLL_INITIAL;
        let held: Vec<_> = names_in(&outlook.leases).into_iter().flatten().collect();
        let room = outlook
            .held
            .len()
            .saturating_add(outlook.room)
            .saturating_sub(held.len());
        let releases = QUEUE_FRONT.saturating_sub(room);
        if releases > 0 {
            self.watch_leases(&outlook.leases, &held, releases, within(jittered(POLL_MAX)));
        }
        Wake::Front
    }

    /// Wait for the lock on `record`, unless a watch is already waiting for
    /// one or records cannot be watched.
    fn watch_record(&mut self, record: Option<&PathBuf>) {
        if !self.unwatchable
            && self.watch.is_none()
            && let Some(record) = record
        {
            self.watch = Watch::start(record);
            self.unwatchable = self.watch.is_none();
        }
    }

    /// Sleep until `releases` of the leases in `held` are gone, or `timeout`.
    fn watch_leases(
        &mut self,
        leases: &Path,
        held: &[std::ffi::OsString],
        releases: usize,
        timeout: Duration,
    ) -> Wake {
        let started = Instant::now();
        // Each attempt releases prompted and that was refused doubles how
        // long the next one waits before releases may prompt it.
        let earliest = if self.refused == 0 {
            Duration::ZERO
        } else {
            POLL_INITIAL
                .saturating_mul(1 << self.refused.min(8))
                .min(POLL_MAX)
        };
        loop {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                break;
            }
            std::thread::sleep(jittered(RELEASE_WATCH).min(timeout - elapsed));
            if started.elapsed() < earliest {
                continue;
            }
            // An unreadable directory is the attempt's to report.
            let gone = names_in(leases).map_or(usize::MAX, |names| {
                held.iter().filter(|name| !names.contains(*name)).count()
            });
            if gone >= releases {
                self.released = true;
                break;
            }
        }
        self.delay = (self.delay * 2).min(POLL_MAX);
        if self.released {
            Wake::Released
        } else {
            Wake::Timer
        }
    }
}

struct WaitSnapshot {
    queue: Option<(usize, usize)>,
    active: usize,
    charged: Resources,
    budget: Resources,
    available: Option<u64>,
    recovering: bool,
}

fn wait_request(cores: u64, bytes: u64) -> String {
    let unit = if cores == 1 { "core" } else { "cores" };
    format!("{cores} {unit} and {}", wait_memory(bytes))
}

fn wait_memory(bytes: u64) -> String {
    bytesize::ByteSize::b(bytes).display().iec().to_string()
}

impl WaitSnapshot {
    fn message(&self, priority: &str, gate: Option<&str>) -> String {
        let queue = match self.queue {
            Some((position, total)) => format!(
                "queue position {position} of {total} among {priority}-priority requests (resource fit may change execution order)"
            ),
            None => format!(
                "not queued; waiting for {}",
                match gate {
                    Some("pressure") if self.recovering => "memory pressure recovery",
                    Some("pressure") => "memory pressure to ease",
                    _ => gate.unwrap_or("scheduler admission"),
                }
            ),
        };
        let memory = if self.budget.memory_bytes == 0 {
            "no pool memory limit".into()
        } else {
            format!(
                "{} of {} pool memory",
                wait_memory(self.charged.memory_bytes),
                wait_memory(self.budget.memory_bytes)
            )
        };
        let available = self.available.map_or_else(String::new, |bytes| {
            format!("; {} available at last sample", wait_memory(bytes))
        });
        format!(
            "{queue}; {} active permits, charged {} of {} pool cores, {memory}{available}",
            self.active, self.charged.cpu, self.budget.cpu
        )
    }
}

fn fits(used: u64, weight: u64, capacity: u64) -> bool {
    used == 0
        || used
            .checked_add(weight)
            .is_some_and(|total| total <= capacity)
}

/// Physical resources. A zero memory ceiling means unlimited memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Resources {
    cpu: u64,
    memory_bytes: u64,
}

impl Resources {
    fn fits(self, used: Self, request: Self) -> bool {
        // Each dimension grants its own empty-scope exception. An oversize
        // CPU request still needs memory room, and vice versa.
        fits(used.cpu, request.cpu, self.cpu)
            && (self.memory_bytes == 0
                || fits(used.memory_bytes, request.memory_bytes, self.memory_bytes))
    }
}

/// The only legacy conversion: old records reserve their full weight on both
/// axes. Keep zero as a real value for new memory-only/CPU-only reservations.
fn record_resources(cpu: Option<u64>, memory: Option<u64>, weight: u64, unit: u64) -> Resources {
    Resources {
        cpu: cpu.unwrap_or(weight),
        memory_bytes: memory.unwrap_or_else(|| weight.saturating_mul(unit)),
    }
}

impl Lease {
    fn resources(&self) -> Resources {
        record_resources(
            self.cpu,
            self.memory_bytes,
            self.weight,
            self.bytes_per_permit,
        )
    }
}

impl Waiting {
    fn resources(&self) -> Resources {
        record_resources(
            self.cpu,
            self.memory_bytes,
            self.weight,
            self.bytes_per_permit,
        )
    }
    fn global_budget(&self, fallback: Resources) -> Resources {
        Resources {
            cpu: self
                .cpu_cap
                .or(self.global_capacity)
                .unwrap_or(fallback.cpu),
            memory_bytes: self.mem_cap.unwrap_or_else(|| {
                self.global_capacity.map_or(fallback.memory_bytes, |cap| {
                    cap.saturating_mul(self.bytes_per_permit)
                })
            }),
        }
    }
    fn domain_budget(&self) -> Resources {
        Resources {
            cpu: self.domain_cpu_cap.unwrap_or(self.domain_capacity),
            memory_bytes: self
                .domain_memory_cap
                .unwrap_or_else(|| self.domain_capacity.saturating_mul(self.bytes_per_permit)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    resources: Resources,
    weight: u64,
    predicted: Option<u64>,
    source: &'static str,
}

const MEMORY_QUANTUM: u64 = 16 * 1024 * 1024;

// Match the scalar charge an old reader computes after a permit-unit change.
fn weight_in_units(weight: u64, original_unit: u64, unit: u64) -> u64 {
    if unit == 0 {
        weight
    } else {
        weight.max(weight.saturating_mul(original_unit).div_ceil(unit))
    }
}

#[cfg(test)]
fn can_pass_waiters(capacity: u64, live: &[u64], older: &[u64], weight: u64) -> bool {
    can_pass_quantized(capacity, live, older, weight, 1)
}

/// Protect every older prefix against every possible completion subset.
#[cfg(test)]
fn can_pass_quantized(capacity: u64, live: &[u64], older: &[u64], charge: u64, unit: u64) -> bool {
    pass_quantized(capacity, live, older, charge, unit, false, |_, _| {})
}

/// Check a pass against every total from `held_max` down that reservations may
/// still charge, each taken off the ceiling. Only with all of them gone (zero)
/// must every queued prefix be reachable.
fn pass_beside_reservations(
    capacity: u64,
    held_max: u64,
    live: &[u64],
    older: &[u64],
    charge: u64,
    mut record: impl FnMut(usize, u64),
) -> bool {
    (0..=held_max.min(capacity)).all(|held| {
        pass_quantized(
            capacity - held,
            live,
            older,
            charge,
            1,
            held > 0,
            &mut record,
        )
    })
}

/// `may_never_fit` accepts a prefix that no completion of `live` makes room
/// for, rather than refusing the pass: the caller checks separately the states
/// in which it can fit.
fn pass_quantized(
    capacity: u64,
    live: &[u64],
    older: &[u64],
    charge: u64,
    unit: u64,
    may_never_fit: bool,
    mut record: impl FnMut(usize, u64),
) -> bool {
    if older.is_empty() {
        return true;
    }
    const MAX_BITS: u64 = 1 << 16;
    let Some(total) = live.iter().chain(older).try_fold(0_u64, |sum, w| {
        sum.checked_add(w.div_ceil(unit))
            .filter(|sum| *sum < MAX_BITS)
    }) else {
        return false;
    };
    let Some(used) = live.iter().try_fold(0_u64, |sum, w| sum.checked_add(*w)) else {
        return false;
    };
    let Some(free) = capacity.checked_sub(used) else {
        return false;
    };
    if charge > free {
        return false;
    }
    let mut sums = vec![0_u64; (total as usize + 1).div_ceil(64)];
    sums[0] = 1;
    for w in live {
        add_subset_weight(&mut sums, w.div_ceil(unit) as usize);
    }
    let mut prefix = 0_u64;
    for (index, h) in older.iter().enumerate() {
        let Some(next) = prefix.checked_add(*h) else {
            return false;
        };
        prefix = next;
        let slack = if prefix <= free {
            free - prefix
        } else {
            let threshold = prefix - free;
            let quantized_threshold = threshold.div_ceil(unit) as usize;
            let first_word = quantized_threshold / 64;
            let Some(sum) = (first_word..sums.len()).find_map(|index| {
                let bits = if index == first_word {
                    sums[index] & (u64::MAX << (quantized_threshold % 64))
                } else {
                    sums[index]
                };
                (bits != 0).then(|| index * 64 + bits.trailing_zeros() as usize)
            }) else {
                // Not even everything finishing, earlier requests included,
                // makes room for the prefix.
                if may_never_fit {
                    add_subset_weight(&mut sums, h.div_ceil(unit) as usize);
                    continue;
                }
                return false;
            };
            // Every eligible exact subset S >= threshold has rounded-up sum
            // Q(S) >= ceil(threshold/unit). Thus the minimum DP sum is no
            // larger than Q(S). Each item adds at most unit-1 rounding bytes;
            // subtracting n*(unit-1) makes this a LOWER bound on every eligible
            // exact sum, hence on slack. Extra ineligible subsets only reduce
            // the bound. Saturation must refuse, not manufacture slack.
            let Some(error) = (live.len() + index)
                .try_into()
                .ok()
                .and_then(|count: u64| count.checked_mul(unit - 1))
            else {
                return false;
            };
            let Some(lower) = (sum as u64)
                .checked_mul(unit)
                .and_then(|sum| sum.checked_sub(error))
            else {
                return false;
            };
            let Some(slack) = lower.checked_sub(threshold) else {
                return false;
            };
            slack
        };
        record(index, slack);
        if charge > slack {
            return false;
        }
        add_subset_weight(&mut sums, h.div_ceil(unit) as usize);
    }
    true
}

fn add_subset_weight(sums: &mut [u64], weight: usize) {
    let words = weight / 64;
    let shift = weight % 64;
    for index in (words..sums.len()).rev() {
        let mut shifted = sums[index - words] << shift;
        if shift != 0 && index > words {
            shifted |= sums[index - words - 1] >> (64 - shift);
        }
        sums[index] |= shifted;
    }
}

fn scope_used<'a>(leases: impl Iterator<Item = &'a Lease>) -> Resources {
    total(leases.map(Lease::resources))
}

fn total(charges: impl Iterator<Item = Resources>) -> Resources {
    charges.fold(Resources::default(), |used, charge| Resources {
        cpu: used.cpu.saturating_add(charge.cpu),
        memory_bytes: used.memory_bytes.saturating_add(charge.memory_bytes),
    })
}

/// Whether a live compilation holds memory that `short` says is short.
///
/// The memory gates wait only for compilations whose finishing would return
/// that memory. When cgroups are short (`Some`), that means the compilations
/// inside any of them: one in another container sharing the pool frees
/// nothing here, and waiting for it would stall this container for as long as
/// any other keeps compiling. When the host is short (`None`), every
/// compilation uses that memory and all of them count. A lease that does not
/// say where its holder sits counts too, as it might be anywhere.
///
/// So under lasting pressure each cgroup still runs one compilation at a time
/// rather than none, and a host short of memory still runs one in the pool.
fn holds_short_memory(
    pool: &Path,
    live: &[Lease],
    short: Option<&[String]>,
    contains: CgroupContains,
) -> bool {
    live.iter()
        .any(|lease| uses_short_memory(pool, lease, short, contains))
}

/// Whether `lease`'s finishing would return memory that `short` says is short.
fn uses_short_memory(
    pool: &Path,
    lease: &Lease,
    short: Option<&[String]>,
    contains: CgroupContains,
) -> bool {
    match (short, &lease.cgroups) {
        (Some(scopes), Some(cgroups)) => scopes
            .iter()
            .any(|scope| contains(pool, scope, cgroups, lease.written)),
        _ => true,
    }
}

/// Whether some limit would still leave less than `needed` bytes after every
/// lease it covers returned its memory, so that waiting cannot help.
/// Reservations count: one that ends returns its memory too.
/// Each limit is judged on its own: a compilation outside a cgroup returns
/// nothing to it.
fn beyond_reach(
    pool: &Path,
    live: &[Lease],
    available: &crate::util::Available,
    needed: u64,
    contains: CgroupContains,
) -> bool {
    available.limits.iter().any(|limit| {
        let scope = limit.cgroup.as_ref().map(std::slice::from_ref);
        live.iter()
            .filter(|lease| uses_short_memory(pool, lease, scope, contains))
            .map(|lease| match lease.resources().memory_bytes {
                // Reserved by cores alone, so what it uses is unknown.
                0 => lease.weight.saturating_mul(lease.bytes_per_permit),
                bytes => bytes,
            })
            .fold(limit.bytes, u64::saturating_add)
            < needed
    })
}

/// Whether a process that recorded `cgroups` at a time is charged to a scope.
type CgroupContains = fn(&Path, &str, &[String], Option<crate::util::Stamp>) -> bool;

/// See `cgroup::contains`. Without cgroups, nothing can be ruled out.
fn cgroup_contains(
    pool: &Path,
    scope: &str,
    cgroups: &[String],
    written: Option<crate::util::Stamp>,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::cgroup::contains(pool, scope, cgroups, written)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pool, scope, cgroups, written);
        true
    }
}

/// The memory cgroups this process sits in; see `cgroup::identities`.
fn memory_cgroups() -> &'static [String] {
    #[cfg(target_os = "linux")]
    {
        crate::cgroup::identities()
    }
    #[cfg(not(target_os = "linux"))]
    {
        &[]
    }
}

/// What the leases of `domain` charge against its ceiling, as seen by a
/// process whose affinity excludes `outside` of the domain's CPUs.
///
/// A reservation names a number of cores, not which ones, so reservations are
/// charged to the process's own CPUs only for what they do not fit on the
/// others. The discount belongs to their sum, not to any one of them: when one
/// exits, it covers more of the rest. Compilers are always charged in full.
fn domain_used(live: &[Lease], domain: &str, outside: u64) -> Resources {
    let in_domain = || {
        live.iter()
            .filter(|lease| lease.domain.as_deref().is_none_or(|id| id == domain))
    };
    let mut used = scope_used(in_domain());
    let reserved = scope_used(in_domain().filter(|lease| lease.reservation)).cpu;
    used.cpu -= reserved.min(outside);
    used
}

/// What reservations hold of each resource that they keep the request from
/// fitting in its domain.
#[derive(Debug, PartialEq, Eq)]
struct HeldBack {
    /// Reserved cores and the domain's core ceiling.
    cpu: Option<(u64, u64)>,
    /// Reserved bytes and the domain's memory ceiling.
    memory: Option<(u64, u64)>,
}

impl HeldBack {
    fn warning(&self) -> String {
        let size = |bytes| bytesize::ByteSize::b(bytes).display().iec().to_string();
        let held = [
            self.cpu.map(|(reserved, ceiling)| {
                format!("{reserved} cores, with a limit of {ceiling} for this build")
            }),
            self.memory.map(|(reserved, ceiling)| {
                format!(
                    "{} of memory, with a limit of {} for this build",
                    size(reserved),
                    size(ceiling)
                )
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; and ");
        format!(
            "compilation is waiting on a reservation (`mbx reserve` or a nextest run): reservations hold {held}, so it cannot start until they exit; to cover a build with a reservation, run it as `mbx reserve -- <command>`"
        )
    }
}

/// Why the request does not fit its domain, when it would were the
/// reservations there released.
fn reservation_holding_back(live: &[Lease], request: &Waiting) -> Option<HeldBack> {
    let budget = request.domain_budget();
    let charge = request.resources();
    let used = domain_used(live, &request.domain, request.cpus_outside_affinity);
    if budget.fits(used, charge) {
        return None;
    }
    let others: Vec<_> = live
        .iter()
        .filter(|lease| !lease.reservation)
        .cloned()
        .collect();
    if !budget.fits(domain_used(&others, &request.domain, 0), charge) {
        return None;
    }
    let reserved = scope_used(live.iter().filter(|lease| {
        lease.reservation
            && lease
                .domain
                .as_deref()
                .is_none_or(|id| id == request.domain)
    }));
    let cpu_short = !fits(used.cpu, charge.cpu, budget.cpu);
    let memory_short = budget.memory_bytes > 0
        && !fits(used.memory_bytes, charge.memory_bytes, budget.memory_bytes);
    let held = HeldBack {
        cpu: (cpu_short && reserved.cpu > 0).then_some((reserved.cpu, budget.cpu)),
        memory: (memory_short && reserved.memory_bytes > 0)
            .then_some((reserved.memory_bytes, budget.memory_bytes)),
    };
    (held.cpu.is_some() || held.memory.is_some()).then_some(held)
}

fn build_fits(live: &[Lease], build: &Option<(String, u64)>, cpu: u64) -> bool {
    build.as_ref().is_none_or(|(id, capacity)| {
        fits(
            scope_used(
                live.iter()
                    .filter(|lease| lease.build_id.as_ref() == Some(id)),
            )
            .cpu,
            cpu,
            *capacity,
        )
    })
}

#[derive(Debug, PartialEq, Eq)]
enum AdmissionDecision {
    Ordered,
    Passing,
    Waiting,
}

fn priority_exception(older: &Waiting, request: &Waiting) -> bool {
    older.priority == "low" && request.priority == "normal"
}

fn older_exception(live: &[Lease], older: &Waiting, request: &Waiting) -> Option<&'static str> {
    if priority_exception(older, request) {
        return Some("exception:priority");
    }
    if !build_fits(live, &older.build, older.resources().cpu) {
        return (older.build.as_ref().map(|(id, _)| id)
            != request.build.as_ref().map(|(id, _)| id))
        .then_some("exception:build");
    }
    if !older.domain_budget().fits(
        domain_used(live, &older.domain, older.cpus_outside_affinity),
        older.resources(),
    ) {
        return (older.domain != request.domain).then_some("exception:domain");
    }
    None
}

/// Both physical axes must fit before queue order or safe passing is checked.
#[cfg(test)]
fn admission_decision<'a>(
    capacity: u64,
    live: &[Lease],
    waiting: impl Iterator<Item = &'a Waiting>,
    request: &Waiting,
) -> AdmissionDecision {
    admission_decision_traced(capacity, live, waiting, request, None)
}

/// Tracing observes the very same predicates and slack bounds as admission.
fn admission_decision_traced<'a>(
    capacity: u64,
    live: &[Lease],
    waiting: impl Iterator<Item = &'a Waiting>,
    request: &Waiting,
    trace: Option<&std::cell::RefCell<decisions::Trace>>,
) -> AdmissionDecision {
    let fallback = Resources {
        cpu: capacity,
        memory_bytes: capacity.saturating_mul(request.bytes_per_permit),
    };
    let budget = request.global_budget(fallback);
    let charge = request.resources();
    if !build_fits(live, &request.build, charge.cpu)
        || !request.domain_budget().fits(
            domain_used(live, &request.domain, request.cpus_outside_affinity),
            charge,
        )
        || !budget.fits(scope_used(live.iter()), charge)
    {
        return AdmissionDecision::Waiting;
    }
    let mut older: Vec<_> = if let Some(trace) = trace {
        let all_older: Vec<_> = waiting
            .filter(|older| older.ticket < request.ticket)
            .collect();
        trace.borrow_mut().initialize(&all_older, live, request);
        all_older
            .into_iter()
            .filter(|older| !priority_exception(older, request))
            .collect()
    } else {
        waiting
            .filter(|older| older.ticket < request.ticket && !priority_exception(older, request))
            .collect()
    };
    older.sort_unstable_by_key(|older| older.ticket);
    let ordered_blocked = older
        .iter()
        .any(|older| older_exception(live, older, request).is_none());
    if !ordered_blocked {
        return AdmissionDecision::Ordered;
    }
    // `domain` carries the CPUs of it that the scope's owner cannot run on.
    let scope_allows = |budget: Resources, build: Option<&str>, domain: Option<(&str, u64)>| {
        let scoped: Vec<_> = live
            .iter()
            .filter(|lease| {
                build.is_none_or(|id| lease.build_id.as_deref() == Some(id))
                    && domain.is_none_or(|(id, _)| {
                        lease
                            .domain
                            .as_deref()
                            .is_none_or(|lease_id| lease_id == id)
                    })
            })
            .collect();
        // Where this scope discounts reservations, their cores are not separate
        // items to the pass arithmetic: they share the discount, and a nextest
        // run gives cores back one at a time. Every total they can still charge
        // is instead taken off the ceiling and checked on its own.
        let outside = domain.map_or(0, |(_, outside)| outside);
        let discounted = outside > 0;
        let held_max = if discounted {
            scope_used(scoped.iter().copied().filter(|lease| lease.reservation))
                .cpu
                .saturating_sub(outside)
        } else {
            0
        };
        let domain = domain.map(|(id, _)| id);
        let heads: Vec<_> = older
            .iter()
            .filter(|waiter| {
                build.is_none_or(|id| waiter.build.as_ref().map(|(id, _)| id.as_str()) == Some(id))
                    && domain.is_none_or(|id| waiter.domain == id)
            })
            .map(|waiter| waiter.resources())
            .collect();
        let tickets = trace.map(|_| {
            older
                .iter()
                .filter(|waiter| {
                    build.is_none_or(|id| {
                        waiter.build.as_ref().map(|(id, _)| id.as_str()) == Some(id)
                    }) && domain.is_none_or(|id| waiter.domain == id)
                })
                .map(|w| w.ticket)
                .collect::<Vec<_>>()
        });
        let scope = if build.is_some() {
            "build"
        } else if domain.is_some() {
            "domain"
        } else {
            "global"
        };
        let cpus: Vec<_> = scoped
            .iter()
            .filter(|lease| !(discounted && lease.reservation))
            .map(|lease| lease.resources().cpu)
            .collect();
        let head_cpus: Vec<_> = heads.iter().map(|r| r.cpu).collect();
        let memory: Vec<_> = scoped
            .iter()
            .map(|lease| lease.resources().memory_bytes)
            .collect();
        let head_memory: Vec<_> = heads.iter().map(|r| r.memory_bytes).collect();
        // Subsets sufficient on both axes are a subset of those sufficient
        // on either one. Independent minima are therefore no larger than
        // the joint minimum; requiring both independent slack bounds is safe.
        pass_beside_reservations(
            budget.cpu,
            held_max,
            &cpus,
            &head_cpus,
            charge.cpu,
            |i, slack| {
                if let (Some(trace), Some(tickets)) = (trace, tickets.as_ref()) {
                    trace
                        .borrow_mut()
                        .slack(tickets[i], scope, budget, "cpu", slack);
                }
            },
        ) && (budget.memory_bytes == 0
            || pass_quantized(
                budget.memory_bytes,
                &memory,
                &head_memory,
                charge.memory_bytes,
                MEMORY_QUANTUM,
                false,
                |i, slack| {
                    if let (Some(trace), Some(tickets)) = (trace, tickets.as_ref()) {
                        trace
                            .borrow_mut()
                            .slack(tickets[i], scope, budget, "memory_bytes", slack);
                    }
                },
            ))
    };
    if !scope_allows(budget, None, None) {
        return AdmissionDecision::Waiting;
    }
    // Queue entries commonly share budgets. Evaluate each physical scope's
    // distinct ceilings once, as in the scalar policy.
    let mut checked_global = std::collections::BTreeSet::from([(budget.cpu, budget.memory_bytes)]);
    let mut checked = std::collections::BTreeSet::new();
    for waiter in &older {
        let global = waiter.global_budget(budget);
        if checked_global.insert((global.cpu, global.memory_bytes))
            && !scope_allows(global, None, None)
        {
            return AdmissionDecision::Waiting;
        }
        let domain = waiter.domain_budget();
        let outside = waiter.cpus_outside_affinity;
        if waiter.domain == request.domain
            && checked.insert((false, domain.cpu, domain.memory_bytes, outside))
            && !scope_allows(domain, None, Some((&waiter.domain, outside)))
        {
            return AdmissionDecision::Waiting;
        }
        if let (Some((id, ceiling)), Some((request_id, _))) = (&waiter.build, &request.build)
            && id == request_id
            && checked.insert((true, *ceiling, 0, 0))
            && !scope_allows(
                Resources {
                    cpu: *ceiling,
                    memory_bytes: 0,
                },
                Some(id),
                None,
            )
        {
            return AdmissionDecision::Waiting;
        }
    }
    // Old writers still decide their own admission using scalar weights.
    // Vector slack cannot protect them: max(cpu, memory permits) is not
    // additive across leases with different dominant resources.
    let scalar_scope_allows = |capacity, unit, build: Option<&str>, domain: Option<&str>| {
        let weights: Vec<_> = live
            .iter()
            .filter(|lease| {
                build.is_none_or(|id| lease.build_id.as_deref() == Some(id))
                    && domain
                        .is_none_or(|id| lease.domain.as_deref().is_none_or(|other| other == id))
            })
            .map(|lease| weight_in_units(lease.weight, lease.bytes_per_permit, unit))
            .collect();
        let heads: Vec<_> = older
            .iter()
            .filter(|waiter| {
                build.is_none_or(|id| waiter.build.as_ref().map(|(id, _)| id.as_str()) == Some(id))
                    && domain.is_none_or(|id| waiter.domain == id)
            })
            .map(|waiter| weight_in_units(waiter.weight, waiter.bytes_per_permit, unit))
            .collect();
        let tickets = trace.map(|_| {
            older
                .iter()
                .filter(|waiter| {
                    build.is_none_or(|id| {
                        waiter.build.as_ref().map(|(id, _)| id.as_str()) == Some(id)
                    }) && domain.is_none_or(|id| waiter.domain == id)
                })
                .map(|w| w.ticket)
                .collect::<Vec<_>>()
        });
        let scope = if build.is_some() {
            "legacy:build"
        } else if domain.is_some() {
            "legacy:domain"
        } else {
            "legacy:global"
        };
        pass_quantized(
            capacity,
            &weights,
            &heads,
            weight_in_units(request.weight, request.bytes_per_permit, unit),
            1,
            false,
            |i, slack| {
                if let (Some(trace), Some(tickets)) = (trace, tickets.as_ref()) {
                    trace.borrow_mut().slack(
                        tickets[i],
                        scope,
                        Resources {
                            cpu: capacity,
                            memory_bytes: unit,
                        },
                        "weight",
                        slack,
                    );
                }
            },
        )
    };
    let mut scalar_checked = std::collections::BTreeSet::new();
    for waiter in &older {
        // New waiters need only the vector checks. An old scalar passer
        // reading their legacy weights is conservative: weight >= cpu and
        // weight * bytes_per_permit >= memory (subject to the existing
        // legacy capacity clamp for oversized demands).
        if waiter.cpu.is_some() && waiter.memory_bytes.is_some() {
            continue;
        }
        let unit = waiter.bytes_per_permit;
        let global = waiter.global_capacity.unwrap_or(capacity);
        if scalar_checked.insert((0, global, unit))
            && !scalar_scope_allows(global, unit, None, None)
        {
            return AdmissionDecision::Waiting;
        }
        if waiter.domain == request.domain
            && scalar_checked.insert((1, waiter.domain_capacity, unit))
            && !scalar_scope_allows(waiter.domain_capacity, unit, None, Some(&waiter.domain))
        {
            return AdmissionDecision::Waiting;
        }
        if let (Some((id, ceiling)), Some((request_id, _))) = (&waiter.build, &request.build)
            && id == request_id
            && scalar_checked.insert((2, *ceiling, unit))
            && !scalar_scope_allows(*ceiling, unit, Some(id), None)
        {
            return AdmissionDecision::Waiting;
        }
    }
    AdmissionDecision::Passing
}

/// What one finished compilation leaves in its flight file: the prediction
/// that lets whoever comes next rebuild the action key and restore instead of
/// compiling.
#[derive(Debug, Serialize, Deserialize)]
struct FlightRecord {
    version: u8,
    adapter: String,
    invocation: String,
    payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt: Option<String>,
}

/// Advisory status only. The attempt ties this to a holder even across upgrades
/// or a crash; neither admission nor artifact reuse depends on this file.
#[derive(Serialize, Deserialize)]
struct FlightOwner {
    attempt: String,
    pid: u32,
    build: Option<String>,
    started: crate::util::Stamp,
}

fn wait_time(duration: Duration) -> String {
    if !duration.is_zero() && duration.as_secs() == 0 {
        return "<1s".into();
    }
    format!(
        "{}m{:02}s",
        duration.as_secs() / 60,
        duration.as_secs() % 60
    )
}

fn owner_path(lock_path: &Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".owner");
    PathBuf::from(path)
}

fn flight_owner_status(path: &Path, previous_duration: Option<Duration>) -> String {
    let mut details = Vec::new();
    let owner = std::fs::read(owner_path(path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<FlightOwner>(&bytes).ok())
        .filter(|owner| {
            std::fs::read_to_string(attempt_path(path)).ok().as_ref() == Some(&owner.attempt)
        });
    if let Some(owner) = owner {
        details.push(format!(
            "last reported owner: wrapper PID {} (namespace-local)",
            owner.pid
        ));
        if let Some(build) = owner.build {
            details.push(format!("build {build}"));
        }
        if let Some(ms) = crate::util::Stamp::now()
            .wall_ms
            .checked_sub(owner.started.wall_ms)
        {
            details.push(format!(
                "ownership reported {} ago",
                wait_time(Duration::from_millis(ms))
            ));
        }
    }
    if let Some(duration) = previous_duration.filter(|duration| !duration.is_zero()) {
        details.push(format!(
            "estimated compile duration {} (based on previous run; excludes queue and restore time)",
            wait_time(duration)
        ));
    }
    if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    }
}

/// Exclusive occupancy of one invocation identity, machine-wide.
///
/// Concurrent builds duplicate work the permit pool can only pace: four CI
/// jobs compiling the same dependency graph run the same `rustc` invocation
/// four times, each burning a permit on a result the store is about to hold
/// anyway. A flight is a lock keyed by the invocation digest, taken just
/// before a real compilation starts. Whoever holds it compiles; anyone else
/// arriving at the same invocation blocks on the lock instead of the
/// compiler, then tries to restore the published result. Invocations can share
/// arguments while their input contents differ, so a restore can miss.
///
/// The handoff needs more than the lock, because a cold waiter has no way to
/// build the action key on its own: the key hashes inputs only the compiler's
/// dependency output names. So the holder leaves its input prediction in the
/// flight file when it publishes, and the waiter rehashes those inputs to
/// rebuild the key -- the same validation a manifest prediction gets, so a
/// stale or foreign record can only miss, never restore the wrong thing. The
/// file outlives the flight: a later build of the same invocation finds the
/// prediction even when its own manifest carries nothing, which is what turns
/// jobs that merely overlap -- rather than collide -- into hits.
///
/// Like the pool, this degrades to compiling: every failure returns `None`
/// and the compilation proceeds as if flights did not exist. A holder that
/// dies releases the lock with its process; a holder that publishes nothing
/// -- a failed or uncacheable compile -- wakes its waiters to a miss, and the
/// first of them compiles while holding the lock, giving later waiters a
/// chance to reuse its result. If the previous holder published a prediction
/// before releasing its lock but it does not restore, we release the lock before
/// compiling: different inputs must not serialize a queue of builds. Waiting
/// is bounded, and a timed-out build compiles without a flight. Predictions
/// are written atomically, including by compilers that released their lock.
pub(crate) struct Flight {
    lock: Option<fslock::LockFile>,
    path: PathBuf,
    adapter: &'static str,
    invocation: String,
    /// Whether another process held this invocation when we arrived.
    waited: bool,
    /// The prediction found under the lock, when it describes this invocation.
    inherited: Option<String>,
    published_while_waiting: bool,
    attempt: String,
    wait_duration: Duration,
}

impl Flight {
    /// Whether this process blocked behind another compiling the same thing.
    pub(crate) fn waited(&self) -> bool {
        self.waited
    }

    /// Whether the previous holder published the prediction found under the lock.
    pub(crate) fn published_while_waiting(&self) -> bool {
        self.published_while_waiting
    }

    /// Release occupancy while retaining the path for a later atomic `leave`.
    pub(crate) fn release(&mut self) {
        drop(self.lock.take());
    }

    /// Whether this flight gave up its lock after an unusable handoff.
    pub(crate) fn released(&self) -> bool {
        self.lock.is_none()
    }

    /// Finish the wrapper's restore attempt before returning or compiling.
    pub(crate) fn finish_restore(&mut self, hit: bool) {
        if !self.waited {
            return;
        }
        let outcome = if hit {
            "restore hit"
        } else if self.published_while_waiting() || self.adapter == WORKSPACE_FLIGHT {
            self.release();
            "restore missed, flight released"
        } else {
            "restore missed, flight kept"
        };
        crate::session::report_shim_wait_debug(&format!(
            "flight {}-{} waited {:.3}s: {outcome}",
            self.adapter,
            self.invocation,
            self.wait_duration.as_secs_f64()
        ));
    }

    /// The prediction the previous holder left, if any.
    pub(crate) fn inherited(&self) -> Option<&str> {
        self.inherited.as_deref()
    }

    /// Leave this compilation's prediction for whoever comes next.
    ///
    /// Written beside the lock file rather than into it, because the lock
    /// file's contents belong to the lock: releasing one truncates it. The
    /// write is atomic, so readers cannot see half a record even when a
    /// compiler has released its flight before publishing. It is not
    /// fsynced: a record lost to a crash costs the next build of this
    /// invocation a cold key, and a torn one fails to parse and is ignored.
    /// The disk round trip was paid once per compilation, on the shim's
    /// critical path, and build scripts that compile many C files at once
    /// queued behind each other on it.
    pub(crate) fn leave(&self, payload: &str) {
        if payload.len() > MAX_FLIGHT_PAYLOAD {
            return;
        }
        let record = FlightRecord {
            version: FLIGHT_VERSION,
            adapter: self.adapter.into(),
            invocation: self.invocation.clone(),
            payload: payload.into(),
            attempt: Some(self.attempt.clone()),
        };
        let written = serde_json::to_vec(&record)
            .map_err(jdx_err::Report::from)
            .and_then(|bytes| crate::util::write_advisory(&record_path(&self.path), &bytes));
        if let Err(error) = written {
            debug!("a flight prediction was not left behind: {error:#}");
        }
    }
}

/// Where the current holder's attempt identity lives, beside its lock.
fn attempt_path(lock_path: &Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".attempt");
    PathBuf::from(path)
}

/// Where one flight's prediction record lives, beside its lock.
fn record_path(lock_path: &Path) -> PathBuf {
    let mut path = lock_path.as_os_str().to_owned();
    path.push(".prediction");
    PathBuf::from(path)
}

/// How long an untouched flight is kept for.
///
/// A flight's files get a fresh timestamp every time its invocation
/// really compiles, so age here means nobody has compiled this identity in a
/// month -- and identities churn with every toolchain and dependency bump,
/// which is why the directory needs a sweep at all.
const FLIGHT_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Drop flight files whose invocations nobody compiles any more.
///
/// Run from `mbx gc` beside the store's own collection. Losing a record
/// costs at most one compilation that would have been a hit; a lock that
/// cannot be taken belongs to a live compilation and is left alone together
/// with its record.
pub(crate) fn prune_flights(cache_dir: &Path) {
    let dir = cache_dir.join(SCHEDULER_DIR).join(INFLIGHT_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let stale = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > FLIGHT_MAX_AGE)
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| {
            extension == "prediction" || extension == "attempt" || extension == "owner"
        }) {
            // Swept with its lock below while the lock exists; on its own it
            // is a leftover from an interrupted sweep.
            if stale(&path) && !path.with_extension("").exists() {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        let record = record_path(&path);
        if !stale(&path) || (record.exists() && !stale(&record)) {
            continue;
        }
        let Ok(mut lock) = fslock::LockFile::open(&path) else {
            continue;
        };
        if lock.try_lock().is_ok_and(|taken| taken) {
            let _ = std::fs::remove_file(&record);
            let _ = std::fs::remove_file(attempt_path(&path));
            let _ = std::fs::remove_file(owner_path(&path));
            // Closed before the removal, because Windows will not delete a
            // file that is still open anywhere.
            drop(lock);
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Drop test history no test binary has used for a month.
///
/// Every history file is written under the one [`TEST_HISTORY_LOCK`], which
/// is never removed, so a sweep holding it cannot race a writer: age is read
/// under the lock, and a file a test appended to a moment ago is no longer
/// stale by then. A lock somebody holds means tests are recording right now;
/// the sweep leaves everything for the next `mbx gc` rather than wait.
pub(crate) fn prune_test_history(cache_dir: &Path) {
    let scheduler = cache_dir.join(SCHEDULER_DIR);
    let Ok(entries) = std::fs::read_dir(scheduler.join(TEST_HISTORY_DIR)) else {
        return;
    };
    let Ok(mut lock) = mbx_cache_core::open_shared_lock(&scheduler.join(TEST_HISTORY_LOCK)) else {
        return;
    };
    if !lock.try_lock().is_ok_and(|taken| taken) {
        return;
    }
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let stale = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > FLIGHT_MAX_AGE);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        // The file stays: it holds the prediction the next build of this
        // invocation restores from. Only the lock is released.
        drop(self.lock.take());
    }
}

/// Join the flight for one invocation, becoming its compiler.
///
/// Returns holding the lock. If another process was already compiling this
/// invocation, that means having waited for it to finish -- which is the
/// point: on waking, `inherited` usually restores and the compiler never
/// runs. `None` means flights could not be used or the wait reached its
/// limit; the compilation just runs.
pub(crate) fn flight(adapter: &'static str, invocation: &str, label: &str) -> Option<Flight> {
    join(adapter, invocation, label, FlightWait::default())
}

/// The adapter of a workspace crate's flight, keyed by action rather than
/// invocation. Nothing queues behind a miss here: a holder that left nothing
/// usually failed to compile these exact inputs, and every other checkout
/// would otherwise repeat that failure in turn.
const WORKSPACE_FLIGHT: &str = "rustc-action";

/// Join the flight for one workspace crate's action key.
///
/// `expected` is how long the compile took when the prediction behind the key
/// was made. A new key has no record of its own to bound the wait by.
pub(crate) fn workspace_flight(
    action: &str,
    label: &str,
    expected: Option<Duration>,
) -> Option<Flight> {
    let policy = FlightWait {
        expected,
        ..Default::default()
    };
    join(WORKSPACE_FLIGHT, action, label, policy)
}

fn join(
    adapter: &'static str,
    invocation: &str,
    label: &str,
    policy: FlightWait,
) -> Option<Flight> {
    let pool = pool()?;
    match flight_at_inner(
        &pool.dir,
        adapter,
        invocation,
        label,
        policy,
        || {},
        crate::session::report_shim_progress,
    ) {
        Ok(flight) => Some(flight),
        Err(error) => {
            debug!("compiling outside a flight: {error:#}");
            None
        }
    }
}

const FLIGHT_POLL_MAX: Duration = Duration::from_millis(100);
const FLIGHT_WAIT_MIN: Duration = Duration::from_secs(10 * 60);

struct FlightWait {
    notice: Duration,
    limit: Option<Duration>,
    /// The compile time to expect when the flight has no record of one.
    expected: Option<Duration>,
}

impl Default for FlightWait {
    fn default() -> Self {
        Self {
            notice: SLOW_WAIT_NOTICE,
            limit: None,
            expected: None,
        }
    }
}

#[cfg(test)]
fn flight_wait_limit(record: Option<&[u8]>) -> Duration {
    duration_wait_limit(previous_compiler_duration(record))
}

fn duration_wait_limit(previous: Option<Duration>) -> Duration {
    previous
        .map(|duration| duration.saturating_mul(4).max(FLIGHT_WAIT_MIN))
        .unwrap_or(FLIGHT_WAIT_MIN)
}

fn previous_compiler_duration(record: Option<&[u8]>) -> Option<Duration> {
    record
        .and_then(|bytes| serde_json::from_slice::<FlightRecord>(bytes).ok())
        .and_then(|record| serde_json::from_str::<serde_json::Value>(&record.payload).ok())
        .and_then(|payload| {
            payload
                .get("compiler_duration_ns")
                .and_then(|value| value.as_u64())
        })
        .map(Duration::from_nanos)
}

#[cfg(test)]
fn flight_at(pool_dir: &Path, adapter: &'static str, invocation: &str) -> Result<Flight> {
    flight_at_inner(
        pool_dir,
        adapter,
        invocation,
        invocation,
        FlightWait::default(),
        || {},
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
fn flight_at_inner(
    pool_dir: &Path,
    adapter: &'static str,
    invocation: &str,
    label: &str,
    policy: FlightWait,
    on_wait: impl FnOnce(),
    mut warning: impl FnMut(&str),
) -> Result<Flight> {
    let _phase = crate::phase_timing::phase("flight_wait");
    let dir = pool_dir.join(INFLIGHT_DIR);
    std::fs::create_dir_all(&dir)
        .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
    let path = dir.join(format!("{adapter}-{invocation}"));
    let mut lock = mbx_cache_core::open_shared_lock(&path)?;
    let waited = !lock.try_lock()?;
    let started = Instant::now();
    if waited {
        let previous = std::fs::read(record_path(&path)).ok();
        let previous_duration = previous_compiler_duration(previous.as_deref()).or(policy.expected);
        let limit = policy
            .limit
            .unwrap_or_else(|| duration_wait_limit(previous_duration));
        drop(previous);
        crate::session::report_shim_flight_join_debug(&format!(
            "waiting for flight {adapter}-{invocation}"
        ));
        on_wait();
        let mut delay = POLL_INITIAL;
        let mut last_notice: Option<Duration> = None;
        loop {
            let elapsed = started.elapsed();
            if elapsed >= limit {
                warning(&format!(
                    "stopped waiting after {:.1} minutes for another build compiling {label} with the same arguments; this build is compiling it itself",
                    elapsed.as_secs_f64() / 60.0
                ));
                jdx_err::bail!("flight {adapter}-{invocation} wait limit reached");
            }
            if lock.try_lock()? {
                break;
            }
            if elapsed.saturating_sub(last_notice.unwrap_or_default()) >= policy.notice {
                warning(&format!(
                    "{} ({}) for another build compiling {label} with the same arguments{}; this build will reuse its result if it matches, or compile when it finishes",
                    if last_notice.is_none() {
                        "waiting"
                    } else {
                        "still waiting"
                    },
                    wait_time(elapsed),
                    flight_owner_status(&path, previous_duration),
                ));
                last_notice = Some(elapsed);
            }
            std::thread::sleep(
                jittered(delay)
                    .min(FLIGHT_POLL_MAX)
                    .min(limit.saturating_sub(started.elapsed())),
            );
            delay = (delay * 2).min(FLIGHT_POLL_MAX);
        }
    }
    // Both reads happen under the lock. A holder may publish before we even
    // arrive, or spend time storing artifacts after publishing its prediction.
    let previous_attempt = std::fs::read_to_string(attempt_path(&path)).ok();
    let record = std::fs::read(record_path(&path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<FlightRecord>(&bytes).ok())
        .filter(|record| {
            record.version == FLIGHT_VERSION
                && record.adapter == adapter
                && record.invocation == invocation
        });
    let published_while_waiting = waited
        && previous_attempt.as_ref().is_some_and(|attempt| {
            record.as_ref().and_then(|record| record.attempt.as_ref()) == Some(attempt)
        });
    let inherited = record.map(|record| record.payload);
    // Establish this attempt before returning to either compiler wrapper.
    // A failed write abandons coordination instead of compiling with a stale id.
    // A process killed before this write has not begun its compilation; the
    // last established attempt remains the one whose publication we inspected.
    let attempt = crate::util::random_string(32);
    crate::util::write_advisory(&attempt_path(&path), attempt.as_bytes())?;
    let owner = FlightOwner {
        attempt: attempt.clone(),
        pid: std::process::id(),
        build: std::env::var(SCHED_BUILD_ID_ENV).ok(),
        started: crate::util::Stamp::now(),
    };
    if let Ok(bytes) = serde_json::to_vec(&owner) {
        let _ = crate::util::write_advisory(&owner_path(&path), &bytes);
    }
    Ok(Flight {
        lock: Some(lock),
        path,
        adapter,
        invocation: invocation.to_string(),
        waited,
        inherited,
        published_while_waiting,
        attempt,
        wait_duration: started.elapsed(),
    })
}

/// Peak compiler RSS by crate name, machine-wide.
///
/// Read the way the savings tally is: anything unreadable is an empty ledger,
/// because refusing to schedule over a corrupt file would help nobody.
#[derive(Debug, Serialize, Deserialize)]
struct MemoryLedger {
    version: u8,
    crates: BTreeMap<String, u64>,
    /// Recent link measurements, newest last, whatever crate they came from.
    link_peaks: Vec<u64>,
    /// Average cores each test binary kept busy, by demand name.
    #[serde(default)]
    cpus: BTreeMap<String, u64>,
    /// Cores each compile mode or link profile was measured keeping busy,
    /// when more than one. Kept apart from `cpus`, with its own cap, so that
    /// compilations can never evict what test binaries were measured using.
    #[serde(default)]
    compiler_cpus: BTreeMap<String, u64>,
    /// Recent link measurements by code-generation profile, newest last.
    #[serde(default)]
    profile_link_peaks: BTreeMap<String, Vec<u64>>,
    /// Program link keys that a failed compile, which may never have reached
    /// the linker, has recorded since a link last succeeded. A harness shares
    /// the key, but is charged as though it were not here.
    #[serde(default)]
    unlinked: BTreeSet<String>,
    /// Successful non-link samples, capped at the trust threshold. Peaks stay
    /// in `crates` so old shims preserve them, but dropping counts is safe.
    #[serde(default)]
    compile_samples: BTreeMap<String, u8>,
    /// Recent successful unwrapped peaks (plus doubled OOM peaks), newest last.
    #[serde(default)]
    memory_windows: BTreeMap<String, Vec<u64>>,
    /// Log-ratio scores. The distinct field ignores old standardized scores.
    #[serde(default, rename = "memory_log_ratios")]
    memory_residuals: BTreeMap<String, Vec<f64>>,
    /// Independent causal calibration for previously unsampled compile modes.
    #[serde(default)]
    sibling_residuals: Vec<f64>,
    /// Between-mode spread, recomputed from the surviving windows on read.
    #[serde(default = "memory::default_sibling_spread")]
    sibling_spread: f64,
    /// Derived once per read, never persisted alongside the raw observations.
    #[serde(skip)]
    pooled_spreads: BTreeMap<String, f64>,
}

impl Default for MemoryLedger {
    fn default() -> Self {
        Self {
            version: 0,
            crates: BTreeMap::new(),
            link_peaks: Vec::new(),
            cpus: BTreeMap::new(),
            compiler_cpus: BTreeMap::new(),
            profile_link_peaks: BTreeMap::new(),
            unlinked: BTreeSet::new(),
            compile_samples: BTreeMap::new(),
            memory_windows: BTreeMap::new(),
            memory_residuals: BTreeMap::new(),
            sibling_residuals: Vec::new(),
            sibling_spread: memory::default_sibling_spread(),
            pooled_spreads: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TestMeasurement {
    peak: Option<u64>,
    cores: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryHeader {
    count: u64,
    maximum: TestMeasurement,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryLookup {
    test: Option<TestMeasurement>,
    header: TestHistoryHeader,
}

#[derive(Debug, Clone, Copy, Default)]
struct TestHistoryRecord {
    hash: u64,
    measurement: TestMeasurement,
}

/// The machine-wide permit pool one process draws from.
pub(crate) struct Pool {
    pub(crate) dir: PathBuf,
    /// Where leases and waiters live when this pool is a slice of another,
    /// such as the cores a nextest run reserved. History, ledgers and logs
    /// stay in `dir`.
    scope: Option<PathBuf>,
    capacity: u64,
    domain_capacity: u64,
    /// The original combined CPU/memory ceiling, written for old readers.
    legacy_domain_capacity: u64,
    memory_capacity: u64,
    domain_memory_capacity: u64,
    /// How many more cores `domain_capacity` would allow without this
    /// process's CPU affinity, as under `taskset`. Zero when unpinned.
    cpus_outside_affinity: u64,
    /// A per-Cargo-build ceiling, separate from the machine-wide capacity.
    build: Option<(String, u64)>,
    /// Whether a permit from this pool lets its compiler's children skip
    /// admission (`MBX_SCHED_PERMIT_HELD`). Only the process-wide pool does.
    export_permit_marker: bool,
    /// Original memory share, retained for fallback guesses and old readers.
    /// Zero disables memory predictions and the available-memory gate.
    bytes_per_permit: u64,
    events: bool,
    priority: SchedulerPriority,
    /// The most to guess an unmeasured nextest test uses, inside a run's
    /// reservation; see `guessing_tests_at`.
    test_guess: Option<u64>,
    /// Probe for currently available memory, injectable for tests.
    available_memory: fn() -> Option<crate::util::Available>,
    pressure: bool,
    pressure_probe: fn() -> crate::pressure::Reading,
    /// The memory domain `pressure_probe` reads, injectable for tests. Pools
    /// in different containers share leases but not pressure state.
    pressure_domain: &'static str,
    /// The memory cgroups this process sits in, recorded in its leases so
    /// that a waiter can tell which compilations hold the memory it is short
    /// of. Injectable for tests.
    memory_cgroups: &'static [String],
    /// Whether a lease's cgroups sit inside a short cgroup, injectable for
    /// tests.
    cgroup_contains: CgroupContains,
    clock: fn() -> u64,
    /// Source of the counter in lease names, injectable for tests.
    lease_nonce: fn() -> u64,
}

impl RunSize {
    /// Whether a reservation of `held` is too small for this run.
    pub(crate) fn outgrows(&self, held: &RunSize) -> bool {
        let total = |size: &RunSize| size.memory.map(|memory| memory.total);
        self.cpus > held.cpus || total(self) > total(held)
    }
}

/// What one nextest run reserves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunSize {
    pub(crate) cpus: u64,
    /// `None` when memory is not scheduled.
    pub(crate) memory: Option<RunMemory>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunMemory {
    pub(crate) total: u64,
    /// What `total` allows each test, before any cap.
    pub(crate) per_test: u64,
    /// Whether any binary in the run has a recorded peak.
    pub(crate) measured: bool,
}

/// The pool this process schedules against, or `None` when scheduling is off.
///
/// Resolved once: from the session's environment when one is running, and from
/// configuration for a persistent wrapper that has no session. Resolution
/// failures turn scheduling off rather than failing the compilation.
pub(crate) fn pool() -> Option<&'static Pool> {
    static POOL: OnceLock<Option<Pool>> = OnceLock::new();
    POOL.get_or_init(resolve_pool).as_ref()
}

/// Construct the pool used by `mbx reserve`.
///
/// Reservations are explicit user requests, unlike compiler shims where a
/// broken scheduler must fail open. Keep their priority separate from the
/// configured default: an unattended external job may deliberately yield to
/// normal builds without changing the priority of every later Cargo command.
pub(crate) fn reservation_pool(config: &Config, priority: SchedulerPriority) -> Option<Pool> {
    let scheduler = &config.scheduler;
    scheduler.enabled.then(|| {
        let permits = scheduler.permits();
        let mut pool = Pool::new(
            config.cache_dir.join(SCHEDULER_DIR),
            permits,
            bytes_per_permit(scheduler.memory_bytes, permits),
            priority,
        );
        pool.set_local_budget(
            scheduler.memory_bytes.unwrap_or(0),
            scheduler.memory_is_default,
            local_cpus(scheduler.reserve_cpus),
            crate::util::memory_total_bytes(),
        );
        pool.set_cpus_outside_affinity(domain_cpus(), scheduler.reserve_cpus);
        pool.events = config.events;
        pool.pressure = scheduler.pressure;
        // A reserved command runs where it is started; supervision moves
        // only compilers.
        pool
    })
}

fn resolve_pool() -> Option<Pool> {
    match std::env::var_os(SCHED_DIR_ENV) {
        Some(dir) if dir.is_empty() => None,
        Some(dir) => {
            let capacity = env_number(SCHED_SLOTS_ENV).unwrap_or_else(default_capacity);
            let mut pool = Pool::new(
                PathBuf::from(dir),
                capacity,
                env_number(SCHED_SLOT_BYTES_ENV).unwrap_or(0),
                std::env::var(SCHED_PRIORITY_ENV)
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_default(),
            );
            pool.events = env_number(SCHED_EVENTS_ENV) != Some(0);
            // The session exports the CPU count before and after the reserve.
            let reserve =
                env_number(SCHED_CPUS_ENV).map_or(0, |cpus| cpus.saturating_sub(capacity));
            pool.set_local_budget(
                env_number(SCHED_MEMORY_BYTES_ENV)
                    .unwrap_or_else(|| capacity.saturating_mul(pool.bytes_per_permit)),
                env_number(SCHED_MEMORY_DEFAULT_ENV) == Some(1),
                local_cpus(reserve),
                crate::util::memory_total_bytes(),
            );
            pool.set_cpus_outside_affinity(domain_cpus(), reserve);
            pool.pressure = env_number(SCHED_PRESSURE_ENV) == Some(1);
            pool.export_permit_marker = true;
            pool.build = std::env::var(SCHED_BUILD_ID_ENV)
                .ok()
                .filter(|id| !id.is_empty())
                .map(|id| {
                    let slots = env_number(SCHED_BUILD_SLOTS_ENV)
                        .unwrap_or(capacity)
                        .clamp(1, capacity.max(1));
                    (id, slots)
                });
            Some(pool)
        }
        None => match Config::load() {
            Ok(config) => Pool::from_config(&config),
            Err(error) => {
                debug!("compile scheduling is off; configuration did not load: {error:#}");
                None
            }
        },
    }
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

fn default_capacity() -> u64 {
    std::thread::available_parallelism().map_or(1, |cpus| cpus.get() as u64)
}

/// The CPUs this process's own builds may use: its CPU limit, less the
/// reserve. The reserve also comes off the shared pool, so a bare host or a
/// single container keeps the budget it had before the pool was sized from
/// the machine.
fn local_cpus(reserve: u64) -> u64 {
    default_capacity().saturating_sub(reserve).max(1)
}

/// The CPUs this process's cgroup may use, whatever its own affinity.
fn domain_cpus() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let cpus = crate::util::machine_cpus();
        crate::cgroup::cpu_limit().map_or(cpus, |limit| cpus.min(limit))
    }
    #[cfg(not(target_os = "linux"))]
    {
        default_capacity()
    }
}

/// The environment a session hands its shims so they schedule consistently.
///
/// An explicit empty directory means "off", stated rather than omitted for the
/// reason `VERIFY_ENV` always is: an absent key would leave a shim resolving
/// configuration on its own, which is the standalone path, not a disabled one.
/// The environment for a Cargo build whose own jobserver may be narrower.
pub(crate) fn session_environment_with_jobs(
    config: &Config,
    cargo_jobs: Option<u64>,
) -> Vec<(String, String)> {
    let scheduler = &config.scheduler;
    if !scheduler.enabled || covered_by_enclosing_reservation() {
        return vec![(SCHED_DIR_ENV.into(), String::new())];
    }
    let permits = scheduler.permits();
    let local_permits = permits.min(local_cpus(scheduler.reserve_cpus));
    let build_permits = cargo_jobs.map_or(local_permits, |jobs| local_permits.min(jobs.max(1)));
    vec![
        (
            SCHED_DIR_ENV.into(),
            config
                .cache_dir
                .join(SCHEDULER_DIR)
                .to_string_lossy()
                .into_owned(),
        ),
        (SCHED_EVENTS_ENV.into(), u8::from(config.events).to_string()),
        (SCHED_SLOTS_ENV.into(), permits.to_string()),
        (SCHED_CPUS_ENV.into(), scheduler.cpus.to_string()),
        (
            SCHED_MEMORY_BYTES_ENV.into(),
            scheduler.memory_bytes.unwrap_or(0).to_string(),
        ),
        (
            SCHED_MEMORY_DEFAULT_ENV.into(),
            u8::from(scheduler.memory_is_default).to_string(),
        ),
        (
            SCHED_PRESSURE_ENV.into(),
            u8::from(scheduler.pressure).to_string(),
        ),
        (
            SCHED_SLOT_BYTES_ENV.into(),
            bytes_per_permit(
                Some(domain_memory_ceiling(
                    scheduler.memory_bytes.unwrap_or(0),
                    scheduler.memory_is_default,
                    crate::util::memory_total_bytes(),
                )),
                local_permits,
            )
            .to_string(),
        ),
        (
            SCHED_PRIORITY_ENV.into(),
            scheduler.priority.as_str().into(),
        ),
        (
            SCHED_SUSPEND_ENV.into(),
            u8::from(suspends(scheduler)).to_string(),
        ),
        (
            "MBX_SCHED_CGROUP_ROOT".into(),
            scheduler
                .cgroup_root
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned()),
        ),
        (SCHED_BUILD_ID_ENV.into(), crate::util::random_string(12)),
        (SCHED_BUILD_SLOTS_ENV.into(), build_permits.to_string()),
    ]
}

/// Whether compiler supervision is on; see `supervision::prepare`.
fn suspends(scheduler: &crate::config::SchedulerSettings) -> bool {
    scheduler.suspend && scheduler.pressure && scheduler.memory_bytes.is_some()
}

fn bytes_per_permit(memory_bytes: Option<u64>, cpus: u64) -> u64 {
    memory_bytes.map_or(0, |memory| memory / cpus.max(1))
}

/// Record what the compiler that just ran cost, for the next admission.
///
/// Crates that fit inside one permit are not worth remembering -- except
/// links that succeeded, whose measurement is what retires the static floor
/// they are otherwise charged. A compiler killed by SIGKILL -- the Linux OOM
/// killer's signature -- is recorded *heavier* than it measured, so the retry
/// runs with more room instead of repeating the crash.
pub(crate) fn record_compiler_memory(demand: &Demand, status: &ExitStatus) {
    let Some(pool) = pool() else {
        return;
    };
    pool.note_compilation(demand, status);
}

/// When this process last started a compiler, and when that compiler last
/// exited. Supervision is set up before the compiler starts, which can wait
/// on other builds, and torn down after it exits; a [`CompilerRun`] measures
/// wall time between these two instead, so neither counts as time it ran.
static COMPILER_SPAWNED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
static COMPILER_EXITED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Count what `child` and the processes it starts use, so that it can be read
/// back once they have exited. Unix does this itself, for every child.
pub(crate) fn measure_child(child: &Child) {
    #[cfg(windows)]
    if let Some(usage) = crate::job_usage::JobUsage::current() {
        usage.add(child);
    }
    #[cfg(not(windows))]
    let _ = child;
}

/// Note that a compiler process has just been started.
pub(crate) fn note_compiler_spawned(child: &Child) {
    measure_child(child);
    if let Ok(mut spawned) = COMPILER_SPAWNED.lock() {
        *spawned = Some(Instant::now());
    }
}

/// Note that the compiler this process started has just exited.
pub(crate) fn note_compiler_exited() {
    if let Ok(mut exited) = COMPILER_EXITED.lock() {
        *exited = Some(Instant::now());
    }
}

/// The CPU time and wall time of one compiler run on this machine, both
/// measured from when the compiler starts, so that neither a build server's
/// attempt, the wait for a permit, nor supervision setup counts as time it
/// ran.
pub(crate) struct CompilerRun {
    cpu_before: Option<Duration>,
    started: Instant,
}

impl CompilerRun {
    pub(crate) fn start() -> Self {
        Self {
            cpu_before: child_cpu_time(),
            started: Instant::now(),
        }
    }

    /// CPU time of the children reaped since the run started, and how long
    /// the compiler ran. `None` where CPU time cannot be measured.
    pub(crate) fn finish(&self) -> Option<(Duration, Duration)> {
        let spawned = COMPILER_SPAWNED.lock().ok().and_then(|spawned| *spawned);
        let began = spawned
            .filter(|spawned| *spawned > self.started)
            .unwrap_or(self.started);
        let exited = COMPILER_EXITED.lock().ok().and_then(|exited| *exited);
        let wall = exited
            .filter(|exited| *exited > began)
            .map_or_else(|| began.elapsed(), |exited| exited - began);
        let cpu = child_cpu_time()?.saturating_sub(self.cpu_before?);
        Some((cpu, wall))
    }
}

/// Record the cores a compiler that ran here kept busy, for its next
/// admission. `own_permit` says whether the compile held a permit of its own.
///
/// A compile nested inside another compiler's permit records nothing: the
/// process that holds the permit reaps it and counts its CPU time. One that
/// ran unscheduled because admission failed is recorded like any other.
pub(crate) fn record_compiler_cpu(
    demand: &Demand,
    status: &ExitStatus,
    run: Option<(Duration, Duration)>,
    own_permit: bool,
) {
    let Some((cpu, wall)) = run else {
        return;
    };
    if !status.success() || !demand.count_compile_samples || wall < MIN_COMPILER_CPU_SAMPLE {
        return;
    }
    let (Some(pool), Some(key)) = (pool(), demand.cpu_key()) else {
        return;
    };
    // Without a memory budget a compile's admission reads no history, so
    // there is nothing to record for it.
    if pool.bytes_per_permit == 0 {
        return;
    }
    if !own_permit
        && pool.permit_held_by_enclosing(std::env::var(SCHED_PERMIT_HELD_ENV).ok().as_deref())
    {
        return;
    }
    let cores = average_cores(cpu, wall);
    if let Err(error) = pool.record_compiler_cpu(&key, cores) {
        debug!("compiler CPU use was not recorded: {error:#}");
    }
}

/// Record what a finished test binary or nextest test cost, for its next
/// admission: its peak memory, and the average cores it kept busy when it
/// exited on its own.
pub(crate) fn record_test_run(demand: &Demand, status: &ExitStatus, cores: Option<u64>) {
    let Some(pool) = pool() else {
        return;
    };
    let Some(identity) = &demand.per_test else {
        pool.note_compilation(demand, status);
        if let Err(error) = pool.record_suite_run(demand, status, child_peak_rss_bytes(), cores) {
            debug!("test measurements were not recorded: {error:#}");
        }
        return;
    };
    let measured = child_peak_rss_bytes();
    pool.observe(demand, status, measured);
    // A successful test is a true reading of what it costs, so it is recorded
    // whatever it measured, the way a successful link is: that is what lets a
    // light test retire the unmeasured default. A failure can only show that
    // a test is heavy.
    let peak = measured.and_then(|measured| {
        ledger_peak(
            measured,
            oom_killed(status),
            true,
            status.success(),
            pool.bytes_per_permit,
        )
    });
    if let Err(error) = pool.record_test_measurement(identity, peak, cores) {
        debug!("test measurements were not recorded: {error:#}");
    }
}

/// Cores kept busy on average: CPU time over the wall time it took, to the
/// nearest whole core and never less than one. The nearest rather than the
/// next, because a suite that averaged just over one core is a one-core suite
/// with a helper thread, not a two-core one.
pub(crate) fn average_cores(cpu: Duration, wall: Duration) -> u64 {
    if wall.is_zero() {
        return 1;
    }
    (cpu.as_secs_f64() / wall.as_secs_f64()).round().max(1.0) as u64
}

// Explicit shared-pool budgets describe the host. Keep the process's own
// CPU/cgroup budget as a second ceiling across every build in its domain.
// A memory budget that fits in local memory is a local budget: it applies as
// configured, so only a larger one is held to 85% of the local memory.
fn local_memory_ceiling(budget: u64, local: Option<u64>) -> u64 {
    local.map_or(budget, |bytes| {
        if budget > bytes {
            bytes / 100 * 85
        } else {
            budget
        }
    })
}

// Preserve fe73826's combined scalar calculation, including permit rounding
// and its one-permit minimum. Old readers cannot see the independent ceilings.
fn legacy_local_ceiling(
    capacity: u64,
    bytes_per_permit: u64,
    cpus: u64,
    memory: Option<u64>,
) -> u64 {
    let memory = if bytes_per_permit == 0 {
        capacity
    } else {
        memory.map_or(capacity, |bytes| {
            // The budget admission enforces. Permit rounding puts it fewer
            // than `capacity` bytes below the configured value.
            let budget = capacity.saturating_mul(bytes_per_permit);
            if budget > bytes {
                (bytes / 100 * 85) / bytes_per_permit
            } else {
                capacity
            }
        })
    };
    capacity.min(cpus).min(memory).max(1)
}

/// The memory ceiling for builds in this process's domain. The machine default
/// describes the whole host, so it always leaves a cgroup 15% of its limit,
/// as the default did when it was measured inside the container.
fn domain_memory_ceiling(budget: u64, is_default: bool, local: Option<u64>) -> u64 {
    if is_default {
        local.map_or(budget, |bytes| budget.min(bytes / 100 * 85))
    } else {
        local_memory_ceiling(budget, local)
    }
}

/// Pure local ceilings, independently applied to each physical axis.
fn local_ceiling(cpu: u64, memory: u64, local_cpus: u64, local_memory: Option<u64>) -> Resources {
    Resources {
        cpu: cpu.min(local_cpus).max(1),
        memory_bytes: local_memory_ceiling(memory, local_memory),
    }
}

impl Pool {
    // `memory` and `self.capacity` are the shared pool's budgets. The domain
    // gets the process's own CPUs (already less the reserve) and memory limit.
    fn set_local_budget(
        &mut self,
        memory: u64,
        memory_is_default: bool,
        local_cpus: u64,
        local_memory: Option<u64>,
    ) {
        self.memory_capacity = memory;
        let domain = Resources {
            cpu: local_ceiling(self.capacity, memory, local_cpus, local_memory).cpu,
            memory_bytes: domain_memory_ceiling(memory, memory_is_default, local_memory),
        };
        self.domain_capacity = domain.cpu;
        self.domain_memory_capacity = domain.memory_bytes;
        self.bytes_per_permit = bytes_per_permit(Some(domain.memory_bytes), domain.cpu);
        self.legacy_domain_capacity =
            legacy_local_ceiling(domain.cpu, self.bytes_per_permit, local_cpus, local_memory);
    }

    /// `domain_cpus` is what the cgroup may use and `reserve` what
    /// `scheduler.reserve_cpus` takes off it. Call after `set_local_budget`.
    fn set_cpus_outside_affinity(&mut self, domain_cpus: u64, reserve: u64) {
        let unpinned = domain_cpus
            .saturating_sub(reserve)
            .max(1)
            .min(self.capacity);
        self.cpus_outside_affinity = unpinned.saturating_sub(self.domain_capacity);
    }

    fn effective_budget(&self) -> Resources {
        self.priority_budget(
            Resources {
                cpu: self.capacity,
                memory_bytes: self.memory_capacity,
            },
            self.priority == SchedulerPriority::Low && self.priority_wait_is_fresh(),
        )
    }

    fn priority_budget(&self, budget: Resources, waiting: bool) -> Resources {
        if self.priority != SchedulerPriority::Low || !waiting {
            return budget;
        }
        let remaining = |capacity: u64| {
            if capacity == 0 {
                0
            } else {
                capacity - (capacity / 4).max(1).min(capacity - 1)
            }
        };
        Resources {
            cpu: remaining(budget.cpu),
            memory_bytes: remaining(budget.memory_bytes),
        }
    }

    pub(crate) fn new(
        dir: PathBuf,
        capacity: u64,
        bytes_per_permit: u64,
        priority: SchedulerPriority,
    ) -> Self {
        let local_cpus = default_capacity();
        let local_memory = crate::util::memory_total_bytes();
        Self {
            dir,
            scope: None,
            capacity: capacity.max(1),
            domain_capacity: local_ceiling(capacity, 0, local_cpus, None).cpu,
            legacy_domain_capacity: legacy_local_ceiling(
                capacity,
                bytes_per_permit,
                local_cpus,
                local_memory,
            ),
            memory_capacity: capacity.saturating_mul(bytes_per_permit),
            domain_memory_capacity: local_memory_ceiling(
                capacity.saturating_mul(bytes_per_permit),
                local_memory,
            ),
            cpus_outside_affinity: 0,
            build: None,
            export_permit_marker: false,
            bytes_per_permit,
            events: true,
            priority,
            test_guess: None,
            available_memory: crate::util::memory_available,
            pressure: true,
            pressure_probe: crate::pressure::probe,
            pressure_domain: crate::pressure::domain(),
            memory_cgroups: memory_cgroups(),
            cgroup_contains,
            clock: crate::pressure::now_ms,
            lease_nonce: next_lease_nonce,
        }
    }

    /// Who holds this pool's capacity, the most cores first, with every lease
    /// of one name counted together.
    pub(crate) fn holders(&self) -> Result<Vec<Holder>> {
        let mut registrar = mbx_cache_core::open_shared_lock(&self.scope_dir().join(POOL_LOCK))?;
        registrar.lock()?;
        let live = scan_leases(&self.scope_dir().join(LEASES_DIR))?;
        drop(registrar);
        let mut holders: Vec<Holder> = Vec::new();
        for lease in live {
            let cpu = lease.resources().cpu;
            match holders.iter_mut().find(|holder| holder.name == lease.name) {
                Some(holder) => {
                    holder.cpu = holder.cpu.saturating_add(cpu);
                    holder.leases += 1;
                }
                None => holders.push(Holder {
                    name: lease.name,
                    cpu,
                    leases: 1,
                }),
            }
        }
        holders.sort_by(|a, b| b.cpu.cmp(&a.cpu).then_with(|| a.name.cmp(&b.name)));
        Ok(holders)
    }

    /// Rewrite the lease this process was last granted to say its compiler
    /// now sits in `cgroup`, after compiler supervision moved it there, or,
    /// with `None` once that compiler is done, back where it was granted:
    /// one permit can cover a retried compiler that runs unsupervised.
    ///
    /// A lease is written at admission, before supervision decides whether
    /// the compiler moves, so it first names this process's own cgroups. A
    /// moved compiler's memory is charged under `scheduler.cgroup_root`
    /// instead, and a gate short of that memory has to find it there. Only
    /// compiler wrappers are supervised, and each launches the compiler its
    /// last grant admitted. Rewritten under the registrar lock, so no
    /// admission reads a lease half-written; a lease that cannot be rewritten
    /// keeps its old place. Only Linux supervision moves compilers.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn relocate_lease(&self, cgroup: Option<&str>) {
        let Some(path) = LAST_GRANT
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&self.dir)
            .cloned()
        else {
            return;
        };
        let Ok(mut registrar) = mbx_cache_core::open_shared_lock(&self.dir.join(POOL_LOCK)) else {
            return;
        };
        if registrar.lock().is_err() {
            return;
        }
        let Some(mut lease) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Lease>(&bytes).ok())
        else {
            return;
        };
        lease.cgroups = match cgroup {
            Some(cgroup) => Some(vec![cgroup.into()]),
            None => (!self.memory_cgroups.is_empty()).then(|| self.memory_cgroups.to_vec()),
        };
        lease.written = Some(crate::util::Stamp::now());
        if let Ok(record) = serde_json::to_vec(&lease) {
            // Truncating and rewriting keeps the holder's lock on the file.
            let _ = std::fs::write(&path, record);
        }
    }

    fn from_config(config: &Config) -> Option<Self> {
        let scheduler = &config.scheduler;
        let permits = scheduler.permits();
        scheduler.enabled.then(|| {
            let mut pool = Self::new(
                config.cache_dir.join(SCHEDULER_DIR),
                permits,
                bytes_per_permit(scheduler.memory_bytes, permits),
                scheduler.priority,
            );
            pool.set_local_budget(
                scheduler.memory_bytes.unwrap_or(0),
                scheduler.memory_is_default,
                local_cpus(scheduler.reserve_cpus),
                crate::util::memory_total_bytes(),
            );
            pool.set_cpus_outside_affinity(domain_cpus(), scheduler.reserve_cpus);
            pool.events = config.events;
            pool.pressure = scheduler.pressure;
            pool
        })
    }

    /// Wait for capacity to run one real compilation.
    ///
    /// `None` means the pool could not be used and the compilation should run
    /// unscheduled; it never means the compilation should not run.
    pub(crate) fn admit(&self, demand: &Demand) -> Option<Permit> {
        let held = std::env::var(SCHED_PERMIT_HELD_ENV).ok();
        let mut permit = self.admit_unless_held(demand, held.as_deref())?;
        if self.export_permit_marker {
            permit.held_for_build = self.build.as_ref().map(|(build, _)| build.clone());
        }
        Some(permit)
    }

    /// [`Pool::admit`] for work that another machine could run instead.
    ///
    /// `spill` is asked only once the request would have to wait here: first
    /// at that moment, then at growing intervals while it stays queued. It is
    /// given how long the request has waited. Returning a value takes the
    /// request out of the local queue, so the work it stands for must then run
    /// without a permit from this pool. The request keeps its place in the
    /// queue while `spill` is asked, which is why `spill` should answer
    /// quickly and do the work itself only after this returns.
    // Only the build-server worker, which runs on Linux alone, calls this
    // outside tests; clients use `admit_or_offload`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn admit_or_spill<S>(
        &self,
        demand: &Demand,
        spill: &mut dyn FnMut(Duration) -> Option<S>,
    ) -> Admission<S> {
        self.admit_or_spill_keeping(demand, spill, false)
    }

    /// [`Self::admit_or_spill`], and offered to `spill` before it starts if a
    /// local slot would leave too little of this machine free for work that
    /// can only run here (see [`OFFLOAD_RESERVE_DIVISOR`]). Declined there,
    /// it is admitted here as if it had not been offered.
    pub(crate) fn admit_or_offload<S>(
        &self,
        demand: &Demand,
        spill: &mut dyn FnMut(Duration) -> Option<S>,
    ) -> Admission<S> {
        self.admit_or_spill_keeping(demand, spill, true)
    }

    fn admit_or_spill_keeping<S>(
        &self,
        demand: &Demand,
        spill: &mut dyn FnMut(Duration) -> Option<S>,
        keep_free: bool,
    ) -> Admission<S> {
        let held = std::env::var(SCHED_PERMIT_HELD_ENV).ok();
        match self.admit_spilling(demand, held.as_deref(), Some(spill), keep_free) {
            Admission::Local(Some(mut permit)) => {
                if self.export_permit_marker {
                    permit.held_for_build = self.build.as_ref().map(|(build, _)| build.clone());
                }
                Admission::Local(Some(permit))
            }
            other => other,
        }
    }

    /// Whether `held`, the build an enclosing compiler says it holds a permit
    /// for, is this pool's build: then a compile beneath it asks for no permit
    /// of its own.
    fn permit_held_by_enclosing(&self, held: Option<&str>) -> bool {
        self.build
            .as_ref()
            .is_some_and(|(build, _)| held == Some(build.as_str()))
    }

    /// `held` is the build an enclosing compiler says it holds a permit for.
    fn admit_unless_held(&self, demand: &Demand, held: Option<&str>) -> Option<Permit> {
        match self.admit_spilling::<std::convert::Infallible>(demand, held, None, false) {
            Admission::Local(permit) => permit,
            Admission::Spilled(never) => match never {},
        }
    }

    fn admit_spilling<S>(
        &self,
        demand: &Demand,
        held: Option<&str>,
        mut spill: Option<&mut dyn FnMut(Duration) -> Option<S>>,
        keep_free: bool,
    ) -> Admission<S> {
        if self.permit_held_by_enclosing(held) {
            debug!(
                "an enclosing compiler already holds this build's permit; not asking for another ({})",
                demand.name
            );
            return Admission::Local(None);
        }
        let _phase = crate::phase_timing::phase("permit_wait");
        demand.observation.set(None);
        let started = Instant::now();
        let mut state = AdmissionState::new(if self.events { (self.clock)() } else { 0 });
        let mut pacing = Pacing::new();
        let mut stamped: Option<Instant> = None;
        let mut last_notice: Option<Duration> = None;
        let mut ledger_cache = None;
        let mut warned_of_reservation = false;
        let mut held_since: Option<Instant> = None;
        let mut spill_delay = SPILL_RETRY_INITIAL;
        let mut next_spill: Option<Instant> = None;
        // Only the first attempt keeps room free: a request it refuses for
        // that is offered elsewhere once, and one refused for any reason then
        // asks here like any other. Rounded up, so that at least a quarter
        // stays free; an idle machine keeps nothing (see `try_admit_inner`).
        state.keep_room = keep_free && spill.is_some();
        loop {
            // Polls can run every 2 ms. Reuse the plan until history reloads;
            // its calibration features remain paired with the cached charge.
            let Plan {
                resources,
                weight,
                predicted,
                source,
            } = self.admission_plan(demand, &mut ledger_cache);
            state.unmeasured_program = demand.unmeasured_program(source);
            // Features are refreshed with the plan and retained on admission.
            // The gate stops applying at its deadline so a machine that stays
            // short of memory delays this compilation rather than starving it.
            let gate = predicted.filter(|_| started.elapsed() < GATE_DEADLINE);
            // Queueing is routine when a build has more jobs than cores, so
            // say nothing until the wait is long enough to look like a hang.
            state.feedback_due = started
                .elapsed()
                .saturating_sub(last_notice.unwrap_or_default())
                >= SLOW_WAIT_NOTICE;
            match self.try_admit_state(resources, weight, gate, &mut state, Some(demand)) {
                Ok(Some(permit)) => {
                    demand.observation.set(Some(accuracy::Admission {
                        weight,
                        resources,
                        predicted,
                        source,
                        wait_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                        started: Instant::now(),
                    }));
                    return Admission::Local(Some(permit));
                }
                Ok(None) if std::mem::take(&mut state.kept_free) => {
                    state.keep_room = false;
                    if let Some(spill) = spill.as_mut()
                        && let Some(spilled) = spill(started.elapsed())
                    {
                        // Never queued: the attempt that refused it stopped
                        // short of the queue.
                        return Admission::Spilled(spilled);
                    }
                    // Asked just now; a wait for a slot here asks again
                    // only after the usual delay.
                    next_spill = Some(Instant::now() + spill_delay);
                    continue;
                }
                Ok(None) => {
                    // Refused like any request, perhaps queued: from now on
                    // it is one, with the usual delay between offers.
                    state.keep_room = false;
                    if let Some(spill) = spill.as_mut()
                        && next_spill.is_none_or(|at| Instant::now() >= at)
                    {
                        if let Some(spilled) = spill(started.elapsed()) {
                            // Out of the queue before the work starts
                            // elsewhere: a waiter that will never take a slot
                            // here must not keep younger requests behind it.
                            let mut events = Vec::new();
                            self.dequeue(&mut state.queued, "spilled", &mut events);
                            self.write_decisions(events);
                            return Admission::Spilled(spilled);
                        }
                        next_spill = Some(Instant::now() + spill_delay);
                        spill_delay = (spill_delay * 2).min(SPILL_RETRY_MAX);
                    }
                }
                Err(error) => {
                    debug!("compiling without a machine-wide permit: {error:#}");
                    return Admission::Local(None);
                }
            }
            self.keep_priority_wait_marked(&mut stamped);
            let elapsed = started.elapsed();
            if state.feedback_due {
                let status = state.feedback.as_ref().map_or_else(
                    || "queue snapshot unavailable".into(),
                    |snapshot| snapshot.message(self.priority.as_str(), state.last_gate),
                );
                crate::session::report_shim_progress(&format!(
                    "{} ({}) for compiler capacity for {}; requesting {}; {status}",
                    if last_notice.is_none() {
                        "waiting"
                    } else {
                        "still waiting"
                    },
                    wait_time(elapsed),
                    demand.name,
                    wait_request(resources.cpu, resources.memory_bytes),
                ));
                last_notice = Some(elapsed);
            }
            held_since = state
                .held_back_by_reservation
                .is_some()
                .then(|| held_since.unwrap_or_else(Instant::now));
            if !warned_of_reservation
                && held_since.is_some_and(|since| since.elapsed() >= RESERVATION_NOTICE)
                && let Some(held) = &state.held_back_by_reservation
            {
                // Worded without the compiler's name or the elapsed time, so
                // that the session shows one line for all of its waiters. Sent
                // from its own thread: a warning waits for the agent's reply,
                // and admission must keep polling.
                let warning = held.warning();
                // A warning is not worth failing a compilation over, so one that
                // gets no thread is dropped.
                let _ = std::thread::Builder::new()
                    .spawn(move || crate::session::report_shim_warning(&warning));
                warned_of_reservation = true;
            }
            // A request comes back for its next offer elsewhere, and to warn
            // of the reservation holding it back. A long queue would
            // otherwise put both off for as long as it keeps the request
            // from attempting, and a reservation that ended meanwhile would
            // never be warned of.
            let due = next_due(next_spill, held_since, warned_of_reservation);
            pacing.wait(state.outlook.as_ref(), due, &mut || {
                self.keep_priority_wait_marked(&mut stamped);
            });
        }
    }

    /// Wait for and hold capacity for work mbx does not launch itself.
    ///
    /// Unlike compiler admission this propagates scheduler errors: silently
    /// running an explicitly reserved command without its reservation would
    /// defeat the command's purpose.
    /// The permits a reservation of `cpus` and `memory_bytes` holds.
    pub(crate) fn reservation_weight(
        &self,
        cpus: Option<u64>,
        memory_bytes: Option<u64>,
    ) -> Result<u64> {
        let cpu_weight = cpus.unwrap_or(0);
        let memory_weight = match memory_bytes {
            Some(_) if self.bytes_per_permit == 0 => {
                jdx_err::bail!("--memory needs scheduler.memory to be configured")
            }
            Some(memory) => memory.div_ceil(self.bytes_per_permit),
            None => 0,
        };
        let weight = cpu_weight.max(memory_weight);
        if weight == 0 {
            jdx_err::bail!("reserve needs --cpus, --memory, or both")
        }
        Ok(weight)
    }

    /// What to reserve for a nextest run that starts `threads` tests at once
    /// from `binaries`, whose order does not matter.
    ///
    /// Memory allows every thread the largest peak recorded in any of the
    /// binaries. It is not rounded up to memory shares, which would charge a
    /// suite of small tests for most of the machine. A binary without history
    /// counts only when none has any: one with no tests in it is never
    /// measured. Cores likewise allow every thread the most recorded in any
    /// binary. Cap both axes at this process's local budget, so a container
    /// cannot reserve host resources that its tests cannot use.
    pub(crate) fn nextest_run_reservation(&self, binaries: &[String], threads: u64) -> RunSize {
        let recorded: Vec<_> = binaries
            .iter()
            .map(|binary| {
                let path = test_history_path(&self.dir.join(TEST_HISTORY_DIR), binary);
                let header = lookup_test_history(&path, binary, "").header;
                (header.count > 0).then_some(header.maximum)
            })
            .collect();
        let threads = threads.max(1);
        let cores = recorded
            .iter()
            .flatten()
            .filter_map(|measurement| measurement.cores)
            .max()
            .unwrap_or(1)
            .max(1);
        let cpus = threads
            .saturating_mul(cores)
            .min(self.capacity)
            .min(self.domain_capacity)
            .max(1);
        let peak = recorded
            .iter()
            .flatten()
            .filter_map(|measurement| measurement.peak)
            .max();
        let memory = (self.bytes_per_permit > 0).then(|| {
            let per_test = peak
                .unwrap_or_else(|| UNMEASURED_TEST_WEIGHT.saturating_mul(self.bytes_per_permit));
            let ceiling = if self.memory_capacity > 0 {
                self.memory_capacity
            } else {
                self.capacity.saturating_mul(self.bytes_per_permit)
            }
            .min(self.domain_memory_capacity);
            RunMemory {
                total: threads.saturating_mul(per_test).min(ceiling),
                per_test,
                measured: peak.is_some(),
            }
        });
        RunSize { cpus, memory }
    }

    /// Charge a test with no history of its own, or its binary's, at most
    /// `bytes`: what its run's reservation allowed for each test. The usual
    /// guess can exceed the whole of a reservation sized from measurements.
    pub(crate) fn guessing_tests_at(mut self, bytes: Option<u64>) -> Pool {
        self.test_guess = bytes;
        self
    }

    /// A pool drawn from this process's own reservation of `cpus` cores and
    /// `memory` bytes, whose leases live under `scope` and so never count
    /// against the machine.
    pub(crate) fn within_reservation(
        &self,
        scope: PathBuf,
        cpus: u64,
        memory: Option<u64>,
    ) -> Pool {
        let cpus = cpus.min(self.domain_capacity).max(1);
        let memory = memory.map(|bytes| bytes.min(self.domain_memory_capacity));
        let permits = match memory {
            Some(memory) if self.bytes_per_permit > 0 => {
                cpus.max(memory.div_ceil(self.bytes_per_permit))
            }
            _ => cpus,
        };
        let mut pool = Pool::new(
            self.dir.clone(),
            permits,
            self.bytes_per_permit,
            self.priority,
        );
        pool.scope = Some(scope);
        pool.domain_capacity = cpus.min(pool.capacity);
        pool.memory_capacity = memory.unwrap_or(0);
        pool.domain_memory_capacity = pool.memory_capacity;
        pool.events = self.events;
        pool.pressure = false;
        pool
    }

    fn scope_dir(&self) -> &Path {
        self.scope.as_deref().unwrap_or(&self.dir)
    }

    /// The cores this pool is charging its holders for, plus what its
    /// waiters ask for. A nextest run's reservation is such a pool, and this
    /// is how much of the reservation its tests are using or want.
    ///
    /// Like an admission scan, this reclaims what dead holders and waiters
    /// left and records the waits they abandoned.
    pub(crate) fn demand(&self) -> Result<u64> {
        let scope = self.scope_dir();
        // Made by the first admission; until then nothing holds or waits.
        if !scope.is_dir() {
            return Ok(0);
        }
        let mut events = Vec::new();
        let mut scan = || -> Result<u64> {
            let mut registrar = mbx_cache_core::open_shared_lock(&scope.join(POOL_LOCK))?;
            registrar.lock()?;
            let leases = scope.join(LEASES_DIR);
            let held = if leases.is_dir() {
                scope_used(scan_leases(&leases)?.iter()).cpu
            } else {
                0
            };
            let waiters = scope.join(WAITERS_DIR);
            let waiting = if waiters.is_dir() {
                scan_waiters_logged(&waiters, Some(self), &mut events)?
                    .iter()
                    .map(|waiter| waiter.resources().cpu)
                    .fold(0, u64::saturating_add)
            } else {
                0
            };
            Ok(held.saturating_add(waiting))
        };
        let demand = scan();
        // Written once the registrar lock is released, as admission does, and
        // even when the scan failed: a wait it reclaimed is gone from disk.
        self.write_decisions(events);
        demand
    }

    pub(crate) fn reserve(&self, cpus: Option<u64>, memory_bytes: Option<u64>) -> Result<Permit> {
        let weight = self.reservation_weight(cpus, memory_bytes)?;

        let started = Instant::now();
        let mut state = AdmissionState::new(if self.events { (self.clock)() } else { 0 });
        state.reservation = true;
        let mut pacing = Pacing::new();
        let mut stamped: Option<Instant> = None;
        let mut last_notice: Option<Duration> = None;
        loop {
            // Like compiler admission, a persistently low available-memory
            // reading must not turn an advisory gate into permanent starvation.
            let gate = memory_bytes.filter(|_| started.elapsed() < GATE_DEADLINE);
            state.feedback_due = last_notice
                .is_none_or(|last| started.elapsed().saturating_sub(last) >= SLOW_WAIT_NOTICE);
            if let Some(permit) = self.try_admit_state(
                Resources {
                    cpu: cpus.unwrap_or(0),
                    memory_bytes: memory_bytes.unwrap_or(0),
                },
                weight,
                gate,
                &mut state,
                None,
            )? {
                return Ok(permit);
            }
            self.keep_priority_wait_marked(&mut stamped);
            if state.feedback_due {
                let elapsed = started.elapsed();
                let status = state.feedback.as_ref().map_or_else(
                    || "queue snapshot unavailable".into(),
                    |snapshot| snapshot.message(self.priority.as_str(), state.last_gate),
                );
                crate::session::report_shim_progress(&format!(
                    "{} ({}) for a resource reservation; requesting {}; {status}",
                    if last_notice.is_none() {
                        "waiting"
                    } else {
                        "still waiting"
                    },
                    wait_time(elapsed),
                    wait_request(cpus.unwrap_or(0), memory_bytes.unwrap_or(0)),
                ));
                last_notice = Some(elapsed);
            }
            pacing.wait(state.outlook.as_ref(), None, &mut || {
                self.keep_priority_wait_marked(&mut stamped);
            });
        }
    }

    /// The permits this demand costs, and its predicted memory when known.
    #[cfg(test)]
    fn plan(&self, demand: &Demand) -> (u64, Option<u64>) {
        let (weight, predicted, _) = self.prediction(demand);
        (weight, predicted)
    }

    #[cfg(test)]
    fn prediction(&self, demand: &Demand) -> (u64, Option<u64>, &'static str) {
        let plan = self.demand_vector(demand);
        (plan.weight, plan.predicted, plan.source)
    }

    #[cfg(test)]
    fn demand_vector(&self, demand: &Demand) -> Plan {
        self.admission_plan(demand, &mut None)
    }

    fn admission_plan(&self, demand: &Demand, cache: &mut Option<LedgerCache>) -> Plan {
        // Nextest uses separate per-test history. CPU-only compilers have no
        // ledger prediction, and do not read it for learned cores either,
        // while test binaries may still need learned cores.
        if demand.per_test.is_some() || (self.bytes_per_permit == 0 && !demand.learns_cpu) {
            return self.demand_vector_with_ledger(demand, &MemoryLedger::default());
        }
        cache
            .get_or_insert_with(LedgerCache::default)
            .prediction(&self.ledger_path(), |ledger| {
                self.demand_vector_with_ledger(demand, ledger)
            })
    }

    fn demand_vector_with_ledger(&self, demand: &Demand, ledger: &MemoryLedger) -> Plan {
        if let Some(identity) = &demand.per_test {
            let path = test_history_path(&self.dir.join(TEST_HISTORY_DIR), &identity.binary);
            let history = lookup_test_history(&path, &identity.binary, &identity.test);
            if history.header.count > 0 {
                refresh_test_history(&path);
            }
            identity.known.set(Some(history.test.unwrap_or_default()));
            let measurement = history
                .test
                .or_else(|| (history.header.count > 0).then_some(history.header.maximum));
            let cores = measurement
                .and_then(|measurement| measurement.cores)
                .unwrap_or(1)
                .max(1);
            if self.bytes_per_permit == 0 {
                return Plan {
                    resources: Resources {
                        cpu: cores,
                        memory_bytes: 0,
                    },
                    weight: cores.min(self.domain_capacity),
                    predicted: None,
                    source: "unmeasured",
                };
            }
            let known_peak = measurement.and_then(|measurement| measurement.peak);
            let guess = UNMEASURED_TEST_WEIGHT.saturating_mul(self.bytes_per_permit);
            let guess = self.test_guess.map_or(guess, |most| most.min(guess));
            let predicted = known_peak.unwrap_or(guess);
            let weight = predicted
                .div_ceil(self.bytes_per_permit)
                .max(cores)
                .clamp(1, self.domain_capacity);
            return Plan {
                resources: Resources {
                    cpu: cores,
                    memory_bytes: if known_peak.is_some() || self.test_guess.is_some() {
                        predicted
                    } else {
                        predicted.max(weight.saturating_mul(self.bytes_per_permit))
                    },
                },
                weight,
                predicted: Some(predicted),
                source: if known_peak.is_some() {
                    "test-history"
                } else {
                    "unmeasured"
                },
            };
        }
        if demand.learns_cpu {
            return self.suite_plan(demand, ledger);
        }
        // A compiler measured keeping more than one core busy is charged for
        // what it kept busy.
        let learned = demand
            .cpu_key()
            .and_then(|key| ledger.compiler_cpus.get(&key).copied())
            .map(|cores| cores.min(self.domain_capacity));
        let threads = learned
            .or(demand.threads)
            .unwrap_or_else(|| self.domain_capacity.div_ceil(2))
            .max(1);
        let link_floor = demand.links.then_some(LINK_WEIGHT);
        if self.bytes_per_permit == 0 {
            return Plan {
                resources: Resources {
                    cpu: link_floor.unwrap_or(1).max(threads),
                    memory_bytes: 0,
                },
                weight: link_floor
                    .unwrap_or(1)
                    .max(threads)
                    .min(self.domain_capacity),
                predicted: None,
                source: "unmeasured",
            };
        }
        let key = ledger_key(&demand.name, demand.links);
        let (predicted, source) = if let Some(mode) = &demand.compile_mode {
            demand.memory_features.set(Some(
                memory::estimate(ledger, mode, "compile")
                    .map_or(memory::Features::COLD, |e| e.features),
            ));
            // One permit is what an unmeasured compile is charged.
            let prediction =
                memory::compile_prediction(ledger, &demand.name, mode, self.bytes_per_permit);
            demand.sibling_features.set(if prediction.1 == "sibling" {
                memory::sibling_estimate(ledger, &demand.name, self.bytes_per_permit)
                    .map(|e| e.features)
            } else {
                None
            });
            prediction
        } else if demand.links {
            let estimate = memory::estimate(ledger, &key, "link");
            demand.memory_features.set(Some(
                estimate.map_or(memory::Features::COLD, |e| e.features),
            ));
            let floor = LINK_WEIGHT.saturating_mul(self.bytes_per_permit);
            let program = demand.executable && !demand.build_script;
            let profile = demand.profile.as_deref();
            match memory::link_prediction(ledger, &key, profile, floor, program) {
                // Other links say little about how small a new program's will
                // be, and concurrent builds can each be admitted on that
                // guess. Test harnesses still borrow: a cold `cargo test`
                // has many, none measured, and most are alike.
                (Some(peak), "link-window") if program && peak < floor => {
                    (Some(floor), "link-floor")
                }
                prediction => prediction,
            }
        } else {
            // cc:<filename> aliases different libraries' same-named sources.
            // All non-mode/non-link keys retain the never-lowered legacy rule.
            (ledger.crates.get(&key).copied(), "legacy")
        };
        // Project the current prediction into the legacy scalar weight.
        // Admission uses independent resources without this capacity clamp.
        // Old readers retain today's oversize under-charge across different
        // capacities; new readers use exact `cpu` and `memory_bytes` fields.
        let weight = predicted
            .map_or(1, |bytes| bytes.div_ceil(self.bytes_per_permit))
            .max(threads)
            .clamp(1, self.domain_capacity);
        let memory_bytes =
            if predicted.is_none() || matches!(source, "unmeasured" | "default" | "link-floor") {
                predicted
                    .unwrap_or(0)
                    .max(weight.saturating_mul(self.bytes_per_permit))
            } else {
                predicted.unwrap_or(0)
            };
        Plan {
            resources: Resources {
                cpu: threads,
                memory_bytes,
            },
            weight,
            predicted,
            source,
        }
    }

    /// One admission attempt under the registrar lock.
    #[cfg(test)]
    fn try_admit(&self, weight: u64, predicted: Option<u64>) -> Result<Option<Permit>> {
        self.try_admit_queued(weight, predicted, &mut None)
    }

    #[cfg(test)]
    fn try_admit_queued(
        &self,
        weight: u64,
        predicted: Option<u64>,
        queued: &mut Option<QueueEntry>,
    ) -> Result<Option<Permit>> {
        self.try_admit_named(
            record_resources(None, None, weight, self.bytes_per_permit),
            weight,
            predicted,
            queued,
            None,
        )
    }

    #[cfg(test)]
    fn try_admit_named(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        queued: &mut Option<QueueEntry>,
        demand: Option<&Demand>,
    ) -> Result<Option<Permit>> {
        let first_arrival_ms = queued
            .as_ref()
            .and_then(|entry| entry.record.as_ref()?.first_arrival_ms)
            .unwrap_or_else(|| (self.clock)());
        let mut state = AdmissionState {
            queued: queued.take(),
            ..AdmissionState::new(first_arrival_ms)
        };
        let result = self.try_admit_state(resources, weight, predicted, &mut state, demand);
        *queued = state.queued;
        result
    }

    fn try_admit_state(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        state: &mut AdmissionState,
        demand: Option<&Demand>,
    ) -> Result<Option<Permit>> {
        let mut events = Vec::new();
        let result = self.try_admit_inner(resources, weight, predicted, state, demand, &mut events);
        // The registrar guard belongs to try_admit_inner and has been dropped,
        // including on errors. No log encoding, append or rotation holds it.
        if result.is_err() {
            self.dequeue(&mut state.queued, "error", &mut events);
        }
        self.write_decisions(events);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn try_admit_inner(
        &self,
        resources: Resources,
        weight: u64,
        predicted: Option<u64>,
        state: &mut AdmissionState,
        demand: Option<&Demand>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<Option<Permit>> {
        let leases = self.scope_dir().join(LEASES_DIR);
        std::fs::create_dir_all(&leases)
            .wrap_err_with(|| format!("failed to create {}", leases.display()))?;
        let registrar_path = self.scope_dir().join(POOL_LOCK);
        let mut registrar = mbx_cache_core::open_shared_lock(&registrar_path)?;
        registrar.lock()?;
        let (live, held) = scan_leases_named(&leases)?;
        if state.feedback_due {
            state.feedback = Some(WaitSnapshot {
                queue: None,
                active: live.len(),
                charged: scope_used(live.iter()),
                budget: self.effective_budget(),
                available: None,
                recovering: false,
            });
        }
        let now = (self.clock)();
        let first_arrival_ms = state.first_arrival_ms;
        state.outlook = None;
        let waiters = self.scope_dir().join(WAITERS_DIR);
        let ticket = state.queued.as_ref().map_or(u64::MAX, |entry| entry.ticket);
        // Two questions are asked of every request in the queue, younger ones
        // included: whether normal work waits in a low-priority request's
        // domain, and how many peers a progress notice should count.
        let whole_queue =
            state.feedback_due || (self.priority == SchedulerPriority::Low && self.scope.is_none());
        // A failure to read the queue is raised only after the gates: an
        // error sends a compiler ahead unscheduled, and a deferred attempt
        // must not get past its gate that way.
        let waiting = std::fs::create_dir_all(&waiters)
            .map_err(jdx_err::Report::from)
            .and_then(|()| Queue::list(&waiters, ticket, whole_queue, Some(self), events));
        let mut request = self.waiting_record(resources, weight, demand, first_arrival_ms, ticket);
        // A waiter in another container cannot use this container's spare
        // CPUs or memory. Reserve local headroom only for a normal waiter
        // sharing its domain; the machine-wide stamp still governs the host.
        let local_waiting = self.priority == SchedulerPriority::Low
            && self.scope.is_none()
            && (self.domain_priority_wait_is_fresh()
                || waiting.iter().flat_map(Queue::read).any(|entry| {
                    entry.priority == "normal" && entry.domain == self.pressure_domain
                }));
        let domain = self.priority_budget(
            Resources {
                cpu: self.domain_capacity,
                memory_bytes: self.domain_memory_capacity,
            },
            local_waiting,
        );
        if domain.cpu < self.domain_capacity {
            request.domain_capacity = self.legacy_domain_capacity.min(domain.cpu);
        }
        request.domain_cpu_cap = Some(domain.cpu);
        request.domain_memory_cap = Some(domain.memory_bytes);
        // The usual idle-scope escape admits oversized work. While local
        // normal work waits, that escape must not consume its reserved room.
        let exceeds_local_headroom = self.priority == SchedulerPriority::Low
            && local_waiting
            && ((domain.cpu < self.domain_capacity && resources.cpu > domain.cpu)
                || (domain.memory_bytes < self.domain_memory_capacity
                    && resources.memory_bytes > domain.memory_bytes));
        // Before the gates, which return early: an attempt they defer must
        // still say whether a reservation is also in its way. A request that
        // waits for priority headroom is not waiting for one.
        state.held_back_by_reservation = (!exceeds_local_headroom)
            .then(|| reservation_holding_back(&live, &request))
            .flatten();
        // Broken sensing disables only this advisory gate, never CPU scheduling.
        let pressure_state = (self.pressure && self.bytes_per_permit > 0)
            .then(|| crate::pressure::domain_state(&self.dir, self.pressure_domain));
        let mut pressure = pressure_state
            .as_ref()
            .and_then(|path| crate::pressure::sample(path, now, self.pressure_probe).ok());
        // Not limited by the gate deadline: a first link can run for many
        // minutes, and the guess is no better after two of them.
        if let Some(program) = &state.unmeasured_program {
            if live
                .iter()
                .any(|lease| lease.executable && lease.mode_key.as_ref() == Some(program))
            {
                self.gated(state, FIRST_LINK_GATE, events, || request.clone());
                return Ok(None);
            }
            // A copy records its peak before it releases its lease, so one
            // that ended since this attempt was planned is in the history now:
            // as a measurement, or as a failure that reached further.
            if demand.is_some_and(|demand| {
                let plan = self.admission_plan(demand, &mut state.current_history);
                demand.unmeasured_program(plan.source).is_none()
                    || plan.resources.memory_bytes > resources.memory_bytes
            }) {
                return Ok(None);
            }
        }
        if self.pressure
            && self.bytes_per_permit > 0
            && !live.is_empty()
            && crate::supervision::resumes_pending(&self.dir, now)
        {
            self.gated(state, "resumes-pending", events, || request.clone());
            return Ok(None);
        }
        if let Some(pressure) = &pressure
            && pressure.valid
            && (pressure.pressured
                || (pressure.recovered_ms.is_some()
                    && pressure.last_admission_ms.is_some_and(|last| {
                        now.saturating_sub(last) < crate::pressure::INTERVAL_MS
                    })))
            && holds_short_memory(
                &self.dir,
                &live,
                pressure.short_scopes().as_deref(),
                self.cgroup_contains,
            )
        {
            if let Some(snapshot) = state.feedback.as_mut().filter(|_| state.feedback_due) {
                snapshot.available = pressure.available_bytes();
                snapshot.recovering = pressure.recovering();
            }
            self.gated(state, "pressure", events, || request.clone());
            return Ok(None);
        }
        let budget = self.effective_budget();
        let capacity = budget.cpu;
        request.global_capacity = Some(capacity);
        request.cpu_cap = Some(budget.cpu);
        request.mem_cap = Some(budget.memory_bytes);
        // The permit arithmetic bounds what history predicted; this bounds it
        // against the machine as it is right now, catching pressure the
        // ledger cannot see -- unmeasured crates already running, or memory
        // that was never the build's to spend.
        //
        // Only while another compilation holds the memory that is short,
        // though. Without one, no compilation's finishing would return it,
        // so deferring would stall the one thing that could proceed and wait
        // out the deadline to reach the same answer.
        if let Some(needed) = predicted
            && let Some(available) = (self.available_memory)()
            && available.bytes < needed
            && holds_short_memory(
                &self.dir,
                &live,
                available.short_of(needed).as_deref(),
                self.cgroup_contains,
            )
            && !(state.reservation
                && beyond_reach(&self.dir, &live, &available, needed, self.cgroup_contains))
        {
            if let Some(snapshot) = state.feedback.as_mut().filter(|_| state.feedback_due) {
                snapshot.available = Some(available.bytes);
            }
            self.gated(state, "available-memory", events, || request.clone());
            return Ok(None);
        }
        let mut waiting = waiting?;
        if exceeds_local_headroom {
            // Like a memory-gated demand, this cannot run yet. Keeping it as
            // a queue head would prevent smaller background work from using
            // the unreserved part of the container's budget.
            self.gated(state, "priority-headroom", events, || request.clone());
            return Ok(None);
        }
        // Refusing a request needs only as much of the queue as refuses it.
        // The rules judge the older requests oldest first, and none of them
        // takes back a refusal on account of a request further down, so the
        // oldest few that refuse it would refuse it with the rest read too.
        // A request is admitted only on a decision that had them all.
        let mut reading = if whole_queue { usize::MAX } else { 0 };
        let (decision, trace) = loop {
            let whole = waiting.read_oldest(reading, Some(self), events)?;
            let trace = (whole && self.events)
                .then(|| std::cell::RefCell::new(decisions::Trace::default()));
            let decision = admission_decision_traced(
                capacity,
                &live,
                waiting.oldest(reading),
                &request,
                trace.as_ref(),
            );
            if whole || decision == AdmissionDecision::Waiting {
                break (decision, trace);
            }
            reading = if reading == 0 {
                QUEUE_READ
            } else {
                reading.saturating_mul(2)
            };
        };
        if decision == AdmissionDecision::Waiting {
            let (ahead, blockers) = waiting.turn(&live, &request, Some(self), events)?;
            let used = scope_used(live.iter());
            let charge = request.resources();
            let passes = budget.fits(used, charge)
                && waiting
                    .oldest(reading)
                    .find(|older| {
                        older.ticket < ticket && older_exception(&live, older, &request).is_none()
                    })
                    .is_some_and(|oldest| !budget.fits(used, oldest.resources()));
            let room = [
                (charge.cpu > 0).then(|| budget.cpu.saturating_sub(used.cpu) / charge.cpu),
                (budget.memory_bytes > 0 && charge.memory_bytes > 0).then(|| {
                    budget.memory_bytes.saturating_sub(used.memory_bytes) / charge.memory_bytes
                }),
            ]
            .into_iter()
            .flatten()
            .min()
            .map_or(0, |room| usize::try_from(room).unwrap_or(usize::MAX));
            state.outlook = Some(Outlook {
                ahead,
                blockers,
                queued: waiting.length,
                passes,
                room,
                leases: leases.clone(),
                held,
            });
            if let Some(entry) = &state.queued {
                let serialized_record = serde_json::to_vec(&request)?;
                if entry.serialized_record != serialized_record {
                    let guard = self.lock_record(&waiters, &serialized_record, Some(ticket))?;
                    state.queued = Some(QueueEntry {
                        ticket,
                        _guard: guard,
                        serialized_record,
                        record: self.events.then(|| request.clone()),
                    });
                }
            } else {
                let ticket = waiting
                    .newest
                    .checked_add(1)
                    .ok_or_else(|| jdx_err::err!("scheduler queue exhausted"))?;
                let record = Waiting { ticket, ..request };
                let serialized_record = serde_json::to_vec(&record)?;
                state.queued = Some(QueueEntry {
                    ticket,
                    _guard: self.lock_record(&waiters, &serialized_record, Some(ticket))?,
                    serialized_record,
                    record: self.events.then(|| record.clone()),
                });
                self.decision_event("enqueued", &record, None, events);
                state.last_gate = None;
            }
            if let Some(snapshot) = state.feedback.as_mut().filter(|_| state.feedback_due) {
                let ticket = state
                    .queued
                    .as_ref()
                    .expect("waiting request is queued")
                    .ticket;
                let peers: Vec<_> = waiting
                    .read()
                    .filter(|entry| {
                        entry.priority == self.priority.as_str() && entry.ticket != ticket
                    })
                    .collect();
                snapshot.queue = Some((
                    peers.iter().filter(|entry| entry.ticket < ticket).count() + 1,
                    peers.len() + 1,
                ));
            }
            return Ok(None);
        }
        // Nothing running here means nothing waits on the room kept free, so
        // an idle machine starts the compilation itself.
        // The room is a quarter of each budget this admission uses: the
        // pool's and, in a container with fewer cores, the container's. It is
        // rounded up, but never all of a budget: a one-core budget keeps
        // nothing, even beside a permit that gave all of its cores back. A
        // scope with nothing running keeps nothing either.
        let short_of_room = |cpu: u64, used: u64, running: bool| {
            let keep = cpu
                .div_ceil(OFFLOAD_RESERVE_DIVISOR)
                .min(cpu.saturating_sub(1));
            running && keep > 0 && cpu.saturating_sub(used.saturating_add(resources.cpu)) < keep
        };
        if state.keep_room {
            let domain = request.domain_budget().cpu;
            let in_domain = live.iter().any(|lease| {
                lease
                    .domain
                    .as_deref()
                    .is_none_or(|id| id == request.domain)
            });
            if short_of_room(budget.cpu, scope_used(live.iter()).cpu, !live.is_empty())
                || (domain < budget.cpu
                    && short_of_room(
                        domain,
                        domain_used(&live, &request.domain, request.cpus_outside_affinity).cpu,
                        in_domain,
                    ))
            {
                state.kept_free = true;
                return Ok(None);
            }
        }
        let permit = self.grant(&leases, resources, weight, demand)?;
        if let Some(trace) = trace {
            self.admitted_event(&request, &live, decision, trace.into_inner(), events);
        }
        state.queued = None;
        state.last_gate = None;
        if let Some((path, state)) = pressure_state.as_ref().zip(pressure.as_mut()) {
            state.last_admission_ms = Some(now);
            let _ = crate::pressure::save(path, state);
        }
        Ok(Some(permit))
    }

    fn waiting_record(
        &self,
        resources: Resources,
        weight: u64,
        demand: Option<&Demand>,
        first_arrival_ms: u64,
        ticket: u64,
    ) -> Waiting {
        Waiting {
            first_arrival_ms: self.events.then_some(first_arrival_ms),
            pid: self.events.then(std::process::id),
            name: demand.map(|d| d.name.clone()),
            mode_key: demand.map(|d| {
                d.compile_mode
                    .clone()
                    .unwrap_or_else(|| ledger_key(&d.name, d.links))
            }),
            ticket,
            weight,
            priority: self.priority.as_str().into(),
            domain: self.pressure_domain.into(),
            domain_capacity: self.legacy_domain_capacity,
            domain_cpu_cap: Some(self.domain_capacity),
            cpus_outside_affinity: self.cpus_outside_affinity,
            global_capacity: Some(self.capacity),
            cpu_cap: Some(self.capacity),
            mem_cap: Some(self.memory_capacity),
            domain_memory_cap: Some(self.domain_memory_capacity),
            cpu: Some(resources.cpu),
            memory_bytes: Some(resources.memory_bytes),
            bytes_per_permit: self.bytes_per_permit,
            build: self.build.clone(),
        }
    }

    /// Create and lock this process's lease. Runs under the registrar lock,
    /// which is what keeps the moment between creation and locking private.
    ///
    /// The name has to be unique against processes this one cannot see. A pid
    /// is only unique within its namespace, and two containers sharing a cache
    /// directory have separate ones -- pid 7 in each is two different
    /// processes. A name collision there would be silent and wrong in both
    /// directions: writing the lease would truncate a live holder's record,
    /// and this compilation would then run unscheduled. So the name carries a
    /// token drawn once per process, and the file is created exclusively so
    /// that a collision is an error to retry rather than an overwrite.
    fn grant(
        &self,
        leases: &Path,
        resources: Resources,
        weight: u64,
        demand: Option<&Demand>,
    ) -> Result<Permit> {
        let lease = serde_json::to_vec(&Lease {
            name: demand.map(|d| d.name.clone()),
            mode_key: demand.map(|d| {
                d.compile_mode
                    .clone()
                    .unwrap_or_else(|| ledger_key(&d.name, d.links))
            }),
            version: LEASE_VERSION,
            reservation: demand.is_none(),
            executable: demand.is_some_and(|d| d.executable),
            cpu: Some(resources.cpu),
            memory_bytes: Some(resources.memory_bytes),
            weight,
            priority: self.priority.as_str().into(),
            build_id: self.build.as_ref().map(|(id, _)| id.clone()),
            domain: Some(self.pressure_domain.into()),
            cgroups: (!self.memory_cgroups.is_empty()).then(|| self.memory_cgroups.to_vec()),
            bytes_per_permit: self.bytes_per_permit,
            written: Some(crate::util::Stamp::now()),
        })?;
        let mut permit = self.lock_record(leases, &lease, None)?;
        permit.granted_cpu = Some(resources.cpu);
        LAST_GRANT
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(self.dir.clone(), permit.path.clone());
        Ok(permit)
    }

    /// `ticket` is a queue record's place in line, which its name carries so
    /// that a scan can tell an older request from a younger one unread.
    fn lock_record(&self, leases: &Path, record: &[u8], ticket: Option<u64>) -> Result<Permit> {
        let mut last = None;
        for _ in 0..LEASE_NAME_ATTEMPTS {
            let mut name = format!(
                "{}-{}-{}",
                std::process::id(),
                process_token(),
                (self.lease_nonce)()
            );
            if let Some(ticket) = ticket {
                name.push_str(TICKET_MARK);
                name.push_str(&ticket.to_string());
            }
            let path = leases.join(name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    std::io::Write::write_all(&mut file, record)
                        .wrap_err_with(|| format!("failed to write {}", path.display()))?;
                    drop(file);
                    let mut lock = fslock::LockFile::open(&path)?;
                    if !lock.try_lock()? {
                        jdx_err::bail!("a freshly created lease was already locked");
                    }
                    return Ok(Permit {
                        lock: Some(lock),
                        path,
                        held_for_build: None,
                        granted_cpu: None,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    last = Some(error);
                }
                Err(error) => {
                    return Err(error)
                        .wrap_err_with(|| format!("failed to create {}", path.display()));
                }
            }
        }
        Err(last.expect("a name is only retried after a collision"))
            .wrap_err("failed to name a lease that was not already taken")
    }

    /// CPU headroom for waiting normal-priority work.
    ///
    /// Never the whole pool. A reserve equal to the capacity -- which a
    /// single-permit machine would otherwise get -- stops a low-priority
    /// build admitting through the ordinary path at all, leaving the
    /// oversized-demand escape as the only way it ever runs, and that one
    /// hands over the entire machine at once. Yielding a quarter must not
    /// become yielding everything and then taking everything.
    #[cfg(test)]
    fn reserved(&self) -> u64 {
        self.capacity - self.effective_budget().cpu
    }

    fn priority_wait_is_fresh(&self) -> bool {
        // A run's own slice already paid for its capacity on the machine pool;
        // yielding again inside it would only stall tests the run reserved for.
        if self.scope.is_some() {
            return false;
        }
        Self::priority_stamp_is_fresh(&self.dir.join(PRIORITY_WAIT_STAMP))
    }

    fn domain_priority_stamp(&self) -> PathBuf {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(self.pressure_domain.as_bytes());
        self.dir
            .join(PRIORITY_DOMAINS_DIR)
            .join(format!("{}.json", hex::encode(&digest[..16])))
    }

    /// Refreshed well inside the freshness window rather than on every
    /// call: this says "somebody is waiting", which does not become truer
    /// for being written forty times a second by every waiter.
    fn keep_priority_wait_marked(&self, stamped: &mut Option<Instant>) {
        if self.priority == SchedulerPriority::Normal
            && stamped.is_none_or(|last| last.elapsed() >= PRIORITY_STAMP_INTERVAL)
        {
            self.mark_priority_wait();
            *stamped = Some(Instant::now());
        }
    }

    fn mark_priority_wait(&self) {
        touch(&self.dir.join(PRIORITY_WAIT_STAMP));
        if self.scope.is_none() {
            let directory = self.dir.join(PRIORITY_DOMAINS_DIR);
            if std::fs::create_dir_all(&directory).is_ok() {
                let path = self.domain_priority_stamp();
                if !path.exists() {
                    // Reuse the pressure-domain retention policy: new
                    // containers remove hints left unwritten for a day.
                    crate::pressure::prune(&directory, std::time::SystemTime::now());
                }
                touch(&path);
            }
        }
    }

    fn domain_priority_wait_is_fresh(&self) -> bool {
        self.scope.is_none() && Self::priority_stamp_is_fresh(&self.domain_priority_stamp())
    }

    fn priority_stamp_is_fresh(path: &Path) -> bool {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|since| since < PRIORITY_WAIT_FRESHNESS)
    }

    fn note_compilation(&self, demand: &Demand, status: &ExitStatus) {
        let measured = child_peak_rss_bytes();
        self.observe(demand, status, measured);
        if self.bytes_per_permit == 0 {
            return;
        }
        let Some(measured) = measured else {
            return;
        };
        if demand.compile_mode.is_some() {
            if let Err(error) =
                self.record_compile(demand, measured, oom_killed(status), status.success())
            {
                debug!("compiler memory was not recorded: {error:#}");
            }
            return;
        }
        let oom = oom_killed(status);
        let peak = ledger_peak(
            measured,
            oom,
            demand.links,
            status.success(),
            self.bytes_per_permit,
        );
        let eligible =
            demand.links && !demand.learns_cpu && status.success() && demand.count_compile_samples;
        let sample_peak = if demand.links && !demand.learns_cpu && oom {
            peak
        } else {
            eligible.then_some(measured).filter(|p| *p > 0)
        };
        if peak.is_none() && sample_peak.is_none() {
            return;
        }
        let sample = sample_peak.map(|peak| memory::Sample {
            peak,
            features: demand.memory_features.take(),
            calibrate: eligible && !oom,
        });
        if let Err(error) = self.record_link_measurement(
            &ledger_key(&demand.name, demand.links),
            peak,
            demand.links,
            demand.profile.as_deref(),
            sample,
            demand.link_outcome(status.success() || oom),
        ) {
            debug!("compiler memory was not recorded: {error:#}");
        }
    }

    fn record_compile(
        &self,
        demand: &Demand,
        measured: u64,
        oom: bool,
        succeeded: bool,
    ) -> Result<()> {
        let Some(key) = demand.compile_mode.as_ref() else {
            return Ok(());
        };
        if self.bytes_per_permit == 0 {
            return Ok(());
        }
        let succeeded = succeeded && demand.count_compile_samples;
        let peak = ledger_peak(measured, oom, false, succeeded, self.bytes_per_permit);
        let sample = if oom {
            peak
        } else {
            succeeded.then_some(measured).filter(|p| *p > 0)
        };
        if sample.is_none()
            && peak.is_none()
            && !read_ledger(&self.ledger_path())
                .crates
                .contains_key(&demand.name)
        {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let mut ledger = read_ledger(&self.ledger_path());
        if let Some(sample) = sample {
            memory::record_sibling(
                &mut ledger,
                sample,
                demand.sibling_features.take(),
                succeeded && !oom,
            );
            let features = demand
                .memory_features
                .take()
                .or_else(|| memory::estimate(&ledger, key, "compile").map(|e| e.features));
            memory::record(
                &mut ledger,
                key,
                "compile",
                sample,
                features,
                succeeded && !oom,
            );
        }
        let legacy_changed =
            update_legacy_compile(&mut ledger, demand, measured, peak, succeeded, oom);
        if sample.is_none() && !legacy_changed {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        trim_compile_ledger(&mut ledger);
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&self.ledger_path(), &contents)
    }

    fn ledger_path(&self) -> PathBuf {
        self.dir.join(LEDGER_FILE)
    }

    /// Raise a planned nextest test's history, skipping the lock and the read
    /// entirely when nothing measured exceeds what planning found.
    ///
    /// Most runs of most tests raise nothing, and every test in a run would
    /// otherwise queue on the one history lock to read its binary's file.
    /// A value another process raised since planning is caught under the
    /// lock, which is where the comparison is repeated.
    fn record_test_measurement(
        &self,
        identity: &TestIdentity,
        peak: Option<u64>,
        cores: Option<u64>,
    ) -> Result<()> {
        let raises = |value: Option<u64>, known: Option<u64>| {
            value.is_some_and(|value| known.is_none_or(|known| value > known))
        };
        if let Some(known) = identity.known.get()
            && !raises(peak, known.peak)
            && !raises(cores, known.cores)
        {
            return Ok(());
        }
        self.record_test_history(&identity.binary, &identity.test, peak, cores)
    }

    /// Raise a nextest test's memory or CPU history without changing suite
    /// records in the shared ledger.
    pub(crate) fn record_test_history(
        &self,
        binary: &str,
        test: &str,
        peak: Option<u64>,
        cores: Option<u64>,
    ) -> Result<()> {
        let dir = self.dir.join(TEST_HISTORY_DIR);
        std::fs::create_dir_all(&dir)
            .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
        let path = test_history_path(&dir, binary);
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(TEST_HISTORY_LOCK))?;
        lock.lock()?;

        let hash = test_history_hash(test);
        let mut records = read_test_history_records(&path, binary);
        let position = records.binary_search_by_key(&hash, |record| record.hash);
        let current = position
            .as_ref()
            .ok()
            .map(|index| records[*index].measurement)
            .unwrap_or_default();
        let updated = raise_measurement(
            current,
            TestMeasurement {
                peak: peak.filter(|value| *value > 0),
                cores: cores.filter(|value| *value > 0),
            },
        );
        if updated == current {
            return Ok(());
        }

        match position {
            Ok(index) => records[index].measurement = updated,
            Err(index) => records.insert(
                index,
                TestHistoryRecord {
                    hash,
                    measurement: updated,
                },
            ),
        }
        enforce_test_history_cap(&mut records, MAX_TEST_HISTORY_ENTRIES);
        let contents = encode_test_history(binary, &records);
        crate::util::write_advisory(&path, &contents)
            .wrap_err_with(|| format!("failed to write {}", path.display()))?;
        Ok(())
    }

    /// Raise the recorded peak for one crate, never lowering it, and add a
    /// link's measurement to the machine-wide window whatever the entry does.
    #[cfg(test)]
    fn record_peak(&self, name: &str, peak: u64, links: bool) -> Result<()> {
        self.record_link_peak(name, peak, links, None)
    }

    #[cfg(test)]
    fn record_link_peak(
        &self,
        name: &str,
        peak: u64,
        links: bool,
        profile: Option<&str>,
    ) -> Result<()> {
        self.record_link_measurement(
            name,
            Some(peak),
            links,
            profile,
            links.then_some(memory::Sample {
                peak,
                features: None,
                calibrate: true,
            }),
            Some(true),
        )
    }

    fn record_link_measurement(
        &self,
        name: &str,
        peak: Option<u64>,
        links: bool,
        profile: Option<&str>,
        sample: Option<memory::Sample>,
        linked: Option<bool>,
    ) -> Result<()> {
        // Plain native keys collide across libraries and never teach windows.
        let sample = sample.filter(|_| links);
        std::fs::create_dir_all(&self.dir)?;
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let path = self.ledger_path();
        let mut ledger = read_ledger(&path);
        if let Some(sample) = sample {
            let kind = if links { "link" } else { "compile" };
            let features = sample
                .features
                .or_else(|| memory::estimate(&ledger, name, kind).map(|e| e.features));
            memory::record(
                &mut ledger,
                name,
                kind,
                sample.peak,
                features,
                sample.calibrate,
            );
        }
        let legacy_changed =
            peak.is_some_and(|peak| update_legacy_link(&mut ledger, name, peak, links, profile));
        if links && peak.is_some() {
            match linked {
                Some(true) => {
                    ledger.unlinked.remove(name);
                }
                // A peak already here may be from a failure too, recorded by
                // an mbx that did not say so. A sampled link outranks this.
                Some(false) => {
                    ledger.unlinked.insert(name.to_string());
                }
                None => {}
            }
        }
        if sample.is_none() && !legacy_changed {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        trim_compile_ledger(&mut ledger);
        ledger
            .unlinked
            .retain(|key| ledger.crates.contains_key(key));
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }
}

impl Pool {
    /// Raise the recorded core count for one test binary, never lowering it.
    ///
    /// Never lowered for the reason memory is not, and one more: a suite
    /// measured while the machine was busy got fewer cores than it would
    /// have used, so the lower of two readings is the less trustworthy.
    fn record_cpu(&self, name: &str, cores: u64) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .wrap_err_with(|| format!("failed to create {}", self.dir.display()))?;
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let path = self.ledger_path();
        let mut ledger = read_ledger(&path);
        if ledger.cpus.get(name).is_some_and(|known| *known >= cores) {
            return Ok(());
        }
        ledger.version = LEDGER_VERSION;
        ledger.cpus.insert(name.to_string(), cores);
        while ledger.cpus.len() > MAX_LEDGER_ENTRIES {
            let smallest = ledger
                .cpus
                .iter()
                .min_by_key(|(_, cores)| **cores)
                .map(|(name, _)| name.clone())
                .expect("an overfull ledger has entries");
            ledger.cpus.remove(&smallest);
        }
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }
}

impl Pool {
    /// Move a compile mode's recorded cores toward a new reading: up to it at
    /// once, and down from it one core per lower reading.
    ///
    /// Unlike a test suite's, a compiler's reading is not a ceiling. The same
    /// mode compiles a whole crate cold and a one-line edit incrementally, and
    /// a crate's codegen parallelism falls when the machine is busy because
    /// its jobserver hands out fewer tokens. Rising at once charges a heavy
    /// compile its full width the next time; falling slowly keeps one light
    /// reading from undoing that, while a mode that has really narrowed still
    /// gives its cores back. A mode back at one core is forgotten.
    fn record_compiler_cpu(&self, key: &str, cores: u64) -> Result<()> {
        // What the reading moves the record to, or `None` for no change. The
        // record decides, never the permit: a permit's cores are clamped to
        // its domain, so a one-core grant does not show that nothing wider is
        // remembered.
        let change = |ledger: &MemoryLedger| {
            let known = ledger.compiler_cpus.get(key).copied();
            let next = match known {
                Some(known) if cores < known => known - 1,
                _ => cores,
            };
            (known != Some(next) && (known.is_some() || next > 1)).then_some(next)
        };
        let path = self.ledger_path();
        // Most compilations are one core wide and remembered as nothing, so
        // they look without taking the lock.
        if change(&read_ledger(&path)).is_none() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)
            .wrap_err_with(|| format!("failed to create {}", self.dir.display()))?;
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(LEDGER_LOCK))?;
        lock.lock()?;
        let mut ledger = read_ledger(&path);
        let Some(next) = change(&ledger) else {
            return Ok(());
        };
        ledger.version = LEDGER_VERSION;
        if next <= 1 {
            ledger.compiler_cpus.remove(key);
        } else {
            ledger.compiler_cpus.insert(key.to_string(), next);
            while ledger.compiler_cpus.len() > MAX_LEDGER_ENTRIES {
                let smallest = ledger
                    .compiler_cpus
                    .iter()
                    .min_by_key(|(_, cores)| **cores)
                    .map(|(name, _)| name.clone())
                    .expect("an overfull ledger has entries");
                ledger.compiler_cpus.remove(&smallest);
            }
        }
        let mut contents = serde_json::to_vec(&ledger)?;
        contents.push(b'\n');
        crate::util::write_advisory(&path, &contents)
    }
}

/// What one crate's memory is remembered under.
///
/// A link and a metadata-only compile of the same crate are different
/// workloads with the same name -- `cargo check` and `cargo build` run both
/// against one crate, often at the same moment -- so they are remembered
/// apart. The suffix cannot collide with a crate name, which is a Rust
/// identifier and can hold neither a space nor a bracket.
fn ledger_key(name: &str, links: bool) -> String {
    if links {
        format!("{name} [link]")
    } else {
        name.to_string()
    }
}

/// Whether this links a program: a `bin` crate type, which is also rustc's
/// default. Cargo names none for a test or benchmark that brings its own
/// harness. libtest harnesses are built with `--test`, which `cargo rustc --
/// --test` adds beside `--crate-type bin`.
fn builds_executable(arguments: &[std::ffi::OsString]) -> bool {
    if arguments.iter().any(|argument| argument == "--test") {
        return false;
    }
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    let mut named = false;
    while let Some(argument) = arguments.next() {
        let kinds = if argument == "--crate-type" {
            arguments.next()
        } else {
            argument.strip_prefix("--crate-type=")
        };
        if let Some(kinds) = kinds {
            if kinds.split(',').any(|kind| kind == "bin") {
                return true;
            }
            named = true;
        }
    }
    !named
}

/// The rustc flags that decide how much memory a link takes: optimization,
/// LTO, codegen units and debug info. The last occurrence of each wins, as it
/// does in rustc.
fn link_profile(arguments: &[std::ffi::OsString]) -> String {
    let (mut opt, mut lto, mut units, mut debug) = (None, None, None, None);
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    while let Some(argument) = arguments.next() {
        let setting = match argument {
            "-C" | "--codegen" => arguments.next(),
            "-O" => {
                opt = Some("3");
                continue;
            }
            "-g" => {
                debug = Some("2");
                continue;
            }
            _ => argument
                .strip_prefix("--codegen=")
                .or_else(|| argument.strip_prefix("-C")),
        };
        let Some(setting) = setting else { continue };
        let (key, value) = setting.split_once('=').unwrap_or((setting, ""));
        match key {
            "opt-level" => opt = Some(value),
            // A bare `-C lto` is fat LTO.
            "lto" => {
                lto = Some(match value {
                    "" | "yes" | "y" | "on" | "true" | "fat" => "fat",
                    "no" | "n" | "off" | "false" => "off",
                    other => other,
                })
            }
            "codegen-units" => units = Some(value),
            "debuginfo" => debug = Some(value),
            _ => {}
        }
    }
    format!(
        "opt{} lto-{} cgu{} debug{}",
        opt.unwrap_or("0"),
        lto.unwrap_or("default"),
        units.unwrap_or("-"),
        debug.unwrap_or("0"),
    )
}

/// Compile suffixes start with `[compile `, unlike link/profile and test
/// suffixes. Rust crate identifiers contain neither spaces nor brackets.
fn compile_profile(arguments: &[std::ffi::OsString]) -> String {
    let mut emits = std::collections::BTreeSet::new();
    let mut saw_emit = false;
    let mut crate_types = std::collections::BTreeSet::new();
    let mut targets = Vec::new();
    let mut test = false;
    let mut incremental = false;
    let mut threads = None;
    let mut args = arguments.iter().filter_map(|a| a.to_str());
    while let Some(arg) = args.next() {
        if arg == "--test" {
            test = true;
            continue;
        }
        let emit = if arg == "--emit" {
            args.next()
        } else {
            arg.strip_prefix("--emit=")
        };
        if let Some(value) = emit {
            saw_emit = true;
            emits.extend(value.split(',').filter_map(|kind| {
                let kind = kind.split('=').next()?;
                (kind != "dep-info").then_some(kind)
            }));
            continue;
        }
        let types = if arg == "--crate-type" {
            args.next()
        } else {
            arg.strip_prefix("--crate-type=")
        };
        if let Some(value) = types {
            crate_types.extend(value.split(','));
            continue;
        }
        let triple = if arg == "--target" {
            args.next()
        } else {
            arg.strip_prefix("--target=")
        };
        if let Some(value) = triple {
            targets.push(value);
            continue;
        }
        let setting = match arg {
            "-C" | "--codegen" => args.next(),
            _ => arg
                .strip_prefix("-C")
                .or_else(|| arg.strip_prefix("--codegen=")),
        };
        if let Some(value) = setting.and_then(|s| s.strip_prefix("incremental=")) {
            incremental = !value.is_empty();
        }
        let unstable = match arg {
            "-Z" => args.next(),
            _ => arg.strip_prefix("-Z"),
        };
        if let Some(value) = unstable.and_then(|s| s.strip_prefix("threads=")) {
            threads = Some(value);
        }
    }
    if !saw_emit {
        emits.insert("link");
    }
    format!(
        "emit={} crate-type={}{}{} {} incremental-{}{}",
        emits.into_iter().collect::<Vec<_>>().join(","),
        crate_types.into_iter().collect::<Vec<_>>().join(","),
        // Every target, in order, when there is more than one: such a compile
        // must not share a key with any single-target compile, whichever
        // target a rustc would honor.
        match targets.as_slice() {
            [] => String::new(),
            [target] => format!(" target={target:?}"),
            targets => format!(" targets={targets:?}"),
        },
        if test { " test" } else { "" },
        link_profile(arguments),
        if incremental { "on" } else { "off" },
        threads.map(|n| format!(" threads={n}")).unwrap_or_default()
    )
}

fn update_legacy_link(
    ledger: &mut MemoryLedger,
    name: &str,
    peak: u64,
    links: bool,
    profile: Option<&str>,
) -> bool {
    // The window records every link, including one whose per-crate entry
    // is already higher: it says what links cost around here lately, which
    // a measurement no worse than the last one still answers.
    if links {
        let window = match profile {
            Some(profile) => ledger
                .profile_link_peaks
                .entry(profile.to_string())
                .or_default(),
            None => &mut ledger.link_peaks,
        };
        window.push(peak);
        let surplus = window.len().saturating_sub(MAX_LINK_SAMPLES);
        window.drain(..surplus);
        while ledger.profile_link_peaks.len() > MAX_LEDGER_ENTRIES {
            ledger.profile_link_peaks.pop_first();
        }
    }
    let known = ledger.crates.get(name).is_some_and(|known| *known >= peak);
    if known && !links {
        // Nothing moved: the entry already stands higher and there is no
        // window entry to add. Rewriting the file identically would cost
        // every repeat compilation a write under this lock.
        return false;
    }
    if !known {
        ledger.crates.insert(name.to_string(), peak);
    }
    true
}

fn update_legacy_compile(
    ledger: &mut MemoryLedger,
    demand: &Demand,
    measured: u64,
    peak: Option<u64>,
    succeeded: bool,
    oom: bool,
) -> bool {
    let key = demand.compile_mode.as_ref().expect("compile mode");
    if peak.is_none() && !ledger.crates.contains_key(&demand.name) {
        return false;
    }
    let mode_peak = peak.unwrap_or(measured);
    let bare_known = ledger.crates.get(&demand.name).copied();
    let mode_known = ledger.crates.get(key).copied();
    let count = ledger.compile_samples.get(key).copied().unwrap_or(0);
    if bare_known.is_some_and(|bare| peak.is_none_or(|peak| peak <= bare))
        && mode_known.is_some_and(|known| known >= mode_peak)
        && (!succeeded || oom || count >= 3)
    {
        return false;
    }
    if let Some(peak) = peak {
        // A mode may survive without its bare entry (e.g. an old writer's
        // eviction). Recreating the fallback must cover every retained
        // mode, rather than cap a known mode below its measured maximum.
        let retained = if bare_known.is_none() {
            let prefix = format!("{} [compile ", demand.name);
            ledger
                .crates
                .iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .map(|(_, peak)| *peak)
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        let bare = ledger.crates.entry(demand.name.clone()).or_default();
        *bare = (*bare).max(peak).max(retained);
    }
    if !ledger.crates.contains_key(&demand.name) {
        return false;
    }
    // Even a light successful mode must learn when its crate is heavy.
    let mode = ledger.crates.entry(key.clone()).or_default();
    *mode = (*mode).max(mode_peak);
    if succeeded && !oom {
        let count = ledger.compile_samples.entry(key.clone()).or_default();
        *count = count.saturating_add(1).min(3);
    }
    true
}

#[cfg(test)]
// Independent old-reader prediction for compatibility assertions only.
fn legacy_compile_prediction(ledger: &MemoryLedger, name: &str, key: &str) -> (Option<u64>, bool) {
    let bare = ledger.crates.get(name).copied();
    if ledger.compile_samples.get(key).copied().unwrap_or(0) >= 3
        && let Some(peak) = ledger.crates.get(key).copied()
    {
        let padded = peak.saturating_add(peak.div_ceil(2));
        return (Some(bare.map_or(padded, |bare| padded.min(bare))), true);
    }
    (bare, false)
}

fn trim_compile_ledger(ledger: &mut MemoryLedger) {
    while ledger.crates.len() > MAX_LEDGER_ENTRIES {
        let smallest = ledger
            .crates
            .iter()
            .min_by_key(|(_, peak)| **peak)
            .map(|(name, _)| name.clone())
            .expect("overfull ledger");
        ledger.crates.remove(&smallest);
        ledger.compile_samples.remove(&smallest);
        // If a crate-wide fallback is evicted, remove its modes too. Counts
        // must never survive an evicted peak and authorize a new low reading.
        let prefix = format!("{smallest} [compile ");
        ledger.crates.retain(|key, _| !key.starts_with(&prefix));
    }
    ledger
        .compile_samples
        .retain(|key, _| ledger.crates.contains_key(key));
}

/// A read-only snapshot: files may include abandoned records until the next
/// admission reclaims them. Inspecting statistics must never acquire a lease.
#[derive(Debug, Serialize)]
pub(crate) struct SchedulerReport {
    enabled: bool,
    capacity: u64,
    memory_capacity: u64,
    bytes_per_permit: u64,
    entries: Vec<SchedulerEntry>,
    memory_calibration: Vec<MemoryCalibration>,
    activity: Vec<SchedulerActivity>,
    accuracy: accuracy::Summary,
    decisions: decisions::Summary,
}

#[derive(Debug, Serialize)]
struct SchedulerEntry {
    key: String,
    recorded_peak_bytes: u64,
    successful_samples: u8,
    n: usize,
    window_max_bytes: Option<u64>,
    bound_bytes: Option<u64>,
    q: Option<f64>,
    charge_bytes: Option<u64>,
    charge_permits: Option<u64>,
    charge_cpu: Option<u64>,
    source: &'static str,
}

#[derive(Debug, Serialize)]
struct MemoryCalibration {
    kind: &'static str,
    target_p: f64,
    sigma_pool: f64,
    residual_count: usize,
    /// A cold-key t multiplier (df=4) until calibrated; each key shows its q.
    q: f64,
    calibrated: bool,
}

#[derive(Debug, Serialize)]
struct SchedulerActivity {
    kind: &'static str,
    name: String,
    mode_key: String,
    build_id: String,
    pressure_domain: String,
    charged_permits: u64,
    charged_cpu: u64,
    charged_memory_bytes: u64,
    charged_bytes: u64,
    age_secs: Option<u64>,
}

/// Charges under the global scheduler settings. A workspace `.mbx.toml` can
/// change them for its own builds, and only `mbx cargo` resolves which
/// workspace that is; lease and waiter records keep what was really charged.
pub(crate) fn scheduler_report(config: &Config) -> SchedulerReport {
    let capacity = config.scheduler.permits();
    let mut report = scheduler_snapshot(
        &config.cache_dir.join(SCHEDULER_DIR),
        capacity,
        bytes_per_permit(config.scheduler.memory_bytes, capacity),
        config.scheduler.enabled,
    );
    report.memory_capacity = config.scheduler.memory_bytes.unwrap_or(0);
    report
}

fn scheduler_snapshot(
    dir: &Path,
    capacity: u64,
    bytes_per_permit: u64,
    enabled: bool,
) -> SchedulerReport {
    let ledger = read_ledger(&dir.join(LEDGER_FILE));
    let memory_calibration = memory::KINDS
        .into_iter()
        .map(|kind| {
            let residual_count = ledger.memory_residuals.get(kind).map_or(0, Vec::len);
            MemoryCalibration {
                kind,
                target_p: memory::TARGET_P,
                sigma_pool: memory::sigma_pool(&ledger, kind),
                residual_count,
                q: memory::quantile(&ledger, kind, 1),
                calibrated: residual_count >= 50,
            }
        })
        .chain(std::iter::once(MemoryCalibration {
            kind: "compile-sibling",
            target_p: memory::TARGET_P,
            sigma_pool: ledger.sibling_spread,
            residual_count: ledger.sibling_residuals.len(),
            q: memory::sibling_quantile(&ledger, 1),
            calibrated: ledger.sibling_residuals.len() >= 50,
        }))
        .collect();
    let mut activity = Vec::new();
    for (subdir, kind) in [(LEASES_DIR, "lease"), (WAITERS_DIR, "waiter")] {
        let Ok(files) = std::fs::read_dir(dir.join(subdir)) else {
            continue;
        };
        let mut paths: Vec<_> = files
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        paths.sort();
        for path in paths {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let age_secs = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs());
            let record = if kind == "lease" {
                serde_json::from_slice::<Lease>(&bytes).ok().map(|mut l| {
                    if let Some(name) = path.file_name() {
                        apply_charge(&mut l, &dir.join(CHARGES_DIR).join(name));
                    }
                    (
                        l.resources(),
                        l.name,
                        l.mode_key,
                        l.build_id,
                        l.domain,
                        l.weight,
                        l.bytes_per_permit,
                    )
                })
            } else {
                serde_json::from_slice::<Waiting>(&bytes).ok().map(|w| {
                    (
                        w.resources(),
                        w.name,
                        w.mode_key,
                        w.build.map(|(id, _)| id),
                        Some(w.domain),
                        w.weight,
                        w.bytes_per_permit,
                    )
                })
            };
            if let Some((resources, name, mode, build, domain, weight, unit)) = record {
                let unknown = || "unknown".to_owned();
                activity.push(SchedulerActivity {
                    kind,
                    name: name.unwrap_or_else(unknown),
                    mode_key: mode.unwrap_or_else(unknown),
                    build_id: build.unwrap_or_else(unknown),
                    pressure_domain: domain.unwrap_or_else(unknown),
                    charged_permits: weight,
                    charged_cpu: resources.cpu,
                    charged_memory_bytes: resources.memory_bytes,
                    charged_bytes: weight.saturating_mul(unit),
                    age_secs,
                });
            }
        }
    }
    // Every key admission could charge from history, including a compile
    // mode remembered only for the cores it keeps busy.
    let keys: std::collections::BTreeSet<_> = ledger
        .crates
        .keys()
        .chain(ledger.memory_windows.keys())
        .chain(ledger.compiler_cpus.keys())
        .chain(
            activity
                .iter()
                .filter(|a| a.mode_key.contains(" [compile "))
                .map(|a| &a.mode_key),
        )
        .collect();
    let entries = keys
        .into_iter()
        .map(|key| {
            let mode = key.split_once(" [compile ");
            let kind = memory::kind(key);
            let predictable = mode.is_some() || !key.contains(" [") || kind == "link";
            let estimate = (mode.is_some() || kind == "link")
                .then(|| memory::estimate(&ledger, key, kind))
                .flatten();
            let (charge, source) = if kind == "link" {
                let profile = key
                    .strip_suffix(" [link]")
                    .and_then(|name| name.split_once(" ["))
                    .map(|(_, profile)| profile.trim_end_matches(']'));
                memory::link_prediction(
                    &ledger,
                    key,
                    profile,
                    LINK_WEIGHT.saturating_mul(bytes_per_permit),
                    // What a program by this name would be charged.
                    true,
                )
            } else if let Some((name, _)) = mode {
                memory::compile_prediction(&ledger, name, key, bytes_per_permit)
            } else if predictable {
                (ledger.crates.get(key).copied(), "legacy")
            } else {
                (None, "see admission")
            };
            let estimate = estimate.or_else(|| {
                if source == "sibling" {
                    mode.and_then(|(name, _)| {
                        memory::sibling_estimate(&ledger, name, bytes_per_permit)
                    })
                } else {
                    None
                }
            });
            // What admission charges: the cores a compile mode or link was
            // measured using, once a memory budget lets it read them.
            // Without one, a native link keeps its floor, which admission
            // requests whatever the capacity.
            let charge_cpu = predictable.then(|| {
                if bytes_per_permit > 0 && (mode.is_some() || kind == "link") {
                    ledger
                        .compiler_cpus
                        .get(key)
                        .map_or(1, |cores| (*cores).min(capacity))
                } else if bytes_per_permit == 0 && kind == "link" {
                    LINK_WEIGHT
                } else {
                    1
                }
            });
            // With a memory budget, the weight and memory admission charges,
            // as `Pool::demand_vector` works them out: memory that was not
            // measured covers every permit the charge takes, cores included.
            let (charge_permits, charge_bytes) = match charge_cpu {
                Some(cpu) if bytes_per_permit > 0 => {
                    let weight = charge
                        .map_or(1, |bytes| bytes.div_ceil(bytes_per_permit))
                        .max(cpu)
                        .clamp(1, capacity);
                    let bytes = if charge.is_none()
                        || matches!(source, "unmeasured" | "default" | "link-floor")
                    {
                        charge
                            .unwrap_or(0)
                            .max(weight.saturating_mul(bytes_per_permit))
                    } else {
                        charge.unwrap_or(0)
                    };
                    (Some(weight), Some(bytes))
                }
                _ => (None, None),
            };
            SchedulerEntry {
                key: key.clone(),
                recorded_peak_bytes: ledger.crates.get(key).copied().unwrap_or(0),
                successful_samples: ledger.compile_samples.get(key).copied().unwrap_or(0),
                n: estimate.map_or(0, |e| e.n),
                window_max_bytes: estimate.map(|e| e.window_max),
                bound_bytes: estimate.map(|e| e.bound),
                q: estimate.map(|e| e.q),
                charge_bytes,
                charge_cpu,
                charge_permits,
                source: if bytes_per_permit == 0 && predictable {
                    "CPU-only"
                } else {
                    source
                },
            }
        })
        .collect();
    SchedulerReport {
        enabled,
        capacity,
        memory_capacity: capacity.saturating_mul(bytes_per_permit),
        bytes_per_permit,
        entries,
        memory_calibration,
        activity,
        accuracy: accuracy::Summary::read(dir),
        decisions: decisions::Summary::read(dir),
    }
}

impl SchedulerReport {
    pub(crate) fn text(&self) -> String {
        let mut lines = vec![format!(
            "Scheduler: {} ({} cores, {} memory budget, from the global settings)",
            if self.enabled { "enabled" } else { "disabled" },
            self.capacity,
            if self.bytes_per_permit == 0 {
                "unlimited".into()
            } else {
                crate::stats::size(self.memory_capacity)
            }
        )];
        for e in &self.entries {
            // A known CPU charge is shown even with no memory prediction,
            // as when a compile mode is remembered only for its cores.
            let charge = match (e.charge_cpu, e.charge_bytes) {
                (Some(cpu), Some(bytes)) => {
                    format!("{cpu} cores + {}", crate::stats::size(bytes))
                }
                (Some(cpu), None) => format!("{cpu} cores"),
                (None, _) => "see admission".to_owned(),
            };
            let source = if e.source == "see admission" {
                String::new()
            } else {
                format!(" ({})", e.source)
            };
            lines.push(format!(
                "  {}: peak={}, samples={}, n={}, window max={}, bound={}, charge={}{}",
                e.key,
                crate::stats::size(e.recorded_peak_bytes),
                e.successful_samples,
                e.n,
                e.window_max_bytes
                    .map_or_else(|| "unknown".into(), crate::stats::size),
                e.bound_bytes
                    .map_or_else(|| "unknown".into(), crate::stats::size),
                charge,
                source
            ));
        }
        if self.entries.is_empty() {
            lines.push("  No recorded memory peaks.".into());
        }
        for calibration in &self.memory_calibration {
            let spread_label = if calibration.kind == "compile-sibling" {
                "between_mode_spread"
            } else {
                "sigma_pool"
            };
            lines.push(format!(
                "  {}: {spread_label}={:.6}, residuals={}, p={}, q={:.6}{}",
                calibration.kind,
                calibration.sigma_pool,
                calibration.residual_count,
                calibration.target_p,
                calibration.q,
                if calibration.calibrated {
                    " (empirical)"
                } else {
                    " (t fallback at n=1; per-key df=4+n-1)"
                }
            ));
        }
        lines.push(
            "  Activity snapshot (may include abandoned records; no lease locks taken):".into(),
        );
        for a in &self.activity {
            lines.push(format!(
                "  {} {}: mode={}, build={}, domain={}, charge={} cores + {}, age={}",
                a.kind,
                a.name,
                a.mode_key,
                a.build_id,
                a.pressure_domain,
                a.charged_cpu,
                crate::stats::size(a.charged_memory_bytes),
                a.age_secs
                    .map_or_else(|| "unknown".into(), |s| format!("{s}s"))
            ));
        }
        if self.activity.is_empty() {
            lines.push("  No lease or waiter records.".into());
        }
        lines.push(self.accuracy.text());
        lines.push(self.decisions.text());
        lines.join("\n")
    }
}

// Atomic ledger replacements have new file identities even if timestamp and
// size match. A bounded lifetime also handles in-place writes and platforms
// without a portable file identity.
const LEDGER_CACHE_MAX_AGE: Duration = Duration::from_secs(1);

#[derive(PartialEq, Eq)]
struct LedgerStamp {
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl LedgerStamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }
}

#[derive(Default)]
struct LedgerCache {
    stamp: Option<LedgerStamp>,
    loaded_at: Option<Instant>,
    ledger: MemoryLedger,
    plan: Option<Plan>,
}

impl LedgerCache {
    fn read(&mut self, path: &Path) -> &MemoryLedger {
        let stamp = LedgerStamp::read(path);
        if stamp != self.stamp
            || self
                .loaded_at
                .is_none_or(|loaded| loaded.elapsed() >= LEDGER_CACHE_MAX_AGE)
        {
            self.ledger = read_ledger(path);
            self.stamp = stamp;
            self.loaded_at = Some(Instant::now());
            self.plan = None;
        }
        &self.ledger
    }

    fn prediction(&mut self, path: &Path, predict: impl FnOnce(&MemoryLedger) -> Plan) -> Plan {
        self.read(path);
        *self.plan.get_or_insert_with(|| predict(&self.ledger))
    }
}

#[cfg(test)]
thread_local! {
    static LEDGER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_ledger(path: &Path) -> MemoryLedger {
    #[cfg(test)]
    LEDGER_READS.with(|reads| reads.set(reads.get() + 1));
    let mut ledger: MemoryLedger = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    memory::prepare(&mut ledger);
    ledger
}

fn test_history_path(dir: &Path, binary: &str) -> PathBuf {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(binary.as_bytes());
    dir.join(format!("{}.hist", hex::encode(&digest[..8])))
}

fn test_history_hash(test: &str) -> u64 {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(test.as_bytes());
    u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 has eight bytes"))
}

fn test_history_binary_tag(binary: &str) -> u64 {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(binary.as_bytes());
    u64::from_le_bytes(digest[8..16].try_into().expect("SHA-256 has sixteen bytes"))
}

/// Mark a history file as still in use, at most once per
/// [`TEST_HISTORY_REFRESH`].
///
/// Done without the history lock. A sweep that judged the file stale just
/// before this refresh can still delete it, which costs that binary one run
/// at the unmeasured estimate; skipping the refresh would cost it that every
/// month.
fn refresh_test_history(path: &Path) {
    let old = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > TEST_HISTORY_REFRESH);
    if old && let Ok(file) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

fn parse_test_history_header(
    bytes: &[u8],
    file_len: u64,
    binary: &str,
) -> Option<TestHistoryHeader> {
    if bytes.len() != TEST_HISTORY_HEADER_LEN as usize
        || file_len < TEST_HISTORY_HEADER_LEN
        || &bytes[..8] != TEST_HISTORY_MAGIC
        || read_u64(&bytes[8..16]) != test_history_binary_tag(binary)
    {
        return None;
    }
    Some(TestHistoryHeader {
        count: (file_len - TEST_HISTORY_HEADER_LEN) / TEST_HISTORY_RECORD_LEN,
        maximum: TestMeasurement {
            peak: nonzero(read_u64(&bytes[16..24])),
            cores: nonzero(read_u64(&bytes[24..32])),
        },
    })
}

fn read_test_history_header(file: &File, binary: &str) -> Option<TestHistoryHeader> {
    let file_len = file.metadata().ok()?.len();
    if file_len < TEST_HISTORY_HEADER_LEN {
        return None;
    }
    let mut bytes = [0; TEST_HISTORY_HEADER_LEN as usize];
    read_exact_at(file, &mut bytes, 0).ok()?;
    parse_test_history_header(&bytes, file_len, binary)
}

fn lookup_test_history(path: &Path, binary: &str, test: &str) -> TestHistoryLookup {
    let Ok(file) = File::open(path) else {
        return TestHistoryLookup::default();
    };
    let Some(header) = read_test_history_header(&file, binary) else {
        return TestHistoryLookup::default();
    };

    let hash = test_history_hash(test);
    let mut low = 0;
    let mut high = header.count;
    let mut found = None;
    while low < high {
        let middle = low + (high - low) / 2;
        let offset = TEST_HISTORY_HEADER_LEN + middle * TEST_HISTORY_RECORD_LEN;
        let mut bytes = [0; TEST_HISTORY_RECORD_LEN as usize];
        if read_exact_at(&file, &mut bytes, offset).is_err() {
            break;
        }
        let record = decode_test_history_record(&bytes);
        match record.hash.cmp(&hash) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => {
                found = Some(record.measurement);
                break;
            }
        }
    }
    TestHistoryLookup {
        test: found,
        header,
    }
}

fn read_test_history_records(path: &Path, binary: &str) -> Vec<TestHistoryRecord> {
    let Ok(contents) = std::fs::read(path) else {
        return Vec::new();
    };
    let Some(header) = contents
        .get(..TEST_HISTORY_HEADER_LEN as usize)
        .and_then(|bytes| parse_test_history_header(bytes, contents.len() as u64, binary))
    else {
        return Vec::new();
    };

    let (record_bytes, _) = contents[TEST_HISTORY_HEADER_LEN as usize..]
        .as_chunks::<{ TEST_HISTORY_RECORD_LEN as usize }>();
    let mut records: Vec<_> = record_bytes
        .iter()
        .take(header.count as usize)
        .map(|bytes| decode_test_history_record(bytes))
        .collect();
    records.sort_unstable_by_key(|record| record.hash);
    let mut unique: Vec<TestHistoryRecord> = Vec::with_capacity(records.len());
    for record in records {
        if let Some(previous) = unique
            .last_mut()
            .filter(|previous| previous.hash == record.hash)
        {
            previous.measurement = raise_measurement(previous.measurement, record.measurement);
        } else {
            unique.push(record);
        }
    }
    unique
}

fn decode_test_history_record(bytes: &[u8]) -> TestHistoryRecord {
    TestHistoryRecord {
        hash: read_u64(&bytes[..8]),
        measurement: TestMeasurement {
            peak: nonzero(read_u64(&bytes[8..16])),
            cores: nonzero(read_u64(&bytes[16..24])),
        },
    }
}

fn encode_test_history(binary: &str, records: &[TestHistoryRecord]) -> Vec<u8> {
    let maximum = records
        .iter()
        .fold(TestMeasurement::default(), |maximum, record| {
            raise_measurement(maximum, record.measurement)
        });
    let mut bytes = Vec::with_capacity(
        TEST_HISTORY_HEADER_LEN as usize + records.len() * TEST_HISTORY_RECORD_LEN as usize,
    );
    bytes.extend_from_slice(TEST_HISTORY_MAGIC);
    bytes.extend_from_slice(&test_history_binary_tag(binary).to_le_bytes());
    bytes.extend_from_slice(&maximum.peak.unwrap_or(0).to_le_bytes());
    bytes.extend_from_slice(&maximum.cores.unwrap_or(0).to_le_bytes());
    for record in records {
        bytes.extend_from_slice(&record.hash.to_le_bytes());
        bytes.extend_from_slice(&record.measurement.peak.unwrap_or(0).to_le_bytes());
        bytes.extend_from_slice(&record.measurement.cores.unwrap_or(0).to_le_bytes());
    }
    bytes
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("history field is eight bytes"))
}

fn nonzero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buffer, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_read(buffer, offset)
}

#[cfg(not(any(unix, windows)))]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read(buffer)
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buffer.is_empty() {
        match read_at(file, buffer, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                offset = offset
                    .checked_add(read as u64)
                    .ok_or(std::io::ErrorKind::InvalidInput)?;
                buffer = &mut buffer[read..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn enforce_test_history_cap(records: &mut Vec<TestHistoryRecord>, limit: usize) -> bool {
    let mut capped = false;
    while records.len() > limit {
        let smallest = records
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| {
                left.measurement
                    .peak
                    .unwrap_or(0)
                    .cmp(&right.measurement.peak.unwrap_or(0))
                    .then_with(|| {
                        left.measurement
                            .cores
                            .unwrap_or(0)
                            .cmp(&right.measurement.cores.unwrap_or(0))
                    })
                    .then_with(|| left.hash.cmp(&right.hash))
            })
            .map(|(index, _)| index)
            .expect("an overfull test history has entries");
        records.remove(smallest);
        capped = true;
    }
    capped
}

fn raise_measurement(current: TestMeasurement, incoming: TestMeasurement) -> TestMeasurement {
    TestMeasurement {
        peak: match (current.peak, incoming.peak) {
            (Some(current), Some(incoming)) => Some(current.max(incoming)),
            (current, incoming) => current.or(incoming),
        },
        cores: match (current.cores, incoming.cores) {
            (Some(current), Some(incoming)) => Some(current.max(incoming)),
            (current, incoming) => current.or(incoming),
        },
    }
}

/// Where the charge of the lease at `lease` is kept, and where a new one is
/// written before it replaces it.
fn charge_paths(lease: &Path) -> Option<(PathBuf, PathBuf)> {
    let name = lease.file_name()?.to_str()?;
    let charges = lease.parent()?.parent()?.join(CHARGES_DIR);
    Some((charges.join(name), charges.join(format!("{name}.new"))))
}

fn remove_charge(lease: &Path) {
    if let Some((charge, staged)) = charge_paths(lease) {
        let _ = std::fs::remove_file(staged);
        let _ = std::fs::remove_file(charge);
    }
}

/// Charge `lease` for the cores in the charge file at `charge`, and for the
/// memory it was admitted with. A missing, unreadable or lapsed charge leaves
/// the lease at what it was admitted for, and no charge goes past that.
fn apply_charge(lease: &mut Lease, charge: &Path) {
    let Some(granted) = lease.cpu else {
        return;
    };
    let written = std::fs::metadata(charge).and_then(|metadata| metadata.modified());
    // A charge dated further ahead than the skew, as after the clock is set
    // back, lapses too, rather than counting until the clock catches up.
    let current =
        written.is_ok_and(
            |written| match std::time::SystemTime::now().duration_since(written) {
                Ok(behind) => behind <= CHARGE_LAPSE - CHARGE_SKEW,
                Err(ahead) => ahead.duration() <= CHARGE_SKEW,
            },
        );
    if !current {
        return;
    }
    let Some(cpu) = std::fs::read_to_string(charge)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
    else {
        return;
    };
    let cpu = cpu.min(granted.max(1));
    let memory_permits = match lease.memory_bytes {
        Some(memory) if lease.bytes_per_permit > 0 => memory.div_ceil(lease.bytes_per_permit),
        _ => 0,
    };
    lease.cpu = Some(cpu);
    lease.weight = cpu.max(memory_permits);
}

/// The leases in `leases` that have a charge file beside them.
fn charged_leases(leases: &Path) -> std::collections::HashSet<std::ffi::OsString> {
    leases
        .parent()
        .and_then(|scope| std::fs::read_dir(scope.join(CHARGES_DIR)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect()
}

/// Queue entries have the same kernel-owned lifetime as leases. A crashed or
/// cancelled waiter cannot leave a permanent head-of-line blocker.
#[cfg(test)]
fn scan_waiters(directory: &Path) -> Result<Vec<Waiting>> {
    scan_waiters_logged(directory, None, &mut Vec::new())
}

#[cfg(test)]
thread_local! {
    /// Fails a waiter scan once it has reclaimed a dead waiter, as an
    /// unreadable record found later in the same scan would.
    static FAIL_AFTER_RECLAIM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How many queue records have been read in each queue directory a test
/// asked to have counted.
#[cfg(test)]
static QUEUE_READS: std::sync::RwLock<Vec<(PathBuf, std::sync::Arc<AtomicU64>)>> =
    std::sync::RwLock::new(Vec::new());

fn scan_waiters_logged(
    directory: &Path,
    pool: Option<&Pool>,
    events: &mut Vec<decisions::Event>,
) -> Result<Vec<Waiting>> {
    let mut waiting = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        waiting.extend(probe_waiter(&entry?.path(), pool, events)?);
    }
    Ok(waiting)
}

/// One queue record, when its request is still waiting. A record nobody
/// holds a lock on was left by a request that died, and is reclaimed.
fn probe_waiter(
    path: &Path,
    pool: Option<&Pool>,
    events: &mut Vec<decisions::Event>,
) -> Result<Option<Waiting>> {
    #[cfg(test)]
    if let Some((_, reads)) = QUEUE_READS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(directory, _)| path.parent() == Some(directory))
    {
        reads.fetch_add(1, Ordering::Relaxed);
    }
    let logged = pool.filter(|pool| pool.events);
    let bytes = match Record::probe(path, logged.is_some())? {
        Record::Gone => return Ok(None),
        Record::Abandoned(left) => {
            if let Some(pool) = logged
                && let Some(left) = left
                && let Ok(Some(record)) = parse_waiter(&left.bytes)
            {
                let age = left
                    .modified_ms
                    .map(|time| (pool.clock)().saturating_sub(time));
                pool.decision_event("abandoned", &record, age, events);
            }
            let _ = std::fs::remove_file(path);
            #[cfg(test)]
            if FAIL_AFTER_RECLAIM.with(std::cell::Cell::get) {
                jdx_err::bail!("a waiter scan failed after reclaiming a wait");
            }
            return Ok(None);
        }
        Record::Held(bytes) => bytes?,
    };
    let Some(mut record) = parse_waiter(&bytes)? else {
        return Ok(None);
    };
    if logged.is_some() && record.first_arrival_ms.is_none() {
        record.first_arrival_ms = waiter_mtime_ms(path);
    }
    Ok(Some(record))
}

/// A lease or queue record, sorted by whether its holder is alive.
///
/// Every scan asks this of every record it reads, under the registrar lock,
/// so it is done in as few system calls as the platform allows.
enum Record {
    /// Removed before it could be opened.
    Gone,
    /// Nobody holds its lock: whoever wrote it has died. Carries what it
    /// held when that was asked for and could be read. The lock taken to
    /// find out is released, so the caller can remove the file.
    Abandoned(Option<Left>),
    /// Its holder is alive; what it holds, or why that could not be read.
    Held(std::io::Result<Vec<u8>>),
}

/// What a dead holder left in its record.
struct Left {
    bytes: Vec<u8>,
    /// When the record was last written, in milliseconds since the epoch.
    /// Taken while the probe still holds the record: on Windows letting go
    /// of the lock empties the file, which makes it look written just now.
    modified_ms: Option<u64>,
}

impl Record {
    /// One descriptor serves the lock and the read. Opened for writing as
    /// its holder opened it, because a file system that emulates these locks
    /// refuses an exclusive one on a read-only descriptor.
    #[cfg(unix)]
    fn probe(path: &Path, read_abandoned: bool) -> Result<Self> {
        use std::io::Read as _;
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Gone),
            Err(error) => return Err(error.into()),
        };
        let read = |file: &mut std::fs::File| {
            let mut bytes = Vec::with_capacity(1024);
            file.read_to_end(&mut bytes).map(|_| bytes)
        };
        match file.try_lock() {
            Ok(()) => Ok(Self::Abandoned(
                read_abandoned
                    .then(|| {
                        let bytes = read(&mut file).ok()?;
                        let modified_ms = file.metadata().ok().and_then(|data| modified_ms(&data));
                        Some(Left { bytes, modified_ms })
                    })
                    .flatten(),
            )),
            Err(std::fs::TryLockError::WouldBlock) => Ok(Self::Held(read(&mut file))),
            Err(std::fs::TryLockError::Error(error))
                if error.kind() == std::io::ErrorKind::Interrupted =>
            {
                Ok(Self::Held(read(&mut file)))
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Windows will not delete a file that is still open, and reads a locked
    /// one only through another handle, so the lock is probed and dropped
    /// before the record is read.
    #[cfg(not(unix))]
    fn probe(path: &Path, read_abandoned: bool) -> Result<Self> {
        let mut lock = match fslock::LockFile::open(path) {
            Ok(lock) => lock,
            Err(_) if being_removed(path) => return Ok(Self::Gone),
            Err(error) => return Err(error.into()),
        };
        if lock.try_lock()? {
            let left = read_abandoned
                .then(|| {
                    let bytes = std::fs::read(path).ok()?;
                    Some(Left {
                        bytes,
                        modified_ms: waiter_mtime_ms(path),
                    })
                })
                .flatten();
            drop(lock);
            return Ok(Self::Abandoned(left));
        }
        Ok(match std::fs::read(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Gone,
            Err(_) if being_removed(path) => Self::Gone,
            bytes => Self::Held(bytes),
        })
    }
}

/// Whether `path`, which could not be opened, is a file whose removal has
/// been asked for and waits for a handle somebody else still has on it, or
/// has finished since.
///
/// A request that waits for the lock on another request's record has that
/// record open when its holder removes it, and Windows then keeps the name
/// in the directory, refusing every new handle, until the last one is closed.
/// It refuses them as "access denied", the same as a file this user really
/// may not open, and only the status behind that error tells the two apart.
/// So this opens the file again itself and asks for that status at once,
/// before anything else on this thread can replace it.
#[cfg(windows)]
fn being_removed(path: &Path) -> bool {
    use windows_sys::Win32::Foundation::{NTSTATUS, STATUS_DELETE_PENDING};
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        /// The status of the last system call this thread made that failed.
        safe fn RtlGetLastNtStatus() -> NTSTATUS;
    }
    match std::fs::File::open(path) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            error.kind() == std::io::ErrorKind::PermissionDenied
                && RtlGetLastNtStatus() == STATUS_DELETE_PENDING
        }
    }
}

/// Elsewhere a removed file is gone from its directory at once, and opening
/// it says so.
#[cfg(not(windows))]
fn being_removed(_path: &Path) -> bool {
    false
}

/// What separates a queue record's ticket from the rest of its name.
const TICKET_MARK: &str = "-t";

/// The ticket a queue record's name carries. Records written by versions
/// that did not name them so have none, and are read to learn it.
fn named_ticket(name: &std::ffi::OsStr) -> Option<u64> {
    let (_, ticket) = name.to_str()?.rsplit_once(TICKET_MARK)?;
    ticket
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| ticket.parse().ok())
        .flatten()
}

/// The queue as one admission attempt sees it: every record's place in line,
/// and the records themselves only as far as the attempt needed them.
///
/// Reading a record costs several system calls and every attempt holds the
/// registrar lock, so reading all of a long queue on every attempt is what
/// makes the lock the thing requests wait for. A request can be refused
/// knowing only the oldest few requests ahead of it, and never needs the
/// younger ones at all.
struct Queue {
    directory: PathBuf,
    /// Requests older than the one asking, oldest first; every request when
    /// the whole queue was asked for.
    slots: Vec<Slot>,
    /// How many of `slots`, from the first, are older than the request asking.
    older: usize,
    /// The largest ticket in the queue, read or not.
    newest: u64,
    /// How many records the queue holds, read or not.
    length: usize,
}

struct Slot {
    ticket: u64,
    name: std::ffi::OsString,
    record: Probed,
}

enum Probed {
    Unread,
    Waiting(Box<Waiting>),
    /// Its request left the queue, or died and was reclaimed.
    Gone,
}

impl Queue {
    /// `before` is the asking request's ticket. `whole` reads every record,
    /// as a caller that asks about younger requests needs.
    fn list(
        directory: &Path,
        before: u64,
        whole: bool,
        pool: Option<&Pool>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<Self> {
        let mut slots = Vec::new();
        let mut newest = 0;
        let mut length = 0;
        for entry in std::fs::read_dir(directory)? {
            let name = entry?.file_name();
            length += 1;
            if let Some(ticket) = named_ticket(&name).filter(|_| !whole) {
                newest = newest.max(ticket);
                if ticket < before {
                    slots.push(Slot {
                        ticket,
                        name,
                        record: Probed::Unread,
                    });
                }
            } else if let Some(record) = probe_waiter(&directory.join(&name), pool, events)? {
                newest = newest.max(record.ticket);
                if whole || record.ticket < before {
                    slots.push(Slot {
                        ticket: record.ticket,
                        name,
                        record: Probed::Waiting(Box::new(record)),
                    });
                }
            }
        }
        slots.sort_by_key(|slot| slot.ticket);
        let older = slots.partition_point(|slot| slot.ticket < before);
        Ok(Self {
            directory: directory.to_path_buf(),
            slots,
            older,
            newest,
            length,
        })
    }

    fn probe(
        &mut self,
        index: usize,
        pool: Option<&Pool>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<Option<&Waiting>> {
        let slot = &mut self.slots[index];
        if matches!(slot.record, Probed::Unread) {
            let path = self.directory.join(&slot.name);
            slot.record = match probe_waiter(&path, pool, events)? {
                Some(record) => {
                    // The order requests are read in comes from their names,
                    // and the rules need it to be the order of their tickets.
                    jdx_err::ensure!(
                        record.ticket == slot.ticket,
                        "queue record {} holds ticket {}",
                        path.display(),
                        record.ticket
                    );
                    Probed::Waiting(Box::new(record))
                }
                None => Probed::Gone,
            };
        }
        Ok(match &slot.record {
            Probed::Waiting(record) => Some(&**record),
            _ => None,
        })
    }

    /// Read the `count` oldest requests; `true` when that was all of them.
    fn read_oldest(
        &mut self,
        count: usize,
        pool: Option<&Pool>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<bool> {
        let count = count.min(self.slots.len());
        for index in 0..count {
            self.probe(index, pool, events)?;
        }
        Ok(count == self.slots.len())
    }

    /// The `count` oldest requests, which `read_oldest` has read.
    fn oldest(&self, count: usize) -> impl Iterator<Item = &Waiting> {
        self.slots[..count.min(self.slots.len())]
            .iter()
            .filter_map(|slot| match &slot.record {
                Probed::Waiting(record) => Some(&**record),
                _ => None,
            })
    }

    /// Every request read so far.
    fn read(&self) -> impl Iterator<Item = &Waiting> {
        self.oldest(self.slots.len())
    }

    /// Where a refused `request` stands: how many older requests are in its
    /// way, counted from the nearest up to `QUEUE_FRONT`, and with that many
    /// their records in the order counted.
    fn turn(
        &mut self,
        live: &[Lease],
        request: &Waiting,
        pool: Option<&Pool>,
        events: &mut Vec<decisions::Event>,
    ) -> Result<(usize, Vec<PathBuf>)> {
        let mut blockers = Vec::new();
        for index in (0..self.older).rev() {
            if self
                .probe(index, pool, events)?
                .is_some_and(|older| older_exception(live, older, request).is_none())
            {
                blockers.push(index);
                if blockers.len() == QUEUE_FRONT {
                    let records = blockers
                        .iter()
                        .map(|index| self.directory.join(&self.slots[*index].name))
                        .collect();
                    return Ok((QUEUE_FRONT, records));
                }
            }
        }
        Ok((blockers.len(), Vec::new()))
    }
}

/// Create an empty file at `path`, or say that the one there was written
/// just now.
///
/// The time is set outright. Windows changes nothing about an empty file
/// that is written empty again, its modification time included, so a mark
/// that is only rewritten there is as old as its first writing.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::File::create(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

fn waiter_mtime_ms(path: &Path) -> Option<u64> {
    modified_ms(&std::fs::metadata(path).ok()?)
}

fn modified_ms(metadata: &std::fs::Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

/// A live waiter's record, or `None` when it is empty or has vanished.
#[cfg(test)]
fn read_waiter(path: &Path) -> Result<Option<Waiting>> {
    match std::fs::read(path) {
        Ok(bytes) => parse_waiter(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// What a live waiter's record holds, or `None` when it is empty.
///
/// Records are completely written before their holder locks them. QueueEntry
/// empties its file while still locked; fslock then unlocks and truncates it,
/// and Permit removes it. A scan can see the lock held and then an empty file
/// or no file; both mean that waiter left the queue. Propagate non-empty
/// unreadable records through the scheduler's usual fail-open path.
fn parse_waiter(bytes: &[u8]) -> Result<Option<Waiting>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(bytes)?))
}

/// The live lease weights, reclaiming any lease whose holder has died.
fn scan_leases(leases: &Path) -> Result<Vec<Lease>> {
    Ok(scan_leases_named(leases)?.0)
}

/// The live leases, and the file names they are held under.
fn scan_leases_named(leases: &Path) -> Result<(Vec<Lease>, Vec<std::ffi::OsString>)> {
    let mut live = Vec::new();
    let mut names = Vec::new();
    let charged = charged_leases(leases);
    for entry in std::fs::read_dir(leases)? {
        let entry = entry?;
        let path = entry.path();
        let charge = charged
            .contains(&entry.file_name())
            .then(|| leases.with_file_name(CHARGES_DIR).join(entry.file_name()));
        let bytes = match Record::probe(&path, false)? {
            Record::Gone => continue,
            Record::Abandoned(_) => {
                // Nobody holds it: the process that created it is gone. Its
                // charge goes first, so none is left without a lease.
                remove_charge(&path);
                let _ = std::fs::remove_file(&path);
                continue;
            }
            Record::Held(bytes) => bytes,
        };
        // A live lease that cannot be read still occupies its holder, so it
        // counts as the smallest thing it could be rather than nothing.
        let lease = bytes
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Lease>(&bytes).ok())
            .map_or_else(
                || Lease {
                    name: None,
                    mode_key: None,
                    version: LEASE_VERSION,
                    reservation: false,
                    executable: false,
                    weight: 1,
                    cpu: None,
                    memory_bytes: None,
                    priority: SchedulerPriority::Normal.as_str().into(),
                    build_id: None,
                    domain: None,
                    cgroups: None,
                    written: None,
                    bytes_per_permit: 0,
                },
                |mut lease| {
                    if let Some(charge) = &charge {
                        apply_charge(&mut lease, charge);
                    }
                    lease.weight = lease.weight.max(1);
                    lease
                },
            );
        live.push(lease);
        names.push(entry.file_name());
    }
    Ok((live, names))
}

/// What the ledger should remember about one finished compilation.
///
/// `None` means nothing worth writing: the compile fit comfortably inside a
/// single permit and carried no static weight worth correcting. An OOM kill
/// is recorded past what was measured -- the measurement is where the killer
/// stopped it, not what it needed -- and past one permit, so the retry
/// provably weighs more.
///
/// The link case is the reason this takes an outcome at all, and the rule is
/// deliberately asymmetric: a *successful* link is recorded whatever it
/// measured, because that is a true reading of what linking that crate costs
/// and it is what retires the static floor. A failed one is not. Whether an
/// invocation links is read off its crate type, so a binary that dies in type
/// checking never reached the linker at all -- and recording its small peak
/// would retire the floor using a number from a compilation that never did
/// the expensive thing, machine-wide, for every later build sharing the
/// cache. A failure is therefore held to the ordinary bar, where it can still
/// teach the ledger that something is *heavy* (a link that died reaching for
/// memory) but can never argue that anything is light.
fn ledger_peak(
    measured: u64,
    oom_killed: bool,
    links: bool,
    succeeded: bool,
    bytes_per_permit: u64,
) -> Option<u64> {
    if oom_killed {
        return Some(
            measured
                .saturating_mul(2)
                .max(bytes_per_permit.saturating_add(1)),
        );
    }
    if links && succeeded {
        return Some(measured);
    }
    (measured > bytes_per_permit).then_some(measured)
}

/// Peak RSS of the compiler this shim ran, from the child rusage counters.
///
/// Exact because a shim process runs exactly one compiler: `RUSAGE_CHILDREN`
/// reports the largest `ru_maxrss` among reaped children, and the identity
/// probes that also ran are orders of magnitude smaller.
///
/// It reaches the linker, which matters here more than anything else it
/// measures. A link is a grandchild -- rustc runs `cc`, which runs `ld` --
/// and the counter still covers it, because a process's own maximum is
/// folded into its parent's children total when it is reaped, all the way up.
#[cfg(unix)]
fn child_peak_rss_bytes() -> Option<u64> {
    let usage = children_usage()?;
    let maxrss = u64::try_from(usage.ru_maxrss).ok()?;
    // Apple counts bytes where everyone else counts kibibytes.
    let bytes = if cfg!(target_vendor = "apple") {
        maxrss
    } else {
        maxrss.saturating_mul(1024)
    };
    Some(bytes).filter(|bytes| *bytes > 0)
}

/// On Windows, the peak committed memory of the largest process this shim
/// ran, the linker a compiler started included. Commit rather than resident
/// memory is what runs out there.
#[cfg(windows)]
fn child_peak_rss_bytes() -> Option<u64> {
    crate::job_usage::JobUsage::current()?.peak_process_bytes()
}

#[cfg(not(any(unix, windows)))]
fn child_peak_rss_bytes() -> Option<u64> {
    None
}

/// CPU time, user and system, of every child this process has reaped.
///
/// A test runner shim reaps one test binary, and the counter folds in
/// whatever that binary ran in turn -- the builds a test starts are charged
/// to it, as its permit is.
#[cfg(unix)]
pub(crate) fn child_cpu_time() -> Option<Duration> {
    let usage = children_usage()?;
    let time = |value: libc::timeval| {
        Some(Duration::new(
            u64::try_from(value.tv_sec).ok()?,
            u32::try_from(value.tv_usec).ok()?.saturating_mul(1000),
        ))
    };
    Some(time(usage.ru_utime)? + time(usage.ru_stime)?)
}

#[cfg(windows)]
pub(crate) fn child_cpu_time() -> Option<Duration> {
    crate::job_usage::JobUsage::current()?.cpu_time()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn child_cpu_time() -> Option<Duration> {
    None
}

#[cfg(unix)]
fn children_usage() -> Option<libc::rusage> {
    // SAFETY: `getrusage` only writes into the zeroed struct it is given.
    unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        (libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) == 0).then_some(usage)
    }
}

/// Whether the compiler died the way the Linux OOM killer kills.
///
/// Only what rustc itself reports, which is the limit of this signal: a
/// linker killed as a grandchild leaves rustc to exit non-zero with a
/// "linking failed" message, and that is indistinguishable here from an
/// ordinary compile error. What saves the case is that the peak is recorded
/// whether or not the compilation succeeded, so a link that died reaching
/// for memory still teaches the ledger roughly what it was holding; it just
/// does not get the doubling on top.
#[cfg(unix)]
fn oom_killed(status: &ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal() == Some(libc::SIGKILL)
}

#[cfg(not(unix))]
fn oom_killed(_status: &ExitStatus) -> bool {
    false
}

/// Spread waiters out so they do not retry in lockstep.
fn jittered(delay: Duration) -> Duration {
    use rand::RngExt as _;
    delay + delay.mul_f64(rand::rng().random_range(0.0..0.5))
}

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
