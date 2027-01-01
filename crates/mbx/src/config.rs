//! Configuration, resolved from environment variables over optional files.
//!
//! Precedence is environment, then the workspace policy, then the platform
//! configuration file, then defaults.

use crate::util::parse_duration;
use bytesize::ByteSize;
use jdx_err::{Context, Result, bail};
pub(crate) use mbx_cache_cargo::config_file_path;
use mbx_cache_core::{
    DEFAULT_S3_COMPRESSION_LEVEL, MAX_S3_COMPRESSION_LEVEL, MIN_S3_COMPRESSION_LEVEL,
    RemoteCacheMode, S3Compression, S3ConditionalWrites, validate_s3_compression_level,
};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use usage_config::{EnvLayer, FileLayer, FileScope, Layers};

const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_HTTP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_HTTP_READ_STALL_BUDGET: Duration = Duration::from_secs(90);
const DEFAULT_HTTP_WRITE_STALL_BUDGET: Duration = Duration::from_secs(30);
const DEFAULT_HTTP_RETRIES: i64 = 3;
const DEFAULT_GC_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Free space a store write leaves on the cache disk unless `gc.store_reserve_size`
/// says otherwise.
const DEFAULT_STORE_RESERVE: u64 = 2 * 1024 * 1024 * 1024;
/// How long a managed target directory may sit unused before collection.
const DEFAULT_TARGET_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How many builds of each executable a managed target keeps.
const DEFAULT_MAX_EXECUTABLE_BUILDS: usize = 1;

const GIB: u64 = 1024 * 1024 * 1024;

/// The largest the action-store budget nobody configured will grow to.
const MAX_STORE_BUDGET: u64 = 500 * GIB;

/// The largest the managed-target budget nobody configured will grow to.
const MAX_TARGET_BUDGET: u64 = 100 * GIB;
/// The largest learned-incremental budget nobody configured will grow to.
const MAX_INCREMENTAL_BUDGET: u64 = 100 * GIB;

/// Scaled budgets are rounded down to a multiple of this.
///
/// 5% of a disk is a number like 16.65GiB, which reads like a measurement
/// rather than a decision. Rounding down to whole increments makes the budget
/// mbx reports back look like something chosen on purpose, and never rounds a
/// budget up past the share it was allowed.
const BUDGET_INCREMENT: u64 = 5 * GIB;

/// A default budget as a share of the disk, bounded at both ends.
///
/// A budget nobody configured should be generous on a large disk and modest on
/// a small one, but neither unbounded nor uselessly tiny: the floor keeps a
/// small disk from a cache too small to hit in. Sizes are stated in IEC units
/// so they read the way `mbx gc` reports them back.
#[derive(Debug, Clone, Copy)]
struct ScaledBudget {
    /// Percent of the whole disk.
    percent: u64,
    floor: u64,
    ceiling: u64,
    /// Used when the disk cannot be measured. Guessing a disk size would be
    /// worse: this is the budget mbx shipped with before it scaled them.
    fallback: u64,
}

const STORE_BUDGET: ScaledBudget = ScaledBudget {
    percent: 5,
    floor: 5 * GIB,
    ceiling: MAX_STORE_BUDGET,
    fallback: 20 * GIB,
};

/// Twice the store's share: target directories hold the linked outputs of every
/// live checkout, and they are what fills a disk in practice.
const TARGET_BUDGET: ScaledBudget = ScaledBudget {
    percent: 10,
    floor: 10 * GIB,
    ceiling: MAX_TARGET_BUDGET,
    fallback: 30 * GIB,
};

/// Private incremental state is valuable to active edit loops but is not
/// shared, so it gets the action store's disk share with a larger floor.
const INCREMENTAL_BUDGET: ScaledBudget = ScaledBudget {
    percent: 5,
    floor: 10 * GIB,
    ceiling: MAX_INCREMENTAL_BUDGET,
    fallback: 20 * GIB,
};

/// Inputs other machines sent a build server cost only a transfer to replace,
/// so they get a small share: enough for the sources and dependency metadata of
/// the workspaces a server builds for, not a second copy of the cache.
const BUILD_SERVER_BUDGET: ScaledBudget = ScaledBudget {
    percent: 5,
    floor: 5 * GIB,
    ceiling: 50 * GIB,
    fallback: 20 * GIB,
};

/// How much free space a sweep keeps on the disks it collects, unless
/// configured: a tenth of a small disk, but never so much of a large one that
/// hundreds of gigabytes of free space would still count as running out.
const MIN_FREE: ScaledBudget = ScaledBudget {
    percent: 10,
    floor: 5 * GIB,
    ceiling: 50 * GIB,
    // Never consulted: the threshold is only resolved against a disk that was
    // just measured, and a disk that cannot be measured cannot be short either.
    fallback: 5 * GIB,
};

/// The largest part of a disk the default free-space minimum asks for, as a
/// divisor of its size.
///
/// The floor above is more than a small cache volume or tmpfs holds at all. A
/// disk can never have more free space than its size, so a minimum at or past
/// that size leaves it short for good, and every sweep then empties the store
/// a build has just filled. A quarter is what the floor already is of a 20 GiB
/// disk, so only disks smaller than that get a lower minimum.
const MIN_FREE_DISK_DIVISOR: u64 = 4;

/// The default `gc.max_growth_size`, as a divisor of the action-store budget.
///
/// The budgets are what collection aims for, so what the cache may add to its
/// disks between two sweeps is sized from one of them. The store's is the one
/// that is always set, and a tenth of it keeps the overshoot small beside it.
const MAX_GROWTH_BUDGET_DIVISOR: u64 = 10;

/// The least the default `gc.max_growth_size` is. One clean build of a large
/// workspace writes a few gigabytes, and a small store budget must not turn
/// each of those into a sweep.
const MAX_GROWTH_FLOOR: u64 = 5 * GIB;

/// `gc.max_growth_size` when it is not set, for a store budget of `max_bytes`.
fn default_max_growth(max_bytes: u64) -> u64 {
    (max_bytes / MAX_GROWTH_BUDGET_DIVISOR).max(MAX_GROWTH_FLOOR)
}

impl ScaledBudget {
    fn resolve(self, disk_total_bytes: Option<u64>) -> u64 {
        let Some(total) = disk_total_bytes.filter(|total| *total > 0) else {
            return self.fallback;
        };
        let share = (total / 100).saturating_mul(self.percent);
        // Floors and the ceiling are whole increments themselves, so clamping
        // cannot reintroduce a ragged number.
        let whole = share - (share % BUDGET_INCREMENT);
        whole.clamp(self.floor, self.ceiling)
    }
}

/// Share of physical memory the compile scheduler budgets by default.
///
/// Deliberately less than the whole machine: the editor, the browser, and the
/// page cache are spending memory the budget cannot see, and a budget equal to
/// physical RAM would schedule compilations into exactly the pressure the
/// scheduler exists to avoid.
const SCHEDULER_MEMORY_PERCENT: u64 = 85;

/// Memory budget used when physical memory cannot be measured.
const SCHEDULER_MEMORY_FALLBACK: u64 = 16 * GIB;

/// The single declaration used to resolve and document mbx configuration.
#[derive(Debug, usage_rs::Config)]
#[usage(file(
    path = "<config directory>/mbx/config.toml",
    scope = "global",
    format = "toml"
))]
pub(crate) struct RawConfig {
    /// Cache directory, which holds the store and private incremental state.
    ///
    /// Managed targets (`target.root`) and compiler shims (`shims_dir`) live
    /// inside it unless configured elsewhere. NFS is unsupported for local
    /// build storage.
    #[usage(
        env = "MBX_CACHE_DIR",
        default_note = "an `mbx` directory in the platform cache directory, such as `~/.cache/mbx`"
    )]
    cache_dir: Option<PathBuf>,
    /// Directory for the persistent compiler shims.
    ///
    /// Containers that share a cache directory should each use a private,
    /// dedicated local directory that survives builds and contains no real
    /// compilers. A relative path resolves under `cache_dir` and cannot climb
    /// above it with `..` or normalize to an empty path.
    #[usage(env = "MBX_SHIMS_DIR", default_note = "`<cache_dir>/shims`")]
    shims_dir: Option<PathBuf>,
    /// Write a JSON build report to this path.
    #[usage(env = "MBX_STATS_REPORT")]
    stats_report: Option<PathBuf>,
    /// Detail of the build summary printed after a build.
    ///
    /// `auto` prints the explanatory `ci` report in CI and the one-line `short`
    /// summary locally; `short`, `ci`, `full`, and `off` select a fixed style.
    #[usage(
        env = "MBX_SUMMARY",
        default = "auto",
        choices("auto", "off", "short", "ci", "full")
    )]
    summary: String,
    /// Open the terminal warning browser after a successful Cargo build.
    ///
    /// Has no effect when `display` is `plain`.
    #[usage(env = "MBX_PRETTY_INSPECT", default = false)]
    pretty_inspect: bool,
    /// How mbx displays Cargo's output.
    ///
    /// `auto` allows animated output in a terminal. `plain` disables it even
    /// there, including the inline build view and its warning browser, so
    /// `pretty_inspect` has no effect.
    #[usage(env = "MBX_DISPLAY", default = "auto", choices("auto", "plain"))]
    display: String,
    /// Compile and consult the cache, then compare outputs.
    #[usage(env = "MBX_VERIFY", default = false, scope = "env")]
    verify: bool,
    /// Percentage of compilation identities to verify (0–100), selected deterministically.
    #[usage(env = "MBX_VERIFY_SAMPLE_RATE", default = 0)]
    verify_sample_rate: i64,
    /// Let Cargo compile local workspace members incrementally.
    ///
    /// mbx stops forcing `CARGO_INCREMENTAL=0`, so Cargo's profiles decide: by
    /// default, dev builds compile incrementally and release builds do not.
    /// Those compilations bypass the shared cache, crates that depend on them
    /// may miss, and learned incremental reuse turns off. Ignored when `CI` is
    /// `1`, `true`, or `yes`, and while `eager_incremental` is in effect. When
    /// it applies, Cargo still honors a `CARGO_INCREMENTAL` already set in the
    /// environment. This may also be set in workspace `.mbx.toml`; the
    /// environment variable wins.
    #[usage(env = "MBX_INCREMENTAL", default = false)]
    incremental: bool,
    /// Keep private workspace incremental state from the first compilation.
    ///
    /// It applies in CI too, and it overrides `incremental` and learned
    /// incremental reuse. Workspace crates then compile with that state
    /// instead of restoring or publishing shared results, and crates that link
    /// them stay private as well. It follows the same LTO and optimization
    /// limits as `learned_incremental`. The first build can be slower. Ignored
    /// for compilations selected for verification by `MBX_VERIFY` or
    /// `verify_sample_rate`. This may also be set in workspace `.mbx.toml`; the
    /// environment variable wins.
    #[usage(env = "MBX_EAGER_INCREMENTAL", default = false)]
    eager_incremental: bool,
    /// Carry workspace crates' incremental state inside cached results.
    ///
    /// On by default in CI (`CI` or `GITHUB_ACTIONS` set to `1`, `true`, or
    /// `yes`) and off elsewhere; `true` turns it on anywhere and `false` off
    /// anywhere. It turns on `eager_incremental`, with the same limits, and
    /// changes what an eligible crate stores: the result of compiling it
    /// with private state is stored under a key of its own, with the
    /// finished incremental session attached. A later build at the same
    /// workspace path that misses fetches the state of the previous result
    /// and compiles from it. A hit restores the outputs only, and the state is
    /// never downloaded unless a compile needs it. State recorded at another
    /// workspace path is not used. A state that cannot be used never fails the
    /// build. Off under `MBX_VERIFY`. Outside CI, `false` also keeps
    /// `learned_incremental` from compiling a workspace crate with state the
    /// first time, so nothing compiled with state is stored. This may also be
    /// set in workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_SHARED_INCREMENTAL")]
    shared_incremental: Option<bool>,
    /// Let a checkout at another path start from carried incremental state.
    ///
    /// rustc normally discards state compiled in another directory. With this
    /// on, a workspace crate that carries state compiles with
    /// `-Zremap-cwd-prefix=.`, so its state fits any checkout.
    ///
    /// Under `shared_incremental`, which CI turns on, every compile carries
    /// its state. A local build that leaves `shared_incremental` unset carries
    /// only the state of crates it compiles unedited: the first edit in another
    /// checkout starts from the state of the result that checkout restored,
    /// and edits stay private and store nothing. That needs
    /// `learned_incremental`, and `eager_incremental` and
    /// `shared_incremental = false` turn it off.
    ///
    /// On stable and beta, mbx sets `RUSTC_BOOTSTRAP=1` for those rustc
    /// processes only, with language features still refused. Debug info
    /// records `.` as the working directory, so a debugger started outside the
    /// checkout needs a source path mapping. With `share_workspace_root` it
    /// records `${workspace}` instead. rustc also discards state when its
    /// output directory changes, so these compiles are given `--out-dir`
    /// relative to the directory rustc runs in. State does not move between
    /// checkouts when the target directory is outside that directory, or, away
    /// from Apple platforms, with `split-debuginfo=unpacked`, unless the output
    /// path is the same. On Linux, a program with debug info also needs its
    /// target directory on the same filesystem as the cache. Needs rustc 1.100
    /// or newer; it does nothing for
    /// Clippy, for a build that sets
    /// `RUSTC_BOOTSTRAP` itself, or, on stable and beta, for one that passes a
    /// `-Z` flag. Results compiled this way have keys of their own. This may
    /// also be set in workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_SHARED_INCREMENTAL_ANY_PATH", default = false)]
    shared_incremental_any_path: bool,
    /// Read the parts of the compiler a build uses into memory in the background.
    ///
    /// On by default in CI (`CI` or `GITHUB_ACTIONS` set to `1`, `true`, or
    /// `yes`) and off elsewhere; `true` turns it on anywhere and `false` off
    /// anywhere. Linux only. At the start of a build, mbx reads the parts of
    /// the Rust toolchain that earlier builds with the same toolchain used,
    /// so the compiler does not wait on the disk for them. The first build
    /// with a toolchain records which parts it used, under `cache_dir`. It
    /// reads nothing when those parts are already in memory or memory is
    /// short, and it never fails the build. With a remote cache, storing a
    /// new record there is given at most three seconds after the build.
    #[usage(env = "MBX_COMPILER_WARM")]
    compiler_warm: Option<bool>,
    /// Use private incremental state for workspace crates and for crates
    /// whose sources keep changing.
    ///
    /// A workspace crate compiles with state the first time a checkout
    /// compiles it, and that result is stored without the state. From its
    /// first source edit, its outputs and those of crates that link them stay
    /// out of the shared cache. Any other crate keeps state after three
    /// consecutive misses with changed sources. Off in CI (`CI` set to `1`, `true`, or `yes`), while
    /// `incremental` or `eager_incremental` is in effect, and for compilations
    /// selected for verification by `MBX_VERIFY` or `verify_sample_rate`.
    /// Not used for compiles that use LTO or are optimized at any opt-level
    /// above 0 (1, 2, 3, `s`, or `z`), where rustc's incremental local ThinLTO
    /// can produce rlibs that do not link. A profile with `lto = "off"` or
    /// `codegen-units = 1` stays eligible; Cargo's default `lto = false` does
    /// not, except at opt-level 1 on rustc 1.100 and later, which no longer
    /// rewrites the previous session in place.
    #[usage(
        key = "learned_incremental",
        env = "MBX_LEARNED_INCREMENTAL",
        default = true
    )]
    _learned_incremental: bool,
    /// Keep first-build incremental state only for packages selected by Cargo.
    ///
    /// With `learned_incremental`, use this to save disk space when you usually
    /// edit the packages you select with `-p`. The first edit to a workspace
    /// dependency can take longer because rustc has to create its state then.
    /// This does not enable incremental compilation or change eager builds.
    #[usage(env = "MBX_BASELINE_PRIMARY_ONLY", default = false)]
    baseline_primary_only: bool,
    /// Has no effect; seeding from other checkouts was removed.
    #[usage(env = "MBX_SEED_INCREMENTAL", default = true)]
    seed_incremental: bool,
    /// Cap on the per-compilation history one build records, or `"none"`.
    ///
    /// Past the cap, the totals the build reports stay complete but its
    /// per-compilation rows stop, and `mbx explain` says so.
    #[usage(
        key = "events_max_size",
        env = "MBX_EVENTS_MAX_SIZE",
        default = "16MiB"
    )]
    events_max_size: String,
    /// Reuse Rust compilations across checkouts with matching build-script output.
    ///
    /// mbx gives rustc a shared, content-addressed `OUT_DIR` in the cache
    /// directory and remaps generated source paths in Rust and C/C++ debug
    /// information. Disable to preserve Cargo's original `OUT_DIR` and paths.
    /// This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(env = "MBX_SHARE_OUT_DIR", default = true)]
    share_out_dir: bool,
    /// Remap the workspace root so compilations do not record their checkout.
    ///
    /// A crate rebuilt in a second checkout then comes out byte-identical, so
    /// its dependents still share. Source paths in debug information and panic
    /// messages name a placeholder instead. C and C++ that build scripts
    /// compile are mapped too: with `cl.exe` that also rewrites `__FILE__`,
    /// while GCC and Clang leave `__FILE__` alone. This may also be set in
    /// workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_SHARE_WORKSPACE_ROOT", default = false)]
    share_workspace_root: bool,
    /// Restore cached outputs by hard link when the filesystem cannot clone them.
    ///
    /// Filesystems with clone support (APFS, Btrfs, XFS with reflink, ZFS) are
    /// unaffected: they clone either way. On other Unix filesystems, ext4 above
    /// all, this is the difference between a restore that writes nothing and
    /// one that copies every cached byte. On Windows, mbx copies whatever it
    /// cannot clone. A hard-linked output is the store's object, so it is
    /// read-only. mbx unlinks it before a compiler rewrites it, but Cargo run
    /// without mbx in the same target directory can fail with
    /// `output file ... is not writeable`. Disable to give every restored
    /// output a file of its own.
    ///
    /// Only one target directory shares a cached file this way. A link has one
    /// modification time, which a restore sets to now, and Cargo in another
    /// target directory holding the file would take that for a rebuild. So a
    /// restore of an output that a target directory already holds copies it.
    ///
    /// Of rustc's outputs, only libraries and metadata (`.rlib`, `.rmeta`),
    /// proc macros, build scripts, and test and bench harnesses are restored
    /// by link. Binaries, examples, and `cdylib` libraries, which Cargo places
    /// at `target/<profile>/` for a job to run, ship, strip, or patch, are
    /// always restored as writable files of their own.
    #[usage(env = "MBX_RESTORE_HARDLINK", default = true)]
    restore_hardlink: bool,
    /// Machines that compile for this one when all of its own slots are taken.
    ///
    /// Each entry is an SSH destination, as in `["buildbox", "me@10.0.0.2"]`.
    /// None by default. A compilation that would have to wait for a
    /// scheduler slot here is offered to each server in order, and runs on the
    /// first with a slot free there; otherwise it waits here as before. A
    /// build on a machine with free slots never uses a server.
    ///
    /// mbx runs `ssh <server> mbx build-server` and sends the files the
    /// compilation reads, each of them once. The server must accept this
    /// machine's SSH key without a prompt, have `mbx` on the `PATH` of an SSH
    /// command, have `bwrap` (bubblewrap) installed, run Linux on the same CPU
    /// architecture, and have the same Rust toolchain installed with rustup.
    /// This machine must run Linux too.
    /// A server that is unreachable, busy, or lacks the toolchain is skipped
    /// and the compilation runs here, so a server can never fail a build.
    ///
    /// Library crates are sent: ones Cargo downloaded, from a registry or a
    /// git repository, and the workspace's own crates, in any profile, when
    /// they compile without incremental state. A local development build
    /// compiles a workspace crate with that state, so those compiles stay
    /// here; a release build does not. CI turns on `shared_incremental` by
    /// default, so a CI build keeps a workspace crate here while that crate
    /// compiles with shared incremental state. Set `shared_incremental = false`,
    /// or `MBX_SHARED_INCREMENTAL=0`, when those libraries should be offered
    /// even then. A unit that compiles without that state can still be
    /// offered: one whose incremental state is past its budget, and an
    /// optimized release compile for which mbx does not add incremental
    /// state. Binaries, tests, proc macros, build scripts, and Clippy runs
    /// compile here. The scheduler must be enabled (`scheduler.enabled`).
    #[usage(env = "MBX_BUILD_SERVERS", parse = "list_by_comma")]
    build_servers: Option<Vec<String>>,
    /// Store compiler outputs by hard link when the filesystem cannot clone them.
    ///
    /// On by default in CI (`CI` or `GITHUB_ACTIONS` set to `1`, `true`, or
    /// `yes`) and off elsewhere; `true` turns it on anywhere and `false` off
    /// anywhere. Unix only. Filesystems with clone support (APFS, Btrfs, XFS
    /// with reflink, ZFS) are unaffected: they clone either way. On others,
    /// ext4 above all, mbx otherwise copies every fresh output into the
    /// cache, so the target directory and the cache each hold the bytes once.
    /// With this on, the cached file and the output in the target directory
    /// are one file on disk, so a cold build takes about half the space.
    ///
    /// Off on a developer machine because of what that shared file costs.
    /// Every freshly compiled output it links becomes read-only. mbx unlinks it before
    /// a compiler rewrites it, but Cargo run without mbx in the same target
    /// directory can fail with `output file ... is not writeable`. And another
    /// checkout restoring the same output gets a copy of it rather than a link
    /// (see `restore_hardlink`). On a fresh CI runner neither matters, and
    /// disk space is what runs out.
    ///
    /// Only rustc outputs that nobody addresses by path are linked: libraries
    /// and metadata (`.rlib`, `.rmeta`), proc macros, build-script
    /// executables, and test and bench harnesses. The binaries, examples, and
    /// `cdylib` libraries a build ships, which Cargo places at
    /// `target/<profile>/`, are always copied and stay writable, so a job can
    /// strip, patch, or sign them in place; so are build-script and C/C++
    /// outputs, documentation, files mbx writes itself, and any output whose
    /// file has another name already or belongs to another user.
    #[usage(env = "MBX_STORE_HARDLINK")]
    store_hardlink: Option<bool>,
    /// Cache executions of build scripts using Cargo's freshness inputs.
    ///
    /// This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(env = "MBX_BUILD_SCRIPT_EXECUTION", default = true)]
    build_script_execution: bool,
    /// Record a per-compilation event stream for `mbx tui` to watch.
    ///
    /// `mbx explain --last` and `mbx analyze` also read it back. A build run
    /// with this off is not recorded, so those commands report the newest build
    /// that was, or find none. Cache entries and other build state are
    /// still stored.
    #[usage(env = "MBX_EVENTS", default = true)]
    events: bool,
    /// Cache C and C++ compilations run by build scripts and by `mbx exec`.
    ///
    /// With this off, `mbx exec` runs its command uncached. This may also be
    /// set in workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_CC", default = true)]
    cc: bool,
    /// Store C objects that embed a path of the checkout under checkout-specific keys.
    ///
    /// Disable for disposable worktrees to avoid storing objects that cannot be
    /// reused at another path. Existing entries may still be restored. Objects
    /// that embed only paths outside the checkout, such as a registry source,
    /// are stored either way: other checkouts reuse them.
    #[usage(env = "MBX_CC_STORE_PATH_SPECIFIC", default = true)]
    cc_store_path_specific: bool,
    /// Set `ZERO_AR_DATE` for build scripts so native archives omit a timestamp.
    ///
    /// Apple's `ar` and `ranlib` read the variable; other archivers ignore it.
    /// Without it, those tools stamp the time into every archive they write,
    /// such as the ones CMake-based dependencies build with `/usr/bin/ar` on
    /// macOS. An archive rebuilt from unchanged objects then gets a new digest,
    /// and every cached action downstream of it misses.
    ///
    /// `auto` normalizes every build whose Cargo `PROFILE` is not `release`.
    /// Cargo reports `release` for `--release` builds and for every profile
    /// that inherits from `release`, such as `bench`, so `auto` leaves their
    /// archives byte-for-byte as the host toolchain made them.
    /// `always` covers those too, and `off` leaves the toolchain alone. A
    /// `ZERO_AR_DATE` you set yourself always wins.
    ///
    /// mbx sets the variable through the build-script wrapper that
    /// `build_script_execution` installs, so this has no effect on build
    /// scripts compiled while that setting is off.
    #[usage(
        env = "MBX_AR_DETERMINISM",
        default = "auto",
        choices("auto", "always", "off")
    )]
    ar_determinism: String,
    /// Forward rustc's diagnostics and artifact notifications to Cargo as they arrive.
    ///
    /// Cargo can then start a dependent against a crate's metadata while that
    /// crate's code generation continues. Disable to hold the compiler's output
    /// until mbx has stored the result, which is useful when diagnosing the
    /// compiler shim itself.
    #[usage(env = "MBX_FORWARD_COMPILER_NOTIFICATIONS", default = true)]
    forward_compiler_notifications: bool,
    /// Cache inside a `rustc-wrapper` the project already sets.
    ///
    /// By default mbx defers to a wrapper that is already configured
    /// (`build.rustc-wrapper`, `RUSTC_WRAPPER`, or `CARGO_BUILD_RUSTC_WRAPPER`),
    /// because it may do more than cache, and that build is not cached. With
    /// this on, Cargo still runs mbx's shim, and the shim runs
    /// `<your wrapper> <mbx shim> <rustc> <arguments>`: your wrapper keeps
    /// its place (a lock or build slot it holds stays held while mbx restores
    /// or compiles) and the compilation is cached inside it. The wrapper must
    /// run its first argument with the remaining ones, as `RUSTC_WRAPPER`
    /// programs do. It also runs for the compiler queries Cargo makes, and a
    /// cache hit still passes through it. This may also be set in workspace
    /// `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_WRAP_EXISTING_WRAPPER", default = false)]
    wrap_existing_wrapper: bool,
    /// Send dev builds typed as plain `cargo` through blaze.
    ///
    /// When the Cargo shim receives `cargo build`, `run`, `test`, or `check`
    /// without `--release` or `--profile`, and `blaze` is on `PATH`, it runs
    /// `blaze` with the same arguments instead of Cargo. blaze rebuilds an
    /// edited function in milliseconds, runs no Cargo, and compiles workspace
    /// crates itself, so mbx caches none of its builds. The shim runs
    /// `blaze test` with `BLAZE_TESTS=all` unless `BLAZE_TESTS` is set, so a
    /// routed `cargo test` runs every test, as Cargo does; a `blaze test` run
    /// directly defaults to the tests an edit affects. Experimental: Linux and
    /// macOS on Apple silicon only, where blaze builds.
    #[usage(env = "MBX_BLAZE", default = false)]
    blaze: bool,
    /// Style of the savings line printed after a build.
    ///
    /// `quips` draws the line from a pool of dry one-liners, `plain` reports
    /// the same figures without a quip, and `off` prints nothing but keeps
    /// the totals.
    #[usage(
        env = "MBX_SAVINGS",
        default = "quips",
        choices("quips", "plain", "off")
    )]
    savings: String,
    /// Cache natively linked test binaries, executables, and proc macros.
    ///
    /// On Linux, `cdylib`s are cached too. Only links for the host qualify: a
    /// binary, test, or `cdylib` built with an explicit `--target`, including
    /// one set by `build.target`, still links normally even when it names the
    /// host triple. The built-in WebAssembly targets are cached regardless of
    /// this setting. On macOS this also passes ld64 `-oso_prefix` so a
    /// debug-info link's debug map stops naming this checkout, which is what
    /// lets the link cache. Supported on Linux, macOS, and Windows; a link mbx
    /// cannot describe exactly still links normally.
    #[usage(
        key = "cache_links",
        env = "MBX_CACHE_LINKS",
        default = true,
        scope = "env"
    )]
    cache_links: bool,
    /// Append the full reason for every bypassed compilation to this path.
    #[usage(key = "bypass_log", env = "MBX_BYPASS_LOG", scope = "env")]
    _bypass_log: Option<PathBuf>,
    /// Log filter, such as `debug` or `mbx=trace`.
    ///
    /// It covers every log the mbx process emits: its own and those of the
    /// libraries it builds on. The default keeps the pty library behind the
    /// inline build view quiet, because mbx falls back to plain Cargo when that
    /// view cannot start.
    #[usage(
        key = "log",
        env = "MBX_LOG",
        default = "info,portable_pty=off",
        scope = "env"
    )]
    _log: String,
    #[usage(flatten)]
    remote: RawRemote,
    #[usage(flatten)]
    http: RawHttp,
    #[usage(flatten)]
    gc: RawGc,
    #[usage(flatten)]
    target: RawTarget,
    #[usage(flatten)]
    scheduler: RawScheduler,
    #[usage(flatten)]
    elsewhere: RawElsewhere,
    #[usage(flatten)]
    linker: RawLinker,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "elsewhere")]
