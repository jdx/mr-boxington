//! Build-session lifecycle: the cache agent, its transport, and the rustc shim
//! that cargo invokes through `RUSTC_WRAPPER`.

use crate::config::{Config, MinFree, SweepTriggers};
use crate::events::{ActionDetail, ActionOutcome, EventWriter};
use crate::util::duration_ns;
use jdx_err::Result;
use log::{debug, warn};
use mbx_cache_cc::CcLanguage;
#[cfg(test)]
use mbx_cache_core::AGENT_PROTOCOL_VERSION;
use mbx_cache_core::{
    ActionDiagnostic, AgentEvent, AgentEventObserver, AgentRemoteCache, AgentRequest,
    AgentResponse, AgentStats, CacheAgent, CacheDigest, FileDigestCache, FileDigestScope,
    FileIdentity, NoFileDigestCache, RecordedFileDigest, canonical_json,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

mod client;
pub mod cmake;
mod diagnostics;
pub(crate) mod msvc;
mod server;
mod shims;
mod stats;
pub(crate) use stats::{cache_misses, unexpected_bypasses};
pub(crate) mod verification;
pub(crate) mod workspace;

#[cfg(test)]
use client::validate_handshake_response;
use client::{request_agent_at, request_standalone_agent};
pub(crate) use diagnostics::{
    note, report_restore_failure, report_shim_debug, report_shim_error,
    report_shim_flight_join_debug, report_shim_progress, report_shim_wait_debug,
    report_shim_warning, reserve_stderr_for_compiler,
};
pub(crate) use server::listener_unavailable;
use server::spawn_server;
#[cfg(unix)]
pub(crate) use server::{SOCKET_FILE, create_fifo, socket_bind_unavailable};
pub(crate) use shims::CC_CRATE_ENV;
#[cfg(all(test, windows))]
use shims::link_path_shim;
use shims::{
    CcShims, NativeShims, install_cc_shims, install_msvc_shims, install_session_shims,
    is_shim_directory,
};
pub use shims::{
    PathShims, ShimLink, install_path_shims, install_shim, install_shim_named, shim_file_name,
};
#[cfg(test)]
use shims::{TargetedCompiler, resolve_named_compiler, targeted_compiler_language};
#[cfg(all(test, unix))]
use shims::{resolve_in_path, resolve_on_path, symlink_shim};
use stats::StatsReport;
pub(crate) use stats::display_stats;
pub(crate) use stats::session_was_active;
#[cfg(test)]
use stats::{
    ci_summary, compiler_change_note, shared_state_summary, short_summary,
    should_display_short_stats, should_display_stats,
};

pub const RUSTC_SHIM_STEM: &str = "mbx-rustc";
pub const RUSTDOC_SHIM_STEM: &str = "mbx-rustdoc";
/// File stem of the C shim, which build scripts inherit as an absolute path.
///
/// It deliberately does not end in `-cc` or `-gcc`. Those suffixes name a
/// cross-compiler prefix by convention -- `aarch64-linux-gnu-gcc` compiles for
/// `aarch64-linux-gnu` -- and tooling reads them back off whatever `CC` holds.
/// The `autotools` crate strips one from the compiler path and passes the rest
/// to `configure` as `--host`, so a shim named `mbx-cc` turned
/// `/var/cache/mbx/shims/mbx-cc` into `--host=/var/cache/mbx/shims/mbx`, which
/// `config.sub` rejects as a machine triple. Anything installed under a name a
/// `CC` variable can carry has to stay clear of those two suffixes.
pub const CC_SHIM_STEM: &str = "mbx-c";
pub const CXX_SHIM_STEM: &str = "mbx-cxx";
/// What the C shim was installed under before [`CC_SHIM_STEM`] changed.
///
/// The shim directory outlives the session that wrote it because a configure
/// step records its compiler by absolute path -- into `CMakeCache.txt`, into a
/// generated makefile -- so a tree configured by an older mbx still invokes
/// this name. Nothing is installed under it any more; it is only recognized.
const LEGACY_CC_SHIM_STEM: &str = "mbx-cc";
pub(crate) const PATH_SHIMS_ENV: &str = "MBX_CC_SHIM_COMPILERS";
pub(crate) const SOCKET_ENV: &str = "MBX_SOCKET";
/// Set to `1` by `mbx exec` and to `0` by a Cargo session. A Cargo started
/// under `mbx exec` inherits that session's socket but no rustc wrapper, so the
/// Cargo shim must start a session of its own rather than reuse it.
pub(crate) const EXEC_SESSION_ENV: &str = "MBX_EXEC_SESSION";
pub(crate) const REAL_CC_ENV: &str = "MBX_REAL_CC";
pub(crate) const REAL_CXX_ENV: &str = "MBX_REAL_CXX";
pub(crate) const STAGING_ENV: &str = "MBX_STAGING_DIR";
pub(crate) const BUILD_ENV: &str = "MBX_BUILD";
pub(crate) const VERIFY_ENV: &str = "MBX_VERIFY";
pub(crate) const SHARE_OUT_DIR_ENV: &str = "MBX_SHARE_OUT_DIR";
pub(crate) const RESTORE_HARDLINK_ENV: &str = "MBX_RESTORE_HARDLINK";
/// `1` when fresh rustc outputs may be stored by hard link; see
/// [`store_hardlink_requested`].
pub(crate) const STORE_HARDLINK_ENV: &str = "MBX_SESSION_STORE_HARDLINK";
pub(crate) const SHARE_WORKSPACE_ROOT_ENV: &str = "MBX_SHARE_WORKSPACE_ROOT";
pub(crate) const BUILD_SCRIPT_EXECUTION_ENV: &str = "MBX_BUILD_SCRIPT_EXECUTION";
pub(crate) const FORWARD_COMPILER_NOTIFICATIONS_ENV: &str = "MBX_FORWARD_COMPILER_NOTIFICATIONS";
/// Set to `1` when the shim should run inside a wrapper the project already
/// configured instead of deferring to it.
pub(crate) const WRAP_EXISTING_WRAPPER_ENV: &str = "MBX_WRAP_EXISTING_WRAPPER";
/// Set to `1` on the call the shim makes through the project's own wrapper.
/// The shim behind it caches there, but does not send the compilation to a
/// build server: the wrapper's controls run on this machine, not on that one.
pub(crate) const INSIDE_PROJECT_WRAPPER_ENV: &str = "MBX_INSIDE_PROJECT_WRAPPER";
pub(crate) const BUILD_SCRIPT_SHIM_PATH_ENV: &str = "MBX_BUILD_SCRIPT_SHIM_PATH";
pub(crate) const AR_DETERMINISM_ENV: &str = "MBX_AR_DETERMINISM";
pub(crate) const EAGER_INCREMENTAL_ENV: &str = "MBX_SESSION_EAGER_INCREMENTAL";
/// `1` when the build carries incremental state inside cached results; see
/// [`shared_incremental_requested`].
pub(crate) const SHARED_INCREMENTAL_ENV: &str = "MBX_SESSION_SHARED_INCREMENTAL";
/// `1` when carried state is compiled to fit any checkout path; see
/// [`shared_incremental_any_path_requested`].
pub(crate) const SHARED_INCREMENTAL_ANY_PATH_ENV: &str = "MBX_SESSION_SHARED_INCREMENTAL_ANY_PATH";
/// `0` when shared incremental state is fetched but never packed; see
/// [`incremental_state_packing_requested`].
pub(crate) const PACK_INCREMENTAL_ENV: &str = "MBX_SESSION_PACK_INCREMENTAL";
/// `1` when a workspace unit keeps rustc state from its first compilation and
/// that result is stored; see [`baseline_incremental_requested`].
pub(crate) const BASELINE_INCREMENTAL_ENV: &str = "MBX_SESSION_BASELINE_INCREMENTAL";
/// A file the first rustc-wrapper call of a build writes its compiler's sysroot
/// to, when the session warming the compiler could not tell which toolchain
/// Cargo would use; empty when the session wants no answer. See
/// [`crate::compiler_warm`].
pub(crate) const COMPILER_WARM_REQUEST_ENV: &str = "MBX_COMPILER_WARM_REQUEST";
pub(crate) const GC_AUTO_ENV: &str = "MBX_SESSION_GC_AUTO";
pub(crate) const GC_MIN_FREE_ENV: &str = "MBX_SESSION_GC_MIN_FREE";
/// The resolved `gc.max_growth_size` in bytes; empty when it is off.
pub(crate) const GC_MAX_GROWTH_ENV: &str = "MBX_SESSION_GC_MAX_GROWTH";
pub(crate) const GC_CACHE_DIR_ENV: &str = "MBX_SESSION_GC_CACHE_DIR";
pub(crate) const GC_TARGET_ROOT_ENV: &str = "MBX_SESSION_GC_TARGET_ROOT";
pub(crate) const GC_EXECUTABLE_ENV: &str = "MBX_SESSION_GC_EXECUTABLE";
pub(crate) const LEARNED_INCREMENTAL_ENV: &str = "MBX_LEARNED_INCREMENTAL";
pub(crate) const INCREMENTAL_BUDGET_ENV: &str = "MBX_SESSION_INCREMENTAL_BUDGET";
pub(crate) const INCREMENTAL_ROOT_ENV: &str = "MBX_INCREMENTAL_ROOT";
pub(crate) const MANAGED_TARGET_LINKERS_ENV: &str = "MBX_MANAGED_TARGET_LINKERS";
pub(crate) const MANAGED_LINKER_ENV: &str = "MBX_MANAGED_LINKER";
pub const CACHE_LINKS_ENV: &str = "MBX_CACHE_LINKS";
/// Group completed builds for one later cache export, used by CI actions.
pub const CACHE_EXPORT_GROUP_ENV: &str = "MBX_CACHE_EXPORT_GROUP";
pub(crate) const WORKSPACE_ROOT_ENV: &str = "MBX_WORKSPACE_ROOT";
pub(crate) const TARGET_DIR_ENV: &str = "MBX_TARGET_DIR";
pub(crate) const BUILD_SCRIPT_REAL_SUFFIX: &str = ".mbx-real";
pub(crate) const PREVIOUS_RUSTC_WRAPPER_ENV: &str = "MBX_PREVIOUS_RUSTC_WRAPPER";
const PREVIOUS_RUSTC_WORKSPACE_WRAPPER_ENV: &str = "MBX_PREVIOUS_RUSTC_WORKSPACE_WRAPPER";
/// The bypass kind of a workspace crate a wrapper compiles instead of rustc.
const WORKSPACE_WRAPPER_BYPASS: &str = "workspace-wrapper";
const REAL_RUSTDOC_ENV: &str = "MBX_REAL_RUSTDOC";
pub(crate) const BYPASS_LOG_ENV: &str = "MBX_BYPASS_LOG";
const VERSION: &str = env!("CARGO_PKG_VERSION");
static SHIM_STAGING_NONCE: AtomicU64 = AtomicU64::new(0);

/// Encode only the resolved retention input the compiler shim needs. The
/// share form is resolved against the disk being checked, so it cannot be
/// turned into one byte value while the Cargo session is starting.
fn session_gc_environment(config: &Config, triggers: SweepTriggers) -> Vec<(String, String)> {
    let min_free = triggers
        .min_free
        .map_or_else(String::new, |min_free| match min_free {
            MinFree::ShareOfDisk => "share".into(),
            MinFree::Bytes(bytes) => bytes.to_string(),
        });
    let max_growth = triggers
        .max_growth_bytes
        .map_or_else(String::new, |bytes| bytes.to_string());
    // The shim runs from the crate it is compiling, so a relative cache path
    // would probe that crate's disk and could start a collector for a stray
    // cache there. Keep this session-only path separate from MBX_CACHE_DIR so
    // nested tools retain the environment they were given.
    let absolute = |path: &Path| {
        std::path::absolute(path)
            .ok()
            .map_or_else(String::new, |path| path.to_string_lossy().into_owned())
    };
    // Inside a shim, `current_exe()` names the shim, and a process started
    // from it would run as that shim instead of as `mbx gc`. The session's
    // own binary is the one the collector must be started from.
    let executable = std::env::current_exe()
        .ok()
        .map_or_else(String::new, |path| absolute(&path));
    vec![
        (GC_AUTO_ENV.into(), u8::from(config.gc.auto).to_string()),
        (GC_MIN_FREE_ENV.into(), min_free),
        (GC_MAX_GROWTH_ENV.into(), max_growth),
        (GC_CACHE_DIR_ENV.into(), absolute(&config.cache_dir)),
        (GC_TARGET_ROOT_ENV.into(), absolute(&config.target.root)),
        (GC_EXECUTABLE_ENV.into(), executable),
    ]
}

/// Create the private temporary directory a build session runs in.
///
/// Builds and `mbx doctor` both create their directory here, so the doctor's
/// transport probe binds a socket path exactly as long as a build's would.
///
/// Compiler output passes through it and the test runner puts it on `PATH`.
pub(crate) fn create_session_dir() -> std::io::Result<tempfile::TempDir> {
    crate::util::private_temp_dir("mbx-session-")
}

/// Resolve the session-only sweep settings without consulting configuration.
/// A missing or malformed value turns its own check off, and the shim hook
/// with it once neither is left.
pub(crate) fn session_sweep_triggers() -> Option<SweepTriggers> {
    sweep_triggers_from_environment(
        std::env::var(GC_AUTO_ENV).ok().as_deref(),
        std::env::var(GC_MIN_FREE_ENV).ok().as_deref(),
        std::env::var(GC_MAX_GROWTH_ENV).ok().as_deref(),
    )
}

/// Check the session's resolved cache disk after a real compiler invocation:
/// for less free space than `gc.min_free_size`, and for more lost since the
/// last collection than `gc.max_growth_size`.
///
/// Persistent wrappers leave the session-only settings absent or empty, so
/// they never load configuration just to decide whether to probe the disk.
pub(crate) fn check_disk_after_compile() {
    let Some(triggers) = session_sweep_triggers() else {
        return;
    };
    let session_path = |name: &str| std::env::var_os(name).filter(|path| !path.is_empty());
    let (Some(cache_dir), Some(target_root), Some(executable)) = (
        session_path(GC_CACHE_DIR_ENV),
        session_path(GC_TARGET_ROOT_ENV),
        session_path(GC_EXECUTABLE_ENV),
    ) else {
        return;
    };
    let mut config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            log::debug!("the sweep check could not load configuration: {error:#}");
            return;
        }
    };
    // The shim runs from the crate it is compiling, so a relative path loaded
    // here would name that crate's disk instead of the session's.
    config.cache_dir = cache_dir.into();
    config.target.root = target_root.into();
    crate::cli::schedule_sweep_after_compile(
        &config,
        triggers,
        &crate::util::disk_space,
        &|config| crate::cli::spawn_collector_from(Path::new(&executable), config),
    );
}

fn sweep_triggers_from_environment(
    auto: Option<&str>,
    min_free: Option<&str>,
    max_growth: Option<&str>,
) -> Option<SweepTriggers> {
    (auto == Some("1")).then_some(())?;
    let triggers = SweepTriggers {
        min_free: match min_free {
            Some("share") => Some(MinFree::ShareOfDisk),
            Some(value) => value.parse().ok().map(MinFree::Bytes),
            None => None,
        },
        max_growth_bytes: max_growth.and_then(|value| value.parse().ok()),
    };
    (triggers != SweepTriggers::default()).then_some(triggers)
}

/// A cache session: the agent, its listener, and the shim cargo will invoke.
pub struct CacheSession {
    socket: String,
    rustc_shim: PathBuf,
    /// Held for the session's lifetime so collection keeps `rustc_shim`.
    _rustc_shim_lease: shims::ShimLease,
    rustdoc_shim: PathBuf,
    cc_shims: Option<CcShims>,
    /// Whether C and C++ caching is on, which decides if a `cl.exe` off
    /// `PATH` is worth looking for once the build's compiler is known.
    cc_enabled: bool,
    native_shims: NativeShims,
    staging: PathBuf,
    verify: bool,
    verify_sample_rate: u8,
    incremental: bool,
    share_out_dir: bool,
    restore_hardlink: bool,
    build_servers: Vec<String>,
    store_hardlink: bool,
    share_workspace_root: bool,
    cc_store_path_specific: bool,
    build_script_execution: bool,
    forward_compiler_notifications: bool,
    wrap_existing_wrapper: bool,
    agent: CacheAgent,
    /// The stream `mbx tui` watches, when event recording is on.
    events: Option<EventStream>,
    /// What the shims need to draw compile permits from the machine-wide pool.
    scheduler_env: Vec<(String, String)>,
    /// The resolved automatic-collection policy for this session.
    gc_env: Vec<(String, String)>,
    store: PathBuf,
    incremental_root: PathBuf,
    /// Where the shim keeps content-addressed copies of build-script output.
    out_dir_root: PathBuf,
    /// Active leases keep collection from deleting checkout-private state
    /// while this session's compiler processes may still be using it.
    incremental_leases: Mutex<Vec<crate::incremental::ActiveLease>>,
    started: Instant,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    server: Mutex<Option<JoinHandle<Result<()>>>>,
    prefetch_manifest: bool,
    /// The manifest load `begin` started ahead of the first shim.
    manifest_load: Mutex<Option<JoinHandle<()>>>,
    task: Arc<SessionTask>,
}

