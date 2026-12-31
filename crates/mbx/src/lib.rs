//! mbx: a build cache for Rust projects.
//!
//! Compilations are cached as individual rustc actions in a content-addressed
//! store shared by every project and worktree on a machine, and optionally
//! shared further through a remote cache.
//!
//! This library target exists so the executable and integration tests can
//! share application code; it is not an embedding API. The supported
//! interfaces are the `mbx` command line -- its subcommands and its versioned
//! JSON output -- and, for anything speaking to a remote cache,
//! `mbx-cache-protocol`. `mbx-cache-core` and `mbx-cache-rustc` are internals
//! too, and say so in their own descriptions.
//!
//! Nothing here carries a compatibility guarantee, and CI's public-API check
//! skips this package for that reason -- see `UNCHECKED_PACKAGES` in
//! `.github/workflows/ci.yml`. Types the CLI alone reads may gain fields in a
//! patch release. Do not restore the check to "protect" these items: it would
//! only force a major bump every time the CLI gains a setting.
//!
//! The modules below are `#[doc(hidden)]` for the same reason. They have to
//! stay `pub` for the binary and the integration tests, but a published crate
//! whose documentation advertises `store` and `session` invites exactly the
//! dependency the paragraph above rules out.

#[cfg(target_os = "linux")]
mod cgroup;
#[doc(hidden)]
pub mod cli;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod doctor;
mod embedded_paths;
pub(crate) mod events;
#[doc(hidden)]
pub mod explain;
#[doc(hidden)]
pub mod logging;
pub mod phase_timing;
#[doc(hidden)]
pub mod policy;
pub mod remote;
pub(crate) mod savings;
#[doc(hidden)]
pub mod session;
pub(crate) mod stats;
#[doc(hidden)]
pub mod store;
#[doc(hidden)]
pub mod target;
mod target_outdated;
mod target_plain;
mod target_processes;
mod target_seed;
mod target_units;
#[doc(hidden)]
pub mod tui;
#[doc(hidden)]
pub mod util;

mod analyze;
mod ar;
mod assembly;
mod build_script;
mod build_server;
// A program of its own, which the build script compiles for Windows. This
// crate shares the format of what it appends to each installed launcher, and
// runs its tests.
#[cfg(any(test, mbx_build_script_launcher))]
#[allow(dead_code)]
#[path = "../launcher/main.rs"]
mod build_script_launcher;
mod cargo_layout;
mod cc;
mod compiler_warm;
mod compilers;
mod debug_map;
mod detached;
mod digest_ledger;
mod disk_usage;
mod elastic;
mod embedded_text;
#[cfg(test)]
mod filetime_compat;
mod host_cpu;
mod incremental;
#[cfg(windows)]
mod job_usage;
mod linker;
mod macro_files;
mod managed_linker;
mod materialize;
mod object_cleanup;
mod out_dir;
mod package_files;
mod pressure;
mod proc_macro_identity;
mod remove_by;
mod retired;
mod rustc;
mod rustdoc;
mod scheduler;
mod shared_disk;
mod sqlx;
mod stable_externs;
mod storage;
#[doc(hidden)]
pub mod supervision;
mod unit_graph;
mod workspace_state;