struct RawElsewhere {
    /// Allow handing whole Cargo commands to another machine.
    ///
    /// Nothing is handed over without `elsewhere.command` and
    /// `elsewhere.projects`. `MBX_ELSEWHERE=0` keeps one command here. This may
    /// also be set in workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_ELSEWHERE", default = true)]
    enabled: bool,
    /// Program that runs a command on another machine, and its first arguments.
    ///
    /// While this machine is busy, mbx starts it with a Cargo command after
    /// these words. It has to run that command in a copy of the current
    /// checkout and pass its output and exit code through. It ends with exit
    /// code 75 if the command was never started, and only then. See
    /// [Running commands elsewhere](/elsewhere).
    #[usage(env = "MBX_ELSEWHERE_COMMAND", parse = "list_by_comma")]
    command: Option<Vec<String>>,
    /// Projects whose commands may run elsewhere, such as `github.com/acme/*`.
    ///
    /// Each is compared with the URL of the repository's `origin` remote,
    /// written as `host/owner/name`. `*` stands for anything. The other machine
    /// runs the project's build scripts and tests.
    #[usage(env = "MBX_ELSEWHERE_PROJECTS", parse = "list_by_comma")]
    projects: Option<Vec<String>>,
    /// Load for each CPU from which on commands are handed over.
    ///
    /// Compared with the average of the last minute. With 0.5, a machine with
    /// 32 CPUs hands over from a load of 16. 0 always hands over.
    #[usage(env = "MBX_ELSEWHERE_MIN_LOAD", default = 0.5)]
    min_load: f64,
    /// Keep a command here if it last took less than this, such as `20s`.
    ///
    /// mbx remembers how long `test`, `nextest run`, `clippy`, and `check` last
    /// took here in each workspace.
    #[usage(env = "MBX_ELSEWHERE_MIN_DURATION", default = "20s")]
    min_duration: String,
    /// Commands that may be away at the same time. More of them run here.
    #[usage(env = "MBX_ELSEWHERE_MAX_JOBS", default = 2)]
    max_jobs: i64,
    /// CPUs for a command that could not be started elsewhere and runs here.
    #[usage(
        env = "MBX_ELSEWHERE_LOCAL_CPUS",
        default_note = "a quarter of the machine's logical CPUs"
    )]
    local_cpus: Option<i64>,
    /// Names of further environment variables to send along.
    ///
    /// Known options of Cargo, rustc, and test runners, such as `RUSTFLAGS`,
    /// are always sent. The values are visible in the runner's command line.
    #[usage(env = "MBX_ELSEWHERE_ENV", parse = "list_by_comma")]
    env: Option<Vec<String>>,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "linker")]
struct RawLinker {
    /// Linker used when the active Cargo profile has no matching selection.
    ///
    /// This may also be set in workspace `.mbx.toml`, but not to a `path:`
    /// selector; `MBX_LINKER` wins.
    #[usage(default = "system")]
    default: String,
    /// Linkers selected by Cargo profile and target triple.
    ///
    /// This may also be set in workspace `.mbx.toml`, where no entry may be a
    /// `path:` selector. Workspace entries replace the global file's entries
    /// for the same profile and target, and `MBX_LINKER` wins over both.
    profiles: Option<BTreeMap<String, BTreeMap<String, String>>>,
    /// Override the configured linker for this invocation.
    #[usage(key = "selection", env = "MBX_LINKER", scope = "env")]
    _selection: Option<String>,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "scheduler")]
struct RawScheduler {
    /// Coordinate real compilations machine-wide through a permit pool.
    ///
    /// Cache hits never take a permit. A compilation that runs the compiler
    /// takes one first, so concurrent mbx builds on one machine share one pool.
    /// This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(env = "MBX_SCHEDULER", default = true)]
    enabled: bool,
    /// CPU core budget in the machine-wide pool before `scheduler.reserve_cpus`.
    ///
    /// Compilers charge their thread counts; test binaries can use learned core
    /// counts. Memory has its own independent budget. This may also be set in
    /// workspace `.mbx.toml`; the environment variable wins.
    #[usage(
        env = "MBX_SCHEDULER_CPUS",
        default_note = "the machine's logical CPUs, or a lower CPU quota or cpuset on a parent cgroup; builds in a container are also held to its CPU limit"
    )]
    cpus: Option<i64>,
    /// CPU cores withheld from `scheduler.cpus` to leave CPUs for other work.
    ///
    /// At least one core always remains; the memory budget is unaffected. This
    /// may also be set in workspace `.mbx.toml`; the environment variable wins.
    #[usage(env = "MBX_SCHEDULER_RESERVE_CPUS", default = 0)]
    reserve_cpus: i64,
    /// Independent memory budget, such as `24GiB`, or `"none"`.
    ///
    /// Requests charge predicted memory bytes separately from CPU cores.
    /// `"none"` schedules CPU only and turns off `scheduler.pressure` and
    /// `scheduler.suspend`.
    /// This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(
        env = "MBX_SCHEDULER_MEMORY",
        default_note = "85% of physical memory, or of a lower memory limit on a parent cgroup; builds in a Linux cgroup with a memory limit are also held to 85% of that limit"
    )]
    memory: Option<String>,
    /// Priority of this build's compilations in the machine-wide permit pool.
    ///
    /// While a normal-priority build is waiting, a `low` build leaves about a
    /// quarter of the pool free for it. This may also be set in workspace
    /// `.mbx.toml`; the environment variable wins.
    #[usage(
        env = "MBX_SCHEDULER_PRIORITY",
        default = "normal",
        choices("normal", "low")
    )]
    priority: String,
    /// Delay additional compilations while memory is under pressure.
    ///
    /// Works on Linux and macOS. Has no effect when `scheduler.memory` is
    /// `"none"`. This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(env = "MBX_SCHEDULER_PRESSURE", default = true)]
    pressure: bool,
    /// Experimentally suspend Linux compiler process trees under memory pressure.
    ///
    /// Takes effect only with `scheduler.cgroup_root` set, `scheduler.pressure`
    /// on, and `scheduler.memory` not `"none"`. When suspension cannot start,
    /// mbx warns once per build and only delays new compilations.
    #[usage(env = "MBX_SCHEDULER_SUSPEND", default = false)]
    suspend: bool,
    /// Absolute path to a delegated cgroup v2 directory for `scheduler.suspend`.
    ///
    /// mbx must be able to write to it. mbx uses it only on Linux, and only
    /// while `scheduler.suspend` is in effect.
    #[usage(env = "MBX_SCHEDULER_CGROUP_ROOT")]
    cgroup_root: Option<PathBuf>,
    /// Run `cargo test` and `cargo nextest` binaries under the same permit pool.
    ///
    /// nextest admits each test separately; `cargo test` admits each binary.
    ///
    /// This may also be set in workspace `.mbx.toml`; the environment
    /// variable wins.
    #[usage(env = "MBX_SCHEDULER_TESTS", default = false)]
    tests: bool,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "remote")]
struct RawRemote {
    /// Remote cache URL; its scheme selects the backend.
    ///
    /// Use `https://` for an mbx cache server, `s3://bucket[/prefix]` for an
    /// S3-compatible bucket, or `oci://registry/repository` for an OCI registry.
    /// mbx refuses the `remote.s3_*` settings with any other scheme.
    #[usage(env = "MBX_REMOTE_URL", ty = "url")]
    url: Option<String>,
    /// Namespace that isolates one project's cache, such as `acme/backend`.
    ///
    /// Required when `remote.url` is set.
    #[usage(env = "MBX_REMOTE_NAMESPACE")]
    namespace: Option<String>,
    /// Bearer token for a cache server.
    ///
    /// An `s3://` remote refuses it. An `oci://` remote uses it as the registry
    /// token. Takes precedence over `remote.token_file` and `remote.oidc_audience`.
    #[usage(env = "MBX_REMOTE_TOKEN")]
    token: Option<String>,
    /// File containing a bearer token for a cache server.
    ///
    /// An `s3://` remote refuses it. An `oci://` remote uses it as the registry
    /// token. `remote.token` takes precedence over it, and it takes precedence
    /// over `remote.oidc_audience`.
    #[usage(env = "MBX_REMOTE_TOKEN_FILE")]
    token_file: Option<PathBuf>,
    /// GitHub Actions OIDC token audience for authenticating to a cache server.
    ///
    /// GitHub Actions only; the job needs `id-token: write`. An `s3://` or
    /// `oci://` remote refuses it.
    #[usage(env = "MBX_REMOTE_OIDC_AUDIENCE")]
    oidc_audience: Option<String>,
    /// Remote access mode.
    ///
    /// Only trusted CI (a push to a protected branch on GitHub Actions or GitLab
    /// CI) may write, unless `remote.trust_writes` is set. Everywhere else,
    /// including a local shell, `read-write` acts as `read-only` and
    /// `write-only` disables the remote.
    #[usage(
        env = "MBX_REMOTE_MODE",
        default = "read-write",
        choices("read-write", "read-only", "write-only")
    )]
    mode: String,
    /// Skip the CI write policy and use `remote.mode` as configured.
    ///
    /// For CI systems mbx does not detect, such as Buildkite or Jenkins. Set it
    /// only from the agent or pipeline environment, only for builds you trust,
    /// and never from a file that a pull request can change. Workspace
    /// `.mbx.toml` refuses it. The write credential should still be limited to
    /// those builds.
    #[usage(env = "MBX_REMOTE_TRUST_WRITES", default = false)]
    trust_writes: bool,
    /// S3 endpoint for a service other than AWS, such as MinIO or R2.
    #[usage(env = "MBX_REMOTE_S3_ENDPOINT", ty = "url")]
    s3_endpoint: Option<String>,
    /// S3 region; Cloudflare R2 uses `auto`.
    #[usage(env = "MBX_REMOTE_S3_REGION")]
    s3_region: Option<String>,
    /// Read a public S3 bucket without AWS credentials.
    ///
    /// Requests are sent unsigned, and mbx ignores any AWS credentials it could
    /// have found. The remote is read-only whatever `remote.mode` and
    /// `remote.trust_writes` say; `write-only` disables it.
    #[usage(env = "MBX_REMOTE_S3_ANONYMOUS", default = false)]
    s3_anonymous: bool,
    /// Address S3 buckets in the path rather than the host.
    #[usage(env = "MBX_REMOTE_S3_FORCE_PATH_STYLE")]
    s3_force_path_style: Option<bool>,
    /// How to handle a bucket that does not implement S3 conditional writes.
    ///
    /// Conditional writes keep concurrent updates to the action manifest, which
    /// prefetch reads, from overwriting each other. `auto` uses them until the
    /// bucket rejects them and then writes without them; `required` fails
    /// against such a bucket; and `off` never sends conditional headers.
    #[usage(
        env = "MBX_REMOTE_S3_CONDITIONAL_WRITES",
        default = "auto",
        choices("auto", "required", "off")
    )]
    s3_conditional_writes: String,
    /// Compression applied to blobs uploaded to an S3 remote cache.
    ///
    /// `none` stores blobs uncompressed. `zstd` compresses uploaded blobs and
    /// sets `Content-Encoding: zstd`. Downloads inspect `Content-Encoding`, so
    /// uncompressed and zstd-compressed blobs remain readable regardless of
    /// this setting.
    #[usage(
        env = "MBX_REMOTE_S3_COMPRESSION",
        default = "none",
        choices("none", "zstd")
    )]
    s3_compression: String,
    /// Zstd compression level for S3 remote cache blobs (1–22).
    ///
    /// Only used when `remote.s3_compression` is `zstd`.
    #[usage(env = "MBX_REMOTE_S3_COMPRESSION_LEVEL", default = 1)]
    s3_compression_level: i64,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "target")]
struct RawTarget {
    /// Let mbx place eligible target directories under the managed target root.
    #[usage(env = "MBX_TARGET_VIEWS", default = true)]
    views: bool,
    /// Give `cargo check` and `cargo clippy` their own directory in the
    /// managed target.
    ///
    /// They then run beside a build instead of waiting for Cargo's target lock.
    #[usage(env = "MBX_TARGET_LANES", default = true)]
    lanes: bool,
    /// Copy registry build units (Cargo 1.100 or later) and Cargo's record of
    /// the compiler's probe answers from another checkout's managed target
    /// into a profile this checkout has not built yet.
    #[usage(env = "MBX_TARGET_SEED", default = true)]
    seed: bool,
    /// Managed target root: the directory that holds managed targets.
    ///
    /// A relative path resolves under `cache_dir`. Changing it moves each
    /// checkout's managed target on its next build; across filesystems, mbx
    /// removes the old outputs rather than copying them. NFS is unsupported for
    /// build outputs.
    #[usage(env = "MBX_TARGET_ROOT", default_note = "`<cache_dir>/targets`")]
    root: Option<PathBuf>,
    /// Size budget for managed targets, or `"none"`.
    ///
    /// Over budget, mbx collects inactive managed targets least recently used
    /// first. Use `target.keep` to protect specific checkouts.
    #[usage(
        env = "MBX_TARGET_MAX_SIZE",
        default_note = "10% of the target disk, from 10 GiB to 100 GiB; shared budget when `gc.max_total_size` is set"
    )]
    max_size: Option<String>,
    /// Collect managed targets, and build units and incremental state in any
    /// target directory mbx builds into, unused this long, or `"none"`.
    #[usage(env = "MBX_TARGET_MAX_AGE", default = "30d", ty = "duration")]
    max_age: String,
    /// Builds of each test binary, example, benchmark, and program a target
    /// directory keeps, or `"none"`.
    ///
    /// A change to a package's features, profile, or dependencies links these
    /// again under a new hash and leaves the previous build behind. Collection keeps this many of the most
    /// recently used and removes the others once no build has used them for a
    /// day. Needs Cargo 1.100 or later and a filesystem that records access
    /// times.
    #[usage(env = "MBX_TARGET_MAX_EXECUTABLE_BUILDS", default = "1")]
    max_executable_builds: String,
    /// Remove units of dependency versions a managed target's `Cargo.lock` no
    /// longer lists, and the units built against them, without waiting for
    /// `target.max_age`.
    ///
    /// Applies once builds through mbx have succeeded with the lockfile as it
    /// is for a day, to units untouched for a day, plus a day of slack for
    /// access times. Needs Cargo 1.100 or later.
    #[usage(env = "MBX_TARGET_PRUNE_OUTDATED_DEPENDENCIES", default = true)]
    prune_outdated_dependencies: bool,
    /// Checkouts whose managed targets are never collected for age or size.
    ///
    /// An absolute path covers the checkouts under it; a relative one matches
    /// wherever it appears in a checkout's path. A leading `~` is your home
    /// directory. When `target.evict_first` also matches a checkout, the entry
    /// that reaches deeper into its path wins, and a tie keeps it. A kept
    /// target is still collected once its checkout is deleted.
    ///
    /// A target directory mbx does not manage, such as one `CARGO_TARGET_DIR`
    /// names, is never removed, and loses no build units or incremental state
    /// while an entry matches a checkout that builds into it or the directory
    /// itself.
    #[usage(env = "MBX_TARGET_KEEP", parse = "list_by_comma")]
    keep: Option<Vec<String>>,
    /// Checkouts whose managed targets are collected first when over budget.
    ///
    /// Entries, such as `.claude/worktrees`, are matched like `target.keep`.
    #[usage(env = "MBX_TARGET_EVICT_FIRST", parse = "list_by_comma")]
    evict_first: Option<Vec<String>>,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "gc")]