#[derive(Default)]
pub(super) struct SessionTask {
    identity: std::sync::OnceLock<String>,
    initialized: tokio::sync::OnceCell<bool>,
    /// Whether any shim connected, which is what makes a run worth committing.
    connected: std::sync::atomic::AtomicBool,
    ledger_dir: std::sync::OnceLock<PathBuf>,
    ledger_seed_started: std::sync::OnceLock<()>,
    ledger_stamp: std::sync::OnceLock<Option<crate::digest_ledger::Stamp>>,
}

impl SessionTask {
    fn connect(self: &Arc<Self>, agent: &CacheAgent) {
        self.connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let Some(root) = self.ledger_dir.get() else {
            return;
        };
        // An up-to-date Cargo build never connects. Start seeding in the
        // background on the first shim connection so early requests that do
        // not touch the ledger (`hello`, executable identity) proceed without
        // waiting; ledger operations await completion inside `CacheAgent`.
        let root = root.clone();
        let task = Arc::clone(self);
        self.ledger_seed_started.get_or_init(|| {
            agent.start_file_digest_seed(move |agent| {
                let stamp = crate::digest_ledger::stamp(&root);
                let cas_dir = agent.store_dir().join("cas");
                let seeded = agent.seed_file_digests_with(|| {
                    crate::digest_ledger::load_for_boot(&root, &cas_dir)
                });
                let _ = task.ledger_stamp.set(stamp);
                debug!("file-digest ledger seeded with {seeded} entries");
            });
        });
    }
}

impl CacheSession {
    /// Live counters for the inline Cargo display, scoped to this session.
    pub(crate) fn progress_stats(&self) -> AgentStats {
        self.agent.stats()
    }

    /// Install the shim, start the agent, and begin serving the shim's requests.
    ///
    /// `session_dir` holds the shim, socket, and staging directory, and is
    /// expected to be a temporary directory owned by the caller.
    pub async fn start(session_dir: &Path, config: &Config) -> Result<Self> {
        Self::start_with_events_limit(
            session_dir,
            config,
            Some(crate::config::DEFAULT_EVENTS_MAX_SIZE),
        )
        .await
    }

    /// Start a session recording at most `events_max_size` bytes of rows.
    ///
    /// Every command that builds under mbx passes the configured value.
    /// `start` keeps the declared default for callers outside this crate,
    /// which have no settings to pass.
    pub(crate) async fn start_with_events_limit(
        session_dir: &Path,
        config: &Config,
        events_max_size: Option<u64>,
    ) -> Result<Self> {
        Self::start_with_jobs(
            session_dir,
            config,
            None,
            events_max_size,
            SweepTriggers::default(),
        )
        .await
    }

    /// Start a session with the resolved automatic-collection policy.
    pub(crate) async fn start_with_events_limit_and_gc(
        session_dir: &Path,
        config: &Config,
        events_max_size: Option<u64>,
        sweep_triggers: SweepTriggers,
    ) -> Result<Self> {
        Self::start_with_jobs(session_dir, config, None, events_max_size, sweep_triggers).await
    }

    /// Start a session whose Cargo jobserver limits compiler concurrency.
    ///
    /// `events_max_size` bounds the row-level history the build records;
    /// `None` records all of it. The counters it reports are unaffected.
    pub(crate) async fn start_with_jobs(
        session_dir: &Path,
        config: &Config,
        cargo_jobs: Option<u64>,
        events_max_size: Option<u64>,
        sweep_triggers: SweepTriggers,
    ) -> Result<Self> {
        let session_shims = install_session_shims(session_dir, &config.shims_dir)?;
        let (shim, rustdoc_shim) = (session_shims.rustc, session_shims.rustdoc);
        let rustc_shim_lease = session_shims.lease;
        let cc_shims = if config.cc {
            // Build systems such as CMake persist HOST_CC as an absolute
            // compiler path. Keep the C/C++ shims outside the temporary
            // session so that path remains executable on the next mbx run,
            // and private to this binary so another installation sharing the
            // shim directory cannot repoint or strand them.
            install_cc_shims(&session_shims.native)?
        } else {
            None
        };
        let staging = session_dir.join("staging");
        std::fs::create_dir(&staging)?;
        let store = config.store_dir();
        #[cfg(windows)]
        if let Err(error) = crate::store::prepare_export_run_lock(&store) {
            debug!("could not prepare the export lock before starting the build: {error}");
        }
        let task = Arc::new(SessionTask::default());
        let remote = action_remote_cache(config, &store).await?;
        let prefetch_manifest = remote.is_some();
        let agent = if let Some(remote) = remote {
            CacheAgent::new_remote_with_download_limit(
                store.clone(),
                VERSION,
                remote,
                config.gc.max_bytes,
            )
        } else {
            CacheAgent::new(store.clone(), VERSION)
        };
        let agent = with_store_reserve(agent, config).with_progress_reporter(|message| {
            note(&format!("mbx[warning]: {message}"));
        });
        let events = config
            .events
            .then(|| Arc::new(EventWriter::with_limit(&store, events_max_size)))
            .map(EventStream::new);
        let agent = match &events {
            Some(events) => agent.with_observer(Arc::new(events.clone())),
            None => agent,
        };
        // A shim that needs the build's predictions is the one that waits for
        // the manifest; the probes cargo runs first only report bypasses.
        let agent = agent.with_task_loader({
            let task = Arc::clone(&task);
            Arc::new(move |agent: &CacheAgent, identity: &str| {
                let task = Arc::clone(&task);
                let identity = identity.to_string();
                Box::pin(async move {
                    if task.identity.get().is_some_and(|known| *known == identity) {
                        server::initialize_task(agent, &task).await;
                    }
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>
            })
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (socket, server) =
            spawn_server(session_dir, agent.clone(), Arc::clone(&task), shutdown_rx).await?;
        Ok(Self {
            socket,
            rustc_shim: shim,
            _rustc_shim_lease: rustc_shim_lease,
            rustdoc_shim,
            cc_shims,
            cc_enabled: config.cc,
            native_shims: session_shims.native,
            staging,
            verify: config.verify,
            verify_sample_rate: config.verify_sample_rate,
            incremental: config.incremental,
            share_out_dir: config.share_out_dir,
            restore_hardlink: config.restore_hardlink,
            build_servers: config.build_servers.clone(),
            store_hardlink: config.store_hardlink_enabled(),
            share_workspace_root: config.share_workspace_root,
            cc_store_path_specific: config.cc_store_path_specific,
            build_script_execution: config.build_script_execution,
            forward_compiler_notifications: config.forward_compiler_notifications,
            wrap_existing_wrapper: config.wrap_existing_wrapper,
            agent,
            events,
            scheduler_env: crate::scheduler::session_environment_with_jobs(config, cargo_jobs),
            gc_env: session_gc_environment(config, sweep_triggers),
            store,
            incremental_root: config.cache_dir.join("incremental"),
            out_dir_root: config.cache_dir.join(crate::out_dir::ROOT),
            incremental_leases: Mutex::new(Vec::new()),
            started: Instant::now(),
            shutdown: Mutex::new(Some(shutdown_tx)),
            server: Mutex::new(Some(server)),
            prefetch_manifest,
            manifest_load: Mutex::new(None),
            task,
        })
    }

    /// Begin the build's action run and return the environment cargo needs.
    ///
    /// `environment` is amended in place so a caller can pass the environment it
    /// already intends to hand to cargo. Any `RUSTC_WRAPPER` already present is
    /// preserved for the shim to chain to. The manifest identity is derived from
    /// `workspace_root` and `command` here so that callers cannot supply one the
    /// protocol would reject.
    pub async fn begin(
        &self,
        workspace_root: &Path,
        target_dir: &Path,
        command: &[String],
        environment: &mut BTreeMap<String, String>,
    ) -> Option<ActionRun> {
        let identity = build_identity(workspace_root, command);
        // Named before the first compilation, so a TUI that attaches mid-build
        // can say whose build it is watching rather than showing bare rows.
        if let Some(events) = &self.events {
            events
                .writer
                .started(workspace_root, command, Some(&identity));
        }
        // Recorded before the build rather than after it: a build that fails
        // still means this checkout is here and using the store, and the record
        // is what stops the collector treating its artifacts as abandoned.
        if let Err(error) =
            crate::store::record_checkout(&self.store, &identity, workspace_root, target_dir)
        {
            warn!("this checkout was not recorded as a cache root: {error}");
        }
        self.offer_earlier_lockfiles(&identity, workspace_root);
        let _ = self.task.identity.set(identity.clone());
        let (export_group, export_lease) =
            export_run_lease(&self.store, std::env::var(CACHE_EXPORT_GROUP_ENV).ok());
        // Overlap network latency with Cargo planning. Local builds can wait
        // for the first prediction request unless a group needs a receipt.
        if self.prefetch_manifest || export_group.is_some() {
            let agent = self.agent.clone();
            let task = Arc::clone(&self.task);
            let load = tokio::spawn(async move {
                server::initialize_task(&agent, &task).await;
            });
            *self.manifest_load.lock().unwrap() = Some(load);
        }
        let action_run = Some(ActionRun {
            run: identity.clone(),
            receipt: build_receipt_run(&identity),
            identity: identity.clone(),
            workspace_root: workspace_root.to_path_buf(),
            _export_lease: export_lease,
            export_group,
            store: self.store.clone(),
            agent: self.agent.clone(),
            initialized: Some(Arc::clone(&self.task)),
        });
        let shim = self.rustc_shim.to_string_lossy().into_owned();
        // The shim maps these roots out of its cache keys; a dependency compiles
        // with its working directory in the registry, so it cannot find them.
        environment.insert(
            WORKSPACE_ROOT_ENV.into(),
            workspace_root.to_string_lossy().into_owned(),
        );
        environment.insert(
            TARGET_DIR_ENV.into(),
            target_dir.to_string_lossy().into_owned(),
        );
        // A compilation that reads build-script output is handed a copy of it
        // under the cache, named for its contents, so checkouts whose
        // generated sources match hand rustc the same path.
        environment.insert(
            crate::out_dir::ROOT_ENV.into(),
            self.out_dir_root.to_string_lossy().into_owned(),
        );
        // Always replace an inherited value. If recording this checkout fails,
        // the shim must use its target-local fallback rather than another
        // checkout's persistent state.
        environment.insert(
            INCREMENTAL_ROOT_ENV.into(),
            target_dir
                .join("mbx-incremental")
                .to_string_lossy()
                .into_owned(),
        );
        match crate::incremental::touch(&self.incremental_root, workspace_root) {
            Ok(checkout) => {
                let root = checkout.directory;
                self.incremental_leases.lock().unwrap().push(checkout.lease);
                environment.insert(
                    INCREMENTAL_ROOT_ENV.into(),
                    root.to_string_lossy().into_owned(),
                );
                let _ = self.task.ledger_dir.set(root);
            }
            Err(error) => warn!("incremental state was not recorded: {error:#}"),
        }
        environment.insert(SOCKET_ENV.into(), self.socket.clone());
        // A Cargo this build runs, as watch and nextest do, inherits the
        // wrapper set below and may reuse this session. Cleared rather than
        // removed, because a value removed here is still inherited from an
        // enclosing `mbx exec`.
        environment.insert(EXEC_SESSION_ENV.into(), "0".into());
        environment.insert(
            STAGING_ENV.into(),
            self.staging.to_string_lossy().into_owned(),
        );
        environment.insert(BUILD_ENV.into(), identity);
        // Always state this explicitly: removing the key would leave the shim
        // inheriting whatever the parent environment had.
        environment.insert(
            VERIFY_ENV.into(),
            if self.verify { "1" } else { "0" }.into(),
        );
        environment.insert(
            verification::SAMPLE_RATE_ENV.into(),
            self.verify_sample_rate.to_string(),
        );
        environment.insert(
            "MBX_CC_STORE_PATH_SPECIFIC".into(),
            if self.cc_store_path_specific {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        environment.insert(
            SHARE_OUT_DIR_ENV.into(),
            if self.share_out_dir { "1" } else { "0" }.into(),
        );
        environment.insert(
            RESTORE_HARDLINK_ENV.into(),
            if self.restore_hardlink { "1" } else { "0" }.into(),
        );
        // Always stated, like the rest: a value removed here would still be
        // inherited from the environment the build was started in.
        environment.insert(
            crate::build_server::SERVERS_ENV.into(),
            self.build_servers.join(","),
        );
        environment.insert(
            STORE_HARDLINK_ENV.into(),
            if self.store_hardlink { "1" } else { "0" }.into(),
        );
        environment.insert(
            SHARE_WORKSPACE_ROOT_ENV.into(),
            if self.share_workspace_root { "1" } else { "0" }.into(),
        );
        environment.insert(
            BUILD_SCRIPT_EXECUTION_ENV.into(),
            if self.build_script_execution {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        environment.insert(
            FORWARD_COMPILER_NOTIFICATIONS_ENV.into(),
            if self.forward_compiler_notifications {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        environment.insert(
            WRAP_EXISTING_WRAPPER_ENV.into(),
            if self.wrap_existing_wrapper { "1" } else { "0" }.into(),
        );
        for (name, value) in &self.scheduler_env {
            environment.insert(name.clone(), value.clone());
        }
        for (name, value) in &self.gc_env {
            environment.insert(name.clone(), value.clone());
        }
        let mut deferring_to_wrapper = false;
        if let Some(previous) = environment.insert("RUSTC_WRAPPER".into(), shim.clone())
            && previous != shim
        {
            if self.wrap_existing_wrapper {
                // The shim runs inside that wrapper and caches there.
                log::debug!("RUSTC_WRAPPER is already set to {previous}; caching inside it");
            } else {
                deferring_to_wrapper = true;
                // The shim defers to a wrapper that was already configured
                // rather than compiling around it, since that wrapper may do
                // more than cache. Say so, because the alternative is a
                // silent no-op.
                warn!(
                    "RUSTC_WRAPPER is already set to {previous}; deferring to it, so this build is not cached"
                );
            }
            environment.insert(PREVIOUS_RUSTC_WRAPPER_ENV.into(), previous);
        }
        if let Some(previous) = environment.get("RUSTC_WORKSPACE_WRAPPER") {
            // Cargo nests this inside RUSTC_WRAPPER, so the shim receives the
            // workspace wrapper where it ordinarily receives rustc. Remember
            // that path to recognize the nested invocation. Clippy has a
            // modeled identity and configuration inputs; other workspace
            // wrappers remain transparent because mbx cannot key their work.
            let stem = executable_stem(OsStr::new(previous));
            if is_blaze_wrapper(stem) {
                // blaze sets it for the Cargo builds it runs, which arrive
                // here when the Cargo shim sent the command through blaze.
                // Each workspace crate it compiles is counted as a bypass
                // under its name, so a warning per build would only repeat it.
                log::debug!("blaze compiles workspace crates through {previous}");
            } else if stem != Some("clippy-driver") {
                warn!(
                    "RUSTC_WORKSPACE_WRAPPER is already set to {previous}; deferring to it for workspace crates, so those compilations are not cached"
                );
            }
            environment.insert(
                PREVIOUS_RUSTC_WORKSPACE_WRAPPER_ENV.into(),
                previous.clone(),
            );
        }
        let rustdoc = configured_rustdoc(environment);
        environment.insert(REAL_RUSTDOC_ENV.into(), rustdoc);
        environment.insert(
            "RUSTDOC".into(),
            self.rustdoc_shim.to_string_lossy().into_owned(),
        );
        // No compiler on `PATH`: outside a developer prompt that is the
        // ordinary state of a Windows machine whose `cc` crate still finds
        // MSVC on its own. Which one it finds depends on the compiler this
        // build selected, which only `begin` knows.
        // A build that named only a cross compiler has shims for that and none
        // for the host, which is the same state for this purpose.
        let look_up_msvc = self.cc_enabled && !deferring_to_wrapper;
        let msvc_shims = match &self.cc_shims {
            None if look_up_msvc => self.msvc_shims(command, environment),
            Some(existing) if look_up_msvc && existing.cc.is_none() && existing.cxx.is_none() => {
                self.msvc_shims(command, environment).map(|mut shims| {
                    shims.targeted = existing.targeted.clone();
                    shims
                })
            }
            _ => None,
        };
        let shims = msvc_shims.as_ref().or(self.cc_shims.as_ref());
        if let Some(shims) = shims {
            // Select CMake from the final per-build environment, just as we
            // do for compilers. Do this before injecting compiler shims: if
            // installing the CMake adapter fails, leave native builds plain
            // rather than exposing an unstable compiler identity to CMake.
            match cmake::environment(&self.native_shims, shims, environment) {
                Ok(cmake_environment) => {
                    self.begin_cc(shims, environment);
                    environment.extend(cmake_environment);
                    environment.extend(self.native_shims.environment());
                }
                Err(error) => warn!("native compiler caching is unavailable: {error:#}"),
            }
        }
        if deferring_to_wrapper {
            // Nothing compiled through someone else's wrapper is cached, so
            // there is nothing to protect by overriding Cargo: leave
            // `CARGO_INCREMENTAL` as the build would see it without mbx.
        } else if self.incremental {
            // Hand the decision back to cargo, which compiles local packages
            // incrementally in dev profiles and never in release. Not
            // overriding is the whole of the feature: the actions themselves
            // still bypass, they are just faster to recompile.
            environment.remove("CARGO_INCREMENTAL");
        } else {
            // Incremental compilation is never cacheable, so it is disabled
            // rather than left to bypass every action.
            environment.insert("CARGO_INCREMENTAL".into(), "0".into());
        }
        action_run
    }

    /// Shims for the host `cl.exe` of the Rust compiler this build selected,
    /// found the way the `cc` crate finds it.
    ///
    /// Nothing is looked up when the compiler is not MSVC's, or cannot be
    /// resolved: asking the default `rustc` instead could hand `cl.exe` to a
    /// `windows-gnu` build.
    fn msvc_shims(
        &self,
        command: &[String],
        environment: &BTreeMap<String, String>,
    ) -> Option<CcShims> {
        if !cfg!(windows) {
            return None;
        }
        let working_dir = std::env::current_dir().ok()?;
        let host = crate::cli::selected_rustc::host_triple(&working_dir, command, environment)?;
        let msvc = msvc::find(&host)?;
        debug!(
            "no C or C++ compiler is on PATH; using {} for host compiles",
            msvc.compiler.display()
        );
        match install_msvc_shims(&self.native_shims, msvc) {
            Ok(shims) => Some(shims),
            Err(error) => {
                warn!("native compiler caching is unavailable: {error:#}");
                None
            }
        }
    }

    /// Point build scripts at the C and C++ shims.
    ///
    /// A build that already chose its compiler keeps it. Unlike `RUSTC_WRAPPER`,
    /// `CC` is commonly exported machine-wide for reasons that have nothing to
    /// do with this build, so standing aside is unremarkable and is logged
    /// rather than warned about; the session summary already reports how much
    /// of the build the cache covered.
    fn begin_cc(&self, shims: &CcShims, environment: &mut BTreeMap<String, String>) {
        // A build that named its own host compiler keeps it. This does not
        // stand in the way of the targeted shims below: those wrap a compiler
        // the build named rather than replacing one it chose, and the `cc`
        // crate reads the host and target variables in different builds.
        let host_chosen = CC_CRATE_ENV
            .iter()
            .find(|name| environment.contains_key(**name) || std::env::var_os(name).is_some());
        match host_chosen {
            Some(name) => {
                debug!("{name} is already set; host C and C++ compilations are not cached");
                let value = environment
                    .get(*name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
                    .unwrap_or_else(|| "<non-UTF-8 value>".into());
                append_cacheability_observation(
                    environment,
                    "cc-compiler-override",
                    &format!(
                        "{name} is already set to `{value}`, so host C and C++ compilations do not pass through mbx; unset it for this build to make them visible to the cache"
                    ),
                );
            }
            // `HOST_CC` rather than `CC`, because of where each sits in the
            // `cc` crate's lookup order: it reads `CC_<target>`, then
            // `HOST_CC` or `TARGET_CC` depending on whether it is
            // cross-compiling, and only then plain `CC`. Setting `CC` would
            // capture cross compiles too, and these shims wrap the *host*
            // compiler -- a `cargo build --target` would silently build target
            // objects with the host driver.
            None => {
                shims.apply_host(environment);
                // Only where the host shims are in use: a build that chose its
                // own compiler must not be given this one's search paths.
                shims.apply_msvc(environment);
            }
        }
        shims.apply_targeted(environment);
        // Each targeted shim finds the compiler it stands in for through this
        // map, keyed by the name it is invoked under -- the same mechanism the
        // standalone shims use.
        let pins = shims.pins();
        if !pins.is_empty()
            && let Ok(encoded) = serde_json::to_string(&pins)
        {
            environment.insert(PATH_SHIMS_ENV.into(), encoded);
        }
    }

    /// Begin a standalone build's action run and return the environment it
    /// needs.
    ///
    /// The cargo-specific keys -- `RUSTC_WRAPPER`, `HOST_CC`,
    /// `CARGO_INCREMENTAL` -- stay untouched: the build finds its compilers
    /// through the shim directory placed first on `PATH` instead.
    pub async fn begin_exec(
        &self,
        project_root: &Path,
        command: &[String],
        shims: Option<&PathShims>,
        environment: &mut BTreeMap<String, String>,
    ) -> Option<ActionRun> {
        let identity = exec_identity(project_root, command);
        if let Some(events) = &self.events {
            events
                .writer
                .started(project_root, command, Some(&identity));
        }
        // The project root stands in for the target directory: a standalone
        // build owns its output directory, so there is nothing managed to
        // record, but the checkout itself must be known for its objects to
        // count as reachable.
        if let Err(error) =
            crate::store::record_checkout(&self.store, &identity, project_root, project_root)
        {
            warn!("this checkout was not recorded as a cache root: {error}");
        }
        let (export_group, export_lease) =
            export_run_lease(&self.store, std::env::var(CACHE_EXPORT_GROUP_ENV).ok());
        let (protocol_build, action_run) =
            match self.agent.begin_task_on_prediction(&identity).await {
                Ok(run) => (
                    run.clone(),
                    Some(ActionRun {
                        receipt: run.clone(),
                        run,
                        identity: identity.clone(),
                        workspace_root: project_root.to_path_buf(),
                        _export_lease: export_lease,
                        export_group,
                        store: self.store.clone(),
                        agent: self.agent.clone(),
                        initialized: None,
                    }),
                ),
                Err(error) => {
                    warn!("build action manifest was not loaded: {error}");
                    (identity, None)
                }
            };
        environment.insert(
            WORKSPACE_ROOT_ENV.into(),
            project_root.to_string_lossy().into_owned(),
        );
        environment.insert(SOCKET_ENV.into(), self.socket.clone());
        // No rustc wrapper is set here, so a Cargo shim under this command
        // must not take the socket as a Cargo session it can join.
        environment.insert(EXEC_SESSION_ENV.into(), "1".into());
        environment.insert(
            STAGING_ENV.into(),
            self.staging.to_string_lossy().into_owned(),
        );
        environment.insert(BUILD_ENV.into(), protocol_build);
        environment.insert(
            VERIFY_ENV.into(),
            if self.verify { "1" } else { "0" }.into(),
        );
        environment.insert(
            verification::SAMPLE_RATE_ENV.into(),
            self.verify_sample_rate.to_string(),
        );
        environment.insert(
            "MBX_CC_STORE_PATH_SPECIFIC".into(),
            if self.cc_store_path_specific {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        for (name, value) in &self.scheduler_env {
            environment.insert(name.clone(), value.clone());
        }
        for (name, value) in &self.gc_env {
            environment.insert(name.clone(), value.clone());
        }
        let Some(shims) = shims else {
            return action_run;
        };
        if let Ok(pins) = serde_json::to_string(&shims.compilers) {
            environment.insert(PATH_SHIMS_ENV.into(), pins);
        }
        // First on PATH, so `make`'s default `cc` and an explicit `CC=gcc`
        // both resolve to a shim, which chains to the compiler pinned above.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(shims.directory.clone()).chain(std::env::split_paths(&path));
        if let Ok(joined) = std::env::join_paths(paths) {
            environment.insert("PATH".into(), joined.to_string_lossy().into_owned());
        }
        action_run
    }

    /// Add the compiler launchers to a CMake configure `mbx exec` runs.
    ///
    /// They live beside this binary's own native shims, which a CMake cache
    /// may record, rather than in the shared `PATH` shim directory.
    pub fn prepare_exec_cmake(
        &self,
        program: &OsStr,
        arguments: &mut Vec<OsString>,
        environment: &mut BTreeMap<String, String>,
    ) {
        if let Err(error) = cmake::exec_arguments(
            &self.native_shims.installation,
            program,
            arguments,
            environment,
        ) {
            warn!("CMake compiler launchers are unavailable: {error:#}");
        }
    }

    /// Warm the recorded actions for a Cargo command without running Cargo.
    pub async fn prefetch(&self, workspace_root: &Path, command: &[String]) -> Result<()> {
        let identity = build_identity(workspace_root, command);
        self.offer_earlier_lockfiles(&identity, workspace_root);
        self.agent.prefetch_task(&identity).await?;
        Ok(())
    }

    /// Let a lockfile nobody has built yet inherit the predictions recorded
    /// for the lockfiles before it, found through the file's Git history.
    fn offer_earlier_lockfiles(&self, identity: &str, workspace_root: &Path) {
        let workspace_root = workspace_root.to_path_buf();
        if let Err(error) = self.agent.register_task_fallbacks(identity, move || {
            mbx_cache_cargo::previous_build_identities(&workspace_root)
        }) {
            debug!("earlier lockfile states were not offered: {error}");
        }
    }

    /// Stop the agent and collect this session's statistics.
    pub async fn finish(&self) -> Result<AgentStats> {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let server = self.server.lock().unwrap().take();
        let draining_server = server.is_some();
        // Held rather than raised: the shims have already been told their objects
        // were stored, so a listener that failed is no reason to abandon the
        // uploads that promise implies.
        let served = match server {
            Some(server) => server
                .await
                .map_err(jdx_err::Report::from)
                .and_then(|served| served),
            None => Ok(()),
        };
        // With the shims gone, nothing is waiting for the predictions. The load
        // still has to be stopped and joined here: left to outlive the runtime,
        // its remote lookup cannot read files and reports the token file as
        // unreadable.
        let load = self.manifest_load.lock().unwrap().take();
        if let Some(load) = load {
            load.abort();
            if let Err(error) = load.await
                && !error.is_cancelled()
            {
                warn!("the build action manifest load failed: {error}");
            }
        }
        self.agent.cancel_prefetches().await;
        // Cancelling first hands the queue the transfer budget the abandoned
        // downloads were holding.
        self.agent.wait_for_uploads().await;
        served?;
        // Saved after the shims are done and before the summary, so the next
        // session in this checkout starts from everything this one hashed.
        // Best-effort like the ledger itself.
        if draining_server && let Some(ledger_dir) = self.task.ledger_dir.get() {
            self.agent.wait_for_file_digests().await;
            if self.agent.has_recorded_file_digests() {
                let stamp = self.task.ledger_stamp.get().copied().flatten();
                let cas_dir = self.agent.store_dir().join("cas");
                match crate::digest_ledger::save_for_boot(
                    ledger_dir,
                    &cas_dir,
                    self.agent.file_digests(),
                    stamp,
                ) {
                    Ok(count) => debug!("file-digest ledger saved with {count} entries"),
                    Err(error) => warn!("the file-digest ledger was not saved: {error:#}"),
                }
            }
        }
        self.incremental_leases.lock().unwrap().clear();
        let mut stats = self.agent.stats();
        stats.session_duration_ns = duration_ns(self.started.elapsed());
        // The same totals the summary reports, so a reader of a finished stream
        // does not have to re-derive them from the rows -- and so a stream that
        // hit its row cap still ends with the whole truth.
        if let Some(events) = &self.events
            && let Ok(totals) = serde_json::to_value(StatsReport::from(&stats))
        {
            events.writer.finished(totals);
        }
        Ok(stats)
    }
}

/// Select the rustdoc behind any session shim already present in the caller.
///
/// Integration tests (and nested `mbx` commands in general) can begin a cache
/// session from inside another one. Chaining the outer rustdoc shim would make
/// it name itself as the real rustdoc and recurse; unwrap it just as the rustc
/// path preserves and explicitly models an existing wrapper.
fn configured_rustdoc(environment: &BTreeMap<String, String>) -> String {
    let configured = environment
        .get("RUSTDOC")
        .cloned()
        .or_else(|| std::env::var("RUSTDOC").ok())
        .unwrap_or_else(|| "rustdoc".into());
    if Path::new(&configured).file_stem() == Some(OsStr::new(RUSTDOC_SHIM_STEM)) {
        environment
            .get(REAL_RUSTDOC_ENV)
            .cloned()
            .or_else(|| std::env::var(REAL_RUSTDOC_ENV).ok())
            .unwrap_or_else(|| "rustdoc".into())
    } else {
        configured
    }
}

impl Drop for CacheSession {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.get_mut().unwrap().take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.get_mut().unwrap().take() {
            server.abort();
        }
    }
}

/// Writes the agent's decisions to this session's event stream.
///
/// The translation lives here rather than in the agent because the agent
/// accounts for compilations and has no opinion about who is watching. What it
/// reports as a compiler invocation becomes a miss, an unconsulted compilation,
/// or a verification row, since that is the distinction a reader wants. A
/// bypass the agent paired with its compile becomes one bypass row carrying
/// the crate and compiler time; a bare bypass compile is dropped, because the
/// bypass row already said so.
#[derive(Clone)]
struct EventStream {
    writer: Arc<EventWriter>,
    diagnostics: Arc<Mutex<VecDeque<PendingDiagnostic>>>,
}

struct PendingDiagnostic {
    outcome: String,
    crate_name: Option<String>,
    diagnostic: ActionDiagnostic,
}

impl EventStream {
    fn new(writer: Arc<EventWriter>) -> Self {
        Self {
            writer,
            diagnostics: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn take_diagnostic(&self, outcome: &str, crate_name: Option<&str>) -> Option<ActionDiagnostic> {
        let mut diagnostics = self.diagnostics.lock().unwrap();
        let position = diagnostics.iter().position(|pending| {
            pending.outcome == outcome && pending.crate_name.as_deref() == crate_name
        })?;
        diagnostics
            .remove(position)
            .map(|pending| pending.diagnostic)
    }
}

impl AgentEventObserver for EventStream {
    fn event(&self, event: AgentEvent) {
        match event {
            AgentEvent::WrapperTiming { timing } => self.writer.wrapper_timing(timing),
            AgentEvent::ActionHit {
                crate_name,
                restore,
                metadata,
            } => {
                let diagnostic = self.take_diagnostic("hit", crate_name.as_deref());
                self.writer.action_with_metadata(
                    ActionOutcome::Hit,
                    crate_name,
                    restore.duration_ns,
                    ActionDetail {
                        avoided_compiler_ns: restore.avoided_compiler_duration_ns,
                        output_files: restore.output_files,
                        output_bytes: restore.output_bytes,
                        reflinked_output_bytes: restore.reflinked_output_bytes,
                        hardlinked_output_bytes: restore.hardlinked_output_bytes,
                        copied_output_bytes: restore.copied_output_bytes,
                    },
                    diagnostic,
                    metadata,
                    None,
                );
            }
            AgentEvent::Bypass { kind } => self.writer.action(
                ActionOutcome::Bypass { reason: kind },
                None,
                0,
                ActionDetail::default(),
            ),
            AgentEvent::BypassedCompilation {
                kind,
                crate_name,
                duration_ns,
                incremental,
                metadata,
            } => self.writer.action_with_metadata(
                ActionOutcome::Bypass { reason: kind },
                crate_name,
                duration_ns,
                ActionDetail::default(),
                None,
                metadata,
                Some(incremental),
            ),
            // Nothing is emitted for the counter itself: the compiler
            // invocation that follows carries the same fact with a crate name
            // and a duration attached, and two rows would double-count it.
            AgentEvent::Unconsulted => {}
            AgentEvent::CompilerInvocation {
                outcome,
                crate_name,
                duration_ns,
                incremental,
                metadata,
            } => {
                let recorded_outcome = match outcome.as_str() {
                    // An incremental compilation reaches the ledger under what
                    // its lookup did. It had no row at all while its outcome
                    // said only that its result was withheld, which is how the
                    // summary and `mbx explain` came to disagree.
                    "miss" | "incremental-miss" => ActionOutcome::Miss,
                    "unconsulted" | "incremental-unconsulted" => ActionOutcome::Unconsulted,
                    // A verification's own row comes from the verification
                    // event, which knows whether it matched; a bypass already
                    // has one.
                    _ => return,
                };
                let diagnostic = self.take_diagnostic(&outcome, crate_name.as_deref());
                self.writer.action_with_metadata(
                    recorded_outcome,
                    crate_name,
                    duration_ns,
                    ActionDetail::default(),
                    diagnostic,
                    metadata,
                    Some(incremental),
                );
            }
            AgentEvent::Verification {
                matched,
                restore,
                metadata,
            } => self.writer.action_with_metadata(
                ActionOutcome::Verification { matched },
                None,
                restore.duration_ns,
                ActionDetail::default(),
                None,
                metadata,
                Some(false),
            ),
            AgentEvent::ActionDiagnostic {
                outcome,
                crate_name,
                diagnostic,
            } => self
                .diagnostics
                .lock()
                .unwrap()
                .push_back(PendingDiagnostic {
                    outcome,
                    crate_name,
                    diagnostic,
                }),
            // A decision this build does not know how to describe is left out
            // rather than guessed at; the totals still count it.
            _ => {}
        }
    }
}

/// An in-flight build's completed action manifest.
pub struct ActionRun {
    run: String,
    receipt: String,
    identity: String,
    workspace_root: PathBuf,
    export_group: Option<String>,
    /// Keeps a short disk from evicting this build's results before the
    /// receipt that names them is written. Dropped with the run, after
    /// `commit` has recorded that receipt.
    _export_lease: Option<crate::store::ExportRunLease>,
    store: PathBuf,
    agent: CacheAgent,
    initialized: Option<Arc<SessionTask>>,
}

/// Keep grouped receipts and their leases together. If the build is not
/// protected from low-disk collection, it can still run and keep its ordinary
/// receipt, but must not promise its results are available for grouped export.
fn export_run_lease(
    store: &Path,
    export_group: Option<String>,
) -> (Option<String>, Option<crate::store::ExportRunLease>) {
    let Some(group) = export_group else {
        return (None, None);
    };
    match crate::store::lease_export_run(store) {
        Ok(lease) => (Some(group), Some(lease)),
        Err(error) => {
            warn!("this build will not be recorded for export group {group:?}: {error:#}");
            (None, None)
        }
    }
}

impl ActionRun {
    pub async fn commit(self) -> Result<()> {
        if self.initialized.as_ref().is_some_and(|task| {
            !task.connected.load(std::sync::atomic::Ordering::Relaxed)
                || task.initialized.get() != Some(&true)
        }) {
            return Ok(());
        }
        let predictions = self.agent.commit_task_actions(&self.run).await?;
        // A build that predicted nothing new has nothing to export that the
        // receipt before it did not already name, so that receipt stands. A
        // grouped export still gets its receipt: the group is the record of
        // which runs took part.
        if predictions.is_empty() && self.export_group.is_none() {
            return Ok(());
        }
        crate::store::record_build_receipt(
            &self.store,
            &self.receipt,
            &self.identity,
            &self.workspace_root,
            self.export_group.as_deref(),
            predictions,
        )
    }
}

/// A unique receipt name for one invocation of a stable Cargo task.
fn build_receipt_run(identity: &str) -> String {
    CacheDigest::blake3(
        format!(
            "{identity}\0{}\0{}",
            std::process::id(),
            crate::util::random_string(12)
        )
        .as_bytes(),
    )
    .hash
}

/// Identity for this build's prefetch manifest.
///
/// Manifests are namespaced by identity, so this only affects how well one
/// build can predict another's actions; action keys themselves are independent
/// of it.
pub fn build_identity(workspace_root: &Path, command: &[String]) -> String {
    mbx_cache_cargo::build_identity(workspace_root, command)
}

/// Identity material for a standalone build's prediction manifest.
///
/// Its own record rather than a reuse of the Cargo one: the two identity
/// spaces must not collide, and the Cargo crate keeps its material private
/// precisely so its scheme can evolve for Cargo's own reasons.
#[derive(Serialize)]
struct ExecIdentity<'a> {
    version: u8,
    project: &'a str,
    command: &'a [String],
    os: &'static str,
    arch: &'static str,
}

/// Identity of a standalone build: the project and the command it runs.
///
/// Worktrees of one project must share a manifest for predictions to travel --
/// the cc adapter has no second way to build a key -- so the marker prefers
/// content and origin over location: a `Cargo.lock` digest where one exists,
/// then the Git or Jujutsu origin URL, and only then the directory name.
pub fn exec_identity(project_root: &Path, command: &[String]) -> String {
    let project = exec_marker(project_root);
    let material = ExecIdentity {
        version: 2,
        project: &project,
        command,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
    };
    let bytes = canonical_json(&material).expect("exec identity must serialize");
    CacheDigest::blake3(&bytes).hash
}

fn exec_marker(project_root: &Path) -> String {
    if let Ok(lock) = std::fs::read(project_root.join("Cargo.lock")) {
        return CacheDigest::blake3(&lock).hash;
    }
    if let Some(origin) = project_origin_marker(project_root) {
        return origin;
    }
    project_root
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The origin URL names a project the same way in every worktree and clone,
/// which a checkout's directory name does not. Try Git first for colocated
/// repositories so they keep exactly the identity they had before.
fn project_origin_marker(project_root: &Path) -> Option<String> {
    if !project_root.join(".git").exists() {
        if project_root.join(".jj").exists() {
            return jj_origin_marker(project_root);
        }
        if project_root.join(".sl").exists() {
            return sapling_origin_marker(project_root);
        }
        if project_root.join(".hg").exists() {
            return mercurial_origin_marker(project_root);
        }
    }
    git_origin_marker(project_root)
        .or_else(|| jj_origin_marker(project_root))
        .or_else(|| sapling_origin_marker(project_root))
        .or_else(|| mercurial_origin_marker(project_root))
}

/// Read Git's origin without imposing a repository layout on explicit roots.
fn git_origin_marker(project_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["config", "--get", "remote.origin.url"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    origin_marker_from_output(&output.stdout)
}

/// Read Jujutsu's origin only from a root that is itself a Jujutsu checkout.
fn jj_origin_marker(project_root: &Path) -> Option<String> {
    // Without this gate `jj -R` may discover an unrelated enclosing checkout.
    if !project_root.join(".jj").exists() {
        return None;
    }
    let output = Command::new("jj")
        .arg("-R")
        .arg(project_root)
        .arg("--ignore-working-copy")
        .args(["git", "remote", "list"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let remotes = String::from_utf8_lossy(&output.stdout);
    let url = jj_origin_url(&remotes)?;
    Some(format!("origin\0{url}"))
}

/// Extract the fetch URL for the conventionally named origin remote.
fn jj_origin_url(remotes: &str) -> Option<&str> {
    remotes.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? == "origin" {
            fields.next()
        } else {
            None
        }
    })
}

/// Read the default source from a native Sapling checkout.
fn sapling_origin_marker(project_root: &Path) -> Option<String> {
    default_path_origin_marker("sl", project_root, &["config", "paths.default"], ".sl")
}

/// Read the default source from a Mercurial checkout.
fn mercurial_origin_marker(project_root: &Path) -> Option<String> {
    default_path_origin_marker("hg", project_root, &["paths", "default"], ".hg")
}

fn default_path_origin_marker(
    program: &str,
    project_root: &Path,
    arguments: &[&str],
    marker: &str,
) -> Option<String> {
    // Without this gate the command may discover an unrelated enclosing
    // checkout, just as Jujutsu would.
    if !project_root.join(marker).exists() {
        return None;
    }
    let output = Command::new(program)
        .arg("-R")
        .arg(project_root)
        .args(arguments)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    origin_marker_from_output(&output.stdout)
}

fn origin_marker_from_output(output: &[u8]) -> Option<String> {
    let url = String::from_utf8_lossy(output).trim().to_string();
    (!url.is_empty()).then(|| format!("origin\0{url}"))
}

async fn action_remote_cache(config: &Config, store: &Path) -> Result<Option<AgentRemoteCache>> {
    // Before the client, so a remote this build may not use is not held to
    // settings only its client needs.
    let Some(mode) = config.remote.effective_mode() else {
        return Ok(None);
    };
    let Some(client) = crate::remote::remote_client(config).await? else {
        return Ok(None);
    };
    Ok(Some(AgentRemoteCache {
        client,
        mode,
        staging_dir: store.join("remote"),
    }))
}

/// Whether this process was invoked as the rustc shim.
pub fn is_rustc_shim() -> bool {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_stem)
        .is_some_and(|stem| stem == OsStr::new(RUSTC_SHIM_STEM))
}

/// Whether Cargo ran `mbx` itself as a rustc wrapper, which is what
/// `build.rustc-wrapper = "mbx"` in Cargo configuration produces. mbx exports
/// its own `RUSTC_WRAPPER` for each session, so the setting is unsupported.
pub fn is_configured_as_rustc_wrapper() -> bool {
    let arguments = std::env::args_os().take(3).collect::<Vec<_>>();
    let Some((program, rest)) = arguments.split_first() else {
        return false;
    };
    let rest = rest.iter().map(OsString::as_os_str).collect::<Vec<_>>();
    is_rustc_wrapper_invocation(program, &rest)
}

/// Tell the user to remove `build.rustc-wrapper`, instead of letting Cargo
/// read the compiler path as a `-Zscript` file.
pub fn reject_configured_rustc_wrapper() -> ExitCode {
    eprintln!(
        "mbx[error]: mbx is configured as Cargo's rustc wrapper (`build.rustc-wrapper`, \
         `RUSTC_WRAPPER`, or `CARGO_BUILD_RUSTC_WRAPPER`), which it does not support.\n\
         Remove that setting: mbx sets `RUSTC_WRAPPER` for each build itself."
    );
    ExitCode::FAILURE
}

fn is_rustc_wrapper_invocation(program: &OsStr, arguments: &[&OsStr]) -> bool {
    let file_stem = |path: &OsStr| Path::new(path).file_stem().map(OsStr::to_os_string);
    match file_stem(program) {
        Some(stem) if stem == OsStr::new("mbx") => {
            let Some(first) = arguments.first() else {
                return false;
            };
            if Path::new(first).components().count() > 1 {
                return file_stem(first).is_some_and(|stem| stem == OsStr::new("rustc"));
            }
            // Without RUSTC set, Cargo passes a bare `rustc`. That also names
            // `cargo rustc`, so only Cargo's compiler probes and compilations
            // qualify: none of these is a `cargo rustc` option. Cargo's own
            // `-V`/`--version` stay with Cargo.
            *first == OsStr::new("rustc")
                && arguments.get(1).is_some_and(|argument| {
                    let argument = argument.to_string_lossy();
                    argument == "-vV"
                        || argument == "-"
                        || argument.starts_with('@')
                        || ["--crate-name", "--emit", "--edition"]
                            .iter()
                            .any(|flag| argument.starts_with(flag))
                })
        }
        _ => false,
    }
}

/// Whether this process was invoked as the rustdoc shim.
pub fn is_rustdoc_shim() -> bool {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_stem)
        .is_some_and(|stem| stem == OsStr::new(RUSTDOC_SHIM_STEM))
}

/// Ultra-early argv0 path used by Cargo's `RUSTDOC` integration.
pub fn run_rustdoc_shim() -> ExitCode {
    let rustdoc = std::env::var_os(REAL_RUSTDOC_ENV).unwrap_or_else(|| "rustdoc".into());
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    match crate::rustdoc::document(&rustdoc, &arguments) {
        Ok(code) => code,
        Err(error) => {
            record_rustdoc_bypass(&error);
            run_transparent_rustdoc(rustdoc, arguments)
        }
    }
}

pub(crate) fn record_rustdoc_bypass(_error: &jdx_err::Report) {
    let _ = request_agent(&[AgentRequest::RecordBypass {
        kind: "rustdoc".into(),
    }]);
    #[cfg(debug_assertions)]
    eprintln!("mbx[warning]: rustdoc cache bypassed: {_error:#}");
}

fn run_transparent_rustdoc(rustdoc: OsString, arguments: Vec<OsString>) -> ExitCode {
    let _lock = crate::rustdoc::lock_shared_output(&arguments);
    let status = Command::new(&rustdoc).args(arguments).status();
    match status {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(error) => {
            eprintln!("mbx[error]: the rustdoc shim failed to execute rustdoc: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Whether this process replaced a Cargo build-script executable.
pub fn is_build_script_shim() -> bool {
    let Some(invoked) = build_script_invocation_path() else {
        return false;
    };
    is_build_script_executable(&invoked) && find_build_script_real_path(&invoked).is_some()
}

/// Cargo runs a build script as `build-script-<stem>`, where `<stem>` names
/// its source file: `build-script-build` for `build.rs`.
fn is_build_script_executable(path: &Path) -> bool {
    build_script_crate_name(path).is_some()
}

/// The crate name rustc compiled a build-script executable under.
fn build_script_crate_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let target = stem
        .strip_prefix("build-script-")
        .or_else(|| stem.strip_prefix("build_script_"))
        .filter(|target| !target.is_empty())?;
    Some(format!("build_script_{}", target.replace('-', "_")))
}

pub(crate) fn build_script_invocation_path() -> Option<PathBuf> {
    build_script_launch().map(|(path, _)| path)
}

/// The arguments Cargo gave the build script, without the launcher's own.
pub(crate) fn build_script_arguments() -> Vec<OsString> {
    let skip = build_script_launch().map_or(1, |(_, skip)| skip);
    std::env::args_os().skip(skip).collect()
}

/// The build-script path this process stands in for, and how many leading
/// arguments the launch added before Cargo's own.
///
/// A shell launcher sets the path in the environment and execs mbx as itself.
/// A direct launcher is a shebang naming the pinned mbx, which the kernel runs
/// as `<pinned mbx> <launcher> <arguments>`.
fn build_script_launch() -> Option<(PathBuf, usize)> {
    if let Some(path) = std::env::var_os(BUILD_SCRIPT_SHIM_PATH_ENV) {
        return Some((PathBuf::from(path), 1));
    }
    let mut arguments = std::env::args_os();
    let program = PathBuf::from(arguments.next()?);
    let pinned = program
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        == Some(OsStr::new(".mbx-build-script-shims"));
    let second = arguments.next();
    if pinned && let Some(launcher) = &second {
        return Some((PathBuf::from(launcher), 2));
    }
    // A kernel that names the launcher in both argv[0] and argv[1] has added
    // the script path once more, ahead of Cargo's arguments.
    if is_build_script_executable(&program)
        && second
            .as_ref()
            .is_some_and(|launcher| Path::new(launcher) == program)
    {
        return Some((program, 2));
    }
    Some((program, 1))
}

pub(crate) fn build_script_real_path(executable: &Path) -> PathBuf {
    let mut name = executable.as_os_str().to_os_string();
    name.push(BUILD_SCRIPT_REAL_SUFFIX);
    PathBuf::from(name)
}

pub(crate) fn build_script_execution_requested() -> bool {
    std::env::var_os(BUILD_SCRIPT_EXECUTION_ENV)
        .is_some_and(|value| !value.is_empty() && value != "0")
}

/// Locate the preserved binary. Cargo runs an un-hashed hard link named
/// `build-script-build`, while rustc produced and mbx wrapped the hashed
/// `build_script_build-<unit>` sibling.
pub(crate) fn find_build_script_real_path(executable: &Path) -> Option<PathBuf> {
    let direct = build_script_real_path(executable);
    if direct.is_file() {
        return Some(direct);
    }
    // Windows resolves `build-script-build` to `build-script-build.exe` itself,
    // so Cargo's argv[0] can lack the extension the preserved copy was named
    // with.
    if cfg!(windows) && executable.extension().is_none() {
        let mut name = executable.as_os_str().to_os_string();
        name.push(".exe");
        let with_extension = build_script_real_path(Path::new(&name));
        if with_extension.is_file() {
            return Some(with_extension);
        }
    }
    let prefix = format!("{}-", build_script_crate_name(executable)?);
    let parent = executable.parent()?;
    let mut matches = std::fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| {
                        name.starts_with(&prefix) && name.ends_with(BUILD_SCRIPT_REAL_SUFFIX)
                    })
        });
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

/// Run Cargo's build script through the execution cache.
pub fn run_build_script_shim() -> ExitCode {
    // The wrapper lives in Cargo's target directory, so it can outlive the mbx
    // session that installed it. A later plain `cargo` invocation must remain
    // a transparent build-script call.
    if session_socket().is_none() || !build_script_execution_requested() {
        return crate::build_script::run_real();
    }
    let _timing = crate::build_script::start_timing();
    match crate::build_script::run() {
        Ok(code) => code,
        Err(error) => {
            report_shim_warning(&format!("build-script cache bypassed: {error:#}"));
            crate::build_script::run_real()
        }
    }
}

/// Compiler names the standalone shim directory stands in for, and the
/// language each name selects.
///
/// Only the plain platform drivers: a versioned name such as `gcc-13` was
/// chosen deliberately by the build, and a compiler chosen that specifically
/// is one this table should not silently intercept.
const PATH_SHIM_NAMES: &[(&str, CcLanguage)] = &[
    ("cc", CcLanguage::C),
    ("gcc", CcLanguage::C),
    ("clang", CcLanguage::C),
    ("c++", CcLanguage::Cxx),
    ("g++", CcLanguage::Cxx),
    ("clang++", CcLanguage::Cxx),
    ("cl.exe", CcLanguage::Cxx),
];

/// A name a build links to a `clang` shim to ask for clang's `cl.exe` mode, as
/// cargo-xwin does. mbx installs no shim under it.
const CLANG_CL_ALIAS: &str = "clang-cl";

/// The language a standalone shim name selects, if the name is one.
fn path_shim_language(name: &str) -> Option<CcLanguage> {
    PATH_SHIM_NAMES
        .iter()
        .find(|(shim, _)| *shim == name)
        .map(|(_, language)| *language)
}

/// Which compiler this process was invoked as a shim for, if any.
pub fn is_cc_shim() -> Option<CcLanguage> {
    let stem = std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_stem)?
        .to_str()?
        .to_string();
    cc_shim_language(&stem)
}

/// The language a shim file stem selects, if it is one mbx installs.
fn cc_shim_language(stem: &str) -> Option<CcLanguage> {
    match stem {
        CC_SHIM_STEM | LEGACY_CC_SHIM_STEM => Some(CcLanguage::C),
        CXX_SHIM_STEM => Some(CcLanguage::Cxx),
        "cl" if cfg!(windows) => Some(CcLanguage::Cxx),
        CLANG_CL_ALIAS => Some(CcLanguage::C),
        // `mbx-cxx-...` is tested first: neither `mbx-c-` nor `mbx-cc-` is a
        // prefix of it, but reading it the other way round invites the mistake.
        other if other.starts_with(&format!("{CXX_SHIM_STEM}-")) => Some(CcLanguage::Cxx),
        other
            if other.starts_with(&format!("{CC_SHIM_STEM}-"))
                || other.starts_with(&format!("{LEGACY_CC_SHIM_STEM}-")) =>
        {
            Some(CcLanguage::C)
        }
        other => path_shim_language(other),
    }
}

/// How a targeted C shim's name was spelled before [`CC_SHIM_STEM`] changed.
///
/// A targeted shim finds the cross compiler it stands in for by looking its own
/// invocation name up in the pin map, so a build still invoking the old name
/// has to reach the same entry. A miss would not fail that build: it would fall
/// through to `MBX_REAL_CC` and compile the cross target's objects with the
/// host compiler.
///
/// The trailing hyphen is what makes the prefix safe to strip. `mbx-c` on its
/// own is a prefix of `mbx-cxx`; `mbx-c-` is a prefix of no C++ shim name.
fn legacy_cc_shim_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix(&format!("{CC_SHIM_STEM}-"))?;
    Some(format!("{LEGACY_CC_SHIM_STEM}-{rest}"))
}

/// The file name this process was invoked under.
fn shim_invocation_name() -> Option<String> {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_name)?
        .to_str()
        .map(ToOwned::to_owned)
}

/// Ultra-early argv0 path used by the `CC` and `CXX` build scripts inherit.
///
/// Unlike `RUSTC_WRAPPER`, there is no convention that hands the shim the real
/// compiler: the build script calls `$CC` and every argument is the
/// compilation's own. The compiler to run therefore arrives out of band, and a
/// shim that cannot find one falls back to the platform default rather than
/// failing a build it was only meant to observe.
pub fn run_cc_shim(language: CcLanguage) -> ExitCode {
    // From here on, stderr carries only what the real compiler would have
    // written: build scripts probe compilers by running them and reading that
    // stream, and a diagnostic mixed into it changes what they decide.
    reserve_stderr_for_compiler();
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if invoked_as_clang_cl() {
        return run_clang_cl_alias(arguments);
    }
    let compiler = match real_compiler(language) {
        Ok(compiler) => compiler,
        Err(error) => {
            eprintln!(
                "mbx[error]: the {} shim found no compiler to run: {error:#}",
                language.shim_stem()
            );
            return ExitCode::from(1);
        }
    };
    hide_shim_directories_from_compiler();
    // After the line above, which would otherwise hand a `PATH` it had not
    // yet seen to the compiler. Only the compiler the session found off
    // `PATH` gets this: another one never asked for these directories.
    if let Some(msvc) = msvc::MsvcEnvironment::from_process()
        && msvc.is_for(&compiler)
    {
        msvc.apply_to_process();
    }
    // A shim reached outside a session has no agent to ask, and this is the
    // ordinary way a persisted compiler path is invoked: a build configured
    // under `mbx exec` and then built without it. Stand aside before probing
    // anything, so that costs one exec rather than a compiler query first.
    if session_socket().is_none() {
        return run_transparent_cc(compiler, arguments);
    }
    match crate::cc::compile(&compiler, &arguments, language) {
        Ok(exit_code) => return exit_code,
        Err(error) => {
            record_cc_bypass(&error);
        }
    }
    run_transparent_cc(compiler, arguments)
}

fn invoked_as_clang_cl() -> bool {
    std::env::args_os()
        .next()
        .as_deref()
        .map(Path::new)
        .and_then(Path::file_stem)
        .is_some_and(|stem| stem == CLANG_CL_ALIAS)
}

/// Run an alias of the `clang` shim the way the same alias of `clang` runs.
///
/// clang picks its driver mode from the name it was invoked under, which the
/// shim replaces with the real compiler's, so the mode is passed as a flag. The
/// session's pinned `MBX_REAL_CC` is the platform's `cc`, which is not what the
/// alias names. These compilations are not cached.
fn run_clang_cl_alias(arguments: Vec<OsString>) -> ExitCode {
    // Pins are keyed by the shim's name; a file on `PATH` needs its extension.
    const CLANG: &str = "clang";
    let file = format!("{CLANG}{}", std::env::consts::EXE_SUFFIX);
    let compiler = match pinned_path_shim(CLANG)
        .map(|compiler| Ok(compiler.into_os_string()))
        .unwrap_or_else(|| compiler_on_path(&file))
    {
        Ok(compiler) => compiler,
        Err(error) => {
            eprintln!("mbx[error]: the clang-cl alias found no compiler to run: {error:#}");
            return ExitCode::from(1);
        }
    };
    hide_shim_directories_from_compiler();
    run_transparent_cc(compiler, clang_cl_arguments(arguments))
}

/// First, so a `--driver-mode` the caller passed still wins: clang takes the
/// last one.
fn clang_cl_arguments(arguments: Vec<OsString>) -> Vec<OsString> {
    std::iter::once(OsString::from("--driver-mode=cl"))
        .chain(arguments)
        .collect()
}

/// Drop mbx's shim directories from the `PATH` the real compiler inherits.
///
/// A compiler driver that finds its own compiler on `PATH` would find this shim
/// first and run it again. ccache's masquerade links (`/usr/lib/ccache/cc`) do
/// exactly that: they skip only links to ccache, so the shim they land on starts
/// another ccache, which lands on the shim, until the process limit is hit.
/// Called after the compiler is resolved, because resolution needs the full
/// `PATH`.
fn hide_shim_directories_from_compiler() {
    let Some(path) = std::env::var_os("PATH") else {
        return;
    };
    if let Some(stripped) = path_without_shim_directories(&path) {
        // SAFETY: the shim is single-threaded at this point; nothing else is
        // reading or writing the environment.
        unsafe { std::env::set_var("PATH", stripped) };
    }
}

/// `path` with every mbx shim directory removed, or `None` when none was there.
fn path_without_shim_directories(path: &OsStr) -> Option<OsString> {
    let directories = std::env::split_paths(path).collect::<Vec<_>>();
    let kept = directories
        .iter()
        .filter(|directory| !is_shim_directory(directory))
        .collect::<Vec<_>>();
    if kept.len() == directories.len() {
        return None;
    }
    std::env::join_paths(kept).ok()
}

/// The compiler a cc shim stands in for.
///
/// The session pins this when it installs the shims: `mbx exec` pins every
/// name it placed on `PATH`, and a cargo session pins the pair build scripts
/// inherit. A shim invoked with no pin searches `PATH` for the name it was
/// invoked under, skipping any candidate that is this binary, so an inherited
/// `CC` or a stale shim directory cannot make the shim call itself.
fn real_compiler(language: CcLanguage) -> Result<OsString> {
    let invoked = shim_invocation_name();
    let pinned_target = invoked.as_deref().and_then(pinned_path_shim);
    let pinned_host_env = match language {
        CcLanguage::C => REAL_CC_ENV,
        CcLanguage::Cxx => REAL_CXX_ENV,
    };
    let pinned_host = std::env::var_os(pinned_host_env).filter(|value| !value.is_empty());
    real_compiler_with(
        language,
        invoked.as_deref(),
        pinned_target,
        pinned_host,
        compiler_on_path,
    )
}

fn real_compiler_with(
    language: CcLanguage,
    invoked: Option<&str>,
    pinned_target: Option<PathBuf>,
    pinned_host: Option<OsString>,
    lookup_on_path: impl FnOnce(&str) -> Result<OsString>,
) -> Result<OsString> {
    if let Some(compiler) = pinned_target {
        return Ok(compiler.into_os_string());
    }
    // A targeted shim stands in for a specific cross-compiler variable, never
    // the host compiler. If it has no pin (for example, a stale hinted shim
    // from an earlier build after `CC_<target>` changed), fail loudly rather
    // than silently compiling target objects with `MBX_REAL_CC` or host `cc`.
    if let Some(name) = invoked
        && is_targeted_cc_shim_name(name)
    {
        jdx_err::bail!(
            "no compiler is pinned for targeted shim {name}; reconfigure or re-run the build under mbx"
        );
    }
    if let Some(compiler) = pinned_host {
        return Ok(compiler);
    }
    // A shim named after a real driver stands in for exactly that driver; the
    // session shim names have no driver of their own and fall back to the
    // platform default.
    let name = invoked
        .filter(|name| path_shim_language(name).is_some())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| language.default_driver().to_string());
    lookup_on_path(&name)
}

fn is_targeted_cc_shim_name(name: &str) -> bool {
    let stem = strip_exe_suffix(name);
    stem.starts_with(&format!("{CXX_SHIM_STEM}-"))
        || stem.starts_with(&format!("{CC_SHIM_STEM}-"))
        || stem.starts_with(&format!("{LEGACY_CC_SHIM_STEM}-"))
}

fn strip_exe_suffix(name: &str) -> &str {
    if let Some(stem_len) = name.len().checked_sub(4)
        && name.is_char_boundary(stem_len)
        && name[stem_len..].eq_ignore_ascii_case(".exe")
    {
        &name[..stem_len]
    } else {
        name
    }
}

/// The first `name` on `PATH` that is neither this binary nor another shim.
fn compiler_on_path(name: &str) -> Result<OsString> {
    let current = std::env::current_exe().ok();
    let path = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path) {
        // `mbx exec` puts its own shim directory first on `PATH`, so identity
        // alone leaves two installations picking each other's shims and
        // handing the compilation back and forth until the box runs out of
        // processes. A marked directory holds shims whoever wrote it.
        if is_shim_directory(&directory) {
            continue;
        }
        let candidate = directory.join(name);
        if !candidate.is_file() || is_same_binary(&candidate, current.as_deref()) {
            continue;
        }
        return Ok(candidate.into_os_string());
    }
    jdx_err::bail!("no {name} was found on PATH")
}

/// The compiler an exec session pinned for this shim name, if any.
fn pinned_path_shim(name: &str) -> Option<PathBuf> {
    let pins = std::env::var(PATH_SHIMS_ENV).ok()?;
    let pins: BTreeMap<String, PathBuf> = serde_json::from_str(&pins).ok()?;
    let compiler = lookup_pinned_path_shim(&pins, name)?;
    pin_names_a_compiler(compiler, std::env::current_exe().ok().as_deref())
        .then(|| compiler.clone())
}

fn lookup_pinned_path_shim<'a>(
    pins: &'a BTreeMap<String, PathBuf>,
    name: &str,
) -> Option<&'a PathBuf> {
    pins.get(name).or_else(|| {
        let stem = strip_exe_suffix(name);
        (stem.len() != name.len()).then(|| pins.get(stem)).flatten()
    })
}

/// Whether a recorded pin names something other than a shim.
///
/// An older mbx recorded these pins, or this one did before shim directories
/// were marked. A pin naming a shim would make this shim stand in for itself,
/// so the caller falls through to the `PATH` search rather than running it.
fn pin_names_a_compiler(compiler: &Path, current: Option<&Path>) -> bool {
    !is_same_binary(compiler, current) && !compiler.parent().is_some_and(is_shim_directory)
}

/// Whether `candidate` is the running mbx binary under another name.
///
/// Shims are hard links, so a path comparison alone cannot recognize one that
/// lives in a different directory -- a stale shim directory an outer session
/// left on `PATH`, say. Device and inode identify the file itself.
fn is_same_binary(candidate: &Path, current: Option<&Path>) -> bool {
    let Some(current) = current else {
        return false;
    };
    let resolved = std::fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let current_resolved = std::fs::canonicalize(current)
        .ok()
        .unwrap_or_else(|| current.to_path_buf());
    resolved == current_resolved || same_device_and_inode(&resolved, current)
}

#[cfg(unix)]
fn same_device_and_inode(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_device_and_inode(_left: &Path, _right: &Path) -> bool {
    false
}

fn run_transparent_cc(compiler: OsString, arguments: Vec<OsString>) -> ExitCode {
    let mut command = Command::new(&compiler);
    command.args(&arguments);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        let error = command.exec();
        eprintln!("mbx[error]: the cc shim failed to execute {compiler:?}: {error}");
        ExitCode::from(1)
    }
    #[cfg(not(unix))]
    {
        match command.status() {
            Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
            Err(error) => {
                eprintln!("mbx[error]: the cc shim failed to execute {compiler:?}: {error}");
                ExitCode::from(1)
            }
        }
    }
}

/// Ultra-early argv0 path used by cargo's `RUSTC_WRAPPER` integration.
///
/// Cargo invokes this thousands of times per build, so it runs before any
/// runtime, logging, or configuration is set up. Cacheable invocations restore
/// from or publish through the cache; anything else is a transparent compiler
/// call.
pub fn run_rustc_shim() -> ExitCode {
    // Cargo captures the wrapper's stderr as compiler output. Keep mbx's own
    // diagnostics out of that stream; the session agent owns their display.
    reserve_stderr_for_compiler();
    // Before anything reads the arguments: the project's wrapper comes first,
    // and the call it makes back into this shim is the one that caches.
    if let Some(wrapper) = wrapper_to_run_inside() {
        return run_inside_wrapper(wrapper);
    }
    let mut arguments = std::env::args_os().skip(1);
    let Some(rustc) = arguments.next() else {
        report_shim_error("the rustc shim expected the rustc executable as its first argument");
        return ExitCode::from(1);
    };
    let mut arguments = arguments.collect::<Vec<_>>();
    // `cargo fix` runs the primary units through its own proxy, which starts
    // the compiler with only the workspace wrapper. `mbx` names this shim as
    // that wrapper too, so it can arrive as `shim shim rustc` for a workspace
    // unit the proxy does not handle; the first of the pair is Cargo calling
    // the wrapper chain and carries no information.
    let rustc = if shim_is_both_wrappers(&rustc) && !arguments.is_empty() {
        arguments.remove(0)
    } else {
        rustc
    };
    // Before anything decides how this call runs: Cargo's first wrapped call,
    // its target probe, is the earliest a session can learn the toolchain.
    crate::compiler_warm::answer_request(&rustc, &arguments);
    apply_managed_linkers(
        &mut arguments,
        std::env::var(MANAGED_TARGET_LINKERS_ENV).ok().as_deref(),
        std::env::var_os(MANAGED_LINKER_ENV).as_deref(),
    );
    let is_workspace_wrapper =
        workspace_wrapper_matches(&rustc) || is_nested_rustc_workspace_wrapper(&rustc, &arguments);
    let (wrapper_argument, compiler_arguments) = workspace_wrapper_arguments(&rustc, &arguments);
    let cacheable_workspace_wrapper = is_workspace_wrapper && wrapper_argument.is_some();
    let opaque_workspace_wrapper = is_workspace_wrapper && !cacheable_workspace_wrapper;
    // Cargo moves long argument lists into `@argfile`s; the flags that name
    // and describe the compilation are inside them then. rustc still receives
    // the arguments as they were given.
    let described = mbx_cache_rustc::RustcInvocation::expand_arguments(&arguments)
        .unwrap_or_else(|_| arguments.clone());
    // Held here rather than inside the cache attempt so that a compilation
    // that bypasses is timed through its compiler run as well.
    let _timing = crate::phase_timing::start("rustc", crate_name_argument(&described));
    let out_dir = std::env::var_os("OUT_DIR").map(PathBuf::from);
    let (unit_id, dependencies) = crate::unit_graph::rustc_unit(&described, out_dir.as_deref());
    crate::phase_timing::identify(unit_id, dependencies);
    // Here rather than in the cache attempt, which another wrapper can rule out.
    if let Ok(working_dir) = std::env::current_dir() {
        crate::macro_files::mark(&described, &working_dir);
    }
    let mut bypassed = None;
    if std::env::var_os(PREVIOUS_RUSTC_WRAPPER_ENV).is_none()
        && (!is_workspace_wrapper || cacheable_workspace_wrapper)
    {
        // Cargo composes RUSTC_WRAPPER outside RUSTC_WORKSPACE_WRAPPER. Clippy
        // occupies the latter, so its wrapper protocol arrives here as
        // `clippy-driver <real-rustc> <rustc arguments>`. The real rustc path
        // must still be passed to the driver when it executes, but it is not a
        // source input and must not be handed to the rustc argument parser.
        match crate::rustc::compile(&rustc, compiler_arguments, wrapper_argument) {
            Ok(exit_code) => return exit_code,
            Err(error) => {
                record_bypass(&error);
                bypassed = Some(if bypassed_only_for_its_link(&error) {
                    crate::rustc::Bypass::LinkOnly
                } else {
                    crate::rustc::Bypass::Other
                });
            }
        }
    }
    if opaque_workspace_wrapper
        && crate_name_argument(&described).is_some()
        && !is_compiler_query(&described)
    {
        record_workspace_wrapper_bypass(&rustc);
    }

    run_transparent_rustc(
        rustc,
        arguments,
        &described,
        bypassed,
        opaque_workspace_wrapper,
    )
}

/// The wrapper this shim should run inside, when the session was asked to
/// cache inside the project's own `rustc-wrapper` (`wrap_existing_wrapper`).
///
/// The call the wrapper makes back to this shim carries no
/// `MBX_PREVIOUS_RUSTC_WRAPPER`, so it finds nothing to run inside and
/// compiles or restores as an unwrapped shim does.
fn wrapper_to_run_inside() -> Option<OsString> {
    std::env::var_os(WRAP_EXISTING_WRAPPER_ENV).filter(|value| value == "1")?;
    std::env::var_os(PREVIOUS_RUSTC_WRAPPER_ENV).filter(|wrapper| !wrapper.is_empty())
}

/// Run `<wrapper> <this shim> <arguments>`: Cargo's call with the project's
/// wrapper in front, so a gate that waits and then runs its first argument
/// holds its place while the shim behind it restores or compiles.
fn run_inside_wrapper(wrapper: OsString) -> ExitCode {
    let mut arguments = std::env::args_os();
    let Some(shim) = arguments.next() else {
        report_shim_error("the rustc shim could not tell what its own path is");
        return ExitCode::from(1);
    };
    let mut command = Command::new(wrapper);
    command.arg(shim).args(arguments);
    // What tells the next call it is the inner one. The workspace wrapper stays
    // in place: it is how that call recognizes Cargo's nested argument list.
    command.env_remove(PREVIOUS_RUSTC_WRAPPER_ENV);
    command.env(INSIDE_PROJECT_WRAPPER_ENV, "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        let error = command.exec();
        report_shim_error(&format!(
            "the rustc shim failed to run the wrapper: {error}"
        ));
        ExitCode::from(1)
    }
    #[cfg(windows)]
    {
        match command.status() {
            Ok(status) => {
                // SAFETY: this process only passes the wrapper's answer on.
                // ExitProcess keeps Windows exception codes, which stable
                // Rust's ExitCode cannot carry.
                unsafe {
                    windows_sys::Win32::System::Threading::ExitProcess(
                        status.code().unwrap_or(1) as u32
                    )
                }
            }
            Err(error) => {
                report_shim_error(&format!(
                    "the rustc shim failed to run the wrapper: {error}"
                ));
                ExitCode::from(1)
            }
        }
    }
}

/// Explicit Cargo targets must not affect host build scripts or proc macros.
/// Add the linker `mbx cargo` selected to one rustc invocation.
///
/// `target_linkers` routes by the `--target` rustc names. `host_linker` was
/// resolved for the host, so it applies only to compilations that name no
/// target: one Cargo builds for `build.target` or `CARGO_BUILD_TARGET`, such
/// as wasm-pack's WebAssembly build, must not inherit it.
fn apply_managed_linkers(
    arguments: &mut Vec<OsString>,
    target_linkers: Option<&str>,
    host_linker: Option<&OsStr>,
) {
    if let Some(selections) = target_linkers
        && let Ok(selections) = serde_json::from_str::<BTreeMap<String, PathBuf>>(selections)
        && let Some(linker) = target_linker(arguments, &selections)
    {
        use_managed_linker(arguments, linker.as_os_str());
        return;
    }
    if let Some(linker) = host_linker.filter(|path| !path.is_empty())
        && rustc_target(arguments).is_none()
    {
        use_managed_linker(arguments, linker);
    }
}

/// The target a rustc invocation names, if any.
fn rustc_target(arguments: &[OsString]) -> Option<&str> {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--target" {
            return arguments.next().and_then(|value| value.to_str());
        }
        if let Some(target) = argument
            .to_str()
            .and_then(|value| value.strip_prefix("--target="))
        {
            return Some(target);
        }
    }
    None
}

fn target_linker<'a>(
    arguments: &[OsString],
    selections: &'a BTreeMap<String, PathBuf>,
) -> Option<&'a PathBuf> {
    let target = rustc_target(arguments)?;
    selections.get(target).or_else(|| {
        // Cargo versions can pass JSON paths without Windows' verbatim
        // prefix. Canonicalize both spellings to the stored routing key.
        if !target.ends_with(".json") {
            return None;
        }
        let canonical = std::fs::canonicalize(target).ok()?;
        selections.get(canonical.to_str()?)
    })
}

/// Route native links through the selected executable while leaving metadata
/// queries and `cargo check` byte-for-byte unchanged.
fn use_managed_linker(arguments: &mut Vec<OsString>, linker: &OsStr) {
    if links_natively(arguments) {
        arguments.push("-Clinker=clang".into());
        arguments.push(format!("-Clink-arg=-fuse-ld={}", Path::new(linker).display()).into());
    }
}

fn workspace_wrapper_arguments<'a>(
    compiler: &OsStr,
    arguments: &'a [OsString],
) -> (Option<&'a OsStr>, &'a [OsString]) {
    let wrapper_argument = arguments.first().filter(|argument| {
        executable_stem(compiler) == Some("clippy-driver")
            && executable_stem(argument) == Some("rustc")
    });
    match wrapper_argument {
        Some(argument) => (Some(argument.as_os_str()), &arguments[1..]),
        None => (None, arguments),
    }
}

fn executable_stem(executable: &OsStr) -> Option<&str> {
    Path::new(executable).file_stem()?.to_str()
}

/// Whether running `compiler` really runs some other program whose memory
/// is not the compile's: Cargo's earlier `RUSTC_WRAPPER`, which wraps every
/// compiler call, or a workspace wrapper other than clippy-driver. Under
/// `cargo clippy` the workspace wrapper is recorded for the whole build, but
/// dependencies still run the real rustc, and clippy-driver compiles in its
/// own process, so both measure a real compile.
pub(crate) fn compiler_runs_through_wrapper(compiler: &OsStr) -> bool {
    compiler_runs_through_wrapper_using(compiler, |name| std::env::var_os(name))
}

/// Whether `compiler` is this shim standing in as both `RUSTC_WRAPPER` and
/// `RUSTC_WORKSPACE_WRAPPER`, which `mbx` arranges for `cargo fix`.
fn shim_is_both_wrappers(compiler: &OsStr) -> bool {
    std::env::var_os("RUSTC_WRAPPER").as_deref() == Some(compiler)
        && std::env::var_os("RUSTC_WORKSPACE_WRAPPER").as_deref() == Some(compiler)
}

/// Cargo subcommands can set a workspace wrapper after mbx started its
/// session. Match Cargo's live variables as well as the session snapshot.
fn workspace_wrapper_matches(compiler: &OsStr) -> bool {
    workspace_wrapper_matches_using(compiler, |name| std::env::var_os(name))
}

/// Check the saved and live Cargo settings for this compiler path.
fn workspace_wrapper_matches_using(
    compiler: &OsStr,
    get: impl Fn(&str) -> Option<OsString>,
) -> bool {
    [
        PREVIOUS_RUSTC_WORKSPACE_WRAPPER_ENV,
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ]
    .into_iter()
    .filter_map(get)
    .any(|wrapper| wrapper == compiler)
}

/// Detect Cargo's nested workspace-wrapper argv even when `--config` supplied it.
fn is_nested_rustc_workspace_wrapper(compiler: &OsStr, arguments: &[OsString]) -> bool {
    !is_clippy_driver(compiler)
        && arguments
            .first()
            .is_some_and(|rustc| executable_stem(rustc) == Some("rustc"))
}

fn compiler_runs_through_wrapper_using(
    compiler: &OsStr,
    get: impl Fn(&str) -> Option<OsString>,
) -> bool {
    get(PREVIOUS_RUSTC_WRAPPER_ENV).is_some()
        || (!is_clippy_driver(compiler) && workspace_wrapper_matches_using(compiler, &get))
}

pub(crate) fn is_clippy_driver(compiler: &OsStr) -> bool {
    executable_stem(compiler) == Some("clippy-driver")
}

/// blaze's workspace wrapper, under its name before and during a workspace's
/// first build.
fn is_blaze_wrapper(stem: Option<&str>) -> bool {
    matches!(stem, Some("ra-jit-rustc" | "ra-jit-rustc-first"))
}

/// Whether an invocation asks the compiler something instead of compiling.
fn is_compiler_query(described: &[OsString]) -> bool {
    described.iter().any(|argument| {
        argument == "-"
            || argument
                .to_str()
                .is_some_and(|argument| argument.starts_with("--print"))
    })
}

/// Whether `--print` leaves this invocation with nothing to compile. Narrower
/// than [`is_compiler_query`]: standard input is compiled, and so is a crate
/// whose link arguments or native libraries are printed along the way.
fn only_prints(described: &[OsString]) -> bool {
    let mut arguments = described.iter().filter_map(|argument| argument.to_str());
    let mut prints = false;
    while let Some(argument) = arguments.next() {
        let value = match argument.strip_prefix("--print") {
            Some("") => arguments.next(),
            Some(value) => value.strip_prefix('='),
            None => continue,
        };
        if value.is_some_and(|value| {
            value.starts_with("native-static-libs") || value.starts_with("link-args")
        }) {
            return false;
        }
        prints = true;
    }
    prints
}

/// Count a workspace crate that a wrapper other than clippy-driver compiles,
/// under the wrapper's name: mbx defers to it rather than keying work it cannot
/// see, and without this the crate is missing from the summary altogether.
fn record_workspace_wrapper_bypass(wrapper: &OsStr) {
    let stem = executable_stem(wrapper);
    let owner = if is_blaze_wrapper(stem) {
        " for blaze"
    } else {
        ""
    };
    let error = jdx_err::err!(
        "workspace crate compiled by {}{owner}, which mbx does not cache",
        stem.unwrap_or("the workspace wrapper")
    );
    append_bypass_log(None, WORKSPACE_WRAPPER_BYPASS, &error, None);
    let diagnostic = bypass_diagnostic(true, &format!("rustc cache bypassed: {error:#}"));
    let _ = request_agent(&[
        AgentRequest::RecordBypass {
            kind: WORKSPACE_WRAPPER_BYPASS.into(),
        },
        diagnostic,
    ]);
}

fn transparent_compiler_demand(
    name: &str,
    described: &[OsString],
    incremental_flag: Option<&OsStr>,
    wrapped: bool,
    clippy: bool,
) -> crate::scheduler::Demand {
    // Cargo names no crate type for a `harness = false` test or benchmark,
    // which leaves rustc's default: a binary.
    let names_a_crate_type = described.iter().any(|argument| {
        argument.to_str().is_some_and(|argument| {
            argument == "--crate-type" || argument.starts_with("--crate-type=")
        })
    });
    let links = if names_a_crate_type {
        links_natively(described)
    } else {
        let mut defaulted = described.to_vec();
        defaulted.push("--crate-type=bin".into());
        links_natively(&defaulted)
    };
    crate::scheduler::Demand::new(name, links).with_compiler_execution(
        described,
        incremental_flag,
        wrapped,
        clippy,
    )
}

/// Run the compiler without caching. `described` is `arguments` with any
/// `@argfile` expanded, which is where to look for what is being compiled;
/// rustc itself is given `arguments` unchanged.
fn run_transparent_rustc(
    rustc: OsString,
    arguments: Vec<OsString>,
    described: &[OsString],
    bypassed: Option<crate::rustc::Bypass>,
    opaque_workspace_wrapper: bool,
) -> ExitCode {
    let wrapped = opaque_workspace_wrapper || compiler_runs_through_wrapper(&rustc);
    // The compiler below may replace this process, and with it any lease on
    // a stable `OUT_DIR`; it compiles against Cargo's own tree instead.
    crate::out_dir::restore();
    let crate_name = crate_name_argument(described);
    // A bypassed compilation is still a real compiler process the machine has
    // to pay for. Probe invocations pass through unscheduled: cargo runs them
    // to learn about the compiler before it plans anything, so making one wait
    // for a permit would stall a build's startup behind its siblings' permits.
    // Most probes carry no --crate-name; the target-info queries carry the
    // placeholder name `___` alongside `--print`, and compile nothing.
    let is_query = is_compiler_query(described);
    if !only_prints(described) {
        // An earlier restore may have left read-only links where this
        // compiler is about to write.
        crate::rustc::clear_linked_outputs_before_bypass(&rustc, described);
    }
    let (incremental_directory, incremental_state) = bypassed
        .and_then(|bypass| crate::rustc::bypassed_library_incremental(&rustc, described, bypass))
        .filter(|(directory, _)| crate::rustc::state_is_usable(directory))
        .map_or((None, None), |(directory, state)| (Some(directory), state));
    let incremental_flag = incremental_directory
        .as_deref()
        .map(crate::rustc::private_incremental_flag);
    let demand = crate_name.as_deref().filter(|_| !is_query).map(|name| {
        transparent_compiler_demand(
            name,
            described,
            incremental_flag.as_deref(),
            wrapped,
            is_clippy_driver(&rustc),
        )
    });
    let permit = demand
        .as_ref()
        .and_then(|demand| crate::scheduler::pool().and_then(|pool| pool.admit(demand)));
    // Started after admission, matching the cached paths: waiting for the
    // machine is not time this compilation cost, and reporting it as compiler
    // time would make the jobs that wait longest -- bypassed links -- look
    // like the slowest crates in the build.
    let started = Instant::now();
    let mut command = if let Some(wrapper) = std::env::var_os(PREVIOUS_RUSTC_WRAPPER_ENV) {
        let mut command = Command::new(wrapper);
        command.arg(&rustc);
        command
    } else {
        Command::new(&rustc)
    };
    command.args(&arguments);
    if let Some(ref flag) = incremental_flag {
        command.arg(flag);
    }
    let incremental_state =
        crate::rustc::state_at_launch(incremental_directory.as_deref(), incremental_state);
    command.env_remove(PREVIOUS_RUSTC_WRAPPER_ENV);
    command.env_remove(PREVIOUS_RUSTC_WORKSPACE_WRAPPER_ENV);
    if let Some(permit) = &permit {
        permit.mark_held(&mut command);
    }
    #[cfg(unix)]
    let eligible = permit.is_some()
        && !inside_project_wrapper()
        && std::env::var_os(PREVIOUS_RUSTC_WRAPPER_ENV).is_none()
        && std::env::var_os(PREVIOUS_RUSTC_WORKSPACE_WRAPPER_ENV).is_none()
        && crate_name
            .as_deref()
            .is_some_and(|name| !name.starts_with("build_script_"));
    #[cfg(unix)]
    let mut action = crate::supervision::prepare(&mut command, eligible);
    // Only a compilation this process waits for can clean up after itself.
    let objects = demand.as_ref().and_then(|_| {
        let working_dir = std::env::current_dir().ok()?;
        object_snapshot_for_transparent_compile(wrapped, described, &working_dir)
    });

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        // A probe compiles nothing worth timing, so this process can become
        // the compiler. A real compilation is waited for even without a
        // permit, so that its time is recorded.
        if demand.is_none() {
            crate::phase_timing::finish();
            let error = command.exec();
            report_shim_error(&format!("the rustc shim failed to execute rustc: {error}"));
            return ExitCode::from(1);
        }
        // A held permit must be released when the compiler finishes, and its
        // lease lock is close-on-exec, so this process has to outlive the
        // compiler rather than become it.
        let compiler = crate::phase_timing::phase("compiler");
        let run = crate::scheduler::CompilerRun::start();
        let waited = command.spawn().and_then(|mut child| {
            if let Some(action) = &mut action {
                action.started();
            }
            child.wait()
        });
        let run = run.finish();
        drop(compiler);
        match waited {
            Ok(status) => {
                let own_permit = permit.is_some();
                // Recorded first, for another copy of this program waiting on it.
                if let Some(demand) = &demand {
                    crate::scheduler::record_compiler_memory(demand, &status);
                }
                drop(permit);
                if let Some(demand) = &demand {
                    crate::scheduler::record_compiler_cpu(demand, &status, run, own_permit);
                }
                if let Some(objects) = objects {
                    objects.remove_superseded(&status);
                }
                let state_kept = incremental_directory.as_deref().is_some_and(|directory| {
                    let forgotten = crate::rustc::forget_bypassed_state_that_hides_a_file(
                        directory,
                        described,
                        status.success(),
                    );
                    if let Err(error) = &forgotten {
                        report_shim_error(&format!("compilation result was refused: {error:#}"));
                    }
                    forgotten.is_err()
                });
                record_transparent_compilation(
                    incremental_flag.is_some(),
                    incremental_state,
                    crate_name.as_deref(),
                    described,
                    duration_ns(started.elapsed()),
                );
                if state_kept && status.success() {
                    return ExitCode::FAILURE;
                }
                crate::materialize::exit_code(status)
            }
            Err(error) => {
                report_shim_error(&format!("the rustc shim failed to execute rustc: {error}"));
                ExitCode::from(1)
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;

        let compiler = crate::phase_timing::phase("compiler");
        let run = crate::scheduler::CompilerRun::start();
        let waited = command.spawn().and_then(|mut child| {
            crate::scheduler::note_compiler_spawned(&child);
            let status = child.wait()?;
            crate::scheduler::note_compiler_exited();
            let mut exit_code = 1;
            // SAFETY: the child owns a valid process handle until it is
            // dropped, and `exit_code` is a valid out pointer.
            if unsafe { GetExitCodeProcess(child.as_raw_handle().cast(), &raw mut exit_code) } == 0
            {
                Err(std::io::Error::last_os_error())
            } else {
                Ok((exit_code, status))
            }
        });
        let run = run.finish();
        drop(compiler);
        match waited {
            Ok((mut exit_code, status)) => {
                let own_permit = permit.is_some();
                // Recorded first, for another copy of this program waiting on it.
                if let Some(demand) = &demand {
                    crate::scheduler::record_compiler_memory(demand, &status);
                }
                drop(permit);
                if let Some(demand) = &demand {
                    crate::scheduler::record_compiler_cpu(demand, &status, run, own_permit);
                }
                if let Some(objects) = objects {
                    objects.remove_superseded(&status);
                }
                let state_kept = incremental_directory.as_deref().is_some_and(|directory| {
                    let forgotten = crate::rustc::forget_bypassed_state_that_hides_a_file(
                        directory,
                        described,
                        status.success(),
                    );
                    if let Err(error) = &forgotten {
                        report_shim_error(&format!("compilation result was refused: {error:#}"));
                    }
                    forgotten.is_err()
                });
                record_transparent_compilation(
                    incremental_flag.is_some(),
                    incremental_state,
                    crate_name.as_deref(),
                    described,
                    duration_ns(started.elapsed()),
                );
                if state_kept && status.success() {
                    exit_code = 1;
                }
                // ExitProcess skips Rust destructors, including the timer.
                crate::phase_timing::finish();
                // SAFETY: This process is only a transparent compiler wrapper.
                // ExitProcess is required to preserve Windows exception codes,
                // which cannot be represented by stable Rust's ExitCode API.
                unsafe { windows_sys::Win32::System::Threading::ExitProcess(exit_code) }
            }
            Err(error) => {
                report_shim_error(&format!("the rustc shim failed to execute rustc: {error}"));
                ExitCode::from(1)
            }
        }
    }
}

/// Record a compilation the transparent wrapper ran without the cache, and
/// whether mbx gave it private incremental state and where that came from.
/// Both platforms report it the same way, so their session rows match.
fn record_transparent_compilation(
    incremental: bool,
    incremental_state: Option<mbx_cache_core::IncrementalState>,
    crate_name: Option<&str>,
    arguments: &[OsString],
    duration_ns: u64,
) {
    record_compiler_invocation_with_metadata(
        if incremental {
            "incremental-bypass"
        } else {
            "bypass"
        },
        crate_name,
        duration_ns,
        None,
        Some(mbx_cache_core::CompileMetadata {
            unit_kind: crate_name
                .and_then(|name| crate::rustc::compiler_unit_kind(arguments, name)),
            incremental_state,
            ..Default::default()
        }),
    );
}

/// Avoid object cleanup when a wrapper can report success without compiling.
fn object_snapshot_for_transparent_compile(
    wrapped: bool,
    described: &[OsString],
    working_dir: &Path,
) -> Option<crate::object_cleanup::ObjectSnapshot> {
    if wrapped {
        return None;
    }
    crate::object_cleanup::ObjectSnapshot::before_compiling(described, working_dir)
}

/// Whether a bypassed invocation will run a linker.
///
/// Read off the raw arguments because there is no parsed invocation here:
/// this is the path a compilation takes when the cache could not model it,
/// and a link mbx cannot describe exactly -- an unidentifiable linker, a
/// native library, a flag that would embed this checkout -- still lands here.
/// They are also the compilations that run a machine out of memory, so the
/// scheduler has to recognize one without the parser's help.
///
/// A test harness links a program whatever its crate type says, which is why
/// `--test` counts on its own -- but only once the emit says a linker runs at
/// all. `cargo check` and `clippy --all-targets` compile those very same
/// binary and test targets with `--emit=metadata`, and charging a check the
/// link weight would make the cheapest stage the heaviest thing queued.
fn links_natively(arguments: &[OsString]) -> bool {
    let mut produces_program = false;
    // No `--emit` at all is rustc's default, which is `link`. Cargo always
    // passes one; something driving rustc by hand may not.
    let mut emits_link = true;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        if argument == "--test" {
            produces_program = true;
        }
        let kinds = if argument == "--crate-type" {
            arguments.next().and_then(|kinds| kinds.to_str())
        } else {
            argument.strip_prefix("--crate-type=")
        };
        // rustc accepts them comma-separated, and any one of them links.
        if kinds.is_some_and(|kinds| {
            kinds.split(',').any(|kind| {
                matches!(
                    kind,
                    "bin" | "cdylib" | "dylib" | "proc-macro" | "staticlib"
                )
            })
        }) {
            produces_program = true;
        }
        let emits = if argument == "--emit" {
            arguments.next().and_then(|emits| emits.to_str())
        } else {
            argument.strip_prefix("--emit=")
        };
        if let Some(emits) = emits {
            // Each kind may carry a path of its own, as `link=/some/where`.
            emits_link = emits
                .split(',')
                .any(|emit| emit.split('=').next() == Some("link"));
        }
    }
    produces_program && emits_link
}

pub(crate) fn crate_name_argument(arguments: &[OsString]) -> Option<String> {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--crate-name" {
            return arguments
                .next()
                .and_then(|name| name.to_str())
                .map(str::to_string);
        }
        if let Some(argument) = argument.to_str()
            && let Some(name) = argument.strip_prefix("--crate-name=")
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Whether this rustc invocation compiles a Cargo build script named
/// `crate_name`.
///
/// A `[[bin]]` target can share a build script's crate name, but Cargo sets
/// `CARGO_BIN_NAME` for every binary target and never for a build script.
pub(crate) fn is_cargo_build_script(crate_name: &str) -> bool {
    mbx_cache_rustc::is_build_script_crate_name(crate_name)
        && std::env::var_os("CARGO_BIN_NAME").is_none()
}

/// Whether every `--crate-type` rustc was given is `bin`, as Cargo gives a
/// build script. A library can share a build script's crate name, but never
/// its crate type.
pub(crate) fn compiles_only_a_binary(arguments: &[OsString]) -> bool {
    let mut types = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let value = if argument == "--crate-type" {
            arguments.next().and_then(|value| value.to_str())
        } else {
            argument
                .to_str()
                .and_then(|argument| argument.strip_prefix("--crate-type="))
        };
        if let Some(value) = value {
            types.extend(value.split(','));
        }
    }
    !types.is_empty() && types.iter().all(|kind| *kind == "bin")
}

/// Whether rustc is asked for a native library output that mbx cannot cache:
/// a `staticlib`, `cdylib`, or `dylib`, possibly beside an `rlib`.
pub(crate) fn compiles_an_uncacheable_library(arguments: &[OsString]) -> bool {
    let mut types = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let value = if argument == "--crate-type" {
            arguments.next().and_then(|value| value.to_str())
        } else {
            argument
                .to_str()
                .and_then(|argument| argument.strip_prefix("--crate-type="))
        };
        if let Some(value) = value {
            types.extend(value.split(','));
        }
    }
    types
        .iter()
        .all(|kind| matches!(*kind, "lib" | "rlib" | "staticlib" | "cdylib" | "dylib"))
        && types
            .iter()
            .any(|kind| matches!(*kind, "staticlib" | "cdylib" | "dylib"))
}