struct RawGc {
    /// Sweep after a build when collection is due.
    #[usage(env = "MBX_GC_AUTO", default = true)]
    auto: bool,
    /// Size budget for the action store.
    ///
    /// It also caps how much one build downloads from the remote cache. Unlike
    /// the other size budgets, it cannot be `"none"`.
    #[usage(
        env = "MBX_GC_MAX_SIZE",
        default_note = "5% of the cache disk, from 5 GiB to 500 GiB; `gc.max_total_size` when set"
    )]
    max_size: Option<String>,
    /// Combined size target for the action store, managed targets, and
    /// incremental state, or `"none"`.
    ///
    /// A size such as `50GiB` counts logical bytes across the action store,
    /// managed targets, learned incremental state, and generated source trees.
    /// When set, it replaces disk-scaled defaults and caps incremental state and
    /// generated source trees at 10% of the total, at least 10 GiB but never
    /// above the total, unless `gc.incremental_max_size` is explicit.
    /// Explicit component limits still apply. Active and protected state may
    /// exceed this target.
    #[usage(env = "MBX_GC_MAX_TOTAL_SIZE")]
    max_total_size: Option<String>,
    /// Shared budget for learned incremental state and generated source trees,
    /// or `"none"`.
    ///
    /// Over budget, mbx collects inactive incremental units from deleted
    /// checkouts first, then from other checkouts. Within each group, the
    /// least recently used units go first, based on rustc session directory
    /// modification times.
    /// Generated source trees are collected first, capped at their current
    /// size or 10% of this shared budget, whichever is smaller. Incremental
    /// units get the remaining budget.
    /// With `gc.max_total_size`, defaults to 10% of that total, at least
    /// 10 GiB but never above the total.
    #[usage(
        env = "MBX_GC_INCREMENTAL_MAX_SIZE",
        default_note = "5% of the cache disk, from 10 GiB to 100 GiB; with `gc.max_total_size`, 10% of the total, at least 10 GiB but never above the total"
    )]
    incremental_max_size: Option<String>,
    /// Collect learned incremental units unused this long, or `"none"`.
    #[usage(env = "MBX_GC_INCREMENTAL_MAX_AGE", default = "30d", ty = "duration")]
    incremental_max_age: String,
    /// Size budget for the files other machines sent this one as a build
    /// server, or `"none"`.
    ///
    /// `mbx build-server` keeps what it receives under
    /// `<cache_dir>/build-server` so later compilations need not receive it
    /// again. Past this size, the least recently used files go first; a file
    /// unused for 14 days goes regardless. The server checks after each
    /// compilation whether it has received enough to be past the budget, and
    /// then collects to a tenth under it. `mbx gc` and automatic sweeps
    /// collect to it as well. Removing a file never disturbs a compilation
    /// that is using it; the next one that needs it receives it again.
    /// Not part of `gc.max_total_size`. Below `gc.min_free_size`, these files
    /// are the first thing collected.
    #[usage(
        env = "MBX_GC_BUILD_SERVER_MAX_SIZE",
        default_note = "5% of the cache disk, from 5 GiB to 50 GiB; 20 GiB when `gc.max_total_size` is set"
    )]
    build_server_max_size: Option<String>,
    /// Keep finished session event files this long, or `"none"` for no age limit.
    ///
    /// Both event limits apply: whichever removes a session first wins. A
    /// session a build is still writing is never removed. Each file can grow
    /// to `events_max_size` (16 MiB by default).
    #[usage(env = "MBX_GC_EVENTS_MAX_AGE", default = "7d", ty = "duration")]
    events_max_age: String,
    /// Keep at most this many newest session event files, or `"none"` for no count limit.
    ///
    /// Both event limits apply: whichever removes a session first wins. A
    /// session a build is still writing is never removed. Each file can grow
    /// to `events_max_size` (16 MiB by default).
    #[usage(env = "MBX_GC_EVENTS_MAX_SESSIONS", default = "256")]
    events_max_sessions: String,
    /// Collect cached Rust compilations for compiler versions unused this
    /// long, or `"none"`.
    ///
    /// A new compiler cannot reuse what an older one cached. A version counts
    /// as in use while any of its cached results was used within this
    /// window, and the sweep removes the results of the others along with the
    /// objects only they need. The most recently used version is always kept.
    /// Off by default; `"90d"` suits a machine that upgrades Rust now and then.
    #[usage(env = "MBX_GC_RUSTC_MAX_AGE", default = "none", ty = "duration")]
    rustc_max_age: String,
    /// Free space to keep on the disks that hold the cache directory and
    /// managed targets, or `"none"`.
    ///
    /// Below it, sweeps run more often and collect private state, generated
    /// source trees, managed targets, and shared store objects past their
    /// budgets to free the shortfall. Active state and explicitly kept targets
    /// stay, so the disk can remain short.
    ///
    /// Each account collects only its own cache, and only when it builds. On
    /// a machine several accounts share, every collection records its cache
    /// in `/var/tmp/mbx-caches`, so a collection that leaves the disk short,
    /// and `mbx doctor`, name the other accounts' caches on that disk and the
    /// account to run `mbx gc` as.
    #[usage(
        env = "MBX_GC_MIN_FREE_SIZE",
        default_note = "10% of each disk, from 5 GiB to 50 GiB, and at most a quarter of the disk"
    )]
    min_free_size: Option<String>,
    /// Free space a build leaves on the cache disk when it stores results, or
    /// `"none"`.
    ///
    /// A result whose copy into the store would leave less free space than
    /// this is not stored; the build goes on and warns once. On a filesystem
    /// that clones (APFS, Btrfs), a clone counts as a copy. The exception is a
    /// compiler output that `store_hardlink` lets the store link or clone: it
    /// shares its bytes with the target directory, takes no space of its own,
    /// and is still stored. Unlike `gc.min_free_size`, this collects nothing:
    /// it only stops the cache from taking the last of a disk a build still
    /// needs. It covers what a build stores and not all it downloads: objects
    /// a remote cache sends together in one pack are kept whatever space is
    /// left.
    #[usage(env = "MBX_GC_STORE_RESERVE_SIZE", default = "2GiB")]
    store_reserve_size: String,
    /// Minimum interval between automatic sweeps while the disks have room
    /// and the cache has not grown past `gc.max_growth_size`.
    ///
    /// While a disk is short of `gc.min_free_size`, or has lost more than
    /// `gc.max_growth_size` of free space since the last collection, the
    /// interval is capped at five minutes, so sweeps can run that often even
    /// when this is longer.
    #[usage(env = "MBX_GC_INTERVAL", default = "1h", ty = "duration")]
    interval: String,
    /// Free space the disks that hold the cache directory and managed targets
    /// may lose after a collection before the next automatic sweep is brought
    /// forward, or `"none"`.
    ///
    /// Several builds at once can grow the cache far past its budgets inside
    /// one `gc.interval`. Each automatic sweep and each `mbx gc` records how
    /// much space those disks have free when it finishes. Once they have this
    /// much less, the wait for the next automatic sweep is capped at five
    /// minutes, the same as below `gc.min_free_size`, and a compilation that
    /// misses the cache can start it before its build ends. That sweep
    /// collects to the usual budgets and no further.
    ///
    /// The measure is free space, not the cache's own size: it counts managed
    /// targets, incremental state, and the action store alike, but also
    /// anything else written to those disks, and it misses growth that only
    /// refills space freed since the last collection. Outputs that share
    /// their bytes with the store by hard link or clone take no space and are
    /// not counted. `"none"` leaves sweeps to `gc.interval` and
    /// `gc.min_free_size`.
    #[usage(
        env = "MBX_GC_MAX_GROWTH_SIZE",
        default_note = "10% of `gc.max_size`, at least 5 GiB"
    )]
    max_growth_size: Option<String>,
}

#[derive(Debug, usage_rs::Config)]
#[usage(prefix = "http")]
struct RawHttp {
    /// Connect timeout, and how long a remote cache request may wait for data.
    ///
    /// A response must begin within this time of its request starting. After
    /// that, the clock restarts whenever response bytes arrive: a long
    /// download keeps going while data flows and fails only after this long
    /// with none. Blob uploads work the same way in the other direction: they
    /// may take any length of time while the server keeps accepting data, and
    /// fail after this long without it accepting more or answering.
    /// `http.download_timeout` caps a whole blob download, retries included.
    /// A connection to a remote cache gets a tenth less than this to open, and
    /// at most one second less, so that one which never opens is reported as a
    /// failed connection and not as a slow response.
    /// Managed linker downloads use this setting only as their connect timeout.
    #[usage(env = "MBX_HTTP_TIMEOUT", default = "30s", ty = "duration")]
    timeout: String,
    /// Deadline for one blob download, retries and backoff included.
    ///
    /// It also caps each whole request mbx makes to download a managed linker.
    #[usage(env = "MBX_HTTP_DOWNLOAD_TIMEOUT", default = "10m", ty = "duration")]
    download_timeout: String,
    /// Wall-clock time a build may lose to failed reads from the remote cache.
    ///
    /// Once it is spent, the build stops reading from the remote and compiles
    /// instead. `0` keeps reading however long it takes. Applies to cache
    /// servers, `s3://` remotes, and `oci://` remotes alike.
    #[usage(env = "MBX_HTTP_READ_STALL_BUDGET", default = "90s", ty = "duration")]
    read_stall_budget: String,
    /// Wall-clock time a build may lose to failed uploads to the remote cache.
    ///
    /// Each failed attempt (a timeout, a refused connection, a 5xx) counts
    /// against it, including the attempts of uploads already in flight. Once it
    /// is spent, the build stops uploading and finishes without the remote, so
    /// a remote that is down costs about one timeout instead of one per
    /// uploaded object. `0` keeps uploading however long it takes. Applies to
    /// cache servers, `s3://` remotes, and `oci://` remotes alike.
    #[usage(env = "MBX_HTTP_WRITE_STALL_BUDGET", default = "30s", ty = "duration")]
    write_stall_budget: String,
    /// How many times to retry a remote cache request after a transient failure.
    #[usage(env = "MBX_HTTP_RETRIES", default = 3)]
    retries: i64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub cache_dir: PathBuf,
    /// Persistent executable wrappers, separate from shared build artifacts.
    pub shims_dir: PathBuf,
    pub stats_report: Option<PathBuf>,
    pub verify: bool,
    pub verify_sample_rate: u8,
    /// Let Cargo compile workspace members incrementally, rather than forcing
    /// `CARGO_INCREMENTAL=0` for the whole build.
    pub incremental: bool,
    /// Seed private workspace incremental state from the first compilation; disabled by default.
    pub eager_incremental: bool,
    /// Carry incremental state inside cached results. `None` follows CI
    /// detection; see [`Config::shared_incremental_enabled`].
    pub shared_incremental: Option<bool>,
    /// Compile carried incremental state to fit any checkout path; disabled by
    /// default.
    pub shared_incremental_any_path: bool,
    /// Read the compiler into memory in the background at the start of a
    /// build. `None` follows CI detection; see [`Config::compiler_warm_enabled`].
    pub compiler_warm: Option<bool>,
    /// Share compilations that read `OUT_DIR` between checkouts.
    ///
    /// Enabled by default. When the source scan finds `OUT_DIR`, rustc receives
    /// a copy of the build-script output under the cache, in a directory named
    /// for its contents. Matching output trees give rustc the same path across
    /// checkouts, allowing a cache hit when the other inputs also match.
    /// Different output trees use different paths and cache keys. If the scan
    /// misses the reference or the output cannot be copied, rustc keeps Cargo's
    /// original `OUT_DIR`.
    ///
    /// Also remap generated source paths in Rust and C/C++ debug information.
    /// Disabling this preserves Cargo's original `OUT_DIR` and literal paths,
    /// so Rust compilations that read `OUT_DIR` remain checkout-specific.
    pub share_out_dir: bool,
    /// Restore cached outputs by hard link where the filesystem cannot clone
    /// them.
    ///
    /// Reflinks are always preferred: a cloned output is its own inode and
    /// behaves like a copy that happened to be cheap. A hard link is the store
    /// object itself, so it is read-only and every checkout holding one shares
    /// its modification time. That is a narrower guarantee, and on a
    /// filesystem without clone support it is the only alternative to writing
    /// every restored byte.
    pub restore_hardlink: bool,
    /// SSH destinations of the machines that take compilations this one would
    /// have to queue, in the order they are asked.
    pub build_servers: Vec<String>,
    /// Handing whole Cargo commands to another machine.
    pub elsewhere: ElsewhereSettings,
    /// Store fresh compiler outputs by hard link where the filesystem cannot
    /// clone them. `None` follows CI detection; see
    /// [`Config::store_hardlink_enabled`].
    pub store_hardlink: Option<bool>,
    /// Remap the workspace root so rustc does not record the checkout a
    /// compilation ran in.
    ///
    /// Off by default. Cargo gives rustc the crate's own directory to work in,
    /// and rustc records it, so a workspace member rebuilt in a second checkout
    /// produces a different artifact even when everything it read was the same,
    /// and every crate above it rebuilds with it. Remapping the root removes
    /// that difference, at the cost of naming a placeholder wherever a source
    /// path is recorded: debug information, `file!()`, and panic locations.
    pub share_workspace_root: bool,
    /// Cache build-script execution when the script declares rerun inputs.
    pub build_script_execution: bool,
    /// Append a per-compilation event stream to the store, for `mbx tui`,
    /// `mbx explain --last`, and `mbx analyze`.
    ///
    /// On by default: one small unbuffered append per accounted compilation,
    /// against a compilation or restore measured in milliseconds. Turn it off
    /// to keep the store free of build history.
    pub events: bool,
    /// Point build scripts at a caching `CC` and `CXX`.
    ///
    /// On by default: the shim never changes the compilation, and anything it
    /// cannot model exactly bypasses to the real compiler.
    pub cc: bool,
    /// Store path-specific C outputs for reuse at the same checkout path.
    pub cc_store_path_specific: bool,
    /// When to normalize native archive timestamps for build scripts.
    pub ar_determinism: String,
    /// Forward the compiler's diagnostics and artifact notifications as they
    /// arrive instead of after the result is stored.
    ///
    /// On by default. Cargo reads the metadata notification from rustc's
    /// standard error and starts dependents against the `.rmeta` right away,
    /// which the shim would otherwise delay until publication finished. The
    /// bytes are still captured for the cache entry and for verification.
    pub forward_compiler_notifications: bool,
    /// Cache inside a project's own `rustc-wrapper` instead of deferring to it.
    pub wrap_existing_wrapper: bool,
    pub remote: RemoteSettings,
    pub http: HttpSettings,
    pub gc: GcSettings,
    pub target: TargetSettings,
    pub scheduler: SchedulerSettings,
    pub linker: LinkerSettings,
}

/// Linker selectors keyed first by Cargo profile, then by target triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkerSettings {
    pub default: String,
    pub profiles: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for LinkerSettings {
    fn default() -> Self {
        Self {
            default: "system".into(),
            profiles: BTreeMap::new(),
        }
    }
}

impl LinkerSettings {
    pub(crate) fn for_build(&self, profile: &str, target: Option<&str>) -> Option<String> {
        let selections = self.selections(profile)?;
        target
            .and_then(|target| selections.get(target))
            .or_else(|| selections.get("default"))
            .cloned()
    }

    /// The profile's selector table. Cargo 1.99's built-in `debug` profile
    /// inherits `dev`, so it uses the `dev` table unless it has its own.
    pub(crate) fn selections(&self, profile: &str) -> Option<&BTreeMap<String, String>> {
        self.profiles.get(profile).or_else(|| {
            (profile == "debug")
                .then(|| self.profiles.get("dev"))
                .flatten()
        })
    }
}

impl Config {
    /// A configuration with everything defaulted, for tests that care about one
    /// setting and should not have to spell out the rest.
    #[cfg(test)]
    pub fn for_test(cache_dir: &std::path::Path) -> Self {
        Self {
            cache_dir: cache_dir.to_path_buf(),
            shims_dir: cache_dir.join("shims"),
            stats_report: None,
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
            // Off like the rest: a test that says nothing about C compilation
            // should not have compiler shims installed underneath it.
            cc: false,
            cc_store_path_specific: true,
            ar_determinism: "auto".into(),
            forward_compiler_notifications: true,
            wrap_existing_wrapper: false,
            remote: Default::default(),
            http: Default::default(),
            gc: Default::default(),
            target: TargetSettings {
                views: true,
                lanes: true,
                seed: false,
                root: cache_dir.join("targets"),
            },
            scheduler: Default::default(),
            linker: Default::default(),
        }
    }
}

/// When whole Cargo commands run on another machine, and how they get there.
/// The default hands over nothing.
#[derive(Debug, Clone, Default)]
pub struct ElsewhereSettings {
    /// Whether commands may leave this machine.
    pub enabled: bool,
    /// The runner and its first arguments.
    pub command: Vec<String>,
    /// Patterns for `host/owner/name` of the projects that may go.
    pub projects: Vec<String>,
    /// Load for each CPU from which on commands go.
    pub min_load: f64,
    /// A command that last took less stays.
    pub min_duration: Duration,
    /// Commands that may be away at the same time.
    pub max_jobs: u64,
    /// CPUs for a command that has to run here after all.
    pub local_cpus: u64,
    /// Further environment variables to send.
    pub env: Vec<String>,
}

/// How real compilations draw from the machine-wide permit pool.
#[derive(Debug, Clone)]
pub struct SchedulerSettings {
    /// Whether compilations take permits at all.
    pub enabled: bool,
    /// Machine-wide CPU core budget before reserving cores for other work.
    pub cpus: u64,
    /// Cores withheld from the configured CPU count.
    pub reserve_cpus: u64,
    /// Independent memory budget; `None` leaves CPU-only scheduling.
    pub memory_bytes: Option<u64>,
    /// Whether `memory_bytes` is the machine default rather than a configured
    /// budget. A default always holds builds in a cgroup with a memory limit
    /// to 85% of that limit; a configured budget that fits the limit applies
    /// as configured.
    pub memory_is_default: bool,
    /// Priority of this build's compilations against other builds.
    pub priority: SchedulerPriority,
    /// Whether `cargo test` and `cargo nextest` binaries take permits too.
    pub tests: bool,
    /// Gate new compilations on live memory pressure.
    pub pressure: bool,
    /// Opt in to Linux compiler supervision and suspension.
    pub suspend: bool,
    /// An explicitly delegated cgroup v2 directory.
    pub cgroup_root: Option<PathBuf>,
}

impl SchedulerSettings {
    /// Compile permits left after preserving capacity for interactive work.
    pub(crate) fn permits(&self) -> u64 {
        self.cpus.saturating_sub(self.reserve_cpus).max(1)
    }
}

/// The scheduling a hand-built `Config` gets: none.
///
/// Deliberately not the declared configuration default, which is enabled. A
/// `Config` assembled in code rather than resolved from the environment has
/// not been told where a machine-wide pool should live or how large the
/// machine is, and guessing would have tests and embedders contending over a
/// real pool they never asked for. Resolution always states every field.
impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            cpus: 1,
            reserve_cpus: 0,
            memory_bytes: None,
            memory_is_default: false,
            priority: SchedulerPriority::Normal,
            tests: false,
            pressure: false,
            suspend: false,
            cgroup_root: None,
        }
    }
}

/// Whose compilations wait when the machine is contended.
///
/// `Low` is for builds nobody is sitting at, such as CI on a shared box or an
/// editor's background check. They leave a share of the permit pool free
/// whenever a normal-priority build is waiting for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SchedulerPriority {
    #[default]
    Normal,
    Low,
}

impl SchedulerPriority {
    /// The spelling the configuration and the session environment use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }
}

impl std::str::FromStr for SchedulerPriority {
    type Err = jdx_err::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "normal" => Ok(Self::Normal),
            "low" => Ok(Self::Low),
            other => Err(jdx_err::err!(
                "priority must be normal or low, not {other:?}"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteSettings {
    pub url: Option<String>,
    pub namespace: Option<String>,
    pub token: Option<String>,
    pub token_file: Option<PathBuf>,
    pub oidc_audience: Option<String>,
    pub mode: RemoteCacheMode,
    pub trust_writes: bool,
    pub s3_endpoint: Option<String>,
    pub s3_region: Option<String>,
    pub s3_anonymous: bool,
    pub s3_force_path_style: Option<bool>,
    pub s3_conditional_writes: S3ConditionalWrites,
    pub s3_compression: S3Compression,
    pub s3_compression_level: i32,
}

impl Default for RemoteSettings {
    fn default() -> Self {
        Self {
            url: None,
            namespace: None,
            token: None,
            token_file: None,
            oidc_audience: None,
            mode: RemoteCacheMode::default(),
            trust_writes: false,
            s3_endpoint: None,
            s3_region: None,
            s3_anonymous: false,
            s3_force_path_style: None,
            s3_conditional_writes: S3ConditionalWrites::default(),
            s3_compression: S3Compression::default(),
            s3_compression_level: DEFAULT_S3_COMPRESSION_LEVEL,
        }
    }
}

impl RemoteSettings {
    /// The URL's scheme, which picks the backend. Read from the parsed URL,
    /// which lowercases it, so every reader agrees with how the client is built.
    pub(crate) fn scheme(&self) -> Option<String> {
        let url: url::Url = self.url.as_deref()?.trim().parse().ok()?;
        Some(url.scheme().to_string())
    }

    /// The mode this build may use, after the write policy and what the remote
    /// itself allows. `None` when that leaves nothing to do.
    pub fn effective_mode(&self) -> Option<RemoteCacheMode> {
        let mode = crate::policy::effective_remote_cache_mode(self.mode, self.trust_writes)?;
        // With any other scheme the setting is a mistake, which building the
        // client reports.
        if !self.s3_anonymous || self.scheme().as_deref() != Some("s3") {
            return Some(mode);
        }
        // Nothing can be published without credentials.
        mode.reads().then_some(RemoteCacheMode::ReadOnly)
    }
}

#[derive(Debug, Clone)]
pub struct HttpSettings {
    pub timeout: Duration,
    pub download_timeout: Duration,
    pub read_stall_budget: Duration,
    pub write_stall_budget: Duration,
    pub retries: i64,
}

/// Where build outputs are written, and whether mbx places them.
#[derive(Debug, Clone)]
pub struct TargetSettings {
    pub views: bool,
    pub lanes: bool,
    pub seed: bool,
    pub root: PathBuf,
}

/// How the store is kept inside its budget.
#[derive(Debug, Clone)]
pub struct GcSettings {
    pub auto: bool,
    pub max_bytes: u64,
    pub interval: Duration,
    /// Free space a store write must leave on the cache disk; `None` stores
    /// regardless.
    pub store_reserve: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct RetentionSettings {
    pub target_max_bytes: Option<u64>,
    pub target_max_age: Option<Duration>,
    /// Builds of each executable collection keeps in a managed target;
    /// `None` keeps all of them until `target_max_age`.
    pub target_max_executable_builds: Option<usize>,
    /// Whether collection removes units of dependency versions a managed
    /// target's lockfile no longer lists ahead of `target_max_age`.
    pub target_prune_outdated_dependencies: bool,
    pub incremental_max_bytes: Option<u64>,
    pub incremental_max_age: Option<Duration>,
    /// What a build server may keep of the inputs other machines send it;
    /// `None` keeps them until they age out.
    pub build_server_max_bytes: Option<u64>,
    pub events_max_age: Option<Duration>,
    pub events_max_sessions: Option<usize>,
    /// Age past which a compiler version's cached results are collected;
    /// `None` never does.
    pub rustc_max_age: Option<Duration>,
    pub max_total_bytes: Option<u64>,
    /// Checkouts whose targets `target.keep` and `target.evict_first` set apart.
    pub target_precedence: crate::target::Precedence,
    /// Free space below which a sweep collects past the budgets above;
    /// `None` never does.
    pub min_free: Option<MinFree>,
    /// Free space the cache's disks may lose after a collection before the
    /// next automatic sweep is brought forward; `None` waits for the interval.
    pub max_growth_bytes: Option<u64>,
}

impl RetentionSettings {
    /// What brings an automatic sweep forward of `gc.interval`.
    pub(crate) fn sweep_triggers(&self) -> SweepTriggers {
        SweepTriggers {
            min_free: self.min_free,
            max_growth_bytes: self.max_growth_bytes,
        }
    }

    /// The units collection removes from a managed target ahead of their age.
    pub(crate) fn target_early_removal(&self) -> crate::target::EarlyRemoval {
        crate::target::EarlyRemoval {
            max_executable_builds: self.target_max_executable_builds,
            outdated_dependencies: self.target_prune_outdated_dependencies,
        }
    }
}

/// The free space `gc.min_free_size` asks a sweep to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MinFree {
    /// A share of whichever disk is being measured. The cache and managed
    /// targets can be on different disks, so this is resolved per disk.
    ShareOfDisk,
    Bytes(u64),
}

impl MinFree {
    pub(crate) fn bytes(self, disk_total_bytes: u64) -> u64 {
        match self {
            Self::ShareOfDisk => MIN_FREE
                .resolve(Some(disk_total_bytes))
                .min(disk_total_bytes / MIN_FREE_DISK_DIVISOR),
            // A configured size stands whatever the disk holds: the user chose it.
            Self::Bytes(bytes) => bytes,
        }
    }
}

/// What brings an automatic sweep forward of `gc.interval`: the two disk
/// measurements a build, and each of its compiler shims, checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SweepTriggers {
    /// `gc.min_free_size`: a disk with less free space than this is short.
    pub min_free: Option<MinFree>,
    /// `gc.max_growth_size`: the free space the disks may lose after a
    /// collection.
    pub max_growth_bytes: Option<u64>,
}

/// The declared default of `events_max_size`.
///
/// The cap exists so the TUI can read a session's tail without reading a
/// build-sized file first. A row carrying key details runs to several KiB, so a
/// large workspace reaches this partway through a build and keeps only the part
/// that fit: enough for the TUI, and raisable for anyone diagnosing a miss
/// with `mbx explain`.
pub(crate) const DEFAULT_EVENTS_MAX_SIZE: u64 = 16 * 1024 * 1024;

/// Settings only the command line consumes.
///
/// `Config` is a public struct callers can construct, so a knob the binary
/// alone reads does not belong on it: adding a field there changes an API this
/// crate does not mean to offer. Releases run cargo-semver-checks over the
/// libraries only (see `scripts/release.py`), so nothing enforces this; keep
/// the knob off `Config` anyway.
#[derive(Debug, Clone)]
pub(crate) struct CliSettings {
    pub retention: RetentionSettings,
    pub savings: SavingsStyle,
    pub summary: SummaryStyle,
    pub pretty_inspect: bool,
    pub plain_output: bool,
    /// Whether a churning crate may compile with its own incremental state.
    pub learned_incremental: bool,
    pub baseline_primary_only: bool,
    pub _seed_incremental: bool,
    pub retired_seed_setting: bool,
    /// A retired global setting was present; only the CLI reports this notice.
    pub removed_incremental_cap: bool,
    /// Whether natively linked programs may be cached.
    pub cache_links: bool,
    /// Whether the Cargo shim sends dev builds through blaze.
    pub blaze: bool,
    /// How many bytes of per-compilation rows one build may record; `None` is
    /// no limit.
    pub events_max_size: Option<u64>,
}

/// Matches the declared defaults: a derived `Default` would silence the savings
/// line, which is the opposite of what an unconfigured machine should get.
impl Default for CliSettings {
    fn default() -> Self {
        Self {
            retention: RetentionSettings::default(),
            savings: SavingsStyle::default(),
            summary: SummaryStyle::default(),
            pretty_inspect: false,
            plain_output: false,
            learned_incremental: true,
            baseline_primary_only: false,
            _seed_incremental: true,
            retired_seed_setting: false,
            removed_incremental_cap: false,
            cache_links: true,
            blaze: false,
            events_max_size: Some(DEFAULT_EVENTS_MAX_SIZE),
        }
    }
}

/// How much of the per-build cache summary is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SummaryStyle {
    #[default]
    Auto,
    Off,
    Short,
    Ci,
    Full,
}

impl SummaryStyle {
    /// Select the environment's default report while preserving explicit styles.
    pub(crate) fn resolve(self, ci: bool) -> Self {
        match self {
            Self::Auto if ci => Self::Ci,
            Self::Auto => Self::Short,
            style => style,
        }
    }
}

impl std::str::FromStr for SummaryStyle {
    type Err = jdx_err::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "off" => Ok(Self::Off),
            "short" => Ok(Self::Short),
            "ci" => Ok(Self::Ci),
            "full" => Ok(Self::Full),
            other => Err(jdx_err::err!(
                "summary must be auto, off, short, ci, or full, not {other:?}"
            )),
        }
    }
}