/// Whether the shim should verify cached results against a real compilation.
///
/// An empty value or `0` is off, matching how the configuration reads it, so
/// that an explicit disable cannot be mistaken for an enable.
pub(crate) fn verify_requested() -> bool {
    verification::requested()
}

/// The session file-digest ledger, answered by the cache agent.
///
/// Both directions are best-effort: a lookup that cannot reach the agent
/// reports misses and the caller hashes as it always did, and a record that
/// fails is dropped -- the ledger is a shortcut, never a dependency.
struct AgentFileDigestCache;

impl FileDigestCache for AgentFileDigestCache {
    fn resolve(
        &self,
        scope: FileDigestScope,
        files: &[FileIdentity],
    ) -> Vec<mbx_cache_core::FileDigestResolution> {
        if files.is_empty() {
            return Vec::new();
        }
        let response = request_agent(&[AgentRequest::ResolveFileDigests {
            scope,
            files: files.to_vec(),
        }]);
        match response.map(|responses| responses.into_iter().next()) {
            Ok(Some(AgentResponse::FileDigestsResolved { resolutions }))
                if resolutions.len() == files.len() =>
            {
                resolutions
            }
            _ => vec![mbx_cache_core::FileDigestResolution::Unresolved; files.len()],
        }
    }

    fn find(&self, scope: FileDigestScope, files: &[FileIdentity]) -> Vec<Option<CacheDigest>> {
        if files.is_empty() {
            return Vec::new();
        }
        let response = request_agent(&[AgentRequest::FindFileDigests {
            scope,
            files: files.to_vec(),
        }]);
        match response.map(|responses| responses.into_iter().next()) {
            Ok(Some(AgentResponse::FileDigests { digests })) if digests.len() == files.len() => {
                digests
            }
            _ => vec![None; files.len()],
        }
    }

    fn record(&self, scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
        if entries.is_empty() {
            return;
        }
        let _ = request_agent(&[AgentRequest::RecordFileDigests { scope, entries }]);
    }
}

/// The file-digest ledger this shim may consult, or none under verification.
///
/// Verification exists to qualify the whole cached path end to end, so it
/// rehashes every input the way a first encounter would rather than trusting
/// what this same session recorded.
pub(crate) fn file_digest_cache() -> &'static dyn FileDigestCache {
    if verify_requested() {
        &NoFileDigestCache
    } else {
        &AgentFileDigestCache
    }
}

/// Record file digests in the session ledger, best-effort.
pub(crate) fn record_file_digests(scope: FileDigestScope, entries: Vec<RecordedFileDigest>) {
    if !verify_requested() {
        AgentFileDigestCache.record(scope, entries);
    }
}

/// Whether this build may cache natively linked programs.
///
/// Restricted to platforms whose linker mbx knows how to identify: a host it
/// cannot describe would otherwise key a link as though the linker did not
/// matter.
pub fn cache_links_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

/// Whether the shim may cache a natively linked program.
///
/// Unset means on, which is the one place this differs from verify mode: a
/// shim installed by `mbx setup` is driven by plain cargo, with no session to
/// have written the variable, and reading absence as "off" there would leave
/// the persistent wrapper on a default nobody chose. A session always states
/// the answer explicitly, so `MBX_CACHE_LINKS=0` still turns it off for both.
///
/// The platform is checked here rather than trusted from whoever set the
/// variable, for the same reason: the standalone shim has no session to have
/// applied the gate.
pub(crate) fn cache_links_requested() -> bool {
    cache_links_supported()
        && std::env::var_os(CACHE_LINKS_ENV).is_none_or(|value| !value.is_empty() && value != "0")
}