/// How the line about accumulated savings reads.
///
/// The quips are the product's voice and the default; `plain` is the same
/// facts in the register of the `mbx[cache]:` and `mbx[gc]:` lines beside them, for
/// people who want their build logs to keep a straight face; `off` keeps the
/// totals without printing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SavingsStyle {
    #[default]
    Quips,
    Plain,
    Off,
}

impl std::str::FromStr for SavingsStyle {
    type Err = jdx_err::Report;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "quips" => Ok(Self::Quips),
            "plain" => Ok(Self::Plain),
            "off" => Ok(Self::Off),
            other => Err(jdx_err::err!(
                "savings must be quips, plain, or off, not {other:?}"
            )),
        }
    }
}

/// The retention a run gets when nobody resolved configuration for it.
///
/// These are the unmeasured fallbacks rather than the disk-scaled budgets: a
/// `Default` cannot probe a disk it has not been told about. Collection still
/// happens, which is the property that matters: a default that pruned nothing
/// would make every unconfigured path a leak.
impl RetentionSettings {
    /// The session event limits, as the store's collection takes them.
    pub(crate) fn sessions(&self) -> crate::store::SessionRetention {
        crate::store::SessionRetention {
            max_age: self.events_max_age,
            max_sessions: self.events_max_sessions,
        }
    }
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            target_max_bytes: Some(TARGET_BUDGET.fallback),
            target_max_age: Some(DEFAULT_TARGET_MAX_AGE),
            target_max_executable_builds: Some(DEFAULT_MAX_EXECUTABLE_BUILDS),
            target_prune_outdated_dependencies: true,
            incremental_max_bytes: Some(INCREMENTAL_BUDGET.fallback),
            incremental_max_age: Some(DEFAULT_TARGET_MAX_AGE),
            build_server_max_bytes: Some(BUILD_SERVER_BUDGET.fallback),
            events_max_age: crate::store::SessionRetention::default().max_age,
            events_max_sessions: crate::store::SessionRetention::default().max_sessions,
            rustc_max_age: None,
            max_total_bytes: None,
            target_precedence: crate::target::Precedence::default(),
            // Off, unlike the configured default: whether a disk is short
            // depends on the machine a test happens to run on.
            min_free: None,
            // Off for the same reason: so does how much its disk has filled.
            max_growth_bytes: None,
        }
    }
}

impl Default for GcSettings {
    fn default() -> Self {
        Self {
            auto: true,
            max_bytes: STORE_BUDGET.fallback,
            interval: DEFAULT_GC_INTERVAL,
            store_reserve: Some(DEFAULT_STORE_RESERVE),
        }
    }
}

impl Default for HttpSettings {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_HTTP_TIMEOUT,
            download_timeout: DEFAULT_HTTP_DOWNLOAD_TIMEOUT,
            read_stall_budget: DEFAULT_HTTP_READ_STALL_BUDGET,
            write_stall_budget: DEFAULT_HTTP_WRITE_STALL_BUDGET,
            retries: DEFAULT_HTTP_RETRIES,
        }
    }
}

impl Config {
    /// Load configuration for this machine.
    pub fn load() -> Result<Self> {
        Self::load_from_environment().map(|(config, _)| config)
    }

    pub(crate) fn load_for_cli() -> Result<(Self, CliSettings)> {
        let (config, settings) = Self::load_from_environment()?;
        // Compiler shims use load(), so only the outer CLI reports this notice.
        if settings.retired_seed_setting {
            log::warn!("seed_incremental has no effect; seeding from other checkouts was removed");
        }
        if settings.removed_incremental_cap {
            log::warn!(
                "learned_incremental_max_size was removed and is ignored; use gc.incremental_max_size to bound aggregate state"
            );
        }
        Ok((config, settings))
    }

    fn load_from_environment() -> Result<(Self, CliSettings)> {
        let env = EnvLayer::from_process();
        let file = config_file_path().map(|path| FileLayer::at(path, FileScope::Global));
        Self::from_layers_for_cli(&env, file.as_ref())
            .map_err(|error| with_repair_hints(error, &env, file.as_ref()))
    }

    fn from_layers_for_cli(
        env: &EnvLayer,
        file: Option<&FileLayer>,
    ) -> Result<(Self, CliSettings)> {
        Self::from_layers_measuring(
            env,
            file,
            crate::util::disk_total_bytes,
            crate::util::shared_pool_memory_bytes,
            crate::util::shared_pool_cpus,
        )
    }

    fn from_layers_measuring(
        env: &EnvLayer,
        file: Option<&FileLayer>,
        measure_disk: impl Fn(&Path) -> Option<u64>,
        measure_memory: impl Fn() -> Option<u64>,
        measure_cpus: impl Fn() -> u64,
    ) -> Result<(Self, CliSettings)> {
        let mut layers = Layers::new().then(env);
        if let Some(file) = file {
            layers = layers.then(file);
        }
        let resolved = resolve_layers(layers)?;
        let mut removed_incremental_cap = false;
        let warnings = resolved
            .warnings
            .iter()
            .filter(|warning| {
                let removed = is_retired_setting(warning);
                if removed {
                    removed_incremental_cap = true;
                }
                !removed
            })
            .collect::<Vec<_>>();
        if !warnings.is_empty() {
            let problems = warnings
                .iter()
                .map(|warning| match &warning.origin {
                    Some(origin) => format!("{} ({})", warning.message, origin.describe()),
                    None => warning.message.clone(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            bail!("invalid configuration:\n{problems}");
        }
        let raw = RawConfig::read(&resolved)?;
        let (config, mut settings) =
            Self::from_raw_measuring(raw, measure_disk, measure_memory, measure_cpus)?;
        settings.removed_incremental_cap = removed_incremental_cap;
        settings.retired_seed_setting =
            resolved
                .origin_key("seed_incremental")
                .is_some_and(|origin| {
                    matches!(
                        origin.kind,
                        usage_config::SourceKind::FILE | usage_config::SourceKind::ENV
                    )
                });
        Ok((config, settings))
    }

    /// Resolve settings, measuring the machine with the given probes.
    ///
    /// The probes are parameters so tests can state a disk or memory size
    /// rather than asserting against whatever machine happens to run them.
    fn from_raw_measuring(
        raw: RawConfig,
        measure_disk: impl Fn(&Path) -> Option<u64>,
        measure_memory: impl Fn() -> Option<u64>,
        measure_cpus: impl Fn() -> u64,
    ) -> Result<(Self, CliSettings)> {
        let cache_dir = raw.cache_dir.or_else(default_cache_dir).ok_or_else(|| {
            jdx_err::err!(
                "could not determine a cache directory; set MBX_CACHE_DIR or `mbx settings set cache_dir <path>`"
            )
        })?;
        let shims_dir = match raw.shims_dir {
            Some(directory) if directory.is_absolute() => directory,
            Some(directory) => {
                let mut relative = PathBuf::new();
                for component in directory.components() {
                    match component {
                        Component::Normal(part) => relative.push(part),
                        Component::CurDir => (),
                        Component::ParentDir if relative.pop() => (),
                        _ => {
                            return Err(jdx_err::err!(
                                "relative paths must stay beneath cache_dir; \
                                 use an absolute path for a directory outside the cache"
                            )
                            .wrap_err(Invalid("shims_dir")));
                        }
                    }
                }
                if relative.as_os_str().is_empty() {
                    return Err(jdx_err::err!(
                        "relative paths must name a directory beneath cache_dir"
                    )
                    .wrap_err(Invalid("shims_dir")));
                }
                cache_dir.join(relative)
            }
            None => cache_dir.join("shims"),
        };
        let target_root = match raw.target.root {
            Some(root) if root.is_absolute() => root,
            Some(root) => cache_dir.join(root),
            None => cache_dir.join("targets"),
        };
        let store_budget = raw
            .gc
            .max_size
            .as_deref()
            .map(parse_store_budget)
            .transpose()
            .wrap_err(Invalid("gc.max_size"))?;
        let target_budget = raw
            .target
            .max_size
            .as_deref()
            .map(parse_optional_byte_size)
            .transpose()
            .wrap_err(Invalid("target.max_size"))?;
        let incremental_budget = raw
            .gc
            .incremental_max_size
            .as_deref()
            .map(parse_optional_byte_size)
            .transpose()
            .wrap_err(Invalid("gc.incremental_max_size"))?;
        let build_server_budget = raw
            .gc
            .build_server_max_size
            .as_deref()
            .map(parse_optional_byte_size)
            .transpose()
            .wrap_err(Invalid("gc.build_server_max_size"))?;
        let total_budget = raw
            .gc
            .max_total_size
            .as_deref()
            .map(parse_optional_byte_size)
            .transpose()
            .wrap_err(Invalid("gc.max_total_size"))?
            .flatten();
        // A combined budget replaces only implicit component caps. Explicit
        // limits (including "none") still win; no disk scaling is needed in
        // this mode, even when targets live on another volume.
        let store_disk = (total_budget.is_none()
            && (store_budget.is_none() || incremental_budget.is_none()))
        .then(|| measure_disk(&cache_dir))
        .flatten();
        let target_disk = (total_budget.is_none() && target_budget.is_none())
            .then(|| measure_disk(&target_root))
            .flatten();
        let max_store_bytes = store_budget
            .or(total_budget)
            .unwrap_or_else(|| STORE_BUDGET.resolve(store_disk));
        let retention = RetentionSettings {
            target_max_bytes: target_budget.unwrap_or_else(|| {
                total_budget
                    .is_none()
                    .then(|| TARGET_BUDGET.resolve(target_disk))
            }),
            target_max_age: parse_optional_duration(&raw.target.max_age)
                .wrap_err(Invalid("target.max_age"))?,
            target_max_executable_builds: parse_max_executable_builds(
                &raw.target.max_executable_builds,
            )
            .wrap_err(Invalid("target.max_executable_builds"))?,
            target_prune_outdated_dependencies: raw.target.prune_outdated_dependencies,
            incremental_max_bytes: incremental_budget.unwrap_or_else(|| {
                Some(total_budget.map_or_else(
                    || INCREMENTAL_BUDGET.resolve(store_disk),
                    |total| total.min((total / 10).max(INCREMENTAL_BUDGET.floor)),
                ))
            }),
            incremental_max_age: parse_optional_duration(&raw.gc.incremental_max_age)
                .wrap_err(Invalid("gc.incremental_max_age"))?,
            // Outside the combined budget, which measures no disk: with one
            // set, this gets the unmeasured default.
            build_server_max_bytes: build_server_budget.unwrap_or_else(|| {
                let disk = match total_budget {
                    Some(_) => None,
                    None => store_disk.or_else(|| measure_disk(&cache_dir)),
                };
                Some(BUILD_SERVER_BUDGET.resolve(disk))
            }),
            events_max_age: parse_optional_duration(&raw.gc.events_max_age)
                .wrap_err(Invalid("gc.events_max_age"))?,
            events_max_sessions: if is_no_limit(&raw.gc.events_max_sessions) {
                None
            } else {
                Some(
                    raw.gc
                        .events_max_sessions
                        .parse::<usize>()
                        .wrap_err(Invalid("gc.events_max_sessions"))?,
                )
            },
            rustc_max_age: parse_optional_duration(&raw.gc.rustc_max_age)
                .wrap_err(Invalid("gc.rustc_max_age"))?,
            max_total_bytes: total_budget,
            target_precedence: crate::target::Precedence {
                keep: checkout_patterns(raw.target.keep.as_deref(), dirs::home_dir())
                    .wrap_err(Invalid("target.keep"))?,
                evict_first: checkout_patterns(raw.target.evict_first.as_deref(), dirs::home_dir())
                    .wrap_err(Invalid("target.evict_first"))?,
            },
            min_free: match raw.gc.min_free_size.as_deref() {
                None => Some(MinFree::ShareOfDisk),
                Some(value) => parse_optional_byte_size(value)
                    .wrap_err(Invalid("gc.min_free_size"))?
                    .map(MinFree::Bytes),
            },
            max_growth_bytes: match raw.gc.max_growth_size.as_deref() {
                None => Some(default_max_growth(max_store_bytes)),
                Some(value) => {
                    parse_optional_byte_size(value).wrap_err(Invalid("gc.max_growth_size"))?
                }
            },
        };
        let mode = raw.remote.mode.parse().wrap_err(Invalid("remote.mode"))?;
        let s3_conditional_writes = raw
            .remote
            .s3_conditional_writes
            .parse()
            .wrap_err(Invalid("remote.s3_conditional_writes"))?;
        let s3_compression = raw
            .remote
            .s3_compression
            .parse()
            .wrap_err(Invalid("remote.s3_compression"))?;
        let s3_compression_level = i32::try_from(raw.remote.s3_compression_level)
            .ok()
            .filter(|level| validate_s3_compression_level(*level).is_ok())
            .ok_or_else(|| {
                jdx_err::err!("expected {MIN_S3_COMPRESSION_LEVEL}–{MAX_S3_COMPRESSION_LEVEL}")
                    .wrap_err(Invalid("remote.s3_compression_level"))
            })?;
        let http = HttpSettings {
            timeout: parse_duration(&raw.http.timeout).wrap_err(Invalid("http.timeout"))?,
            download_timeout: parse_duration(&raw.http.download_timeout)
                .wrap_err(Invalid("http.download_timeout"))?,
            read_stall_budget: parse_duration(&raw.http.read_stall_budget)
                .wrap_err(Invalid("http.read_stall_budget"))?,
            write_stall_budget: parse_duration(&raw.http.write_stall_budget)
                .wrap_err(Invalid("http.write_stall_budget"))?,
            retries: raw.http.retries,
        };
        let gc = GcSettings {
            auto: raw.gc.auto,
            max_bytes: max_store_bytes,
            interval: parse_duration(&raw.gc.interval).wrap_err(Invalid("gc.interval"))?,
            store_reserve: parse_optional_byte_size(&raw.gc.store_reserve_size)
                .wrap_err(Invalid("gc.store_reserve_size"))?,
        };
        let target = TargetSettings {
            views: raw.target.views,
            lanes: raw.target.lanes,
            seed: raw.target.seed,
            root: target_root,
        };
        let scheduler_cpus = match raw.scheduler.cpus {
            Some(cpus) => u64::try_from(cpus)
                .ok()
                .filter(|cpus| *cpus > 0)
                .ok_or_else(|| {
                    jdx_err::err!("must be a positive count").wrap_err(Invalid("scheduler.cpus"))
                })?,
            None => measure_cpus().max(1),
        };
        let scheduler_reserve_cpus = u64::try_from(raw.scheduler.reserve_cpus).map_err(|_| {
            jdx_err::err!("must be a non-negative count")
                .wrap_err(Invalid("scheduler.reserve_cpus"))
        })?;
        let scheduler_memory = match raw.scheduler.memory.as_deref() {
            Some(value) => parse_optional_byte_size(value).wrap_err(Invalid("scheduler.memory"))?,
            // Measured only when the scheduler would use the answer, like the
            // disk budgets above.
            None => Some(
                raw.scheduler
                    .enabled
                    .then(&measure_memory)
                    .flatten()
                    .map_or(SCHEDULER_MEMORY_FALLBACK, |total| {
                        total / 100 * SCHEDULER_MEMORY_PERCENT
                    }),
            ),
        };
        let scheduler = SchedulerSettings {
            enabled: raw.scheduler.enabled,
            cpus: scheduler_cpus,
            reserve_cpus: scheduler_reserve_cpus,
            memory_bytes: scheduler_memory,
            memory_is_default: raw.scheduler.memory.is_none(),
            priority: raw
                .scheduler
                .priority
                .parse()
                .wrap_err(Invalid("scheduler.priority"))?,
            tests: raw.scheduler.tests,
            pressure: raw.scheduler.pressure,
            suspend: raw.scheduler.suspend,
            cgroup_root: raw.scheduler.cgroup_root,
        };
        let list = |values: Option<Vec<String>>| {
            values
                .unwrap_or_default()
                .into_iter()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
        };
        let elsewhere = ElsewhereSettings {
            enabled: raw.elsewhere.enabled,
            // An empty argument can have a meaning, but a program needs a name.
            command: raw
                .elsewhere
                .command
                .filter(|command| command.first().is_some_and(|name| !name.trim().is_empty()))
                .unwrap_or_default(),
            projects: list(raw.elsewhere.projects),
            min_load: Some(raw.elsewhere.min_load)
                .filter(|load| *load >= 0.0)
                .ok_or_else(|| {
                    jdx_err::err!("must not be negative").wrap_err(Invalid("elsewhere.min_load"))
                })?,
            min_duration: parse_duration(&raw.elsewhere.min_duration)
                .wrap_err(Invalid("elsewhere.min_duration"))?,
            max_jobs: u64::try_from(raw.elsewhere.max_jobs).map_err(|_| {
                jdx_err::err!("must be a non-negative count")
                    .wrap_err(Invalid("elsewhere.max_jobs"))
            })?,
            local_cpus: match raw.elsewhere.local_cpus {
                Some(cpus) => u64::try_from(cpus)
                    .ok()
                    .filter(|cpus| *cpus > 0)
                    .ok_or_else(|| {
                        jdx_err::err!("must be a positive count")
                            .wrap_err(Invalid("elsewhere.local_cpus"))
                    })?,
                None => (crate::util::machine_cpus() / 4).max(1),
            },
            env: list(raw.elsewhere.env),
        };
        // Checked here rather than when a build picks its linker, so
        // `mbx settings set` refuses a selector no build could use.
        crate::managed_linker::validate_selector(&raw.linker.default)
            .wrap_err(Invalid("linker.default"))?;
        let linker_profiles = raw.linker.profiles.unwrap_or_default();
        for (profile, selections) in &linker_profiles {
            for (target, selection) in selections {
                crate::managed_linker::validate_selector(selection)
                    .wrap_err_with(|| format!("invalid linker.profiles.{profile}.{target}"))?;
            }
        }
        let config = Self {
            cache_dir,
            shims_dir,
            gc,
            target,
            scheduler,
            elsewhere,
            linker: LinkerSettings {
                default: raw.linker.default,
                profiles: linker_profiles,
            },
            stats_report: raw.stats_report,
            verify: raw.verify,
            verify_sample_rate: u8::try_from(raw.verify_sample_rate)
                .ok()
                .filter(|rate| *rate <= 100)
                .ok_or_else(|| {
                    jdx_err::err!("expected 0–100").wrap_err(Invalid("verify_sample_rate"))
                })?,
            incremental: raw.incremental,
            eager_incremental: raw.eager_incremental,
            shared_incremental: raw.shared_incremental,
            shared_incremental_any_path: raw.shared_incremental_any_path,
            compiler_warm: raw.compiler_warm,
            share_out_dir: raw.share_out_dir,
            restore_hardlink: raw.restore_hardlink,
            build_servers: raw
                .build_servers
                .unwrap_or_default()
                .into_iter()
                .map(|server| server.trim().to_owned())
                .filter(|server| !server.is_empty())
                .collect(),
            store_hardlink: raw.store_hardlink,
            share_workspace_root: raw.share_workspace_root,
            build_script_execution: raw.build_script_execution,
            events: raw.events,
            cc: raw.cc,
            cc_store_path_specific: raw.cc_store_path_specific,
            ar_determinism: raw.ar_determinism,
            forward_compiler_notifications: raw.forward_compiler_notifications,
            wrap_existing_wrapper: raw.wrap_existing_wrapper,
            remote: RemoteSettings {
                url: raw.remote.url,
                namespace: raw.remote.namespace,
                token: raw.remote.token,
                token_file: raw.remote.token_file,
                oidc_audience: raw.remote.oidc_audience,
                mode,
                trust_writes: raw.remote.trust_writes,
                s3_endpoint: raw.remote.s3_endpoint,
                s3_region: raw.remote.s3_region,
                s3_anonymous: raw.remote.s3_anonymous,
                s3_force_path_style: raw.remote.s3_force_path_style,
                s3_conditional_writes,
                s3_compression,
                s3_compression_level,
            },
            http,
        };
        Ok((
            config,
            CliSettings {
                retention,
                savings: raw.savings.parse().wrap_err(Invalid("savings"))?,
                summary: raw.summary.parse().wrap_err(Invalid("summary"))?,
                pretty_inspect: raw.pretty_inspect,
                plain_output: raw.display == "plain",
                learned_incremental: raw._learned_incremental,
                baseline_primary_only: raw.baseline_primary_only,
                _seed_incremental: raw.seed_incremental,
                retired_seed_setting: false,
                removed_incremental_cap: false,
                cache_links: raw.cache_links,
                blaze: raw.blaze,
                events_max_size: parse_optional_byte_size(&raw.events_max_size)
                    .wrap_err(Invalid("events_max_size"))?,
            },
        ))
    }

    /// Apply the deliberately small, safe policy surface from `.mbx.toml` at
    /// the resolved Cargo workspace root.
    pub fn apply_workspace_policy(&mut self, workspace_root: &Path) -> Result<()> {
        self.apply_workspace_policy_with(workspace_root, |name| std::env::var_os(name).is_some())
    }

    fn apply_workspace_policy_with(
        &mut self,
        workspace_root: &Path,
        environment_contains: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let path = workspace_root.join(".mbx.toml");
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
            }
        };
        let document = contents
            .parse::<toml_edit::DocumentMut>()
            .wrap_err_with(|| format!("failed to parse {}", path.display()))?;

        for (key, value) in document.iter() {
            if key == "learned_incremental_max_size" {
                log::warn!(
                    "learned_incremental_max_size was removed and is ignored; use gc.incremental_max_size to bound aggregate state"
                );
                continue;
            }
            if key == "linker" {
                if environment_contains("MBX_LINKER") {
                    continue;
                }
                let table = value
                    .as_table()
                    .ok_or_else(|| jdx_err::err!("{}.linker must be a table", path.display()))?;
                for (linker_key, value) in table.iter() {
                    match linker_key {
                        "default" => {
                            let selection = value.as_str().ok_or_else(|| {
                                jdx_err::err!("{}.linker.default must be a string", path.display())
                            })?;
                            crate::managed_linker::validate_workspace_selector(selection)
                                .wrap_err_with(|| {
                                    format!("invalid {}.linker.default", path.display())
                                })?;
                            self.linker.default = selection.to_owned();
                        }
                        "profiles" => {
                            for (profile, selections) in workspace_linker_profiles(&path, value)? {
                                self.linker
                                    .profiles
                                    .entry(profile)
                                    .or_default()
                                    .extend(selections);
                            }
                        }
                        _ => bail!(
                            "{} contains unsupported workspace setting \"linker.{linker_key}\"; only linker.default and linker.profiles are allowed",
                            path.display()
                        ),
                    }
                }
                continue;
            }
            if key == "elsewhere" {
                let table = value
                    .as_table()
                    .ok_or_else(|| jdx_err::err!("{}.elsewhere must be a table", path.display()))?;
                for (elsewhere_key, value) in table.iter() {
                    match elsewhere_key {
                        "enabled" if environment_contains("MBX_ELSEWHERE") => {}
                        "enabled" => {
                            self.elsewhere.enabled =
                                workspace_bool(&path, "elsewhere.enabled", value)?;
                        }
                        // A checkout must not choose a program for mbx to run.
                        _ => bail!(
                            "{} contains unsupported workspace setting \"elsewhere.{elsewhere_key}\"; only elsewhere.enabled is allowed",
                            path.display()
                        ),
                    }
                }
                continue;
            }
            if key == "scheduler" {
                let table = value
                    .as_table()
                    .ok_or_else(|| jdx_err::err!("{}.scheduler must be a table", path.display()))?;
                for (scheduler_key, value) in table.iter() {
                    let setting = format!("scheduler.{scheduler_key}");
                    match scheduler_key {
                        "enabled" if !environment_contains("MBX_SCHEDULER") => {
                            self.scheduler.enabled = workspace_bool(&path, &setting, value)?;
                        }
                        "cpus" if !environment_contains("MBX_SCHEDULER_CPUS") => {
                            self.scheduler.cpus = workspace_count(&path, &setting, value, false)?;
                        }
                        "reserve_cpus" if !environment_contains("MBX_SCHEDULER_RESERVE_CPUS") => {
                            self.scheduler.reserve_cpus =
                                workspace_count(&path, &setting, value, true)?;
                        }
                        "memory" if !environment_contains("MBX_SCHEDULER_MEMORY") => {
                            let memory = value.as_str().ok_or_else(|| {
                                jdx_err::err!("{}.{} must be a string", path.display(), setting)
                            })?;
                            self.scheduler.memory_bytes = parse_optional_byte_size(memory)
                                .wrap_err_with(|| {
                                    format!("invalid {}.{setting}", path.display())
                                })?;
                            self.scheduler.memory_is_default = false;
                        }
                        "priority" if !environment_contains("MBX_SCHEDULER_PRIORITY") => {
                            let priority = value.as_str().ok_or_else(|| {
                                jdx_err::err!("{}.{} must be a string", path.display(), setting)
                            })?;
                            self.scheduler.priority = priority.parse().wrap_err_with(|| {
                                format!("invalid {}.{setting}", path.display())
                            })?;
                        }
                        "pressure" if !environment_contains("MBX_SCHEDULER_PRESSURE") => {
                            self.scheduler.pressure = workspace_bool(&path, &setting, value)?;
                        }
                        "tests" if !environment_contains("MBX_SCHEDULER_TESTS") => {
                            self.scheduler.tests = workspace_bool(&path, &setting, value)?;
                        }
                        "enabled" | "cpus" | "reserve_cpus" | "memory" | "priority" | "tests"
                        | "pressure" => {}
                        _ => bail!(
                            "{} contains unsupported workspace setting {setting:?}; only scheduler.enabled, scheduler.cpus, scheduler.reserve_cpus, scheduler.memory, scheduler.priority, scheduler.pressure, and scheduler.tests are allowed",
                            path.display()
                        ),
                    }
                }
                continue;
            }
            if !matches!(
                key,
                "incremental"
                    | "eager_incremental"
                    | "shared_incremental"
                    | "shared_incremental_any_path"
                    | "share_out_dir"
                    | "share_workspace_root"
                    | "build_script_execution"
                    | "cc"
                    | "wrap_existing_wrapper"
            ) {
                bail!(
                    "{} contains unsupported workspace setting {key:?}; only incremental, eager_incremental, shared_incremental, shared_incremental_any_path, share_out_dir, share_workspace_root, build_script_execution, cc, wrap_existing_wrapper, linker, and scheduler are allowed",
                    path.display()
                );
            }
            let value = value
                .as_bool()
                .ok_or_else(|| jdx_err::err!("{}.{} must be a boolean", path.display(), key))?;
            match key {
                "incremental" if !environment_contains("MBX_INCREMENTAL") => {
                    self.incremental = value;
                }
                "eager_incremental" if !environment_contains("MBX_EAGER_INCREMENTAL") => {
                    self.eager_incremental = value;
                }
                // Verification still turns the mode off, whatever the file says.
                "shared_incremental" if !environment_contains("MBX_SHARED_INCREMENTAL") => {
                    self.shared_incremental = Some(value);
                }
                "shared_incremental_any_path"
                    if !environment_contains("MBX_SHARED_INCREMENTAL_ANY_PATH") =>
                {
                    self.shared_incremental_any_path = value;
                }
                "share_out_dir" if !environment_contains("MBX_SHARE_OUT_DIR") => {
                    self.share_out_dir = value;
                }
                "share_workspace_root" if !environment_contains("MBX_SHARE_WORKSPACE_ROOT") => {
                    self.share_workspace_root = value;
                }
                "build_script_execution" if !environment_contains("MBX_BUILD_SCRIPT_EXECUTION") => {
                    self.build_script_execution = value;
                }
                "cc" if !environment_contains("MBX_CC") => {
                    self.cc = value;
                }
                "wrap_existing_wrapper" if !environment_contains("MBX_WRAP_EXISTING_WRAPPER") => {
                    self.wrap_existing_wrapper = value;
                }
                "incremental"
                | "eager_incremental"
                | "shared_incremental"
                | "shared_incremental_any_path"
                | "share_out_dir"
                | "share_workspace_root"
                | "build_script_execution"
                | "cc"
                | "wrap_existing_wrapper" => {}
                _ => unreachable!("workspace policy keys were validated above"),
            }
        }
        Ok(())
    }

    /// Whether builds carry incremental state inside cached results: as set,
    /// or in CI when unset, and never while verifying.
    pub fn shared_incremental_enabled(&self) -> bool {
        self.shared_incremental_enabled_in(crate::policy::is_ci())
    }

    fn shared_incremental_enabled_in(&self, ci: bool) -> bool {
        self.shared_incremental.unwrap_or(ci) && !self.verify
    }

    /// Whether builds read the compiler into memory in the background: as
    /// set, or in CI when unset.
    pub fn compiler_warm_enabled(&self) -> bool {
        self.compiler_warm_enabled_in(crate::policy::is_ci())
    }

    fn compiler_warm_enabled_in(&self, ci: bool) -> bool {
        self.compiler_warm.unwrap_or(ci)
    }

    /// Whether fresh compiler outputs are stored by hard link where they
    /// cannot be cloned: as set, or in CI when unset.
    pub fn store_hardlink_enabled(&self) -> bool {
        self.store_hardlink_enabled_in(crate::policy::is_ci())
    }

    fn store_hardlink_enabled_in(&self, ci: bool) -> bool {
        self.store_hardlink.unwrap_or(ci)
    }

    /// Where cached actions and blobs live.
    pub fn store_dir(&self) -> PathBuf {
        self.cache_dir.join("actions")
    }
}

fn workspace_bool(path: &Path, setting: &str, value: &toml_edit::Item) -> Result<bool> {
    value
        .as_bool()
        .ok_or_else(|| jdx_err::err!("{}.{} must be a boolean", path.display(), setting))
}

fn workspace_linker_profiles(
    path: &Path,
    value: &toml_edit::Item,
) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let profiles = value
        .as_table()
        .ok_or_else(|| jdx_err::err!("{}.linker.profiles must be a table", path.display()))?;
    let mut resolved = BTreeMap::new();
    for (profile, targets) in profiles {
        let targets = targets.as_table().ok_or_else(|| {
            jdx_err::err!(
                "{}.linker.profiles.{profile} must be a table of target selectors",
                path.display()
            )
        })?;
        let mut selections = BTreeMap::new();
        for (target, selection) in targets {
            let selection = selection.as_str().ok_or_else(|| {
                jdx_err::err!(
                    "{}.linker.profiles.{profile}.{target} must be a string",
                    path.display()
                )
            })?;
            crate::managed_linker::validate_workspace_selector(selection).wrap_err_with(|| {
                format!(
                    "invalid {}.linker.profiles.{profile}.{target}",
                    path.display()
                )
            })?;
            selections.insert(target.to_owned(), selection.to_owned());
        }
        resolved.insert(profile.to_owned(), selections);
    }
    Ok(resolved)
}