/// Whether a restore may hard link the store's object into the target
/// directory when the filesystem cannot clone it. Read the same way as verify
/// mode, except that an absent value means yes: a shim started outside a
/// session still restores, and a copy is the slower answer, not the safer one.
pub(crate) fn restore_hardlink_requested() -> bool {
    std::env::var_os(RESTORE_HARDLINK_ENV).is_none_or(|value| !value.is_empty() && value != "0")
}

/// Whether a fresh rustc output may be stored by hard link when the
/// filesystem cannot clone it. Off when unset: a shim started outside a
/// session, under a persistent wrapper, has no resolved setting, and a copy
/// leaves the output as plain Cargo would.
pub(crate) fn store_hardlink_requested() -> bool {
    std::env::var_os(STORE_HARDLINK_ENV).is_some_and(|value| value == "1")
}

/// Whether the shim may make a compilation independent of its `OUT_DIR` so two
/// checkouts can share it. Read the same way as verify mode.
pub(crate) fn share_out_dir_requested() -> bool {
    std::env::var_os(SHARE_OUT_DIR_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether the shim may keep the checkout out of what rustc records, so a
/// crate rebuilt in a second checkout matches the first. Read the same way as
/// verify mode.
pub(crate) fn share_workspace_root_requested() -> bool {
    std::env::var_os(SHARE_WORKSPACE_ROOT_ENV)
        .is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether this shim was started by the project's own `rustc-wrapper` (see
/// `wrap_existing_wrapper`), so a compilation stays on this machine.
pub(crate) fn inside_project_wrapper() -> bool {
    std::env::var_os(INSIDE_PROJECT_WRAPPER_ENV).is_some_and(|value| value == "1")
}

/// Whether the shim forwards the compiler's output as it arrives. Unlike the
/// other switches this is on when unset: a shim running outside a session
/// should behave like a released build, not like a diagnosis of one.
pub(crate) fn forward_compiler_notifications_requested() -> bool {
    std::env::var_os(FORWARD_COMPILER_NOTIFICATIONS_ENV)
        .is_none_or(|value| value.is_empty() || value != "0")
}

/// Whether the shim may compile a churning crate with its own incremental
/// state instead of publishing it. Read the same way as verify mode.
pub(crate) fn learned_incremental_requested() -> bool {
    std::env::var_os(LEARNED_INCREMENTAL_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether the session opted into private workspace state from the first compilation.
pub(crate) fn eager_incremental_requested() -> bool {
    std::env::var_os(EAGER_INCREMENTAL_ENV).is_some_and(|value| value == "1")
}

/// Whether the build carries incremental state inside cached results: an
/// eligible eager unit is looked up under a key of its own before it compiles
/// with private state, starts from the state the previous result carried when
/// it has none, and stores what it compiled with that state attached. Only
/// meaningful in eager mode.
pub(crate) fn shared_incremental_requested() -> bool {
    std::env::var_os(SHARED_INCREMENTAL_ENV).is_some_and(|value| value == "1")
}

/// Whether carried state is compiled with its working directory remapped, so a
/// checkout at another path can use it. With [`shared_incremental_requested`]
/// every compile of a workspace unit carries state; with
/// [`baseline_incremental_requested`] only an unedited one does.
pub(crate) fn shared_incremental_any_path_requested() -> bool {
    std::env::var_os(SHARED_INCREMENTAL_ANY_PATH_ENV).is_some_and(|value| value == "1")
}

/// Whether a learned build compiles a workspace unit with private state from
/// its first compilation and stores that result, so the unit's first edit
/// finds state to start from. Nothing is packed or fetched, unless
/// [`shared_incremental_any_path_requested`]: the stored result is the outputs
/// alone, under the key a result compiled with state has. An edited unit stays
/// private, as learned reuse keeps it.
pub(crate) fn baseline_incremental_requested() -> bool {
    std::env::var_os(BASELINE_INCREMENTAL_ENV).is_some_and(|value| {
        value == "1" || (value == "primary" && std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some())
    })
}

/// Whether a build sharing incremental state packs the state it compiles,
/// as [`crate::policy::packs_incremental_state`] decided for the session.
pub(crate) fn incremental_state_packing_requested() -> bool {
    std::env::var_os(PACK_INCREMENTAL_ENV).is_none_or(|value| value != "0")
}

/// The resolved aggregate incremental budget, forwarded by the session.
/// A standalone shim without a budget applies no backstop.
pub(crate) fn incremental_budget() -> Option<u64> {
    std::env::var(INCREMENTAL_BUDGET_ENV)
        .ok()
        .and_then(|value| {
            crate::config::parse_optional_byte_size(&value)
                .ok()
                .flatten()
        })
}

/// Tell the session that this compilation was not cacheable.
///
/// Bypasses never reach the agent otherwise, so without this they are invisible
/// outside a debug build. Reported by reason kind rather than message, since
/// several reasons carry a path or a flag.
/// Whether the cache declined this compilation only because of what its
/// native link reads or embeds. rustc's front end and code generation are
/// those of a unit the cache could have keyed, so private incremental state
/// serves it as well as any other workspace crate; only its result stays out
/// of the store.
fn bypassed_only_for_its_link(error: &jdx_err::Report) -> bool {
    use mbx_cache_rustc::BypassReason::*;
    matches!(
        error.downcast_ref::<mbx_cache_rustc::BypassReason>(),
        Some(
            UnportableNativeLink(_)
                | UnmodeledLinkArgument(_)
                | NativeLibrary(_)
                | MissingNativeLibrary(_)
                | CustomTargetNativeLibrary(_)
        )
    )
}

fn record_bypass(error: &jdx_err::Report) {
    let reason = error.downcast_ref::<mbx_cache_rustc::BypassReason>();
    let kind = reason.map_or("other", mbx_cache_rustc::BypassReason::kind);
    append_bypass_log(
        None,
        kind,
        error,
        reason.and_then(mbx_cache_rustc::BypassReason::remediation),
    );
    // A shim running outside a session has nowhere to report, which is fine.
    // Sent before the compiler runs, so an interrupted compilation is still
    // reported. The shim's connection to the agent lasts as long as the shim,
    // so the compile time recorded afterwards arrives on the same connection,
    // where the agent pairs it with this reason.
    let diagnostic = bypass_diagnostic(
        expected_rustc_bypass(reason),
        &format!("rustc cache bypassed: {error:#}"),
    );
    let _ = request_agent(&[AgentRequest::RecordBypass { kind: kind.into() }, diagnostic]);
}

/// Tell the session that a C or C++ compilation was not cacheable.
///
/// Kinds are prefixed so that a reason the two adapters share by name, such as
/// an unmodeled flag, does not merge into one statistic covering both.
fn record_cc_bypass(error: &jdx_err::Report) {
    let reason = error.downcast_ref::<mbx_cache_cc::CcBypassReason>();
    let kind = reason.map_or_else(
        || "cc-other".to_string(),
        |reason| format!("cc-{}", reason.kind()),
    );
    append_bypass_log(
        None,
        &kind,
        error,
        reason.and_then(mbx_cache_cc::CcBypassReason::remediation),
    );
    // A shim running outside a session has nowhere to report, which is fine.
    let diagnostic = bypass_diagnostic(
        expected_cc_bypass(reason),
        &format!("cc cache bypassed: {error:#}"),
    );
    let _ = request_agent(&[AgentRequest::RecordBypass { kind }, diagnostic]);
}

/// `agent`, keeping `gc.store_reserve_size` free on the store's disk.
pub(crate) fn with_store_reserve(agent: CacheAgent, config: &Config) -> CacheAgent {
    match config.gc.store_reserve {
        Some(bytes) => agent.with_space_reserve(mbx_cache_core::SpaceReserve::new(
            bytes,
            |path: &std::path::Path| crate::util::disk_space(path).map(|space| space.available),
        )),
        None => agent,
    }
}

/// Whether `error` is the store declining an object to keep its free-space
/// reserve. The agent already warned about that once for the whole build, so
/// a shim says no more than a debug line about the result it cost.
pub(crate) fn is_space_refusal(error: &jdx_err::Report) -> bool {
    format!("{error:#}").contains(mbx_cache_core::STORE_SPACE_REFUSED_MESSAGE)
}

/// Report a result that was not stored: a warning, unless the store skipped
/// it to keep its free-space reserve.
pub(crate) fn report_unstored(what: &str, error: &jdx_err::Report) {
    let message = format!("{what} was not stored: {error:#}");
    if is_space_refusal(error) {
        report_shim_debug(&message);
    } else {
        report_shim_warning(&message);
    }
}

/// A crate that is never cached was only recognized by what it compiled from.
/// `mbx explain` lists it like any bypass. The compilation already has an
/// outcome, so no second one is counted.
pub(crate) fn report_never_stored(unit: &str, reason: &mbx_cache_rustc::BypassReason) {
    let error = jdx_err::err!("{reason}");
    append_bypass_log(Some(unit), reason.kind(), &error, reason.remediation());
    report_shim_debug(&format!("result was not stored: {reason}"));
}

/// A compiler succeeded but its result could not be cached. Do not count a
/// second outcome: this invocation already recorded its compilation outcome.
pub(crate) fn report_cc_publication_failure(unit: &str, error: &jdx_err::Report) {
    let reason = error.downcast_ref::<mbx_cache_cc::CcBypassReason>();
    let kind = reason.map_or_else(
        || "cc-other".to_string(),
        |reason| format!("cc-{}", reason.kind()),
    );
    append_bypass_log(
        Some(unit),
        &kind,
        error,
        reason.and_then(mbx_cache_cc::CcBypassReason::remediation),
    );
    let diagnostic = bypass_diagnostic(
        expected_cc_bypass(reason) || is_space_refusal(error),
        &format!(
            "cc result was not published for {}: {error:#}",
            unit.escape_default()
        ),
    );
    let _ = request_agent(&[diagnostic]);
}

/// Only known routine decisions are downgraded: adapter errors also include
/// failed reads and invalid state, which must retain warning severity.
fn expected_rustc_bypass(reason: Option<&mbx_cache_rustc::BypassReason>) -> bool {
    use mbx_cache_rustc::BypassReason::*;
    matches!(
        reason,
        Some(
            CompilerQuery
                | UnknownFlag(_)
                | UnknownCodegenOption(_)
                | StandardInput
                | Incremental
                | UnsupportedCrateType(_)
                | UnsupportedEmit(_)
                | NoCacheableOutput
                | NoDepInfo
                | NativeLibrary(_)
                | MissingNativeLibrary(_)
                | CustomTargetNativeLibrary(_)
                | UnportableNativeLink(_)
                | UnmodeledLinkArgument(_)
                | UnsupportedSearchPath(_)
                | UnmappedAbsolutePath(_)
                | NonUtf8Argument { .. }
                | NonUtf8Path(_)
                | SplitOutputDirectories
                | ImplicitEmitWithOutputFile(_)
                | AmbiguousOutputName(_)
                | BuildScriptInputOverlapsOutputs(_)
                | BuildScriptDeclarationsPending(_)
                | AssembledFile(_)
        )
    )
}

fn expected_cc_bypass(reason: Option<&mbx_cache_cc::CcBypassReason>) -> bool {
    use mbx_cache_cc::CcBypassReason::*;
    matches!(
        reason,
        Some(
            CompilerQuery
                | NotACompile
                | MissingOutput
                | UnknownFlag(_)
                | ResponseFile(_)
                | NonObjectOutput(_)
                | StandardInput
                | UnsupportedLanguage(_)
                | CallerDependencyFlags(_)
                | PrecompiledHeader(_)
                | CoverageInstrumentation(_)
                | SplitDebugOutput(_)
                | SaveTemps(_)
                | ToolPassthrough(_)
                | Plugin(_)
                | UnportableOutput(_)
                | PathSpecificStorageDisabled
                | SearchPathModifiedDuringCompilation(_)
                | SysrootRelativeDirectory(_)
                | LocalCpuTarget(_)
                | UnsupportedCompilerDriver(_)
                | UnsupportedEnvironment(_)
                | EmbeddedTimestampMacro(_)
                | AssemblerInputDirective(_)
                | TooManyInputs
                | UnmappedAbsolutePath(_)
                | NonUtf8Argument { .. }
                | NonUtf8Path(_)
        )
    )
}

/// Known routine bypass reasons describe conservative decisions. Other
/// errors represent failed cache paths even when the compiler can recover.
fn bypass_diagnostic(expected: bool, message: &str) -> AgentRequest {
    let message = diagnostics::diagnostic_message(message);
    if expected {
        AgentRequest::RecordDebug {
            target: module_path!().into(),
            message,
        }
    } else {
        AgentRequest::RecordWarning { message }
    }
}

/// Record a compilation the cache had no key to look up with.
pub(crate) fn record_unconsulted() {
    // A shim running outside a session has nowhere to report, which is fine.
    let _ = request_agent(&[AgentRequest::RecordUnconsulted]);
}

pub(crate) fn record_compiler_invocation(
    outcome: &str,
    crate_name: Option<&str>,
    duration_ns: u64,
) {
    record_compiler_invocation_with_diagnostic(outcome, crate_name, duration_ns, None);
}

pub(crate) fn record_compiler_invocation_with_diagnostic(
    outcome: &str,
    crate_name: Option<&str>,
    duration_ns: u64,
    diagnostic: Option<mbx_cache_core::ActionDiagnostic>,
) {
    record_compiler_invocation_with_metadata(outcome, crate_name, duration_ns, diagnostic, None);
}

pub(crate) fn record_compiler_invocation_with_metadata(
    outcome: &str,
    crate_name: Option<&str>,
    duration_ns: u64,
    diagnostic: Option<mbx_cache_core::ActionDiagnostic>,
    metadata: Option<mbx_cache_core::CompileMetadata>,
) {
    let mut requests = Vec::new();
    if let Some(diagnostic) = diagnostic
        && let Some(request) = action_diagnostic_request(outcome, crate_name, diagnostic)
    {
        requests.push(request);
    }
    requests.extend(unit_outcome_requests(outcome, crate_name));
    requests.push(AgentRequest::RecordCompilerInvocation {
        outcome: outcome.into(),
        crate_name: crate_name.map(str::to_string),
        duration_ns,
        metadata,
    });
    let _ = request_agent(&requests);
}

/// Use Cargo's output fingerprint, not a crate name shared by package versions.
/// The reserved debug envelope keeps the public v6 request enum unchanged.
pub(crate) fn unit_outcome_requests(outcome: &str, crate_name: Option<&str>) -> Vec<AgentRequest> {
    let Some(crate_name) = crate_name else {
        return Vec::new();
    };
    let arguments: Vec<_> = std::env::args_os()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    let fingerprint = compiler_unit_key(crate_name, arguments.iter().cloned());
    let uplifted = std::env::var_os("CARGO_MANIFEST_PATH").and_then(|manifest| {
        compiler_uplifted_unit_key(crate_name, Path::new(&manifest), &arguments)
    });
    fingerprint
        .into_iter()
        .chain(uplifted)
        .filter_map(|unit| {
            Some(AgentRequest::RecordDebug {
                target: "mbx::unit-outcome".into(),
                message: serde_json::to_string(&(unit, outcome)).ok()?,
            })
        })
        .collect()
}

/// Cargo can report only an uplifted executable/library, without its hash.
/// Scope this fallback to the package manifest, target and output directory;
/// never infer an outcome from a crate name alone. If Cargo reuses an uplifted
/// path for multiple configurations, the collected outcomes remain mixed.
pub(crate) fn uplifted_unit_key(
    manifest: &Path,
    directory: &Path,
    crate_name: &str,
    mut crate_types: Vec<String>,
) -> Option<String> {
    let directory = if directory.file_name()? == "deps" {
        directory.parent()?
    } else {
        directory
    };
    crate_types.sort();
    crate_types.dedup();
    if crate_types.is_empty() {
        return None;
    }
    let identity = serde_json::to_vec(&(
        manifest
            .canonicalize()
            .unwrap_or_else(|_| manifest.to_path_buf()),
        directory
            .canonicalize()
            .unwrap_or_else(|_| directory.to_path_buf()),
        crate_name.replace('-', "_"),
        crate_types,
    ))
    .ok()?;
    Some(format!("uplifted:{}", CacheDigest::blake3(&identity).hash))
}

pub(crate) fn compiler_uplifted_unit_key(
    crate_name: &str,
    manifest: &Path,
    arguments: &[String],
) -> Option<String> {
    // Test artifacts retain hashes and can share a target name with a normal
    // build. Do not add them to the normal target's uplifted alias.
    if arguments.iter().any(|argument| argument == "--test") {
        return None;
    }
    let mut directory = None;
    let mut crate_types = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        if matches!(flag, "--out-dir" | "--crate-type") {
            let value = inline.or_else(|| arguments.next().map(String::as_str))?;
            if flag == "--out-dir" {
                directory = Some(PathBuf::from(value));
            } else {
                crate_types.extend(value.split(',').map(str::to_string));
            }
        }
    }
    uplifted_unit_key(manifest, &directory?, crate_name, crate_types)
}

pub(crate) fn compiler_unit_key(
    crate_name: &str,
    arguments: impl IntoIterator<Item = String>,
) -> Option<String> {
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let option = if argument == "-C" {
            arguments.next()?
        } else if let Some(option) = argument.strip_prefix("-C") {
            option.to_string()
        } else {
            continue;
        };
        if let Some(hash) = option.strip_prefix("extra-filename=-")
            && (8..=64).contains(&hash.len())
            && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Some(format!("{crate_name}:{hash}"));
        }
    }
    None
}

const ACTION_DIAGNOSTIC_PREFIX: &str = "@mbx-action-diagnostic\t";

#[derive(Serialize)]
struct ActionDiagnosticEnvelope<'a> {
    outcome: &'a str,
    crate_name: Option<&'a str>,
    diagnostic: ActionDiagnostic,
}

pub(crate) fn action_diagnostic_request(
    outcome: &str,
    crate_name: Option<&str>,
    diagnostic: ActionDiagnostic,
) -> Option<AgentRequest> {
    // Keep diagnostics on the v6 wire without adding fields to the public,
    // exhaustively matchable AgentRequest variants. The agent recognizes this
    // reserved warning envelope and does not surface it as a user warning.
    let payload = serde_json::to_string(&ActionDiagnosticEnvelope {
        outcome,
        crate_name,
        diagnostic,
    })
    .ok()?;
    Some(AgentRequest::RecordWarning {
        message: format!("{ACTION_DIAGNOSTIC_PREFIX}{payload}"),
    })
}

/// Append the full reason to `MBX_BYPASS_LOG`, when one is configured.
///
/// The aggregate counts say which kinds dominate; this says exactly which flag
/// or path caused each one. It exists because stderr cannot be relied on:
/// cargo swallows the output of its own probe invocations, so some bypasses are
/// invisible there.
fn append_bypass_log(
    unit: Option<&str>,
    kind: &str,
    error: &jdx_err::Report,
    remediation: Option<&str>,
) {
    let Some(path) = std::env::var_os(BYPASS_LOG_ENV).filter(|path| !path.is_empty()) else {
        return;
    };
    // O_APPEND places each write at the end of the file, so one write per
    // record is what keeps parallel shims from splicing their lines together.
    // Records are a single short line for that reason: a write the kernel had
    // to break up could still interleave, and nothing here can prevent it.
    let suffix = remediation.map_or_else(String::new, |text| format!("\t{text}"));
    let unit = unit.map_or_else(String::new, |unit| {
        format!("\tunit={}", unit.escape_default())
    });
    let line = format!("{kind}\t{error:#}{suffix}{unit}\n");
    if let Err(problem) = append_line(&path, &line) {
        // Say so once. This runs per compilation and a destination that cannot
        // be written now will fail for every later record too, so warning each
        // time would bury the build in identical lines. Without this the
        // requested log is simply absent, with nothing explaining why.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "mbx[warning]: {BYPASS_LOG_ENV} was not written ({}): {problem}",
                Path::new(&path).display()
            );
        });
    }
}