fn workspace_count(
    path: &Path,
    setting: &str,
    value: &toml_edit::Item,
    zero_allowed: bool,
) -> Result<u64> {
    let count = value
        .as_integer()
        .and_then(|count| u64::try_from(count).ok())
        .filter(|count| zero_allowed || *count > 0);
    count.ok_or_else(|| {
        let requirement = if zero_allowed {
            "non-negative"
        } else {
            "positive"
        };
        jdx_err::err!(
            "{}.{} must be a {requirement} count",
            path.display(),
            setting
        )
    })
}

/// Resolve a byte size, written either plainly or with a unit.
///
/// Both IEC and SI spellings parse. `20GiB` and `20GB` are different numbers,
/// and sizes are reported back in IEC, so the two are not interchangeable.
fn parse_byte_size(value: &str) -> Result<u64> {
    // `ByteSize`'s parse error is a bare `String`, so it cannot be a source.
    value
        .trim()
        .parse::<ByteSize>()
        .map(|size| size.as_u64())
        .map_err(|error| jdx_err::err!(error))
}

/// The spelling that turns a limit off outright.
///
/// A limit needs an off switch that is not "unset", because unset now means the
/// scaled default. Only this exact word does it: anything else that fails to
/// parse is still an error, so a typo cannot quietly disable collection.
const NO_LIMIT: &str = "none";

fn is_no_limit(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(NO_LIMIT)
}

/// Parse the store budget, which alone has no off switch.
///
/// An unbounded action store is the problem collection exists to prevent, so
/// `"none"` is refused. It has to be refused in words, since the sibling size
/// settings accept it and `bytesize` would otherwise blame a float.
fn parse_store_budget(value: &str) -> Result<u64> {
    if is_no_limit(value) {
        jdx_err::bail!("the action store budget cannot be disabled; set a size such as 20GiB");
    }
    parse_byte_size(value)
}

pub(crate) fn parse_optional_byte_size(value: &str) -> Result<Option<u64>> {
    if is_no_limit(value) {
        return Ok(None);
    }
    parse_byte_size(value).map(Some)
}

/// `target.keep` or `target.evict_first` as paths to match checkouts against.
///
/// A leading `~` is the home directory, and an absolute entry that exists is
/// resolved the way checkout paths are recorded, so a symlinked home still
/// matches. Relative entries stay relative: they match anywhere.
///
/// A `~` entry with no home directory to expand it is an error: read as a
/// relative path it would match nothing, and a `target.keep` that silently
/// protects nothing is worse than a configuration that fails to load.
fn checkout_patterns(entries: Option<&[String]>, home: Option<PathBuf>) -> Result<Vec<PathBuf>> {
    entries
        .unwrap_or_default()
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let path = match entry.strip_prefix('~') {
                Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
                    let Some(home) = home.clone() else {
                        jdx_err::bail!("{entry:?} starts with ~, but there is no home directory");
                    };
                    std::fs::canonicalize(&home)
                        .unwrap_or(home)
                        .join(rest.trim_start_matches(['/', '\\']))
                }
                _ => PathBuf::from(entry),
            };
            Ok(if path.is_absolute() {
                std::fs::canonicalize(&path).unwrap_or(path)
            } else {
                path
            })
        })
        .collect()
}

fn parse_max_executable_builds(value: &str) -> Result<Option<usize>> {
    if is_no_limit(value) {
        return Ok(None);
    }
    value
        .trim()
        .parse::<usize>()
        .map(Some)
        .wrap_err_with(|| format!("{value:?} is not a count of builds or \"none\""))
}

fn parse_optional_duration(value: &str) -> Result<Option<Duration>> {
    if is_no_limit(value) {
        return Ok(None);
    }
    parse_duration(value).map(Some)
}

/// The setting a value was refused for, as the context of the error, so a
/// report can say where the value came from and how to change it.
#[derive(Debug)]
struct Invalid(&'static str);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid {}", self.0)
    }
}

fn is_retired_setting(warning: &usage_config::Warning) -> bool {
    warning.kind == usage_config::WarningKind::UnknownSetting
        && warning.origin.as_ref().is_some_and(|origin| {
            origin.kind == usage_config::SourceKind::FILE
                && origin
                    .identifier
                    .rsplit_once('#')
                    .is_some_and(|(_, key)| key == "learned_incremental_max_size")
        })
}

/// `error` followed by how to fix each setting it names.
///
/// Resolved a second time rather than threaded through, because only a
/// failing load pays for it and the resolution itself has no side effects.
fn with_repair_hints(
    error: jdx_err::Report,
    env: &EnvLayer,
    file: Option<&FileLayer>,
) -> jdx_err::Report {
    let mut layers = Layers::new().then(env);
    if let Some(file) = file {
        layers = layers.then(file);
    }
    let Ok(resolved) = resolve_layers(layers) else {
        return error;
    };
    let warnings = resolved
        .warnings
        .iter()
        .filter(|warning| !is_retired_setting(warning))
        .collect::<Vec<_>>();
    let hints = if warnings.is_empty() {
        error
            .downcast_ref::<Invalid>()
            .and_then(|invalid| {
                resolved
                    .origin_key(invalid.0)
                    .and_then(|origin| repair_hint(origin, invalid.0, false))
            })
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        warnings
            .iter()
            .filter_map(|warning| {
                let origin = warning.origin.as_ref()?;
                let key = match origin.kind {
                    usage_config::SourceKind::FILE => origin.identifier.rsplit_once('#')?.1,
                    _ => "",
                };
                let unknown = warning.kind == usage_config::WarningKind::UnknownSetting;
                repair_hint(origin, key, unknown)
            })
            .collect()
    };
    if hints.is_empty() {
        return error;
    }
    jdx_err::err!("{error:#}\n{}", hints.join("\n"))
}

/// How to change a value that came from `origin`, for the setting `key`.
fn repair_hint(origin: &usage_config::Origin, key: &str, unknown: bool) -> Option<String> {
    match origin.kind {
        usage_config::SourceKind::ENV => Some(format!(
            "{} sets it; change or unset that variable",
            origin.identifier
        )),
        usage_config::SourceKind::FILE if unknown => {
            Some(format!("`mbx settings unset {key}` removes it"))
        }
        usage_config::SourceKind::FILE => Some(format!(
            "`mbx settings set {key} <value>` replaces it, or `mbx settings unset {key}` restores the default"
        )),
        _ => None,
    }
}

/// Every setting mbx declares.
pub(crate) fn settings_registry() -> usage_config::Registry {
    RawConfig::SETTINGS_REGISTRY
}

/// Resolve the settings from the environment and the global file, without
/// the workspace policy.
pub(crate) fn resolve_settings() -> Result<usage_config::Resolved> {
    resolve_settings_from(Some(&EnvLayer::from_process()))
}

/// Resolve the settings from the global file alone: what would apply once the
/// environment stopped overriding it.
pub(crate) fn resolve_file_settings() -> Result<usage_config::Resolved> {
    resolve_settings_from(None)
}

// Both TOML parsers put the location on the first line and quote the
// offending source below it. That excerpt can contain remote.token.
pub(crate) fn config_error_header(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

fn resolve_layers(layers: Layers<'_>) -> Result<usage_config::Resolved> {
    // The file layer has already formatted the parser error as a string.
    usage_config::resolve(settings_registry(), layers).map_err(
        |usage_config::LayerError::Unreadable { source, why }| {
            jdx_err::err!("could not read {source}: {}", config_error_header(&why))
        },
    )
}

fn resolve_settings_from(env: Option<&EnvLayer>) -> Result<usage_config::Resolved> {
    let mut layers = Layers::new();
    if let Some(env) = env {
        layers = layers.then(env);
    }
    let file = config_file_path().map(|path| FileLayer::at(path, FileScope::Global));
    if let Some(file) = &file {
        layers = layers.then(file);
    }
    resolve_layers(layers)
}

/// Check that `contents` would be a valid global configuration file at `path`,
/// ignoring the environment so a variable cannot hide a bad value.
///
/// `path` must exist, because the file layer treats a missing file as empty
/// before it ever reaches the text it is handed here.
pub(crate) fn check_global_file(path: &Path, contents: String) -> Result<()> {
    let file = FileLayer::at(path, FileScope::Global).preprocess(move |_| Ok(contents.clone()));
    Config::from_layers_for_cli(&EnvLayer::new(Vec::<(String, String)>::new()), Some(&file))
        .map(|_| ())
}

fn default_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("mbx"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::ffi::{OsStr, OsString};

    /// The disk size the tests below resolve scaled budgets against, so an
    /// assertion describes the scaling rule rather than the disk running it.
    const TEST_DISK: u64 = 400 * GIB;
    const CACHE_ROOT_EMPTY_TEST_CHILD: &str = "MBX_CONFIG_TEST_CACHE_ROOT_EMPTY_CHILD";

    #[cfg(unix)]
    const CACHE_ROOT_TEST_CASE: &str = "MBX_CONFIG_TEST_CACHE_ROOT_CASE";
    #[cfg(unix)]
    const CACHE_ROOT_TEST_EXPECTED: &str = "MBX_CONFIG_TEST_CACHE_ROOT_EXPECTED";

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum CacheRootCase {
        EmptyEnvironment,
        NonUnicodeEnvironment,
        NoEnvironmentWithFile,
        XdgConfigFile,
        ValidEnvironment,
        Default,
    }

    #[cfg(unix)]
    impl CacheRootCase {
        fn label(self) -> &'static str {
            match self {
                Self::EmptyEnvironment => "empty-environment",
                Self::NonUnicodeEnvironment => "non-unicode-environment",
                Self::NoEnvironmentWithFile => "no-environment-with-file",
                Self::XdgConfigFile => "xdg-config-file",
                Self::ValidEnvironment => "valid-environment",
                Self::Default => "default",
            }
        }
    }

    fn configured(file: Option<&str>, values: &[(&str, &str)]) -> Result<Config> {
        configured_for_cli(file, values).map(|(config, _)| config)
    }

    fn configured_for_cli(
        file: Option<&str>,
        values: &[(&str, &str)],
    ) -> Result<(Config, CliSettings)> {
        configured_on_disk(file, values, Some(TEST_DISK))
    }

    fn configured_retention(
        file: Option<&str>,
        values: &[(&str, &str)],
    ) -> Result<(Config, RetentionSettings)> {
        configured_for_cli(file, values).map(|(config, settings)| (config, settings.retention))
    }

    fn configured_on_disk(
        file: Option<&str>,
        values: &[(&str, &str)],
        disk_total_bytes: Option<u64>,
    ) -> Result<(Config, CliSettings)> {
        configured_measuring(file, values, move |_| disk_total_bytes)
    }

    /// Resolve with a stated size per path, for the budgets that are measured
    /// against different disks.
    fn configured_measuring(
        file: Option<&str>,
        values: &[(&str, &str)],
        measure_disk: impl Fn(&Path) -> Option<u64>,
    ) -> Result<(Config, CliSettings)> {
        let env = EnvLayer::new(
            values
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        );
        let directory = tempfile::tempdir().unwrap();
        let file = file.map(|contents| {
            let path = directory.path().join("config.toml");
            std::fs::write(&path, contents).unwrap();
            FileLayer::at(path, FileScope::Global)
        });
        Config::from_layers_measuring(&env, file.as_ref(), measure_disk, || Some(32 * GIB), || 8)
    }

    /// Compare the two public cache-root resolution paths in a child process
    /// with an isolated home and configuration directory. The child keeps
    /// process environment changes away from other tests.
    #[cfg(unix)]
    fn assert_cache_root_resolvers_match(test_name: &str, case: CacheRootCase) {
        if let Some(child_case) = std::env::var_os(CACHE_ROOT_TEST_CASE) {
            assert_eq!(child_case, OsStr::new(case.label()));
            let config = Config::load().expect("configuration should resolve in the fixture");
            let cache_root = mbx_cache_cargo::cache_root();
            // An empty directory is rejected once Config is used; the early
            // resolver reports none instead of a working-directory path.
            let expected_root =
                Some(config.cache_dir.as_path()).filter(|root| !root.as_os_str().is_empty());
            assert_eq!(
                cache_root.as_deref(),
                expected_root,
                "Config resolved {:?}, while cache_root resolved {:?}",
                config.cache_dir,
                cache_root,
            );
            if let Some(expected) = std::env::var_os(CACHE_ROOT_TEST_EXPECTED) {
                assert_eq!(config.cache_dir, PathBuf::from(expected));
            }
            return;
        }

        use std::os::unix::ffi::OsStringExt as _;

        let home = tempfile::tempdir().unwrap();
        let use_xdg_config =
            !cfg!(target_os = "macos") || matches!(case, CacheRootCase::XdgConfigFile);
        let config_home = if use_xdg_config {
            home.path().join("xdg config")
        } else {
            home.path().join("Library/Application Support")
        };
        let platform_cache_home = if cfg!(target_os = "macos") {
            home.path().join("Library/Caches")
        } else {
            home.path().join(".cache")
        };
        let file_cache = home.path().join("file-cache");
        let environment_cache = home.path().join("environment-cache");
        let default_cache = platform_cache_home.join("mbx");

        let (environment, configured_cache, expected) = match case {
            CacheRootCase::EmptyEnvironment => (
                Some(OsString::new()),
                Some(file_cache.clone()),
                Some(PathBuf::new()),
            ),
            CacheRootCase::NonUnicodeEnvironment => (
                Some(OsString::from_vec(vec![0xff, b'x'])),
                Some(file_cache.clone()),
                Some(file_cache.clone()),
            ),
            CacheRootCase::NoEnvironmentWithFile | CacheRootCase::XdgConfigFile => {
                (None, Some(file_cache.clone()), Some(file_cache.clone()))
            }
            CacheRootCase::ValidEnvironment => (
                Some(environment_cache.clone().into_os_string()),
                Some(file_cache),
                Some(environment_cache),
            ),
            CacheRootCase::Default => (None, None, Some(default_cache)),
        };

        if let Some(configured_cache) = configured_cache {
            let config_file = config_home.join("mbx/config.toml");
            std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
            std::fs::write(
                &config_file,
                format!("cache_dir = {:?}\n", configured_cache.to_string_lossy()),
            )
            .unwrap();
        }

        let executable = std::env::current_exe().unwrap();
        let test_name = format!("config::tests::{test_name}");
        let mut command = std::process::Command::new(executable);
        command
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| {
                !name
                    .to_string_lossy()
                    .to_ascii_uppercase()
                    .starts_with("MBX_")
            }))
            .args([
                test_name.as_str(),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CACHE_ROOT_TEST_CASE, case.label())
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME");

        if use_xdg_config {
            command.env("XDG_CONFIG_HOME", &config_home);
        }
        if !cfg!(target_os = "macos") {
            command.env("XDG_CACHE_HOME", &platform_cache_home);
        }
        if let Some(environment) = environment {
            command.env("MBX_CACHE_DIR", environment);
        }
        if let Some(expected) = expected {
            command.env(CACHE_ROOT_TEST_EXPECTED, expected);
        }

        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "cache-root case {} failed:\n{stdout}\n{stderr}",
            case.label(),
        );
    }

    #[test]
    fn repository_policy_cannot_opt_into_process_supervision() {
        let directory = tempfile::tempdir().unwrap();
        for policy in ["suspend = true", "cgroup_root = '/delegated'"] {
            std::fs::write(
                directory.path().join(".mbx.toml"),
                format!("[scheduler]\n{policy}\n"),
            )
            .unwrap();
            let mut config = configured(None, &[]).unwrap();
            assert!(
                config
                    .apply_workspace_policy_with(directory.path(), |_| false)
                    .is_err()
            );
        }
    }

    #[test]
    fn suspension_requires_explicit_opt_in() {
        let config = configured(None, &[]).unwrap();
        assert!(!config.scheduler.suspend);
        assert!(config.scheduler.cgroup_root.is_none());
        let config = configured(
            None,
            &[
                ("MBX_SCHEDULER_SUSPEND", "1"),
                ("MBX_SCHEDULER_CGROUP_ROOT", "/delegated"),
            ],
        )
        .unwrap();
        assert!(config.scheduler.suspend);
        assert_eq!(
            config.scheduler.cgroup_root,
            Some(PathBuf::from("/delegated"))
        );
    }

    #[test]
    fn pressure_setting_defaults_and_overrides() {
        assert!(configured(None, &[]).unwrap().scheduler.pressure);
        assert!(
            !configured(Some("[scheduler]\npressure = false"), &[])
                .unwrap()
                .scheduler
                .pressure
        );
        assert!(
            !configured(None, &[("MBX_SCHEDULER_PRESSURE", "0")])
                .unwrap()
                .scheduler
                .pressure
        );
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[scheduler]\npressure = false",
        )
        .unwrap();
        let mut config = configured(None, &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
        assert!(!config.scheduler.pressure);
    }

    #[test]
    fn environment_overrides_the_file() {
        let file = r#"
            cache_dir = "/from/file"
            [remote]
            url = "https://file.example"
            namespace = "file"
            mode = "read-only"
            s3_conditional_writes = "required"
            [http]
            timeout = "5s"
            retries = 9
            [gc]
            auto = false
            max_size = "1GiB"
            interval = "6h"
            [target]
            views = true
            root = "/from/file/targets"
            "#;
        let config = configured(
            Some(file),
            &[
                ("MBX_CACHE_DIR", "/from/env"),
                ("MBX_REMOTE_URL", "https://env.example"),
                ("MBX_REMOTE_MODE", "write-only"),
                ("MBX_HTTP_TIMEOUT", "250ms"),
                ("MBX_GC_MAX_SIZE", "2GiB"),
                ("MBX_TARGET_ROOT", "/from/env/targets"),
            ],
        )
        .unwrap();

        assert_eq!(config.cache_dir, PathBuf::from("/from/env"));
        assert_eq!(config.remote.url.unwrap(), "https://env.example");
        assert_eq!(config.remote.mode, RemoteCacheMode::WriteOnly);
        assert_eq!(config.http.timeout, Duration::from_millis(250));
        assert_eq!(config.gc.max_bytes, 2 * 1024 * 1024 * 1024);
        // Values absent from the environment still come from the file.
        assert_eq!(config.remote.namespace.unwrap(), "file");
        assert_eq!(
            config.remote.s3_conditional_writes,
            S3ConditionalWrites::Required
        );
        assert_eq!(config.http.retries, 9);
        assert!(!config.gc.auto);
        assert_eq!(config.gc.interval, Duration::from_secs(6 * 60 * 60));
        assert_eq!(config.target.root, PathBuf::from("/from/env/targets"));
        assert!(config.target.views);
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_is_none_when_environment_is_empty() {
        assert_cache_root_resolvers_match(
            "cache_root_is_none_when_environment_is_empty",
            CacheRootCase::EmptyEnvironment,
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_matches_config_when_environment_is_non_unicode() {
        assert_cache_root_resolvers_match(
            "cache_root_matches_config_when_environment_is_non_unicode",
            CacheRootCase::NonUnicodeEnvironment,
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_uses_file_config_when_environment_is_absent() {
        assert_cache_root_resolvers_match(
            "cache_root_uses_file_config_when_environment_is_absent",
            CacheRootCase::NoEnvironmentWithFile,
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_uses_xdg_config_when_cache_environment_is_absent() {
        assert_cache_root_resolvers_match(
            "cache_root_uses_xdg_config_when_cache_environment_is_absent",
            CacheRootCase::XdgConfigFile,
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_uses_valid_environment_before_file_config() {
        assert_cache_root_resolvers_match(
            "cache_root_uses_valid_environment_before_file_config",
            CacheRootCase::ValidEnvironment,
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_root_uses_platform_default_without_environment_or_file() {
        assert_cache_root_resolvers_match(
            "cache_root_uses_platform_default_without_environment_or_file",
            CacheRootCase::Default,
        );
    }

    #[test]
    fn cache_root_is_none_when_environment_is_empty_on_all_platforms() {
        if std::env::var_os(CACHE_ROOT_EMPTY_TEST_CHILD).is_some() {
            let config = configured(None, &[("MBX_CACHE_DIR", "")])
                .expect("an empty cache root should resolve through the environment layer");
            assert_eq!(config.cache_dir, PathBuf::new());

            assert_eq!(mbx_cache_cargo::cache_root(), None);
            return;
        }

        let executable = std::env::current_exe().unwrap();
        let test_name =
            "config::tests::cache_root_is_none_when_environment_is_empty_on_all_platforms";
        let mut command = std::process::Command::new(executable);
        command
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| {
                !name
                    .to_string_lossy()
                    .to_ascii_uppercase()
                    .starts_with("MBX_")
            }))
            .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
            .env(CACHE_ROOT_EMPTY_TEST_CHILD, "1")
            .env("MBX_CACHE_DIR", "");

        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "empty cache-root case failed:\n{stdout}\n{stderr}",
        );
    }

    #[test]
    fn private_shims_resolve_relative_to_the_cache_and_environment_overrides_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        let private = directory.path().join("private shims");
        let cache_text = cache.to_str().unwrap();
        let from_file = configured(
            Some("shims_dir = 'worker/shims'"),
            &[("MBX_CACHE_DIR", cache_text)],
        )
        .unwrap();
        assert_eq!(from_file.shims_dir, cache.join("worker/shims"));
        let from_environment = configured(
            Some("shims_dir = 'worker/shims'"),
            &[
                ("MBX_CACHE_DIR", cache_text),
                ("MBX_SHIMS_DIR", private.to_str().unwrap()),
            ],
        )
        .unwrap();
        assert_eq!(from_environment.shims_dir, private);
        assert_eq!(from_environment.store_dir(), cache.join("actions"));
        let relative = configured(
            None,
            &[("MBX_CACHE_DIR", cache_text), ("MBX_SHIMS_DIR", "local")],
        )
        .unwrap();
        assert_eq!(relative.shims_dir, cache.join("local"));
    }

    #[test]
    fn relative_shims_cannot_traverse_above_the_cache_root() {
        for path in ["../private", "worker/../../private", "../cache/private"] {
            let error = configured(None, &[("MBX_SHIMS_DIR", path)]).unwrap_err();
            assert!(error.to_string().contains("invalid shims_dir"), "{error}");
            let file = format!("shims_dir = '{path}'");
            assert!(configured(Some(&file), &[]).is_err());
        }
    }

    #[test]
    fn shims_reject_empty_and_empty_normalizing_paths() {
        for path in ["", ".", "./", "a/.."] {
            let file = format!("shims_dir = '{path}'");
            for result in [
                configured(None, &[("MBX_SHIMS_DIR", path)]),
                configured(Some(&file), &[]),
            ] {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("invalid shims_dir"), "{error}");
            }
        }
    }

    #[test]
    fn relative_shims_normalize_parent_components_within_the_cache_root() {
        let config = configured(None, &[("MBX_SHIMS_DIR", "worker/../private/./shims")]).unwrap();
        assert_eq!(config.shims_dir, config.cache_dir.join("private/shims"));
    }

    #[test]
    fn defaults_apply_without_configuration() {
        let (config, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(
            config.remote.s3_conditional_writes,
            S3ConditionalWrites::Auto
        );
        assert_eq!(config.remote.s3_compression, S3Compression::None);
        assert_eq!(
            config.remote.s3_compression_level,
            DEFAULT_S3_COMPRESSION_LEVEL
        );
        assert_eq!(config.http.timeout, DEFAULT_HTTP_TIMEOUT);
        assert_eq!(config.http.download_timeout, DEFAULT_HTTP_DOWNLOAD_TIMEOUT);
        assert_eq!(config.http.retries, DEFAULT_HTTP_RETRIES);
        assert_eq!(config.remote.mode, RemoteCacheMode::ReadWrite);
        assert!(config.remote.url.is_none());
        assert!(!config.verify);
        assert!(!config.incremental);
        assert!(config.share_out_dir);
        assert!(config.build_script_execution);
        assert!(config.store_dir().ends_with("actions"));
        assert_eq!(config.shims_dir, config.cache_dir.join("shims"));
        assert!(config.gc.auto, "collection runs until it is turned off");
        assert_eq!(config.gc.max_bytes, 20 * GIB, "5% of a 400GiB disk");
        assert_eq!(config.gc.interval, DEFAULT_GC_INTERVAL);
        assert!(
            config.target.views,
            "eligible target directories are managed"
        );
        assert_eq!(config.target.root, config.cache_dir.join("targets"));
        // Collection of live target directories is on by default; leaving these
        // unset is what used to let a disk fill up indefinitely.
        assert_eq!(
            retention.target_max_bytes,
            Some(40 * GIB),
            "10% of a 400GiB disk"
        );
        assert_eq!(retention.target_max_age, Some(DEFAULT_TARGET_MAX_AGE));
        assert_eq!(retention.incremental_max_bytes, Some(20 * GIB));
        assert_eq!(retention.incremental_max_age, Some(DEFAULT_TARGET_MAX_AGE));
        assert_eq!(
            retention.max_total_bytes, None,
            "a combined budget stays opt-in"
        );
        assert_eq!(retention.min_free, Some(MinFree::ShareOfDisk));
        assert_eq!(
            retention.max_growth_bytes,
            Some(5 * GIB),
            "a tenth of the 20GiB store budget is under the floor"
        );
    }

    #[test]
    fn the_free_space_minimum_scales_with_each_disk() {
        let share = MinFree::ShareOfDisk;
        assert_eq!(share.bytes(32 * GIB), 5 * GIB, "the floor on a small disk");
        assert_eq!(share.bytes(256 * GIB), 25 * GIB);
        assert_eq!(share.bytes(4_096 * GIB), 50 * GIB, "the ceiling");
        assert_eq!(MinFree::Bytes(GIB).bytes(4_096 * GIB), GIB);
    }

    #[test]
    fn the_default_free_space_minimum_fits_a_disk_smaller_than_its_floor() {
        let share = MinFree::ShareOfDisk;
        assert_eq!(
            share.bytes(4 * GIB),
            GIB,
            "a 4 GiB cache volume can never have 5 GiB free"
        );
        assert_eq!(share.bytes(16 * GIB), 4 * GIB);
        assert_eq!(
            share.bytes(20 * GIB),
            5 * GIB,
            "the floor stands from 20 GiB up"
        );
        for total in [1, 4_096, GIB, 4 * GIB, 5 * GIB, 6 * GIB, 19 * GIB] {
            assert!(
                share.bytes(total) < total,
                "a {total}-byte disk must be able to meet its own minimum"
            );
        }
        assert_eq!(
            MinFree::Bytes(5 * GIB).bytes(4 * GIB),
            5 * GIB,
            "a configured size stands"
        );
    }

    #[test]
    fn the_free_space_minimum_can_be_set_or_turned_off() {
        let (_, retention) =
            configured_retention(None, &[("MBX_GC_MIN_FREE_SIZE", "8GiB")]).unwrap();
        assert_eq!(retention.min_free, Some(MinFree::Bytes(8 * GIB)));
        let (_, retention) =
            configured_retention(Some("[gc]\nmin_free_size = \"none\""), &[]).unwrap();
        assert_eq!(retention.min_free, None);
        let error = configured_retention(None, &[("MBX_GC_MIN_FREE_SIZE", "lots")]).unwrap_err();
        assert!(
            format!("{error:#}").contains("gc.min_free_size"),
            "{error:#}"
        );
    }

    #[test]
    fn the_growth_limit_follows_the_store_budget_and_can_be_set_or_turned_off() {
        assert_eq!(default_max_growth(300 * GIB), 30 * GIB);
        assert_eq!(default_max_growth(50 * GIB), 5 * GIB);
        assert_eq!(default_max_growth(GIB), 5 * GIB, "the floor");

        let (config, retention) =
            configured_retention(None, &[("MBX_GC_MAX_SIZE", "300GiB")]).unwrap();
        assert_eq!(config.gc.max_bytes, 300 * GIB);
        assert_eq!(retention.max_growth_bytes, Some(30 * GIB));
        // A combined budget is the store's when the store has none of its own.
        let (_, retention) =
            configured_retention(Some("[gc]\nmax_total_size = \"100GiB\""), &[]).unwrap();
        assert_eq!(retention.max_growth_bytes, Some(10 * GIB));

        let (_, retention) = configured_retention(
            None,
            &[
                ("MBX_GC_MAX_SIZE", "300GiB"),
                ("MBX_GC_MAX_GROWTH_SIZE", "8GiB"),
            ],
        )
        .unwrap();
        assert_eq!(retention.max_growth_bytes, Some(8 * GIB));
        let (_, retention) =
            configured_retention(Some("[gc]\nmax_growth_size = \"2GiB\""), &[]).unwrap();
        assert_eq!(retention.max_growth_bytes, Some(2 * GIB));
        let (_, retention) =
            configured_retention(Some("[gc]\nmax_growth_size = \"none\""), &[]).unwrap();
        assert_eq!(retention.max_growth_bytes, None);
        let (_, retention) =
            configured_retention(None, &[("MBX_GC_MAX_GROWTH_SIZE", "none")]).unwrap();
        assert_eq!(retention.max_growth_bytes, None);
        // The free-space minimum is a separate setting.
        let (_, retention) =
            configured_retention(Some("[gc]\nmin_free_size = \"none\""), &[]).unwrap();
        assert_eq!(retention.max_growth_bytes, Some(5 * GIB));

        let error = configured_retention(None, &[("MBX_GC_MAX_GROWTH_SIZE", "lots")]).unwrap_err();
        assert!(
            format!("{error:#}").contains("gc.max_growth_size"),
            "{error:#}"
        );
        assert_eq!(
            retention.sweep_triggers(),
            SweepTriggers {
                min_free: None,
                max_growth_bytes: Some(5 * GIB),
            }
        );
    }

    #[test]
    fn the_store_reserve_defaults_to_two_gib_and_can_be_set_or_turned_off() {
        let (config, _) = configured_retention(None, &[]).unwrap();
        assert_eq!(config.gc.store_reserve, Some(2 * GIB));
        let (config, _) =
            configured_retention(None, &[("MBX_GC_STORE_RESERVE_SIZE", "512MiB")]).unwrap();
        assert_eq!(config.gc.store_reserve, Some(512 * 1024 * 1024));
        let (config, _) =
            configured_retention(Some("[gc]\nstore_reserve_size = \"none\""), &[]).unwrap();
        assert_eq!(config.gc.store_reserve, None);
        // The sweep's free-space minimum is a separate setting.
        let (config, _) = configured_retention(None, &[("MBX_GC_MIN_FREE_SIZE", "8GiB")]).unwrap();
        assert_eq!(config.gc.store_reserve, Some(2 * GIB));
        let error =
            configured_retention(None, &[("MBX_GC_STORE_RESERVE_SIZE", "lots")]).unwrap_err();
        assert!(
            format!("{error:#}").contains("gc.store_reserve_size"),
            "{error:#}"
        );
    }

    #[test]
    fn the_build_server_budget_scales_with_the_cache_disk_and_can_be_set_or_turned_off() {
        let (_, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(
            retention.build_server_max_bytes,
            Some(20 * GIB),
            "5% of a 400GiB disk"
        );
        for (disk, budget) in [(40 * GIB, 5 * GIB), (1800 * GIB, 50 * GIB)] {
            let (_, settings) = configured_measuring(None, &[], |_| Some(disk)).unwrap();
            assert_eq!(settings.retention.build_server_max_bytes, Some(budget));
        }
        let (_, retention) =
            configured_retention(None, &[("MBX_GC_BUILD_SERVER_MAX_SIZE", "8GiB")]).unwrap();
        assert_eq!(retention.build_server_max_bytes, Some(8 * GIB));
        let (_, retention) =
            configured_retention(Some("[gc]\nbuild_server_max_size = \"none\""), &[]).unwrap();
        assert_eq!(retention.build_server_max_bytes, None);
        let error =
            configured_retention(None, &[("MBX_GC_BUILD_SERVER_MAX_SIZE", "lots")]).unwrap_err();
        assert!(
            format!("{error:#}").contains("gc.build_server_max_size"),
            "{error:#}"
        );
    }

    #[test]
    fn target_precedence_reads_lists_from_the_file_and_environment() {
        let (_, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(
            retention.target_precedence,
            crate::target::Precedence::default()
        );

        let (_, retention) = configured_retention(
            Some("[target]\nkeep = [\"~/src/app\"]\nevict_first = [\".claude/worktrees\"]"),
            &[],
        )
        .unwrap();
        let home = dirs::home_dir().unwrap();
        let home = std::fs::canonicalize(&home).unwrap_or(home);
        assert_eq!(retention.target_precedence.keep, [home.join("src/app")]);
        assert_eq!(
            retention.target_precedence.evict_first,
            [PathBuf::from(".claude/worktrees")]
        );

        let (_, retention) = configured_retention(
            None,
            &[("MBX_TARGET_EVICT_FIRST", ".claude/worktrees, scratch")],
        )
        .unwrap();
        assert_eq!(
            retention.target_precedence.evict_first,
            [PathBuf::from(".claude/worktrees"), PathBuf::from("scratch")]
        );
    }

    #[test]
    fn a_home_relative_pattern_without_a_home_is_an_error() {
        let entries = ["~/src/app".to_string(), "scratch".to_string()];

        let error = checkout_patterns(Some(&entries), None).unwrap_err();
        assert!(format!("{error:#}").contains("~/src/app"), "{error:#}");
        assert_eq!(
            checkout_patterns(Some(&entries[1..]), None).unwrap(),
            [PathBuf::from("scratch")],
            "entries that need no home still load"
        );
        assert_eq!(
            checkout_patterns(
                Some(&entries[..1]),
                Some(PathBuf::from("/nonexistent-home"))
            )
            .unwrap(),
            [PathBuf::from("/nonexistent-home/src/app")]
        );
    }

    #[test]
    fn path_specific_storage_defaults_on_and_environment_overrides_file() {
        let (config, _) = configured_retention(None, &[]).unwrap();
        assert!(config.cc_store_path_specific);
        let (config, _) =
            configured_retention(Some("cc_store_path_specific = false"), &[]).unwrap();
        assert!(!config.cc_store_path_specific);
        let (config, _) = configured_retention(
            Some("cc_store_path_specific = false"),
            &[("MBX_CC_STORE_PATH_SPECIFIC", "1")],
        )
        .unwrap();
        assert!(config.cc_store_path_specific);
    }

    #[test]
    fn budgets_scale_with_the_disk_within_bounds() {
        let cases = [
            // A small disk lands on the floors rather than a cache too small
            // to ever hit in.
            (Some(32 * GIB), STORE_BUDGET.floor, TARGET_BUDGET.floor),
            (Some(400 * GIB), 20 * GIB, 40 * GIB),
            // 5% and 10% of 1TiB are 51.2 and 102.4 GiB: the first rounds down
            // to a whole increment, the second meets its ceiling.
            (Some(1_024 * GIB), 50 * GIB, MAX_TARGET_BUDGET),
            // A large shared disk can give the store more than the old 100GiB
            // ceiling while managed targets remain capped there.
            (Some(8_000 * GIB), 400 * GIB, MAX_TARGET_BUDGET),
            // The store still has a ceiling on exceptionally large disks.
            (Some(20_000 * GIB), MAX_STORE_BUDGET, MAX_TARGET_BUDGET),
            // An unmeasurable disk uses the fixed fallbacks.
            (None, STORE_BUDGET.fallback, TARGET_BUDGET.fallback),
        ];
        for (disk, store, target) in cases {
            let (config, settings) = configured_on_disk(None, &[], disk).unwrap();
            let retention = settings.retention;
            assert_eq!(config.gc.max_bytes, store, "store budget for {disk:?}");
            assert_eq!(
                retention.target_max_bytes,
                Some(target),
                "target budget for {disk:?}"
            );
        }
    }

    #[test]
    fn a_scaled_budget_is_always_a_whole_increment() {
        // Awkward disk sizes are the point: 5% of 333GiB is 16.65GiB, which
        // should be reported as a number somebody could have chosen.
        for disk_gib in [17_u64, 63, 333, 500, 999, 1_500, 4_000] {
            for budget in [STORE_BUDGET, TARGET_BUDGET, INCREMENTAL_BUDGET] {
                let resolved = budget.resolve(Some(disk_gib * GIB));
                assert_eq!(
                    resolved % BUDGET_INCREMENT,
                    0,
                    "{resolved} is not a whole increment for a {disk_gib}GiB disk"
                );
                assert!(resolved >= budget.floor);
                assert!(resolved <= budget.ceiling);
            }
        }
    }

    #[test]
    fn rounding_never_hands_out_more_than_the_share() {
        // Rounded down, never to nearest: a budget must not exceed the share of
        // the disk it was allowed, floors aside.
        for disk_gib in [200_u64, 333, 617, 1_000] {
            let total = disk_gib * GIB;
            let resolved = STORE_BUDGET.resolve(Some(total));
            let share = (total / 100) * STORE_BUDGET.percent;
            assert!(
                resolved <= share.max(STORE_BUDGET.floor),
                "{resolved} exceeds the {share} share of a {disk_gib}GiB disk"
            );
        }
    }

    #[test]
    fn configured_budgets_outrank_the_disk() {
        let (config, settings) = configured_on_disk(
            None,
            &[("MBX_GC_MAX_SIZE", "3GiB"), ("MBX_TARGET_MAX_SIZE", "7GiB")],
            Some(8_000 * GIB),
        )
        .unwrap();
        let retention = settings.retention;

        assert_eq!(config.gc.max_bytes, 3 * GIB);
        assert_eq!(retention.target_max_bytes, Some(7 * GIB));
        assert_eq!(
            retention.incremental_max_bytes,
            Some(MAX_INCREMENTAL_BUDGET)
        );
    }

    #[test]
    fn each_budget_is_sized_from_the_disk_that_holds_it() {
        // A scratch volume for targets is exactly why these are measured apart:
        // sizing a 4TiB disk from a 64GiB home directory would prune it to the
        // floor.
        let (config, settings) = configured_measuring(
            None,
            &[("MBX_CACHE_DIR", "/cache"), ("MBX_TARGET_ROOT", "/scratch")],
            |path| {
                Some(if path.starts_with("/scratch") {
                    4_000 * GIB
                } else {
                    64 * GIB
                })
            },
        )
        .unwrap();

        assert_eq!(config.gc.max_bytes, STORE_BUDGET.floor, "5% of 64GiB");
        assert_eq!(
            settings.retention.incremental_max_bytes,
            Some(INCREMENTAL_BUDGET.floor),
            "5% of 64GiB, at the floor"
        );
        assert_eq!(
            settings.retention.target_max_bytes,
            Some(MAX_TARGET_BUDGET),
            "10% of 4TiB, at the ceiling"
        );
    }

    #[test]
    fn the_store_budget_cannot_be_disabled() {
        let error = configured(None, &[("MBX_GC_MAX_SIZE", "none")])
            .expect_err("an unbounded store is what collection exists to prevent");
        let message = format!("{error:#}");
        assert!(
            message.contains("cannot be disabled"),
            "the error should say why rather than blame a float: {message}"
        );
    }

    #[test]
    fn compiler_version_collection_is_off_until_configured() {
        let (_, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(retention.rustc_max_age, None);
        let (_, retention) =
            configured_retention(Some("[gc]\nrustc_max_age = \"90d\""), &[]).unwrap();
        assert_eq!(
            retention.rustc_max_age,
            Some(Duration::from_secs(90 * 86_400))
        );
        let (_, retention) =
            configured_retention(None, &[("MBX_GC_RUSTC_MAX_AGE", "30d")]).unwrap();
        assert_eq!(
            retention.rustc_max_age,
            Some(Duration::from_secs(30 * 86_400))
        );
    }

    #[test]
    fn none_turns_a_retention_limit_off() {
        let (_, retention) = configured_retention(
            None,
            &[
                ("MBX_TARGET_MAX_SIZE", "none"),
                ("MBX_TARGET_MAX_AGE", "NONE"),
                ("MBX_GC_INCREMENTAL_MAX_SIZE", "none"),
                ("MBX_GC_INCREMENTAL_MAX_AGE", "none"),
                ("MBX_GC_MAX_TOTAL_SIZE", "None"),
            ],
        )
        .unwrap();

        assert_eq!(retention.target_max_bytes, None);
        assert_eq!(retention.target_max_age, None);
        assert_eq!(retention.incremental_max_bytes, None);
        assert_eq!(retention.incremental_max_age, None);
        assert_eq!(retention.max_total_bytes, None);
    }

    #[test]
    fn the_unconfigured_retention_default_still_collects() {
        // Paths that resolve no configuration must not silently stop pruning.
        let retention = RetentionSettings::default();
        assert_eq!(retention.target_max_bytes, Some(TARGET_BUDGET.fallback));
        assert_eq!(retention.target_max_age, Some(DEFAULT_TARGET_MAX_AGE));
        assert_eq!(
            retention.incremental_max_bytes,
            Some(INCREMENTAL_BUDGET.fallback)
        );
        assert_eq!(retention.incremental_max_age, Some(DEFAULT_TARGET_MAX_AGE));
    }

    #[test]
    fn a_total_budget_replaces_only_implicit_size_limits() {
        for (total, incremental) in [
            (10 * 1024 * GIB, 1024 * GIB),
            (100 * GIB, 10 * GIB),
            (50 * GIB, 10 * GIB),
            (8 * GIB, 8 * GIB),
            (123 * GIB + 7, (123 * GIB + 7) / 10),
        ] {
            let value = format!("{total}B");
            let (config, settings) =
                configured_measuring(None, &[("MBX_GC_MAX_TOTAL_SIZE", &value)], |_| {
                    panic!("a total budget needs no disk-scaled defaults")
                })
                .unwrap();
            assert_eq!(config.gc.max_bytes, total);
            assert_eq!(settings.retention.max_total_bytes, Some(total));
            assert_eq!(settings.retention.target_max_bytes, None);
            assert_eq!(settings.retention.incremental_max_bytes, Some(incremental));
            assert_eq!(
                settings.retention.build_server_max_bytes,
                Some(BUILD_SERVER_BUDGET.fallback),
                "build-server inputs are outside the total"
            );
            assert_eq!(settings.retention.min_free, Some(MinFree::ShareOfDisk));
            assert_eq!(
                settings.retention.target_max_age,
                Some(DEFAULT_TARGET_MAX_AGE)
            );
        }

        let (config, settings) = configured_for_cli(
            Some(
                r#"
learned_incremental_max_size = "2GiB"
[target]
max_size = "3GiB"
[gc]
max_total_size = "10GiB"
max_size = "4GiB"
incremental_max_size = "5GiB"
"#,
            ),
            &[],
        )
        .unwrap();
        assert_eq!(config.gc.max_bytes, 4 * GIB);
        assert_eq!(settings.retention.target_max_bytes, Some(3 * GIB));
        assert_eq!(settings.retention.incremental_max_bytes, Some(5 * GIB));

        let (_, settings) = configured_for_cli(
            Some(
                r#"
learned_incremental_max_size = "none"
[target]
max_size = "none"
[gc]
max_total_size = "10GiB"
incremental_max_size = "none"
"#,
            ),
            &[],
        )
        .unwrap();
        assert_eq!(settings.retention.target_max_bytes, None);
        assert_eq!(settings.retention.incremental_max_bytes, None);
    }

    #[test]
    fn disabling_the_total_budget_restores_component_defaults() {
        let (expected_config, expected) = configured_for_cli(None, &[]).unwrap();
        let (config, settings) = configured_for_cli(
            Some("[gc]\nmax_total_size = \"1GiB\""),
            &[("MBX_GC_MAX_TOTAL_SIZE", "none")],
        )
        .unwrap();
        assert_eq!(config.gc.max_bytes, expected_config.gc.max_bytes);
        assert_eq!(settings.retention.max_total_bytes, None);
        assert_eq!(
            settings.retention.target_max_bytes,
            expected.retention.target_max_bytes
        );
        assert_eq!(
            settings.retention.incremental_max_bytes,
            expected.retention.incremental_max_bytes
        );
    }

    #[test]
    fn reads_target_and_whole_cache_retention_limits() {
        let (_, retention) = configured_retention(
            None,
            &[
                ("MBX_TARGET_MAX_SIZE", "8GiB"),
                ("MBX_TARGET_MAX_AGE", "14d"),
                ("MBX_GC_INCREMENTAL_MAX_SIZE", "9GiB"),
                ("MBX_GC_INCREMENTAL_MAX_AGE", "21d"),
                ("MBX_GC_MAX_TOTAL_SIZE", "12GiB"),
            ],
        )
        .unwrap();

        assert_eq!(retention.target_max_bytes, Some(8 * 1024 * 1024 * 1024));
        assert_eq!(
            retention.target_max_age,
            Some(Duration::from_secs(14 * 86_400))
        );
        assert_eq!(retention.incremental_max_bytes, Some(9 * GIB));
        assert_eq!(
            retention.incremental_max_age,
            Some(Duration::from_secs(21 * 86_400))
        );
        assert_eq!(retention.max_total_bytes, Some(12 * 1024 * 1024 * 1024));
    }

    #[test]
    fn managed_targets_can_be_turned_off() {
        for value in ["0", "false", "no", "off", ""] {
            let config = configured(None, &[("MBX_TARGET_VIEWS", value)]).unwrap();
            assert!(
                !config.target.views,
                "MBX_TARGET_VIEWS={value:?} should disable managed targets"
            );
        }
    }

    #[test]
    fn relative_target_roots_are_anchored_to_the_cache_directory() {
        let config = configured(
            None,
            &[
                ("MBX_CACHE_DIR", "/cache"),
                ("MBX_TARGET_ROOT", "target-views"),
            ],
        )
        .unwrap();

        assert_eq!(config.target.root, PathBuf::from("/cache/target-views"));
    }

    #[test]
    fn rejects_unparseable_values() {
        assert!(configured(None, &[("MBX_REMOTE_MODE", "sideways")]).is_err());
        assert!(configured(None, &[("MBX_HTTP_TIMEOUT", "later")]).is_err());
        assert!(configured(None, &[("MBX_HTTP_RETRIES", "many")]).is_err());
        assert!(configured(None, &[("MBX_GC_MAX_SIZE", "lots")]).is_err());
        assert!(configured(None, &[("MBX_GC_MAX_TOTAL_SIZE", "lots")]).is_err());
        assert!(configured(None, &[("MBX_GC_INTERVAL", "later")]).is_err());
        assert!(configured(None, &[("MBX_TARGET_MAX_SIZE", "lots")]).is_err());
        assert!(configured(None, &[("MBX_TARGET_MAX_AGE", "later")]).is_err());
        // A budget that cannot be read must not be guessed at, and neither must
        // a switch: silently collecting to the wrong number, or not at all, is
        // worse than saying so.
        assert!(configured(None, &[("MBX_GC_AUTO", "maybe")]).is_err());
        assert!(configured(None, &[("MBX_TARGET_VIEWS", "sometimes")]).is_err());
    }

    #[test]
    fn collection_runs_until_it_is_turned_off() {
        for value in ["0", "false", "no", "off", ""] {
            let config = configured(None, &[("MBX_GC_AUTO", value)]).unwrap();
            assert!(!config.gc.auto, "MBX_GC_AUTO={value:?} should disable");
        }
        for value in ["1", "true", "yes", "on", "ON"] {
            let config = configured(None, &[("MBX_GC_AUTO", value)]).unwrap();
            assert!(config.gc.auto, "MBX_GC_AUTO={value:?} should enable");
        }
    }

    #[test]
    fn reads_a_budget_in_either_unit_convention() {
        // `20GB` and `20GiB` are different numbers and sizes are reported back
        // in IEC, so both spellings have to mean exactly what they say.
        for (value, expected) in [
            ("20GiB", 20 * 1024 * 1024 * 1024),
            ("20GB", 20_000_000_000),
            ("1024", 1024),
        ] {
            let config = configured(None, &[("MBX_GC_MAX_SIZE", value)]).unwrap();
            assert_eq!(config.gc.max_bytes, expected, "{value} should parse");
        }
    }

    #[test]
    fn the_environment_can_turn_off_what_the_file_turned_on() {
        let file = "incremental = true";
        let config = configured(Some(file), &[]).unwrap();
        assert!(config.incremental);
        let config = configured(Some(file), &[("MBX_INCREMENTAL", "0")]).unwrap();
        assert!(!config.incremental);
    }

    #[test]
    fn eager_incremental_is_opt_in_and_workspace_policy_respects_environment() {
        assert!(!configured(None, &[]).unwrap().eager_incremental);
        assert!(
            configured(None, &[("MBX_EAGER_INCREMENTAL", "1")])
                .unwrap()
                .eager_incremental
        );
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "eager_incremental = true",
        )
        .unwrap();
        let mut config = configured(Some("eager_incremental = false"), &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
        assert!(config.eager_incremental);
        let mut config = configured(
            Some("eager_incremental = true"),
            &[("MBX_EAGER_INCREMENTAL", "0")],
        )
        .unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |name| name == "MBX_EAGER_INCREMENTAL")
            .unwrap();
        assert!(!config.eager_incremental);
    }

    #[test]
    fn shared_incremental_follows_ci_unless_set_and_is_off_while_verifying() {
        let unset = configured(None, &[]).unwrap();
        assert!(unset.shared_incremental_enabled_in(true));
        assert!(!unset.shared_incremental_enabled_in(false));
        for value in ["1", "true"] {
            let config = configured(None, &[("MBX_SHARED_INCREMENTAL", value)]).unwrap();
            assert!(config.shared_incremental_enabled_in(false), "{value}");
        }
        for value in ["0", "false"] {
            let config = configured(None, &[("MBX_SHARED_INCREMENTAL", value)]).unwrap();
            assert!(!config.shared_incremental_enabled_in(true), "{value}");
        }
        let file = configured(Some("shared_incremental = false"), &[]).unwrap();
        assert!(!file.shared_incremental_enabled_in(true));
        let verifying = configured(
            None,
            &[("MBX_SHARED_INCREMENTAL", "1"), ("MBX_VERIFY", "1")],
        )
        .unwrap();
        assert!(!verifying.shared_incremental_enabled_in(true));

        // A workspace file can set it, the environment wins, and verifying
        // still turns it off.
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "shared_incremental = true",
        )
        .unwrap();
        let mut config = configured(None, &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
        assert!(config.shared_incremental_enabled_in(false));
        let mut config = configured(None, &[("MBX_SHARED_INCREMENTAL", "0")]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |name| name == "MBX_SHARED_INCREMENTAL")
            .unwrap();
        assert!(!config.shared_incremental_enabled_in(true));
        let mut config = configured(None, &[("MBX_VERIFY", "1")]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
        assert!(!config.shared_incremental_enabled_in(true));
    }

    #[test]
    fn compiler_warm_follows_ci_unless_set() {
        let unset = configured(None, &[]).unwrap();
        assert!(unset.compiler_warm_enabled_in(true));
        assert!(!unset.compiler_warm_enabled_in(false));
        for value in ["1", "true"] {
            let config = configured(None, &[("MBX_COMPILER_WARM", value)]).unwrap();
            assert!(config.compiler_warm_enabled_in(false), "{value}");
        }
        for value in ["0", "false"] {
            let config = configured(None, &[("MBX_COMPILER_WARM", value)]).unwrap();
            assert!(!config.compiler_warm_enabled_in(true), "{value}");
        }
        let file = configured(Some("compiler_warm = false"), &[]).unwrap();
        assert!(!file.compiler_warm_enabled_in(true));
        let file = configured(Some("compiler_warm = true"), &[]).unwrap();
        assert!(file.compiler_warm_enabled_in(false));

        // A machine setting, not a workspace one: a checked-in `.mbx.toml`
        // cannot set it.
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(".mbx.toml"), "compiler_warm = true").unwrap();
        let mut config = configured(None, &[]).unwrap();
        assert!(
            config
                .apply_workspace_policy_with(directory.path(), |_| false)
                .is_err()
        );
    }

    #[test]
    fn store_hardlink_follows_ci_unless_set() {
        let unset = configured(None, &[]).unwrap();
        assert!(unset.store_hardlink_enabled_in(true));
        assert!(!unset.store_hardlink_enabled_in(false));
        for value in ["1", "true"] {
            let config = configured(None, &[("MBX_STORE_HARDLINK", value)]).unwrap();
            assert!(config.store_hardlink_enabled_in(false), "{value}");
        }
        for value in ["0", "false"] {
            let config = configured(None, &[("MBX_STORE_HARDLINK", value)]).unwrap();
            assert!(!config.store_hardlink_enabled_in(true), "{value}");
        }
        let file = configured(Some("store_hardlink = false"), &[]).unwrap();
        assert!(!file.store_hardlink_enabled_in(true));
        let file = configured(Some("store_hardlink = true"), &[]).unwrap();
        assert!(file.store_hardlink_enabled_in(false));
    }

    /// Retired values still parse so existing configuration remains valid.
    #[test]
    fn retired_seed_incremental_accepts_config_and_environment() {
        assert!(configured_for_cli(None, &[]).unwrap().1._seed_incremental);
        assert!(
            !configured_for_cli(None, &[])
                .unwrap()
                .1
                .retired_seed_setting
        );
        assert!(
            configured_for_cli(Some("seed_incremental = false"), &[])
                .unwrap()
                .1
                .retired_seed_setting
        );
        assert!(
            configured_for_cli(None, &[("MBX_SEED_INCREMENTAL", "0")])
                .unwrap()
                .1
                .retired_seed_setting
        );
        assert!(
            !configured_for_cli(Some("seed_incremental = false"), &[])
                .unwrap()
                .1
                ._seed_incremental
        );
        assert!(
            !configured_for_cli(None, &[("MBX_SEED_INCREMENTAL", "0")])
                .unwrap()
                .1
                ._seed_incremental
        );
        assert!(
            configured_for_cli(
                Some("seed_incremental = false"),
                &[("MBX_SEED_INCREMENTAL", "1")]
            )
            .unwrap()
            .1
            ._seed_incremental
        );
    }

    #[test]
    fn seed_incremental_config_ignores_inherited_session_policy() {
        for (file, inherited, expected) in [
            (None, "0", true),
            (Some("seed_incremental = false"), "1", false),
            (Some("seed_incremental = true"), "0", true),
        ] {
            assert_eq!(
                configured_for_cli(file, &[("MBX_SESSION_SEED_INCREMENTAL", inherited)])
                    .unwrap()
                    .1
                    ._seed_incremental,
                expected
            );
        }
    }

    #[test]
    fn learned_incremental_is_on_until_it_is_turned_off() {
        let (_, settings) = configured_for_cli(None, &[]).unwrap();
        assert!(settings.learned_incremental);

        let (_, settings) = configured_for_cli(None, &[("MBX_LEARNED_INCREMENTAL", "0")]).unwrap();
        assert!(!settings.learned_incremental);
    }

    #[test]
    fn removed_incremental_cap_is_ignored_without_hiding_other_errors() {
        let (_, settings) = configured_for_cli(None, &[]).unwrap();
        assert!(!settings.removed_incremental_cap);
        for value in ["2GiB", "none", "invalid"] {
            let contents = format!("learned_incremental_max_size = {value:?}");
            let (_, settings) = configured_for_cli(Some(&contents), &[]).unwrap();
            assert!(settings.removed_incremental_cap);
        }
        let error = configured_for_cli(
            Some("learned_incremental_max_size = \"2GiB\"\nunknown_key = true"),
            &[],
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown_key"));
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "learned_incremental_max_size = \"8GiB\"",
        )
        .unwrap();
        let (mut config, _) = configured_for_cli(None, &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
    }

    /// The default keeps the TUI's read cheap; diagnosing a miss on a large
    /// workspace needs more history than it allows.
    #[test]
    fn recorded_history_is_capped_by_default_and_can_be_lifted() {
        let (_, settings) = configured_for_cli(None, &[]).unwrap();
        assert_eq!(settings.events_max_size, Some(DEFAULT_EVENTS_MAX_SIZE));

        let (_, settings) = configured_for_cli(None, &[("MBX_EVENTS_MAX_SIZE", "256MiB")]).unwrap();
        assert_eq!(settings.events_max_size, Some(256 * 1024 * 1024));

        let (_, settings) = configured_for_cli(None, &[("MBX_EVENTS_MAX_SIZE", "none")]).unwrap();
        assert_eq!(settings.events_max_size, None);

        let error = configured_for_cli(None, &[("MBX_EVENTS_MAX_SIZE", "lots")]).unwrap_err();
        assert!(error.to_string().contains("events_max_size"));
    }

    #[test]
    fn workspace_policy_overrides_global_safe_settings() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "incremental = true\nshare_out_dir = true\nbuild_script_execution = true\n",
        )
        .unwrap();
        let mut config = configured(
            Some("incremental = false\nshare_out_dir = false\nbuild_script_execution = false"),
            &[],
        )
        .unwrap();

        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();

        assert!(config.incremental);
        assert!(config.share_out_dir);
        assert!(config.build_script_execution);
    }

    #[test]
    fn a_workspace_may_opt_in_to_caching_inside_its_own_wrapper() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "wrap_existing_wrapper = true\n",
        )
        .unwrap();

        let mut config = configured(None, &[]).unwrap();
        assert!(!config.wrap_existing_wrapper);
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
        assert!(config.wrap_existing_wrapper);

        // The environment variable wins, whatever the file says.
        let mut config = configured(None, &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |name| {
                name == "MBX_WRAP_EXISTING_WRAPPER"
            })
            .unwrap();
        assert!(!config.wrap_existing_wrapper);

        std::fs::write(
            directory.path().join(".mbx.toml"),
            "wrap_existing_wrapper = \"yes\"\n",
        )
        .unwrap();
        let error = configured(None, &[])
            .unwrap()
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap_err();
        assert!(error.to_string().contains("must be a boolean"));
    }

    #[test]
    fn linkers_are_selected_by_profile_and_target() {
        let file = r#"
[linker]
default = "system"

[linker.profiles.dev]
default = "wild@0.10.0"
aarch64-apple-darwin = "rust-lld"

[linker.profiles.release]
default = "rust-lld"
"#;
        let config = configured(Some(file), &[]).unwrap();

        assert_eq!(
            config.linker.for_build("dev", Some("aarch64-apple-darwin")),
            Some("rust-lld".into())
        );
        assert_eq!(
            config
                .linker
                .for_build("dev", Some("x86_64-unknown-linux-gnu")),
            Some("wild@0.10.0".into())
        );
        assert_eq!(
            config.linker.for_build("release", None),
            Some("rust-lld".into())
        );
        assert_eq!(config.linker.for_build("bench", None), None);
        assert_eq!(
            config
                .linker
                .for_build("debug", Some("x86_64-unknown-linux-gnu")),
            Some("wild@0.10.0".into()),
            "Cargo's debug profile inherits dev"
        );
    }

    #[test]
    fn linker_selectors_are_checked_when_the_configuration_loads() {
        let refused = |file| format!("{:#}", configured(Some(file), &[]).unwrap_err());
        assert_eq!(
            refused("[linker]\ndefault = \"__invalid__\""),
            "invalid linker.default: unknown linker selector `__invalid__`; use system, rust-lld, path:<executable>, or mold|wild@<version>"
        );
        assert_eq!(
            refused("[linker]\ndefault = \"mold@latest\""),
            "invalid linker.default: managed linker `mold` must name an exact version"
        );
        assert_eq!(
            refused("[linker.profiles.release]\nx86_64-unknown-linux-gnu = \"mold\""),
            "invalid linker.profiles.release.x86_64-unknown-linux-gnu: unknown linker selector `mold`; use system, rust-lld, path:<executable>, or mold|wild@<version>"
        );
        // The global file belongs to the user, so it may name an executable.
        let config = configured(Some("[linker]\ndefault = \"path:/opt/bin/ld\""), &[]).unwrap();
        assert_eq!(config.linker.default, "path:/opt/bin/ld");
    }

    #[test]
    fn workspace_linker_policy_overrides_the_global_selection() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[linker.profiles.dev]\ndefault = \"mold@2.42.0\"\n",
        )
        .unwrap();
        let mut config = configured(
            Some(
                "[linker.profiles.dev]\ndefault = \"system\"\naarch64-apple-darwin = \"rust-lld\"",
            ),
            &[],
        )
        .unwrap();

        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();

        assert_eq!(
            config
                .linker
                .for_build("dev", Some("x86_64-unknown-linux-gnu")),
            Some("mold@2.42.0".into())
        );
        assert_eq!(
            config.linker.for_build("dev", Some("aarch64-apple-darwin")),
            Some("rust-lld".into())
        );
    }

    #[test]
    fn workspace_linker_policy_preserves_unrelated_global_profiles() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[linker.profiles.dev]\ndefault = \"mold@2.42.0\"\n",
        )
        .unwrap();
        let mut config = configured(
            Some("[linker.profiles.release]\ndefault = \"rust-lld\""),
            &[],
        )
        .unwrap();

        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();

        assert_eq!(
            config.linker.for_build("release", None),
            Some("rust-lld".into())
        );
        assert_eq!(
            config.linker.for_build("dev", None),
            Some("mold@2.42.0".into())
        );
    }

    #[test]
    fn workspace_policy_refuses_remote_trust_writes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[remote]\ntrust_writes = true\n",
        )
        .unwrap();
        let mut config = configured(None, &[]).unwrap();

        let error = config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap_err();

        assert!(format!("{error:?}").contains("unsupported workspace setting \"remote\""));
        assert!(!config.remote.trust_writes);
    }

    #[test]
    fn workspace_linker_policy_rejects_executable_paths() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[linker.profiles.dev]\ndefault = \"path:./linker\"\n",
        )
        .unwrap();
        let mut config = configured(None, &[]).unwrap();

        let error = config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap_err();

        assert!(
            format!("{error:?}")
                .contains("workspace linker policy may not select an executable path")
        );
    }

    #[test]
    fn workspace_policy_accepts_scheduler_settings() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[scheduler]\nenabled = true\ncpus = 8\nreserve_cpus = 2\nmemory = \"6GiB\"\npriority = \"low\"\ntests = true\n",
        )
        .unwrap();
        let mut config = configured(None, &[("MBX_SCHEDULER", "false")]).unwrap();
        assert!(config.scheduler.memory_is_default);

        config
            .apply_workspace_policy_with(directory.path(), |name| name == "MBX_SCHEDULER")
            .unwrap();

        assert!(!config.scheduler.enabled, "the environment still wins");
        assert_eq!(config.scheduler.cpus, 8);
        assert_eq!(config.scheduler.reserve_cpus, 2);
        assert_eq!(config.scheduler.permits(), 6);
        assert_eq!(config.scheduler.memory_bytes, Some(6 * GIB));
        assert!(!config.scheduler.memory_is_default);
        assert_eq!(config.scheduler.priority, SchedulerPriority::Low);
        assert!(config.scheduler.tests);
    }

    #[test]
    fn environment_overrides_workspace_scheduler_policy() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "[scheduler]\ncpus = 8\nreserve_cpus = 2\nmemory = \"6GiB\"\npriority = \"low\"\n",
        )
        .unwrap();
        let environment = [
            ("MBX_SCHEDULER_CPUS", "5"),
            ("MBX_SCHEDULER_RESERVE_CPUS", "1"),
            ("MBX_SCHEDULER_MEMORY", "4GiB"),
            ("MBX_SCHEDULER_PRIORITY", "normal"),
        ];
        let mut config = configured(None, &environment).unwrap();

        config
            .apply_workspace_policy_with(directory.path(), |name| {
                environment.iter().any(|(key, _)| *key == name)
            })
            .unwrap();

        assert_eq!(config.scheduler.cpus, 5);
        assert_eq!(config.scheduler.reserve_cpus, 1);
        assert_eq!(config.scheduler.memory_bytes, Some(4 * GIB));
        assert_eq!(config.scheduler.priority, SchedulerPriority::Normal);
    }

    #[test]
    fn workspace_policy_validates_scheduler_settings() {
        for setting in [
            "[scheduler]\ncpus = 0",
            "[scheduler]\nreserve_cpus = -1",
            "[scheduler]\nmemory = \"plenty\"",
            "[scheduler]\npriority = \"urgent\"",
            "[scheduler]\nunknown = true",
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join(".mbx.toml"), setting).unwrap();
            let mut config = configured(None, &[]).unwrap();
            assert!(
                config
                    .apply_workspace_policy_with(directory.path(), |_| false)
                    .is_err(),
                "{setting:?} should be rejected"
            );
        }
    }

    #[test]
    fn environment_overrides_workspace_policy() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join(".mbx.toml"),
            "incremental = true\nshare_out_dir = true\nbuild_script_execution = true\n",
        )
        .unwrap();
        let mut config = configured(
            None,
            &[
                ("MBX_SHARE_OUT_DIR", "0"),
                ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
            ],
        )
        .unwrap();

        config
            .apply_workspace_policy_with(directory.path(), |_| true)
            .unwrap();

        assert!(!config.incremental);
        assert!(!config.share_out_dir);
        assert!(!config.build_script_execution);
    }

    #[test]
    fn workspace_policy_rejects_every_setting_outside_the_allowlist() {
        for setting in [
            "cache_dir = \"elsewhere\"",
            "verify = true",
            "[remote]\nurl = \"https://example.com\"",
            // Credentials and the store they authenticate to are a machine's
            // business, never a repository's.
            "[remote]\ns3_endpoint = \"https://store.example.com\"",
            "[remote]\ns3_region = \"us-west-2\"",
            "[gc]\nauto = false",
            "[target]\nviews = false",
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join(".mbx.toml"), setting).unwrap();
            let mut config = configured(None, &[]).unwrap();
            let error = config
                .apply_workspace_policy_with(directory.path(), |_| false)
                .unwrap_err();
            assert!(
                error.to_string().contains("unsupported workspace setting"),
                "{error}"
            );
        }
    }

    #[test]
    fn missing_workspace_policy_is_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = configured(None, &[]).unwrap();
        config
            .apply_workspace_policy_with(directory.path(), |_| false)
            .unwrap();
    }

    #[test]
    fn a_refused_value_names_its_setting_for_the_repair_hint() {
        let error = configured(Some("[gc]\ninterval = \"soon\"\n"), &[]).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Invalid>().map(|invalid| invalid.0),
            Some("gc.interval")
        );
        let error = configured(None, &[("MBX_SCHEDULER_CPUS", "0")]).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "invalid scheduler.cpus: must be a positive count"
        );
        let env = EnvLayer::new([("MBX_SCHEDULER_CPUS".to_string(), "0".to_string())]);
        assert_eq!(
            format!("{:#}", with_repair_hints(error, &env, None)),
            "invalid scheduler.cpus: must be a positive count\n\
             MBX_SCHEDULER_CPUS sets it; change or unset that variable"
        );
    }

    #[test]
    fn an_anonymous_s3_remote_is_read_only_even_where_writes_are_trusted() {
        for (mode, effective) in [
            ("read-write", Some(RemoteCacheMode::ReadOnly)),
            ("read-only", Some(RemoteCacheMode::ReadOnly)),
            ("write-only", None),
        ] {
            let config = configured(
                None,
                &[
                    ("MBX_REMOTE_URL", "s3://cache-bucket"),
                    ("MBX_REMOTE_MODE", mode),
                    ("MBX_REMOTE_TRUST_WRITES", "true"),
                    ("MBX_REMOTE_S3_ANONYMOUS", "true"),
                ],
            )
            .unwrap();
            assert_eq!(config.remote.effective_mode(), effective, "{mode}");
        }

        let trusted = configured(None, &[("MBX_REMOTE_TRUST_WRITES", "true")]).unwrap();
        assert!(!trusted.remote.s3_anonymous);
        assert_eq!(
            trusted.remote.effective_mode(),
            Some(RemoteCacheMode::ReadWrite)
        );
    }

    #[test]
    fn s3_compression_settings_parse_and_validate() {
        let config = configured(
            Some("[remote]\ns3_compression = \"zstd\"\ns3_compression_level = 6\n"),
            &[],
        )
        .unwrap();
        assert_eq!(config.remote.s3_compression, S3Compression::Zstd);
        assert_eq!(config.remote.s3_compression_level, 6);

        let env_config = configured(
            Some("[remote]\ns3_compression = \"none\"\ns3_compression_level = 1\n"),
            &[
                ("MBX_REMOTE_S3_COMPRESSION", "zstd"),
                ("MBX_REMOTE_S3_COMPRESSION_LEVEL", "19"),
            ],
        )
        .unwrap();
        assert_eq!(env_config.remote.s3_compression, S3Compression::Zstd);
        assert_eq!(env_config.remote.s3_compression_level, 19);

        let bad_mode = configured(Some("[remote]\ns3_compression = \"gzip\"\n"), &[]).unwrap_err();
        assert!(
            format!("{bad_mode:#}").contains("s3_compression"),
            "{bad_mode:#}"
        );

        for bad_level in ["0", "-1", "23"] {
            let err =
                configured(None, &[("MBX_REMOTE_S3_COMPRESSION_LEVEL", bad_level)]).unwrap_err();
            assert_eq!(
                err.downcast_ref::<Invalid>().map(|invalid| invalid.0),
                Some("remote.s3_compression_level")
            );
        }
    }

    #[test]
    fn retired_setting_does_not_hide_an_invalid_values_repair_hint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "learned_incremental_max_size = \"2GiB\"\n[gc]\ninterval = \"soon\"\n",
        )
        .unwrap();
        let env = EnvLayer::new(Vec::<(String, String)>::new());
        let file = FileLayer::at(&path, FileScope::Global);
        let error = Config::from_layers_for_cli(&env, Some(&file)).unwrap_err();
        let message = format!("{:#}", with_repair_hints(error, &env, Some(&file)));
        assert!(message.contains("invalid gc.interval"), "{message}");
        assert!(
            message.contains("`mbx settings set gc.interval <value>`"),
            "{message}"
        );
        assert!(
            !message.contains("learned_incremental_max_size"),
            "{message}"
        );
    }

    #[test]
    fn unknown_file_keys_are_rejected() {
        let error = configured(Some("not_a_setting = true"), &[]).unwrap_err();
        assert!(error.to_string().contains("not_a_setting"), "{error}");
    }

    #[test]
    fn verification_sample_rate_is_a_percentage() {
        assert_eq!(configured(None, &[]).unwrap().verify_sample_rate, 0);
        for rate in ["0", "1", "25", "100"] {
            let config = configured(None, &[("MBX_VERIFY_SAMPLE_RATE", rate)]).unwrap();
            assert_eq!(config.verify_sample_rate.to_string(), rate);
        }
        assert_eq!(
            configured(Some("verify_sample_rate = 5"), &[])
                .unwrap()
                .verify_sample_rate,
            5
        );
        for rate in ["-1", "101", "256", "bad"] {
            assert!(configured(None, &[("MBX_VERIFY_SAMPLE_RATE", rate)]).is_err());
        }
    }

    #[test]
    fn verify_is_off_for_empty_and_zero() {
        for value in ["", "0"] {
            let config = configured(None, &[("MBX_VERIFY", value)]).unwrap();
            assert!(!config.verify, "MBX_VERIFY={value:?} should not enable");
        }
        let config = configured(None, &[("MBX_VERIFY", "1")]).unwrap();
        assert!(config.verify);
    }

    #[test]
    fn savings_default_to_quips_with_plain_and_off_as_choices() {
        let (_, settings) = configured_for_cli(None, &[]).unwrap();
        assert_eq!(
            settings.savings,
            SavingsStyle::Quips,
            "an unconfigured machine gets the voice"
        );
        let (_, settings) = configured_for_cli(None, &[("MBX_SAVINGS", "plain")]).unwrap();
        assert_eq!(settings.savings, SavingsStyle::Plain);
        let (_, settings) = configured_for_cli(None, &[("MBX_SAVINGS", "off")]).unwrap();
        assert_eq!(settings.savings, SavingsStyle::Off);
        assert!(
            configured_for_cli(None, &[("MBX_SAVINGS", "sarcastic")]).is_err(),
            "an unknown style is an error, not a silent default"
        );
    }

    #[test]
    fn summaries_default_to_auto_and_allow_fixed_styles() {
        let (_, settings) = configured_for_cli(None, &[]).unwrap();
        assert_eq!(settings.summary, SummaryStyle::Auto);
        assert_eq!(settings.summary.resolve(false), SummaryStyle::Short);
        assert_eq!(settings.summary.resolve(true), SummaryStyle::Ci);
        for (value, style) in [
            ("off", SummaryStyle::Off),
            ("short", SummaryStyle::Short),
            ("ci", SummaryStyle::Ci),
            ("full", SummaryStyle::Full),
        ] {
            let (_, settings) = configured_for_cli(None, &[("MBX_SUMMARY", value)]).unwrap();
            assert_eq!(settings.summary.resolve(false), style);
            assert_eq!(settings.summary.resolve(true), style);
            let (_, settings) =
                configured_for_cli(Some(&format!("summary = {value:?}")), &[]).unwrap();
            assert_eq!(settings.summary.resolve(true), style);
        }
        assert!(
            configured_for_cli(None, &[("MBX_SUMMARY", "verbose")]).is_err(),
            "an unknown style is an error, not a silent default"
        );
    }

    #[test]
    fn the_scheduler_defaults_on_with_most_of_the_measured_memory() {
        let config = configured(None, &[]).unwrap();
        assert!(config.scheduler.enabled);
        assert_eq!(config.scheduler.cpus, 8);
        // 85% of the 32GiB the test harness reports.
        assert_eq!(
            config.scheduler.memory_bytes,
            Some(32 * GIB / 100 * 85),
            "the budget leaves headroom for what it cannot see"
        );
        assert_eq!(config.scheduler.priority, SchedulerPriority::Normal);
        assert_eq!(config.scheduler.reserve_cpus, 0);
    }

    #[test]
    fn the_scheduler_is_configurable_and_refuses_nonsense() {
        let config = configured(
            None,
            &[
                ("MBX_SCHEDULER_CPUS", "3"),
                ("MBX_SCHEDULER_RESERVE_CPUS", "1"),
                ("MBX_SCHEDULER_MEMORY", "4GiB"),
                ("MBX_SCHEDULER_PRIORITY", "low"),
            ],
        )
        .unwrap();
        assert_eq!(config.scheduler.cpus, 3);
        assert_eq!(config.scheduler.reserve_cpus, 1);
        assert_eq!(config.scheduler.permits(), 2);
        assert_eq!(config.scheduler.memory_bytes, Some(4 * GIB));
        assert_eq!(config.scheduler.priority, SchedulerPriority::Low);

        let config = configured(None, &[("MBX_SCHEDULER", "false")]).unwrap();
        assert!(!config.scheduler.enabled);

        let config = configured(None, &[("MBX_SCHEDULER_MEMORY", "none")]).unwrap();
        assert_eq!(
            config.scheduler.memory_bytes, None,
            "\"none\" keeps plain CPU permits"
        );

        let config = configured(
            None,
            &[
                ("MBX_SCHEDULER_CPUS", "3"),
                ("MBX_SCHEDULER_RESERVE_CPUS", "9"),
            ],
        )
        .unwrap();
        assert_eq!(config.scheduler.permits(), 1, "one permit always remains");

        let error = configured(None, &[("MBX_SCHEDULER_CPUS", "0")]).unwrap_err();
        assert!(error.to_string().contains("scheduler.cpus"), "{error}");
        let error = configured(None, &[("MBX_SCHEDULER_RESERVE_CPUS", "-1")]).unwrap_err();
        assert!(
            error.to_string().contains("scheduler.reserve_cpus"),
            "{error}"
        );
        let error = configured(None, &[("MBX_SCHEDULER_PRIORITY", "loud")]).unwrap_err();
        assert!(error.to_string().contains("scheduler.priority"), "{error}");
    }

    #[test]
    fn machine_defaults_do_not_use_the_process_cpu_budget() {
        let env = EnvLayer::new([] as [(String, String); 0]);
        let machine_cpus = std::thread::available_parallelism().unwrap().get() as u64 + 17;
        let (config, _) = Config::from_layers_measuring(
            &env,
            None,
            |_| None,
            || Some(128 * GIB),
            || machine_cpus,
        )
        .unwrap();
        assert_eq!(config.scheduler.cpus, machine_cpus);
        assert_eq!(config.scheduler.memory_bytes, Some(128 * GIB / 100 * 85));
        assert!(config.scheduler.memory_is_default);

        let env = EnvLayer::new([("MBX_SCHEDULER_MEMORY".to_string(), "24GiB".to_string())]);
        let (config, _) = Config::from_layers_measuring(
            &env,
            None,
            |_| None,
            || Some(128 * GIB),
            || machine_cpus,
        )
        .unwrap();
        assert_eq!(config.scheduler.memory_bytes, Some(24 * GIB));
        assert!(!config.scheduler.memory_is_default);
    }

    #[test]
    fn a_disabled_scheduler_needs_no_memory_measurement() {
        let env = EnvLayer::new([("MBX_SCHEDULER".to_string(), "false".to_string())]);
        let (config, _) = Config::from_layers_measuring(
            &env,
            None,
            |_| None,
            || panic!("a disabled scheduler must not probe memory"),
            || 8,
        )
        .unwrap();
        assert!(!config.scheduler.enabled);
    }

    #[test]
    fn the_usage_spec_declares_files_environment_and_defaults() {
        let spec = RawConfig::spec_kdl();
        assert!(spec.contains(r#"file "<config directory>/mbx/config.toml""#));
        assert!(spec.contains(r#"env "MBX_GC_MAX_SIZE""#));
        assert!(spec.contains(r#"prop "gc.max_size""#));
        assert!(spec.contains(r#"env "MBX_GC_MAX_GROWTH_SIZE""#));
        assert!(spec.contains("10% of `gc.max_size`, at least 5 GiB"));
        assert!(spec.contains(r#"prop "target.max_size""#));
        assert!(spec.contains(r#"env "MBX_TARGET_MAX_AGE""#));
        assert!(spec.contains(r#"default="30d""#));
        // The scaled budgets have no literal default to declare, so the
        // generated reference has to describe them instead.
        assert!(spec.contains("5% of the cache disk"));
        assert!(spec.contains("10% of the target disk"));
        assert!(spec.contains(r#"env "MBX_SAVINGS""#));
        assert!(spec.contains(r#"default="quips""#));
        // The declared log default is the filter the logger actually installs.
        assert!(spec.contains(&format!(r#"default="{}""#, crate::logging::DEFAULT_FILTER)));
    }
    #[test]
    fn executable_build_limit_parses_defaults_files_and_environment() {
        let (_, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(retention.target_max_executable_builds, Some(1));
        let (_, retention) =
            configured_retention(Some("[target]\nmax_executable_builds = 3"), &[]).unwrap();
        assert_eq!(retention.target_max_executable_builds, Some(3));
        let (_, retention) = configured_retention(
            Some("[target]\nmax_executable_builds = 3"),
            &[("MBX_TARGET_MAX_EXECUTABLE_BUILDS", "none")],
        )
        .unwrap();
        assert_eq!(retention.target_max_executable_builds, None);
        assert!(
            configured_retention(None, &[("MBX_TARGET_MAX_EXECUTABLE_BUILDS", "some")]).is_err()
        );
    }

    #[test]
    fn session_retention_settings_parse_defaults_files_and_environment() {
        let (_, retention) = configured_retention(None, &[]).unwrap();
        assert_eq!(
            retention.events_max_age,
            Some(Duration::from_secs(7 * 86_400))
        );
        assert_eq!(retention.events_max_sessions, Some(256));
        let (_, retention) = configured_retention(
            Some("[gc]\nevents_max_age = \"2d\"\nevents_max_sessions = 512"),
            &[],
        )
        .unwrap();
        assert_eq!(
            retention.events_max_age,
            Some(Duration::from_secs(2 * 86_400))
        );
        assert_eq!(retention.events_max_sessions, Some(512));
        let (_, retention) = configured_retention(
            Some("[gc]\nevents_max_age = \"2d\"\nevents_max_sessions = 512"),
            &[
                ("MBX_GC_EVENTS_MAX_AGE", "none"),
                ("MBX_GC_EVENTS_MAX_SESSIONS", "none"),
            ],
        )
        .unwrap();
        assert_eq!(retention.events_max_age, None);
        assert_eq!(retention.events_max_sessions, None);
        assert!(configured_retention(None, &[("MBX_GC_EVENTS_MAX_AGE", "bad")]).is_err());
        assert!(configured_retention(None, &[("MBX_GC_EVENTS_MAX_SESSIONS", "bad")]).is_err());
    }
}