/// Record a cacheability problem that prevents compiler invocations from ever
/// reaching a shim. It is separate from bypasses because there is no observed
/// compilation to count.
fn append_cacheability_observation(
    environment: &BTreeMap<String, String>,
    kind: &str,
    detail: &str,
) {
    let Some(path) = environment
        .get(BYPASS_LOG_ENV)
        .filter(|path| !path.is_empty())
    else {
        return;
    };
    let line = format!("@observation\t{kind}\t{detail}\n");
    if let Err(problem) = append_line(OsStr::new(path), &line) {
        debug!("cacheability observation was not recorded: {problem}");
    }
}

fn append_line(path: &OsStr, line: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

pub(crate) fn request_agent(requests: &[AgentRequest]) -> Result<Vec<AgentResponse>> {
    let _phase = requests
        .first()
        .and_then(|request| match request {
            AgentRequest::FindActionResult { .. } | AgentRequest::FindActionPrediction { .. } => {
                Some("lookup")
            }
            AgentRequest::FindBlobs { .. } => Some("blob_transfer"),
            AgentRequest::JoinActionPromise { .. } => Some("flight_wait"),
            AgentRequest::ResolveFileDigests { .. } | AgentRequest::FindFileDigests { .. } => {
                Some("key")
            }
            _ => None,
        })
        .map(crate::phase_timing::phase);

    match session_socket() {
        Some(socket) => request_agent_at(&socket, requests),
        None => request_standalone_agent(requests),
    }
}

/// The session socket a shim should ask, if a session named one.
///
/// An empty value means the same as an absent one: there is no session to
/// reach. Everything that asks whether this process has a session has to
/// agree on that, because the alternatives are not equivalent for a cc shim
/// -- a standalone agent runs in the shim itself and writes to the stderr the
/// compiler owns, which is what [`report_shim_warning`] exists to avoid.
fn session_socket() -> Option<OsString> {
    std::env::var_os(SOCKET_ENV).filter(|socket| !socket.is_empty())
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
