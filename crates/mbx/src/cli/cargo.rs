use super::gc::{schedule_sweep, take_sweep_report};
use crate::config::{CliSettings, Config, RetentionSettings, SummaryStyle};
use crate::session::{self, CacheSession};
use crate::{policy, target};
use bytesize::ByteSize;
use jdx_err::{Context, Result};
use mbx_cache_core::AgentStats;
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Marks that this machine has been told what mbx set up.
///
/// A stamp of its own rather than a side effect of some other file: whether to
/// explain mbx and whether to count a run's savings are unrelated questions,
/// and answering both from one file forces every change to one to reason about
/// the other.
const NOTICE_STAMP: &str = "notice/v1/explained";

pub(super) fn run(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
) -> Result<ExitCode> {
    cargo_with_settings_bypass_log_and_roots(config, settings, arguments, None, None)
}

/// Run Cargo with roots an earlier probe already resolved.
///
/// The persistent Cargo shim probes before loading configuration so an
/// invocation outside a usable workspace can pass through untouched. Reusing
/// that result here keeps the shim from running the same `cargo metadata`
/// command twice.
pub(super) fn run_with_roots(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
    roots: Roots,
) -> Result<ExitCode> {
    cargo_with_settings_bypass_log_and_roots(config, settings, arguments, None, Some(roots))
}

pub(crate) fn cargo_with_bypass_log(
    config: &Config,
    arguments: &[String],
    bypass_log: Option<&Path>,
) -> Result<ExitCode> {
    cargo_with_settings_bypass_log_and_roots(
        config,
        &CliSettings::default(),
        arguments,
        bypass_log,
        None,
    )
}

pub(crate) fn cargo_with_settings_and_bypass_log(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
    bypass_log: Option<&Path>,
) -> Result<ExitCode> {
    cargo_with_settings_bypass_log_and_roots(config, settings, arguments, bypass_log, None)
}

/// The leases a command mbx leaves to Cargo holds for its whole run: the
/// view's when the checkout has one, and the target directory's own when
/// mbx does not manage it.
///
/// A link an earlier placement left still sends Cargo into the view, so
/// collection must wait for this command as it does for a managed one. A
/// checkout with a view can still build somewhere else, into a directory
/// `CARGO_TARGET_DIR` or `--target-dir` names; a wrapped build may have
/// recorded that directory, collection cleans it, and the view's lease says
/// nothing about it. So both are taken. The target directory has no lease of
/// its own when it is the link or lies under the managed root.
pub(super) fn passthrough_leases(
    config: &Config,
    roots: &Roots,
) -> (Option<target::ViewLease>, Option<target::ViewLease>) {
    let view_lease = target::is_recorded(&config.target.root, &roots.workspace_root)
        .then(
            || match target::ViewLease::acquire(&config.target.root, &roots.workspace_root) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    log::warn!(
                        "the managed target directory is not protected from collection: {error:#}"
                    );
                    None
                }
            },
        )
        .flatten();
    let plain_lease = crate::target_plain::lease(&config.target.root, &roots.target_dir);
    (view_lease, plain_lease)
}

/// Run a Cargo command elsewhere if [`super::elsewhere`] says so, and otherwise
/// here.
///
/// Here means with managed target placement and a cache session, reusing
/// previously resolved roots when supplied. Scope placement to this invocation
/// so tests and build scripts do not inherit an mbx-selected target directory.
fn cargo_with_settings_bypass_log_and_roots(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
    bypass_log: Option<&Path>,
    roots: Option<Roots>,
) -> Result<ExitCode> {
    if !config.elsewhere.configured() {
        return cargo_on_this_machine(config, settings, arguments, bypass_log, roots);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // Somebody who names a file for a report wants to know about the
    // compilations, which only a build on this machine can say.
    let report = bypass_log.is_some()
        || config.stats_report.is_some()
        || std::env::var_os(crate::session::BYPASS_LOG_ENV).is_some_and(|path| !path.is_empty());
    let expanded = (!report)
        .then(|| super::cargo_invocation::expanded_arguments(&cargo, arguments))
        .flatten()
        .filter(|expanded| super::elsewhere::kind(expanded).is_some());
    let roots = match &expanded {
        // An alias can name another manifest, and with it another project.
        Some(expanded) if roots.is_none() || expanded != arguments => cargo_roots(
            &cargo,
            expanded,
            std::env::var_os(CARGO_TARGET_DIR_ENV).as_deref(),
        ),
        _ => roots,
    };
    let mut history = None;
    if let (Some(expanded), Some(roots)) = (&expanded, &roots) {
        let mut config = config.clone();
        config.apply_workspace_policy(&roots.workspace_root)?;
        match super::elsewhere::offer(&config, &cargo, expanded, roots)? {
            super::elsewhere::Outcome::Ran(code) => return Ok(code),
            super::elsewhere::Outcome::Here(here) => history = here,
        }
    }
    // The decision was about this command. One that runs inside of it, in a
    // test for example, is part of it.
    // SAFETY: no other thread of this process has started yet.
    unsafe { std::env::set_var(super::elsewhere::SWITCH_ENV, "0") };
    super::elsewhere::timed(history, || {
        cargo_on_this_machine(config, settings, arguments, bypass_log, roots)
    })
}

fn cargo_on_this_machine(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
    bypass_log: Option<&Path>,
    roots: Option<Roots>,
) -> Result<ExitCode> {
    let retention = &settings.retention;
    let summary = if cargo_is_quiet(arguments) {
        SummaryStyle::Off
    } else {
        settings.summary
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // Running a toolchain Cargo directly skips rustup's compiler selection.
    // Select Cargo's own compiler before crate working directories can change
    // it. An explicit RUSTC wins, as it does for rustup, and so does
    // RUSTUP_TOOLCHAIN: with it set, rustup sends every compiler invocation to
    // that one toolchain, so nothing can mix.
    let rustc = selected_compiler(&cargo, arguments);
    if super::launch::needs_plain_launch(arguments) {
        // Cargo resolves the runner here, but the command is still a `cargo
        // run`: it builds, and then runs what it built after Cargo's lock is
        // gone. Collection has to wait for it like for any other, so ask
        // where it builds, as a wrapped command does. A probe that fails
        // leaves the launch as it was, without a lease.
        let roots = roots.or_else(|| {
            cargo_roots(
                &cargo,
                arguments,
                std::env::var_os(CARGO_TARGET_DIR_ENV).as_deref(),
            )
        });
        let _leases = roots
            .as_ref()
            .map(|roots| passthrough_leases(config, roots));
        // The command is Cargo's own `run`, which no alias can stand for, so
        // the arguments as given name the profile it builds.
        #[cfg(unix)]
        if let Some(roots) = &roots {
            repair_launchers_for_plain_launch(roots, arguments);
        }
        return super::launch::plain_launch(&cargo, arguments, rustc.as_deref());
    }
    let os_arguments = arguments
        .iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    if super::shim::cargo_proxy_passthrough(&os_arguments) {
        return run_cargo(&cargo, arguments, BTreeMap::new());
    }
    // Only where mbx can identify the linker precisely enough to key what it
    // produced. Said out loud only to somebody who asked for it: this is on
    // by default now, and a platform that cannot do it would otherwise warn
    // every build about a setting nobody chose.
    let cache_links = settings.cache_links && session::cache_links_supported();
    if settings.cache_links && !cache_links && std::env::var_os(session::CACHE_LINKS_ENV).is_some()
    {
        log::warn!("caching native links is not supported on this platform");
    }
    if cargo_help_requested(arguments) {
        return run_cargo(&cargo, arguments, BTreeMap::new());
    }
    crate::storage::check_cache(config)?;
    let working_dir = std::env::current_dir()?;
    // Keep the Cargo argument resolution shared with other dispatch decisions:
    // a supported alias may carry the effective global options after Cargo
    // expands it, while unsupported aliases remain conservatively unresolved.
    let expanded = super::cargo_invocation::expanded_arguments(&cargo, arguments);
    let wrapper_environment = inherited_environment(|name| std::env::var(name).ok(), &working_dir);
    let wrapper_config = expanded.as_ref().and_then(|expanded| {
        let wrappers = super::launch::configured_wrappers(
            &invocation_dir(&working_dir, expanded),
            expanded,
            &wrapper_environment,
        );
        if wrappers.is_none() {
            // Delegated output must match plain Cargo, so the reason stays at debug level.
            log::debug!(
                "Cargo's compiler wrapper configuration cannot be resolved; running Cargo without the cache"
            );
        }
        wrappers
    });
    let alias_unresolved = expanded.is_none();
    let expanded = expanded.unwrap_or_else(|| arguments.to_vec());
    let mut roots = match roots {
        Some(roots) => roots,
        None => {
            let target_dir_env = std::env::var_os(CARGO_TARGET_DIR_ENV);
            match cargo_roots_reported(&cargo, arguments, target_dir_env.as_deref()) {
                Ok(roots) => roots,
                Err(reason) => match super::shim::failed_probe(
                    &cargo,
                    &os_arguments,
                    target_dir_env.as_deref(),
                )? {
                    super::shim::FailedProbe::Roots(roots) => *roots,
                    super::shim::FailedProbe::Passthrough => {
                        // No lease: Cargo found no manifest, or does not
                        // know the command, so it has no local package to
                        // build and mbx no target directory to name.
                        return run_cargo(&cargo, arguments, BTreeMap::new());
                    }
                    super::shim::FailedProbe::Reject(retry_reason) => {
                        let reason = super::shim::probe_failure_reason(reason, retry_reason);
                        jdx_err::bail!(
                            "could not verify Cargo build storage: metadata probing failed; run cargo metadata --no-deps --format-version 1 with the same manifest and configuration options to diagnose it: {reason}"
                        )
                    }
                },
            }
        }
    };
    // What Cargo will run, not what was typed: with an alias such as
    // `nt = "nextest run"`, `-j` belongs to nextest rather than to Cargo.
    // Held until the command ends: Cargo builds in it and it is removed after.
    let install_scratch = remote_install_scratch(
        &expanded,
        &mut roots,
        &working_dir,
        std::env::var_os(CARGO_TARGET_DIR_ENV).as_deref(),
    )?;
    let scratch_arguments;
    let arguments = match &install_scratch {
        Some(scratch) => {
            scratch_arguments = lane_cargo_arguments(arguments, scratch.path());
            &scratch_arguments[..]
        }
        None => arguments,
    };
    let mut config = config.clone();
    config.apply_workspace_policy(&roots.workspace_root)?;
    // State carried in cached results is the state eager units keep, so the
    // mode turns eager reuse on, with the same limits.
    let shared_incremental = config.shared_incremental_enabled();
    let eager_incremental = (config.eager_incremental || shared_incremental) && !config.verify;
    let incremental = policy::incremental_allowed(config.incremental) && !eager_incremental;
    let pack_incremental = policy::packs_incremental_state(
        config.remote.url.as_deref(),
        config.remote.effective_mode(),
    );
    if config.incremental && !incremental && !eager_incremental {
        log::warn!(
            "incremental compilation is disabled here; it needs an earlier build to build on"
        );
    }
    // An enabled build stops overriding CARGO_INCREMENTAL rather than setting
    // it, so a 0 already in the environment still wins -- which CI images and
    // rust-cache set as a matter of course. Say so, because the alternative is
    // a setting that silently does nothing.
    if incremental && std::env::var("CARGO_INCREMENTAL").as_deref() == Ok("0") {
        log::warn!(
            "CARGO_INCREMENTAL=0 is set in the environment, so this build is not incremental after all"
        );
    }
    config.incremental = incremental;
    // Cargo-managed incremental already covers the inner loop, and a shadow
    // compilation has nothing to compare against if its inputs carry
    // incremental state, so learned reuse yields to both.
    let learned_incremental = policy::learned_incremental_allowed(settings.learned_incremental)
        && !incremental
        && !config.verify
        && !eager_incremental;
    // A learned build seeds each workspace unit's state on its first
    // compilation and stores that result. `shared_incremental = false` asks
    // that nothing compiled with state is stored, which leaves learned reuse
    // as it was: no state until a unit's first edit.
    let baseline_incremental = learned_incremental && config.shared_incremental != Some(false);
    let config = &config;

    // Cargo's intermediate directory usually lies outside the target, where
    // placement cannot change it, so reject it before prompting for, migrating,
    // or placing the target. One nested in the target follows the target to
    // its placed destination, so it is checked with the target after placement.
    let require_local_build_dir = |build_dir: &Path| {
        crate::storage::require_local(
            build_dir,
            "Cargo intermediate build directory",
            "CARGO_BUILD_BUILD_DIR or build.build-dir",
        )
    };
    let separate_build_dir = roots
        .build_dir
        .as_deref()
        .filter(|build_dir| **build_dir != *roots.target_dir);
    let nested_build_dir =
        separate_build_dir.filter(|build_dir| build_dir.starts_with(&roots.target_dir));
    if nested_build_dir.is_none()
        && let Some(build_dir) = separate_build_dir
    {
        require_local_build_dir(build_dir)?;
    }
    if std::fs::symlink_metadata(&roots.target_dir)
        .is_ok_and(|metadata| crate::target::is_real_dir(&roots.target_dir, &metadata))
    {
        crate::storage::require_local(
            &roots.target_dir,
            "Cargo target directory",
            "CARGO_TARGET_DIR or build.target-dir",
        )?;
    }
    let Some(wrapper_config) = wrapper_config else {
        // Unknown aliases or wrapper overrides must stay with Cargo, but only
        // after their actual output paths pass the local-storage checks.
        crate::storage::require_local(
            &roots.target_dir,
            "Cargo target directory",
            "CARGO_TARGET_DIR or build.target-dir",
        )?;
        if let Some(build_dir) = nested_build_dir {
            require_local_build_dir(build_dir)?;
        }
        let (view_lease, _plain_lease) = passthrough_leases(config, &roots);
        // What Cargo will run, where an alias could be expanded: it can name
        // a profile the arguments as given do not.
        #[cfg(unix)]
        repair_launchers_for_plain_launch(&roots, &expanded);
        // An earlier build may have restored outputs here.
        unshare_for_unwrapped_compilers(&roots.target_dir, roots.build_dir.as_deref(), &expanded);
        if alias_unresolved {
            super::cargo_invocation::warn_unresolved_alias(&cargo, arguments);
        }
        // `arguments` carries any install scratch directory checked above.
        let outcome = super::launch::plain_launch(&cargo, arguments, rustc.as_deref());
        if view_lease.is_some() {
            target::touch_managed(config, &roots.workspace_root, &roots.target_dir);
        }
        return outcome;
    };
    let existing_target = manage_existing_target(config, &roots, arguments)?;
    let default_target = roots.workspace_root.join("target");
    let placing_editor = roots.target_dir_requested
        && roots.target_dir == roots.workspace_root.join(super::RUST_ANALYZER_TARGET_DIR);
    let placement_candidate = if placing_editor {
        target::placement_candidate(config, &roots.workspace_root, &default_target, false)
    } else {
        target::placement_candidate(
            config,
            &roots.workspace_root,
            &roots.target_dir,
            roots.target_dir_requested,
        )
    };
    if existing_target.is_some() || placement_candidate {
        crate::storage::require_local(
            &config.target.root,
            "managed target directory",
            "MBX_TARGET_ROOT",
        )?;
        crate::storage::require_local(
            &target::view_dir(&config.target.root, &roots.workspace_root),
            "managed target directory",
            "MBX_TARGET_ROOT",
        )?;
    }
    // Held for the whole command, execution included: Cargo's own lock ends
    // with compilation, and the record refresh above ends with placement,
    // while `cargo test`, `cargo nextest run` and the program `cargo run`
    // starts all keep using the directory after both. Collection needs this
    // lock exclusively before it can remove the view.
    //
    // Taken whenever the checkout has a recorded view, not only when
    // `target.views` is on: with it off, a link an earlier placement left still
    // sends Cargo's writes into the view (see `target::touch_managed`). A
    // checkout that never had a view gets no lock file.
    let view_lease = if existing_target.is_some()
        || placement_candidate
        || target::is_recorded(&config.target.root, &roots.workspace_root)
    {
        match target::ViewLease::acquire(&config.target.root, &roots.workspace_root) {
            Ok(lease) => Some(lease),
            Err(error) => {
                log::warn!(
                    "the managed target directory is not protected from collection: {error:#}"
                );
                None
            }
        }
    } else {
        None
    };
    // Placed before the session starts, because the target directory is what
    // the shim maps out of its cache keys and it has to be the one cargo will
    // actually write to.
    let (placement, removed_target_bytes, adopted_target_bytes) =
        match existing_target.filter(|_| view_lease.is_some()) {
            Some(ExistingTarget::Adopt) => {
                match target::adopt_existing(
                    config,
                    &roots.workspace_root,
                    &roots.target_dir,
                    roots.target_dir_requested,
                    view_lease
                        .as_ref()
                        .expect("existing target requires a lease"),
                ) {
                    Ok(outcome) => {
                        let adopted = outcome.managed.is_some().then_some(outcome.adopted_bytes);
                        (
                            TargetViewPlacement {
                                directory: outcome.managed,
                                touch_path: roots.target_dir.clone(),
                            },
                            None,
                            adopted,
                        )
                    }
                    Err(error) => {
                        // A move that could not happen is not the build's
                        // failure, so the build goes on either way.
                        match adoption_failure(&error, &roots) {
                            AdoptionFailure::NotMoved => log::debug!("{error:#}"),
                            AdoptionFailure::LeftInPlace => log::warn!(
                                "{error:#}; the build continues in the existing target directory"
                            ),
                            // The error names where the outputs were retained.
                            AdoptionFailure::Stranded => log::warn!("{error:#}"),
                        }
                        (
                            place_target_view(config, &roots, view_lease.as_ref()),
                            None,
                            None,
                        )
                    }
                }
            }
            Some(ExistingTarget::Remove) => {
                let outcome = target::migrate_existing(
                    config,
                    &roots.workspace_root,
                    &roots.target_dir,
                    roots.target_dir_requested,
                    view_lease
                        .as_ref()
                        .expect("existing target requires a lease"),
                )?;
                (
                    TargetViewPlacement {
                        directory: outcome.managed,
                        touch_path: roots.target_dir.clone(),
                    },
                    outcome.removed_bytes,
                    None,
                )
            }
            None => (
                place_target_view(config, &roots, view_lease.as_ref()),
                None,
                None,
            ),
        };
    // Chosen after placement, because it is a directory inside the managed
    // view: a build that could not place `target/` has nowhere to put one.
    let check_lane = check_lane(config, &roots, &placement, &working_dir, &expanded);
    let lane_arguments = check_lane
        .as_ref()
        .map(|lane| lane_cargo_arguments(arguments, lane));
    if let Some(lane) = &check_lane {
        roots.target_dir.clone_from(lane);
    }
    crate::storage::require_local(
        &roots.target_dir,
        "Cargo target directory",
        "CARGO_TARGET_DIR or build.target-dir",
    )?;
    if let Some(build_dir) = nested_build_dir {
        require_local_build_dir(build_dir)?;
    }
    // A target directory mbx does not manage has a lease of its own, held
    // like the view's for the whole command, execution included. Collection
    // removes unused units from such a directory and needs the lease
    // exclusively to do it.
    let plain_lease = placement
        .directory
        .is_none()
        .then(|| crate::target_plain::lease(&config.target.root, &roots.target_dir))
        .flatten();
    let managed_linker = crate::managed_linker::resolve(
        &config.linker,
        &config.cache_dir,
        &config.http,
        &expanded,
        || configured_build_targets(&invocation_dir(&working_dir, &expanded), &expanded),
    )?;
    if let Some(bytes) = removed_target_bytes {
        crate::session::note(&format!(
            "mbx[gc]: removed the existing target/ directory ({} logical)",
            ByteSize::b(bytes).display().iec()
        ));
    }
    if let Some(bytes) = adopted_target_bytes {
        crate::session::note(&format!(
            "mbx[cache]: moved the existing target/ directory under the managed root ({} logical)",
            ByteSize::b(bytes).display().iec()
        ));
    }
    if let Some(view) = placement.directory.as_deref() {
        // A check lane and the editor's checks keep profiles of their own below
        // the managed target, so they start from the same lane in another
        // checkout rather than from its build profiles.
        let lane = if placing_editor {
            super::RUST_ANALYZER_TARGET_DIR
        } else if check_lane.is_some() {
            super::CHECK_LANE_TARGET_DIR
        } else {
            "target"
        };
        let lane = Path::new(lane)
            .strip_prefix("target")
            .unwrap_or(Path::new(""));
        // The editor's placement names its own directory inside the view, so
        // its lane is found from the view itself.
        let view = if placing_editor {
            target::view_dir(&config.target.root, &roots.workspace_root)
        } else {
            view.to_path_buf()
        };
        // Launchers name their pinned mbx by absolute path, so a profile that
        // has moved needs them rewritten whether or not it is also seeded,
        // and one that lost its pinned binaries needs them back.
        #[cfg(unix)]
        crate::target_seed::repair_all_launchers(
            &view.join(lane),
            &crate::target_seed::profile_directories(&expanded),
        );
        // A build directory Cargo keeps apart from the target holds the build
        // scripts and their launchers itself. One outside the target did not
        // move with it, and one further down inside it can put its profiles
        // deeper than the levels looked at above.
        #[cfg(unix)]
        if let Some(build_dir) = separate_build_dir {
            crate::target_seed::repair_all_launchers(
                build_dir,
                &crate::target_seed::profile_directories(&expanded),
            );
        }
        if config.target.seed {
            seed_target_view(
                config,
                &cargo,
                &roots.workspace_root,
                &view,
                lane,
                arguments,
            );
        }
    }
    if placement.directory.is_none() {
        // Placement declined, but an earlier one may have left a link this
        // build is about to write through. Keep that directory's record fresh
        // so collection does not treat it as idle.
        target::touch_managed(config, &roots.workspace_root, &placement.touch_path);
        // A directory mbx does not manage moves too, and in CI it does so
        // routinely: a job's cache step restores `target/` wherever that job
        // checked the repository out, and may have saved the launchers
        // without the mbx they exec. Build scripts live in the build
        // directory when Cargo keeps one apart from the target directory.
        #[cfg(unix)]
        crate::target_seed::repair_all_launchers(
            roots.build_dir.as_deref().unwrap_or(&roots.target_dir),
            &crate::target_seed::profile_directories(&expanded),
        );
    }

    // Probed rather than assumed, and only on the one run that will say
    // something about it. Placement is best-effort, so wait until it has
    // finished and probe the directory cargo will actually use rather than
    // predicting that a managed target will win.
    if !policy::is_ci() && !cargo_help_requested(arguments) && !was_explained(&config.store_dir()) {
        let target_dir = placement.directory.as_deref().unwrap_or(&roots.target_dir);
        let reflinks = crate::util::reflinks_work(&config.cache_dir, target_dir);
        crate::session::note(&first_run_notice(config, retention, reflinks));
        mark_explained(&config.store_dir());
    }

    let _interrupt = SurviveInterrupt::install();
    let session_dir = crate::session::create_session_dir()?;
    let launch = super::launch::Launch::prepare(arguments, session_dir.path())?;
    let test_runner = super::test_runner::TestRunner::prepare(
        config,
        arguments,
        &roots.workspace_root,
        session_dir.path(),
    )?;
    let cargo_jobs = cargo_job_limit(&expanded);
    // Started before the session so the compiler is coming into memory while
    // the session sets up. Dropping it stops the thread without learning
    // anything, which is all an early return or an interrupt should do.
    let mut compiler_warm =
        crate::compiler_warm::start(config, rustc.as_deref(), session_dir.path());
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    // Cargo owns compiler parallelism. Local session workers serve shim IPC,
    // with file hashing on Tokio's separate blocking pool.
    if config.remote.url.is_none()
        && config.build_servers.is_empty()
        && std::env::var_os("TOKIO_WORKER_THREADS").is_none()
    {
        runtime.worker_threads(std::thread::available_parallelism().map_or(1, |n| n.get().min(2)));
    }
    let runtime = runtime.enable_all().build()?;

    // A lane is only used without a separate build directory, and the one Cargo
    // reported is then the target directory the lane left, which this command
    // neither writes nor should wait for.
    let build_dir = roots.build_dir.as_deref().filter(|_| check_lane.is_none());
    unshare_for_unwrapped_compilers(&roots.target_dir, build_dir, &expanded);

    // Compared once Cargo is done, so a lockfile that changed underneath the
    // build is not taken for the one it compiled.
    let lockfile = crate::target_outdated::lockfile_digest(&roots.workspace_root).ok();
    let session_outcome = runtime.block_on(async {
        let session = match CacheSession::start_with_jobs(
            session_dir.path(),
            config,
            cargo_jobs,
            settings.events_max_size,
            settings.retention.sweep_triggers(),
        )
            .await
        {
            Ok(session) => session,
            Err(error) if session::listener_unavailable(&error) => {
                crate::session::note(&format!(
                    "mbx[warning]: cache session unavailable; running Cargo without mbx caching: {error:#}"
                ));
                // Protect nested Cargo calls from re-entering mbx, and ensure
                // compiler wrappers cannot inherit an enclosing session that
                // this build did not start. An empty socket is deliberately
                // equivalent to an absent one to every mbx shim.
                let mut environment = BTreeMap::from([
                    ("MBX_DISABLE".into(), "1".into()),
                    (session::SOCKET_ENV.into(), String::new()),
                ]);
                if let Some(rustc) = &rustc {
                    environment.insert("RUSTC".into(), rustc.to_string_lossy().into_owned());
                }
                if settings.plain_output {
                    environment.insert("CARGO_TERM_PROGRESS_WHEN".into(), "never".into());
                }
                // No shim of this session will answer a request.
                drop(compiler_warm.take());
                // The lane still applies: without the session Cargo would
                // otherwise go back to the target a build may be holding.
                let fallback = lane_arguments.as_deref().unwrap_or(arguments);
                return Ok((run_cargo(&cargo, fallback, environment), None));
            }
            Err(error) => return Err(error),
        };
        let mut environment = wrapper_environment.clone();
        if config.scheduler.enabled {
            session::workspace::record_members(
                roots.workspace_members.as_deref(),
                session_dir.path(),
                &mut environment,
            );
        }
        if let Some(rustc) = &rustc {
            environment.insert("RUSTC".into(), rustc.to_string_lossy().into_owned());
        }
        if let Some(wrapper) = &wrapper_config.rustc {
            environment.insert("RUSTC_WRAPPER".into(), wrapper.clone());
        }
        if let Some(wrapper) = &wrapper_config.workspace {
            environment.insert("RUSTC_WORKSPACE_WRAPPER".into(), wrapper.clone());
        }
        let _lease = super::launch::lease(session_dir.path(), &mut environment)?;
        if let Some(path) = bypass_log {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                working_dir.join(path)
            };
            environment.insert(
                crate::session::BYPASS_LOG_ENV.into(),
                path.display().to_string(),
            );
        }
        let run = session
            .begin(
                &roots.workspace_root,
                &roots.target_dir,
                arguments,
                &mut environment,
            )
            .await;
        route_primary_fix_units_through_the_shim(&expanded, &mut environment);
        // The session has recorded a `--config` workspace wrapper. Cargo adds
        // it from its own arguments, and exporting it here would also wrap the
        // builds that tests and build scripts start.
        if wrapper_config.workspace_from_cli {
            environment.remove("RUSTC_WORKSPACE_WRAPPER");
        }
        // Clear inherited selections, including when this build uses the system linker.
        environment.insert(session::MANAGED_LINKER_ENV.into(), String::new());
        environment.insert(session::MANAGED_TARGET_LINKERS_ENV.into(), String::new());
        if let Some(selection) = &managed_linker {
            if let Some(executable) = &selection.host {
                environment.insert(session::MANAGED_LINKER_ENV.into(), executable.to_string_lossy().into_owned());
            }
            if !selection.targets.is_empty() {
                environment.insert(session::MANAGED_TARGET_LINKERS_ENV.into(), serde_json::to_string(&selection.targets)?);
            }
        }
        // Stated explicitly for the same reason as the session's own keys: an
        // unset value would let the shim inherit one from the parent, with no
        // way to turn it off here.
        // Keep resolved session policy separate from the user override so a
        // nested workspace can still apply its own checked-in configuration.
        environment.insert(
            session::EAGER_INCREMENTAL_ENV.into(),
            if eager_incremental { "1" } else { "0" }.into(),
        );
        environment.insert(
            session::SHARED_INCREMENTAL_ENV.into(),
            if shared_incremental { "1" } else { "0" }.into(),
        );
        environment.insert(
            session::SHARED_INCREMENTAL_ANY_PATH_ENV.into(),
            if config.shared_incremental_any_path {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        environment.insert(
            session::PACK_INCREMENTAL_ENV.into(),
            if pack_incremental { "1" } else { "0" }.into(),
        );
        environment.insert(
            session::BASELINE_INCREMENTAL_ENV.into(),
            match (baseline_incremental, settings.baseline_primary_only) {
                (false, _) => "0",
                (true, true) => "primary",
                (true, false) => "1",
            }
            .into(),
        );
        // Always stated, so a nested session's shims never answer an outer
        // session's request, nor this one's an inner session's.
        environment.insert(
            session::COMPILER_WARM_REQUEST_ENV.into(),
            compiler_warm
                .as_ref()
                .and_then(crate::compiler_warm::CompilerWarm::request_file)
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        );
        environment.insert(
            session::LEARNED_INCREMENTAL_ENV.into(),
            if learned_incremental { "1" } else { "0" }.into(),
        );
        environment.insert(
            session::INCREMENTAL_BUDGET_ENV.into(),
            settings
                .retention.incremental_max_bytes
                .map_or_else(|| "none".to_string(), |bytes| bytes.to_string()),
        );
        environment.insert(
            session::CACHE_LINKS_ENV.into(),
            if cache_links { "1" } else { "0" }.into(),
        );
        environment.insert(
            session::AR_DETERMINISM_ENV.into(),
            config.ar_determinism.clone(),
        );

        if let Some(launch) = &launch {
            launch.environment(&mut environment, &cargo)?;
        }
        if let Some(test_runner) = &test_runner {
            test_runner.environment(&mut environment)?;
        }
        if settings.plain_output {
            environment.insert("CARGO_TERM_PROGRESS_WHEN".into(), "never".into());
        }
        // The cache reports its own work. Leave Cargo's CLX parent alone:
        // applications and tests can outlive the cache session, and a
        // Cargo alias may launch a program without going through our shim.
        super::launch::record_overlay(&mut environment)?;
        // Placement must affect this Cargo invocation, not the environment
        // inherited by tests and build scripts. Their nested Cargo builds
        // resolve their own targets, including any caller-specified setting.
        let placed_arguments;
        let cargo_arguments = if check_lane.is_some() {
            placed_arguments = lane_cargo_arguments(arguments, &roots.target_dir);
            &placed_arguments
        } else if placement.directory.is_some() {
            placed_arguments = placed_cargo_arguments(arguments, &roots.target_dir);
            &placed_arguments
        } else {
            arguments
        };
        let progress_eligible = || {
            !matches!(settings.summary, SummaryStyle::Off)
                && log::max_level() < log::LevelFilter::Debug
                && super::plain_progress::eligible(
                    &expanded,
                    std::env::var("CARGO_TERM_PROGRESS_WHEN").ok().as_deref(),
                    super::plain_progress::cargo_term_quiet(
                        &invocation_dir(&working_dir, &expanded),
                        &expanded,
                        &environment,
                    ),
                )
        };
        #[cfg(unix)]
        let compact = !settings.plain_output
            && progress_eligible()
            && super::plain_progress::compact::enabled(
                &invocation_dir(&working_dir, &expanded), &expanded, &environment,
            );
        #[cfg(unix)]
        let hosted = (clx_protocol::descriptor().is_some() && progress_eligible())
            .then(|| clx_protocol::Activity::start(if compact { "Cargo" } else { "mbx cache" }))
            .flatten();
        // Check before any runner can spawn Cargo. The pretty and plain
        // runners spawn it themselves, bypassing run_cargo's check.
        let status = if interrupted() {
            Ok(ExitCode::from(INTERRUPTED_EXIT_CODE))
        } else {
            #[cfg(unix)]
            let hosted_status = if compact {
                Some(super::plain_progress::compact::run(
                    &cargo,
                    &invocation_dir(&working_dir, &expanded),
                    cargo_arguments,
                    &expanded,
                    environment.clone(),
                    hosted.as_ref(),
                    || session.progress_stats(),
                ))
            } else {
                hosted.as_ref().map(|job| {
                    super::plain_progress::hosted(
                        job,
                        || session.progress_stats(),
                        || run_cargo(&cargo, cargo_arguments, environment.clone()),
                    )
                })
            };
            #[cfg(not(unix))]
            let hosted_status: Option<Result<ExitCode>> = None;
            if let Some(status) = hosted_status {
                status
            } else if !settings.plain_output && super::pretty::enabled(arguments) {
                match super::pretty::run(&cargo, cargo_arguments, &environment, settings.pretty_inspect, || session.progress_stats()) {
                    Ok(Some(status)) => Ok(status),
                    Ok(None) => run_cargo(&cargo, cargo_arguments, environment),
                    Err(error) => Err(error),
                }
            } else if progress_eligible()
                && (settings.plain_output || !std::io::stderr().is_terminal())
            {
                super::plain_progress::run(
                    &cargo,
                    &invocation_dir(&working_dir, &expanded),
                    cargo_arguments,
                    &expanded,
                    environment,
                    || session.progress_stats(),
                )
            } else {
                run_cargo(&cargo, cargo_arguments, environment)
            }
        };
        // Cargo has exited, successfully or not: stop reading the compiler and
        // learn which parts of it the build used. An interrupted build only
        // stops the thread; what it paged in says little about a whole build.
        let mut warm_report = if interrupted() {
            drop(compiler_warm.take());
            None
        } else {
            compiler_warm
                .take()
                .and_then(crate::compiler_warm::CompilerWarm::finish)
        };
        // The shim records a prediction only after a compilation has either
        // been restored or published successfully. Preserve that completed
        // portion even when a later compilation makes cargo fail: it is still
        // useful to the retry, and the collector must know it is reachable.
        if let Some(run) = run
            && let Err(error) = run.commit().await
        {
            log::warn!("the completed build was not fully recorded: {error}");
        }
        // After the commit: the page map is a hint, and a slow remote cache
        // must not hold up the record of what the build did.
        if let Some(report) = &mut warm_report {
            report.publish(config).await;
        }

        let stats = match session.finish().await {
            Ok(stats) => {
                // Keep standalone CI's cache diagnostics, explicitly requested
                // summaries and the on-disk stats report.
                #[cfg(unix)]
                let summary = if compact
                    && (hosted.is_some() || !policy::is_ci())
                    && matches!(summary, SummaryStyle::Auto)
                {
                    SummaryStyle::Off
                } else {
                    summary
                };
                crate::session::display_stats(&stats, config, summary);
                Some(stats)
            }
            Err(error) => {
                log::warn!("the cache session did not shut down cleanly: {error}");
                None
            }
        };
        #[cfg(unix)]
        if let Some(job) = hosted {
            if let Some(stats) = &stats {
                super::plain_progress::sample(&job, stats);
            }
            job.finish(match &status {
                Ok(code) if *code == ExitCode::SUCCESS => clx_protocol::Completion::Success,
                Ok(code) if *code == ExitCode::from(INTERRUPTED_EXIT_CODE) => clx_protocol::Completion::Cancelled,
                _ => clx_protocol::Completion::Failure,
            });
        }
        if let Some(note) = warm_report.and_then(|report| report.note())
            && !matches!(summary.resolve(policy::is_ci()), SummaryStyle::Off)
        {
            crate::session::note(&note);
        }
        // Said here because the counters cannot: cargo-miri replaces mbx's
        // compiler wrapper with its own, so those compilations never reach
        // the session.
        // An alias can carry `--quiet`, which `summary` did not see.
        if super::launch::cargo_subcommand(&expanded) == Some("miri")
            && !cargo_is_quiet(&expanded)
            && !matches!(summary.resolve(policy::is_ci()), SummaryStyle::Off)
        {
            crate::session::note(
                "mbx[cache]: cargo miri compilations are not cached; Miri does not support compiler wrappers",
            );
        }
        Ok((status, stats))
    });
    // Stops a warm the session never reached the end of.
    drop(compiler_warm);
    // Tests are over; give back whatever a nextest run held for them.
    drop(test_runner);
    // Read before a launched application runs: it, or whatever else happens
    // while it does, may leave a lockfile nothing here was built with.
    let built_lockfile = lockfile.filter(|before| {
        crate::target_outdated::lockfile_digest(&roots.workspace_root)
            .is_ok_and(|after| after == *before)
    });
    // Finish the build session before the application takes over stderr, but
    // keep the automatic target sweep after it exits: collection must not
    // remove the executable Cargo just selected before we have started it.
    let session_outcome = match session_outcome {
        // An interrupt swallowed while the session wound down cancels the
        // application too.
        Ok((Ok(status), stats))
            if status == ExitCode::SUCCESS
                && interrupted()
                && launch.as_ref().is_some_and(|launch| launch.was_captured()) =>
        {
            Ok((Ok(ExitCode::from(INTERRUPTED_EXIT_CODE)), stats))
        }
        Ok((Ok(status), stats))
            if status == ExitCode::SUCCESS
                && launch.as_ref().is_some_and(|launch| launch.was_captured()) =>
        {
            Ok((launch.unwrap().run(), stats))
        }
        other => other,
    };
    // Finishing a command counts as using its target, even if Cargo failed.
    // Refresh while collection is still excluded, then release before the sweep.
    if view_lease.is_some() {
        let lockfile = built_lockfile.as_deref().filter(|_| {
            compiles(&expanded)
                && !moves_the_build(arguments, &expanded)
                && matches!(&session_outcome, Ok((Ok(status), _)) if *status == ExitCode::SUCCESS)
        });
        target::finish_managed(
            config,
            &roots.workspace_root,
            &placement.touch_path,
            lockfile,
        );
    }
    drop(view_lease);
    if placement.directory.is_none() {
        // A target directory mbx does not manage is cleaned only once
        // collection knows where it is.
        crate::target_plain::note(
            &config.target.root,
            &roots.target_dir,
            &roots.workspace_root,
            &settings.retention.target_precedence,
        );
    }
    // Released before the sweep this command may start.
    drop(plain_lease);
    account_session(config, settings, session_outcome, removed_target_bytes)
}

/// Whether a Cargo command that succeeds has built against the lockfile it
/// leaves. `cargo update`, say, rewrites the lockfile and builds nothing.
pub(super) fn compiles(arguments: &[String]) -> bool {
    match super::launch::cargo_subcommand(arguments) {
        Some(
            "build" | "b" | "check" | "c" | "test" | "t" | "run" | "r" | "bench" | "clippy" | "doc"
            | "d" | "rustc",
        ) => true,
        Some("nextest") => nextest_compiles(arguments),
        _ => false,
    }
}

/// Whether a nextest command builds. Some build nothing, and `run` and `list`
/// build nothing when they reuse an archive or binaries built earlier.
fn nextest_compiles(arguments: &[String]) -> bool {
    let own = arguments
        .iter()
        .skip_while(|argument| *argument != "nextest")
        .skip(1)
        .take_while(|argument| *argument != "--");
    let command = own.clone().find(|argument| {
        [
            "run",
            "r",
            "list",
            "archive",
            "bench",
            "show-config",
            "self",
            "store",
            "replay",
            "debug",
            "help",
        ]
        .contains(&argument.as_str())
    });
    let reuses = || {
        own.clone().any(|argument| {
            ["--archive-file", "--binaries-metadata"]
                .iter()
                .any(|option| {
                    argument
                        .strip_prefix(option)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
                })
        })
    };
    match command.map(String::as_str) {
        // `archive` names the file it writes with the same option.
        Some("archive") => true,
        Some("run" | "r" | "list" | "bench") => !reuses(),
        _ => false,
    }
}

/// Whether an alias expanded into options that can send the build to another
/// workspace or target directory. The roots and the placement were resolved
/// from the arguments as typed, so neither describes such a build.
pub(super) fn moves_the_build(typed: &[String], expanded: &[String]) -> bool {
    fn count(arguments: &[String]) -> usize {
        mbx_cache_cargo::cargo_arguments(arguments)
            .iter()
            .filter(|argument| {
                ["--target-dir", "--manifest-path", "--directory", "--config"]
                    .iter()
                    .any(|option| {
                        argument
                            .strip_prefix(option)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
                    })
                    || argument.starts_with("-C")
            })
            .count()
    }
    count(expanded) > count(typed)
}

/// Whether Cargo may run a compiler that skips the shim, and with it the
/// unlinking of restored outputs: `cargo fix`, and `cargo clippy --fix`, which
/// runs it under Clippy's own workspace wrapper.
pub(super) fn starts_compilers_unwrapped(arguments: &[String]) -> bool {
    match super::launch::cargo_subcommand(arguments) {
        Some("fix") => true,
        Some("clippy") => mbx_cache_cargo::cargo_arguments(arguments)
            .iter()
            .any(|argument| argument == "--fix"),
        _ => false,
    }
}

/// Make `cargo fix` compile its primary units through the shim.
///
/// Cargo runs those units through a proxy of its own that starts the real
/// compiler with only the workspace wrapper, so a `RUSTC_WRAPPER` the shim
/// occupies never sees them and the crates being fixed bypass the cache
/// entirely. Naming the shim as the workspace wrapper as well makes the proxy
/// start it. A wrapper the user configured keeps its place.
pub(super) fn route_primary_fix_units_through_the_shim(
    arguments: &[String],
    environment: &mut BTreeMap<String, String>,
) {
    if super::launch::cargo_subcommand(arguments) != Some("fix")
        || environment.contains_key("RUSTC_WORKSPACE_WRAPPER")
        || environment.contains_key(session::PREVIOUS_RUSTC_WRAPPER_ENV)
    {
        return;
    }
    if let Some(shim) = environment.get("RUSTC_WRAPPER").cloned() {
        environment.insert("RUSTC_WORKSPACE_WRAPPER".into(), shim);
    }
}

/// Anchor public artifact paths in the checkout, while the target link puts
/// the bytes in the managed view. A command-line config value is scoped to
/// Cargo itself; CARGO_TARGET_DIR would leak this choice into nested builds.
pub(super) fn placed_cargo_arguments(arguments: &[String], target: &Path) -> Vec<String> {
    let mut arguments = arguments.to_vec();
    let index = arguments
        .iter()
        .take_while(|arg| arg.starts_with('+'))
        .count();
    arguments.splice(
        index..index,
        [
            "--config".into(),
            format!(
                "build.target-dir={}",
                toml::Value::String(target.to_string_lossy().into_owned())
            ),
        ],
    );
    arguments
}

/// Send a check to its lane. Unlike the placement above, this has to reach
/// `cargo-clippy`: an external subcommand never sees the global `--config`, but
/// it forwards its own flags to the `cargo check` it runs, so the flag goes
/// right after the subcommand and ahead of anything meant for the compiler.
pub(super) fn lane_cargo_arguments(arguments: &[String], lane: &Path) -> Vec<String> {
    let mut arguments = arguments.to_vec();
    let after_subcommand = super::launch::cargo_subcommand_at(&arguments)
        .map_or(arguments.len(), |(index, _)| index + 1);
    arguments.splice(
        after_subcommand..after_subcommand,
        ["--target-dir".into(), lane.to_string_lossy().into_owned()],
    );
    arguments
}

pub(super) struct TargetViewPlacement {
    pub(super) directory: Option<PathBuf>,
    pub(super) touch_path: PathBuf,
}

/// The directory a diagnostics-only command writes to, when it should not
/// share `target/` with builds.
///
/// Cargo holds a lock on the target directory while it compiles, so a `cargo
/// clippy` started beside a `cargo build` waits for the build to finish. Checks
/// write metadata rather than the binaries a build leaves in `target/`, so they
/// can live in a directory of their own inside the managed view, the way the
/// editor's checks do. The shared cache warms both.
///
/// Only for a build that mbx is placing and that nobody has directed
/// elsewhere: a flag, the environment, or Cargo's configuration naming a target
/// or build directory is the caller's choice, and one Cargo keeps outside the
/// target would leave the lock shared anyway.
pub(super) fn check_lane(
    config: &Config,
    roots: &Roots,
    placement: &TargetViewPlacement,
    working_dir: &Path,
    expanded: &[String],
) -> Option<PathBuf> {
    let separate_build_dir = roots
        .build_dir
        .as_deref()
        .is_some_and(|build_dir| *build_dir != *roots.target_dir);
    // The cheap questions first: this runs on every command.
    (config.target.lanes
        && placement.directory.is_some()
        && !roots.target_dir_requested
        && !separate_build_dir
        && roots.target_dir == roots.workspace_root.join("target")
        && matches!(
            super::launch::cargo_subcommand(expanded),
            Some("check" | "clippy")
        )
        && !target_dir_named_in(expanded)
        && !build_dir_configured(working_dir, expanded))
    .then(|| roots.workspace_root.join(super::CHECK_LANE_TARGET_DIR))
}

/// A `--target-dir` among the arguments meant for Cargo.
pub(super) fn target_dir_named_in(arguments: &[String]) -> bool {
    mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|argument| argument == "--target-dir" || argument.starts_with("--target-dir="))
}

/// Whether the caller named Cargo's build directory, where its lock lives.
///
/// The probe reports the directory Cargo will use either way, and one left at
/// its default is the target itself, so a setting that names the target's own
/// path is indistinguishable from none. A lane moves the target but not a
/// build directory that was set, so any setting rules a lane out.
pub(super) fn build_dir_configured(working_dir: &Path, arguments: &[String]) -> bool {
    // Checked by name: the configuration loader below reads files, and Cargo
    // lets this variable stand in for the setting.
    std::env::var_os("CARGO_BUILD_BUILD_DIR").is_some()
        || build_dir_named_in(arguments)
        || match cargo_config2::Config::load_with_cwd(invocation_dir(working_dir, arguments)) {
            Ok(config) => config.build.build_dir.is_some(),
            // Cargo will not run with configuration it cannot read either.
            Err(_) => true,
        }
}

/// The directory Cargo reads its configuration from: where it is run, moved by
/// any `-C` or `--directory`. Cargo takes both as global options, so they count
/// before or after the command, in every spelling clap accepts, and up to the
/// arguments meant for the program.
pub(super) fn invocation_dir(working_dir: &Path, arguments: &[String]) -> PathBuf {
    let mut directory = working_dir.to_path_buf();
    let mut arguments = mbx_cache_cargo::cargo_arguments(arguments).iter();
    while let Some(argument) = arguments.next() {
        let moved = if argument == "-C" || argument == "--directory" {
            arguments.next().map(String::as_str)
        } else if let Some(value) = argument.strip_prefix("--directory=") {
            Some(value)
        } else {
            argument
                .strip_prefix("-C")
                .map(|value| value.strip_prefix('=').unwrap_or(value))
        };
        if let Some(moved) = moved {
            directory = directory.join(moved);
        }
    }
    directory
}

/// A `--config` that mentions the build directory, or names a file that could.
pub(super) fn build_dir_named_in(arguments: &[String]) -> bool {
    let mut arguments = mbx_cache_cargo::cargo_arguments(arguments).iter();
    while let Some(argument) = arguments.next() {
        let value = match argument.strip_prefix("--config=") {
            Some(value) => value,
            None if argument == "--config" => match arguments.next() {
                Some(value) => value,
                None => return false,
            },
            None => continue,
        };
        if value.contains("build-dir") || !value.contains('=') {
            return true;
        }
    }
    false
}

/// Repair the build-script launchers a command handed to Cargo as it is may
/// run. It builds without the cache, but into a directory where an earlier
/// build through the cache can have left launchers, and Cargo runs those
/// whoever started it. They are in the build directory when Cargo keeps one
/// apart from the target directory.
///
/// `arguments` are what Cargo will run, with any alias expanded. They name
/// the profile this command builds, which is the one whose lock is waited
/// for; every other profile is repaired only if it is free.
#[cfg(unix)]
fn repair_launchers_for_plain_launch(roots: &Roots, arguments: &[String]) {
    crate::target_seed::repair_all_launchers(
        roots.build_dir.as_deref().unwrap_or(&roots.target_dir),
        &crate::target_seed::profile_directories(arguments),
    );
}

/// Prepare the output directories of a command whose compilers may skip the
/// shim. `arguments` are what Cargo will run, with any alias expanded.
/// `build_dir` is the separate build directory the command may be using.
fn unshare_for_unwrapped_compilers(
    target_dir: &Path,
    build_dir: Option<&Path>,
    arguments: &[String],
) {
    if !starts_compilers_unwrapped(arguments) {
        return;
    }
    let wanted = crate::target_seed::profile_directories(arguments);
    let build = build_dir.unwrap_or(target_dir);
    // A build directory is walked from itself even when it is inside the
    // target: its profiles are waited for, and a link to it is not followed.
    if let Some(build_dir) = build_dir
        && build_dir != target_dir
    {
        crate::materialize::unshare_readonly_outputs(build_dir, build, &wanted);
    }
    crate::materialize::unshare_readonly_outputs(target_dir, build, &wanted);
}

/// Place the editor's explicit target inside the checkout's managed view.
///
/// Cargo's `--target-dir` normally opts out of placement. The exact path that
/// `mbx setup` writes is different: placing its `target` parent first prevents
/// an editor-first checkout from creating a real directory that would block
/// managed targets later. Cargo still writes into the requested child, so its
/// directory lock remains independent from terminal builds.
pub(super) fn place_target_view(
    config: &Config,
    roots: &Roots,
    lease: Option<&target::ViewLease>,
) -> TargetViewPlacement {
    let Some(lease) = lease else {
        log::debug!(
            "leaving the target directory where Cargo put it because no view lease is held"
        );
        return TargetViewPlacement {
            directory: None,
            touch_path: roots.target_dir.clone(),
        };
    };
    let default = roots.workspace_root.join("target");
    if roots.target_dir_requested
        && roots.target_dir == roots.workspace_root.join(super::RUST_ANALYZER_TARGET_DIR)
    {
        let directory = target::place(config, &roots.workspace_root, &default, false, lease)
            .map(|_| roots.target_dir.clone());
        return TargetViewPlacement {
            directory,
            touch_path: default,
        };
    }
    TargetViewPlacement {
        directory: target::place(
            config,
            &roots.workspace_root,
            &roots.target_dir,
            roots.target_dir_requested,
            lease,
        ),
        touch_path: roots.target_dir.clone(),
    }
}

/// Start each profile this build writes that the checkout has not built yet
/// from another checkout: its registry build units, and Cargo's record of the
/// compiler's probe answers. `lane` is where those profiles sit below the
/// managed target: nowhere for a build, or the check lane's or the editor's
/// directory.
fn seed_target_view(
    config: &Config,
    cargo: &std::ffi::OsStr,
    workspace_root: &Path,
    view: &Path,
    lane: &Path,
    arguments: &[String],
) {
    let profiles = crate::target_seed::profile_directories(arguments);
    if profiles
        .iter()
        .all(|profile| view.join(lane).join(profile).join("build").exists())
    {
        return;
    }
    let mut donors = target::seed_donors(&config.target.root, workspace_root);
    if donors.is_empty() {
        return;
    }
    let unit_donor = seed_units(
        config,
        cargo,
        workspace_root,
        view,
        lane,
        arguments,
        &profiles,
        &donors,
    );
    // Any checkout's record will do if the same compiler built it, and the one
    // whose units fit this checkout is the likeliest to be that. This comes
    // after the units because copying them is what creates a lane's directory
    // on the first build in it.
    donors.sort_by_key(|donor| Some(&donor.workspace_root) != unit_donor.as_ref());
    crate::target_seed::seed_compiler_record(view, lane, &donors);
}

/// Copy registry build units from the first of `donors` that has them, and
/// return that checkout.
#[allow(clippy::too_many_arguments)]
fn seed_units(
    config: &Config,
    cargo: &std::ffi::OsStr,
    workspace_root: &Path,
    view: &Path,
    lane: &Path,
    arguments: &[String],
    profiles: &[PathBuf],
    donors: &[crate::target_seed::Donor],
) -> Option<PathBuf> {
    let lockfile = std::fs::read_to_string(workspace_root.join("Cargo.lock")).ok()?;
    let packages = crate::target_seed::registry_packages(&lockfile);
    if packages.is_empty() {
        return None;
    }
    // An older Cargo never reads units from their own directories, so copying
    // them would only cost space. Asked only on a profile's first build with
    // another checkout to copy from, and with this build's own toolchain.
    let mut version = Command::new(cargo);
    if let Some(toolchain) = arguments
        .first()
        .filter(|argument| argument.starts_with('+'))
    {
        version.arg(toolchain);
    }
    let supported = version
        .arg("-V")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .is_some_and(|version| crate::target_seed::keeps_units_in_directories(&version));
    if !supported {
        return None;
    }
    let dates =
        crate::target_seed::DatePolicy::detect(&config.ar_determinism, workspace_root, arguments);
    let outcome = crate::target_seed::seed(view, lane, profiles, &packages, donors, dates);
    if let Some(donor) = &outcome.donor {
        crate::session::note(&format!(
            "mbx[target]: copied {} registry build units from {}",
            outcome.units,
            donor.display()
        ));
    }
    outcome.donor
}

/// Record the session's savings and leave the store sweep behind it.
///
/// Shared by every session-running command, and placed after its runtime has
/// been dropped. The sweep itself runs in a process of its own, so a walk of
/// the whole store adds nothing to the build the user is waiting on; what the
/// previous sweep freed is said here, once.
pub(super) fn account_session(
    config: &Config,
    settings: &CliSettings,
    session_outcome: Result<(Result<ExitCode>, Option<AgentStats>)>,
    removed_target_bytes: Option<u64>,
) -> Result<ExitCode> {
    let retention = &settings.retention;
    // A session that never started still leaves collection to do, so the error
    // travels as the build's result rather than short-circuiting past the sweep.
    let (status, stats) = match session_outcome {
        Ok((status, stats)) => (status, stats),
        Err(error) => (Err(error), None),
    };
    for line in take_sweep_report(&config.store_dir()) {
        session::note(&format!("mbx[gc]: {line}"));
    }
    // Removing the checkout's own `target/` on the way in freed disk too, and
    // it is the largest single reclaim a first build ever reports -- but the
    // user confirmed it, so it must not feed the counters the collection
    // brags read: that directory had not outlived anything.
    let mut delta = crate::savings::Delta {
        freed_requested_bytes: removed_target_bytes.unwrap_or_default(),
        ..crate::savings::Delta::default()
    };
    let facts = stats
        .as_ref()
        .map_or_else(crate::savings::SessionFacts::default, |stats| {
            crate::savings::SessionFacts {
                hits: stats.hits,
                avoided_compiler_ns: stats.avoided_compiler_duration_ns,
            }
        });
    if let Some(stats) = &stats {
        // A session that was never consulted did not build anything worth
        // counting as a build; storing its zeroes would dilute every average.
        if crate::session::session_was_active(stats) {
            delta.builds = 1;
        }
        delta.cached_compilations = stats.hits;
        delta.avoided_compiler_ns = stats.avoided_compiler_duration_ns;
        delta.hit_sources.local = stats.local_hits.into();
        delta.hit_sources.remote = stats.remote_hits.into();
        let compiler = |outcome: &str| {
            stats.compiler.get(outcome).map_or((0, 0), |compiler| {
                (compiler.invocations, compiler.duration_ns)
            })
        };
        // Every count comes from the compiler outcomes the action rows use, so
        // they add up to the same compilations; `stats.unconsulted` and
        // `stats.bypasses` count other things and would not.
        let outcomes = &mut delta.outcomes;
        outcomes.hits = stats.hits;
        (outcomes.misses, outcomes.miss_compiler_ns) = compiler("miss");
        (outcomes.unconsulted, outcomes.unconsulted_compiler_ns) = compiler("unconsulted");
        (outcomes.bypasses, outcomes.bypass_compiler_ns) = compiler("bypass");
        (outcomes.verifications, outcomes.verification_compiler_ns) = compiler("verification");
        outcomes.incremental = stats.incremental_compilations;
        // Both mechanisms save the same thing: a second copy of bytes the
        // store already holds. The ledger counts them together under the name
        // it has always persisted under.
        delta.reflinked_bytes = stats
            .reflinked_output_bytes
            .saturating_add(stats.hardlinked_output_bytes);
    }
    if let Some(line) =
        crate::savings::record_and_describe(&config.store_dir(), &delta, &facts, settings.savings)
    {
        crate::session::note(&line);
    }
    // Unconditional, including after a run that built nothing: a sweep that
    // comes due during `cargo build --help` is as due as any other.
    schedule_sweep(config, retention);
    status
}

/// Run a build command outside cargo with the C and C++ shims first on PATH.
pub(super) fn was_explained(store: &Path) -> bool {
    store.join(NOTICE_STAMP).exists()
}

/// Written immediately after the notice prints, so a build that fails later
/// does not explain itself again.
pub(super) fn mark_explained(store: &Path) {
    if let Err(error) = crate::util::write_atomic_shared(&store.join(NOTICE_STAMP), b"") {
        // Worth one line at debug: the cost is a repeated notice, and a store
        // this cannot write to has larger problems than that.
        log::debug!("the first-run notice was not recorded: {error}");
    }
}

/// What mbx has arranged on this machine, said once.
///
/// A cache that manages its own disk should say so before it starts deleting
/// things, and the numbers it prints are the resolved ones rather than the
/// documented ones: budgets scale with the disk, so a fixed sentence here would
/// be wrong on most machines. A limit somebody turned off is left unmentioned
/// rather than described.
pub(super) fn first_run_notice(
    config: &Config,
    retention: &RetentionSettings,
    reflinks: bool,
) -> String {
    let mut lines = vec!["mbx[setup]: first build on this machine".to_string()];
    // Collection is what the rest of this describes, so a machine that turned
    // it off is told what it has instead of what it does not.
    if config.gc.auto {
        lines.push(format!(
            "mbx[setup]:   cache is {}, shared by every checkout and worktree, pruned to {}",
            config.cache_dir.display(),
            ByteSize::b(config.gc.max_bytes).display().iec(),
        ));
    } else {
        lines.push(format!(
            "mbx[setup]:   cache is {}, shared by every checkout and worktree; automatic collection is off, so only `mbx gc` reclaims it",
            config.cache_dir.display(),
        ));
    }
    // Only when a probe just proved it: this is a promise about what the
    // user's disk will do, and a machine on ext4 must not be promised
    // sharing that every restore will quietly turn into a copy.
    if reflinks {
        lines.push(
            "mbx[setup]:   this filesystem supports reflinks, so target/ shares disk with the cache instead of copying"
                .to_string(),
        );
    }
    if config.target.views && config.gc.auto {
        let mut reasons = vec!["its checkout is gone".to_string()];
        if let Some(age) = retention.target_max_age {
            reasons.push(format!("unused for {}", crate::util::format_span(age)));
        }
        if let Some(bytes) = retention.target_max_bytes {
            reasons.push(format!("over {} total", ByteSize::b(bytes).display().iec()));
        }
        if let Some(bytes) = retention.max_total_bytes {
            reasons.push(format!(
                "combined managed data exceeds {} logical",
                ByteSize::b(bytes).display().iec(),
            ));
        }
        if retention.min_free.is_some() {
            reasons.push("the disk runs low".to_string());
        }
        lines.push(format!(
            "mbx[setup]:   target/ is managed: deleted when {}",
            join_clauses(&reasons),
        ));
    }
    lines.push(
        "mbx[setup]:   `mbx gc --dry-run` previews cleanup; `mbx settings ls gc` shows every limit"
            .to_string(),
    );

    lines.join("\n")
}

/// Join reasons as prose: "a", "a or b", "a, b, or c".
pub(super) fn join_clauses(clauses: &[String]) -> String {
    match clauses {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} or {second}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
    }
}

/// What a failed adoption means for the build that attempted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdoptionFailure {
    /// This build moved nothing, and `target` is no longer a real directory:
    /// a concurrent build adopted it or is partway through doing so.
    NotMoved,
    /// The outputs never moved and Cargo will build into them.
    LeftInPlace,
    /// This build moved the outputs but could not link them or put them back.
    Stranded,
}

/// Classify by what this build did rather than by what is at `target` now,
/// because a concurrent adoption leaves the path briefly empty between its
/// move and its link.
pub(super) fn adoption_failure(error: &jdx_err::Report, roots: &Roots) -> AdoptionFailure {
    if error.downcast_ref::<target::StrandedAdoption>().is_some() {
        AdoptionFailure::Stranded
    } else if std::fs::symlink_metadata(&roots.target_dir)
        .is_ok_and(|metadata| crate::target::is_real_dir(&roots.target_dir, &metadata))
    {
        AdoptionFailure::LeftInPlace
    } else {
        AdoptionFailure::NotMoved
    }
}

/// What a build does with an existing default target directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExistingTarget {
    /// Rename the directory under the managed root and keep its outputs.
    Adopt,
    /// Delete the outputs and start a managed directory in their place. Only
    /// offered when the directory cannot be renamed into the managed root.
    Remove,
}

/// Bring an existing default target directory under management.
///
/// A rename keeps every output, so it needs nobody's agreement and happens
/// whether or not anyone is at a terminal: a refusal typed into one would
/// otherwise be undone by the next build an agent runs. CI is left alone,
/// because a job's cache step saves and restores `target/` itself and would
/// save only the link. Removal loses outputs, so it is only ever asked, and a
/// non-interactive run must never wait for input.
pub(super) fn manage_existing_target(
    config: &Config,
    roots: &Roots,
    arguments: &[String],
) -> Result<Option<ExistingTarget>> {
    if cargo_help_requested(arguments) || policy::is_ci() {
        return Ok(None);
    }
    manage_existing_target_with(config, roots, |directory| {
        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            return Ok(false);
        }
        let description = format!(
            "mbx can remove {} and replace it with a managed target that is pruned after this checkout is deleted. It cannot be moved there: the managed root is on another filesystem.",
            directory.display()
        );
        // Removal deletes outputs, so a hurried Enter keeps them.
        match demand::Confirm::new("Use a managed target directory?")
            .description(&description)
            .affirmative("Remove target/")
            .negative("Keep it")
            .selected(false)
            .run()
        {
            Ok(answer) => Ok(answer),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error.into()),
        }
    })
}

pub(super) fn cargo_help_requested(arguments: &[String]) -> bool {
    arguments.first().is_some_and(|argument| argument == "help")
        || mbx_cache_cargo::cargo_arguments(arguments)
            .iter()
            .any(|argument| argument == "--help" || argument == "-h")
}

/// Decide what to do with an existing target directory: move it when a
/// rename can, and otherwise ask whether to remove it.
pub(super) fn manage_existing_target_with(
    config: &Config,
    roots: &Roots,
    ask_to_remove: impl FnOnce(&Path) -> Result<bool>,
) -> Result<Option<ExistingTarget>> {
    if !target::can_remove_existing(
        config,
        &roots.workspace_root,
        &roots.target_dir,
        roots.target_dir_requested,
    ) {
        return Ok(None);
    }
    if target::can_move_existing(config, &roots.workspace_root, &roots.target_dir) {
        return Ok(Some(ExistingTarget::Adopt));
    }
    Ok(ask_to_remove(&roots.target_dir)?.then_some(ExistingTarget::Remove))
}

/// The compiler mbx gives `cargo`, if it needs to choose one at all.
///
/// Cargo already resolves the right compiler when RUSTC or RUSTUP_TOOLCHAIN is
/// set; otherwise a Cargo inside a rustup toolchain gets that toolchain's own.
pub(super) fn compiler_for_cargo(
    cargo: &Path,
    get_env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if ["RUSTC", "CARGO_BUILD_RUSTC", "RUSTUP_TOOLCHAIN"]
        .iter()
        .any(|name| get_env(name).is_some())
    {
        return None;
    }
    toolchain_rustc(cargo)
}

/// The targets Cargo builds when it is given no `--target`:
/// `CARGO_BUILD_TARGET`, or `build.target` in its configuration files.
fn configured_build_targets(cwd: &Path, arguments: &[String]) -> Vec<String> {
    configured_build_targets_with(cwd, arguments, &BTreeMap::new())
}

pub(super) fn configured_build_targets_with(
    cwd: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> Vec<String> {
    let configured = super::launch::load_invocation_config(cwd, arguments, environment)
        .and_then(|config| Ok(config.build_target_for_cli(Vec::<String>::new())?));
    match configured {
        Ok(targets) => targets,
        Err(error) => {
            log::debug!("could not read Cargo's build.target: {error:#}");
            std::env::var("CARGO_BUILD_TARGET")
                .ok()
                .into_iter()
                .collect()
        }
    }
}

/// [`compiler_for_cargo`] for this invocation, which also leaves the choice to
/// a `+toolchain` argument and to a compiler Cargo's configuration names
/// (`build.rustc`): the injected RUSTC would override either.
pub(super) fn selected_compiler(cargo: &std::ffi::OsStr, arguments: &[String]) -> Option<PathBuf> {
    if mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|argument| argument.starts_with('+'))
    {
        return None;
    }
    let rustc = compiler_for_cargo(Path::new(cargo), |name| std::env::var_os(name))?;
    (!build_rustc_configured(&std::env::current_dir().ok()?, arguments)).then_some(rustc)
}

/// Whether Cargo's configuration names a compiler: `build.rustc` set by a
/// `--config` value, in a file a `--config` names, or in a configuration file.
/// Other settings, `build.rustc-wrapper` included, do not choose a compiler.
pub(super) fn build_rustc_configured(working_dir: &Path, arguments: &[String]) -> bool {
    fn names_rustc(config: &toml::Value) -> bool {
        config
            .get("build")
            .is_some_and(|build| build.get("rustc").is_some())
    }
    // The loader below does not follow an `include`, and Cargo does. One that
    // cannot be read counts as naming a compiler.
    let includes_rustc =
        |path: &Path| !super::launch::includes_are_supported(path, |config| !names_rustc(config));
    let directory = invocation_dir(working_dir, arguments);
    let mut remaining = mbx_cache_cargo::cargo_arguments(arguments).iter();
    while let Some(argument) = remaining.next() {
        let value = match argument.strip_prefix("--config=") {
            Some(value) => value,
            None if argument == "--config" => match remaining.next() {
                Some(value) => value,
                None => return false,
            },
            None => continue,
        };
        // Cargo reads a value with `=` as TOML and anything else as a file.
        let named = if value.contains('=') {
            value
                .parse::<toml::Table>()
                .is_ok_and(|table| table.contains_key("include") || names_rustc(&table.into()))
        } else {
            // Relative to where Cargo runs, which `-C` moves.
            let path = directory.join(value);
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| toml::from_str(&text).ok())
                .is_some_and(|config| names_rustc(&config) || includes_rustc(&path))
        };
        if named {
            return true;
        }
    }
    if cargo_config2::Walk::new(&directory).any(|path| includes_rustc(&path)) {
        return true;
    }
    match cargo_config2::Config::load_with_cwd(directory) {
        Ok(config) => config.build.rustc.is_some(),
        // Cargo will not run with configuration it cannot read either.
        Err(_) => true,
    }
}

/// Recognize rustup's toolchain layout without guessing what a Cargo wrapper
/// or a system installation runs. The rustup proxy on PATH remains untouched.
pub(super) fn toolchain_rustc(cargo: &Path) -> Option<PathBuf> {
    let executable = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    if !cargo.is_absolute() || cargo.file_name()? != executable {
        return None;
    }
    let bin = cargo.parent()?;
    if bin.file_name()? != "bin" || bin.parent()?.parent()?.file_name()? != "toolchains" {
        return None;
    }
    let rustc = bin.join(if cfg!(windows) { "rustc.exe" } else { "rustc" });
    rustc.is_file().then_some(rustc)
}

pub(super) fn run_cargo(
    cargo: &std::ffi::OsStr,
    arguments: &[impl AsRef<std::ffi::OsStr>],
    environment: BTreeMap<String, String>,
) -> Result<ExitCode> {
    // An interrupt swallowed during setup still cancels the command: the
    // session is torn down and the command never starts.
    if interrupted() {
        return Ok(ExitCode::from(INTERRUPTED_EXIT_CODE));
    }
    let mut command = Command::new(cargo);
    command.args(arguments);
    command.envs(environment);
    let status = command
        .status()
        .wrap_err_with(|| format!("failed to run {}", cargo.to_string_lossy()))?;
    Ok(exit_code(status))
}

/// Windows ends a process that receives Ctrl+C through `ExitProcess`, which
/// skips destructors, so an interrupted build would leave its session
/// directory in the temp directory for good. Held from the session
/// directory's creation until it is removed, so setup and the wait for cache
/// uploads are covered too. The child shares the console and still receives
/// the event; mbx only has to outlive it to clean up and report the child's
/// exit code. Elsewhere the default signal handling is kept.
pub(super) struct SurviveInterrupt;

/// The conventional exit code for a command ended by Ctrl+C.
pub(super) const INTERRUPTED_EXIT_CODE: u8 = 130;

#[cfg(windows)]
static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether Ctrl+C or Ctrl+Break arrived while a [`SurviveInterrupt`] guard was
/// held.
pub(super) fn interrupted() -> bool {
    #[cfg(windows)]
    return INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(windows))]
    false
}

#[cfg(not(windows))]
impl SurviveInterrupt {
    pub(super) fn install() -> Self {
        Self
    }
}

#[cfg(windows)]
impl SurviveInterrupt {
    pub(super) fn install() -> Self {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        INTERRUPTED.store(false, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the handler only stores to an atomic. A handler routine, not
        // the null "ignore" form, because only the null form is inherited and
        // the child must keep its default Ctrl+C behavior.
        unsafe { SetConsoleCtrlHandler(Some(swallow_interrupt), 1) };
        Self
    }
}

#[cfg(windows)]
impl Drop for SurviveInterrupt {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        // SAFETY: removes the handler install added.
        unsafe { SetConsoleCtrlHandler(Some(swallow_interrupt), 0) };
    }
}

#[cfg(windows)]
unsafe extern "system" fn swallow_interrupt(control: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    if control == CTRL_C_EVENT || control == CTRL_BREAK_EVENT {
        INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
        1
    } else {
        0
    }
}

/// Cargo's quiet flag applies to mbx's build summary as well as Cargo's own
/// progress. Arguments after `--` belong to rustc or the program being run.
pub(super) fn cargo_is_quiet(arguments: &[String]) -> bool {
    mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|argument| matches!(argument.as_str(), "-q" | "--quiet"))
}

#[cfg(unix)]
pub(super) fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    use std::os::unix::process::ExitStatusExt as _;
    // A signalled cargo has no exit code of its own; report the conventional
    // 128 + signal so callers can tell it apart from a clean failure.
    match (status.code(), status.signal()) {
        (Some(code), _) => ExitCode::from(code as u8),
        (None, Some(signal)) => ExitCode::from(128u8.saturating_add(signal as u8)),
        (None, None) => ExitCode::FAILURE,
    }
}

#[cfg(not(unix))]
pub(super) fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    // Windows codes are 32 bits wide, and keeping the low byte would report 256
    // as success. One that does not fit is a plain failure, as in the
    // interactive view.
    match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

pub(super) use mbx_cache_cargo::CargoRoots as Roots;

/// Carry rustc wrappers the caller already configured into the session.
///
/// The session records them so the shim can defer to them; without this a
/// workspace wrapper is mistaken for rustc because Cargo nests it inside
/// `RUSTC_WRAPPER`.
pub(super) fn inherited_environment(
    get_env: impl Fn(&str) -> Option<String>,
    working_dir: &Path,
) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    if let Some(wrapper) = get_env("RUSTC_WRAPPER").filter(|value| !value.is_empty()) {
        environment.insert("RUSTC_WRAPPER".into(), wrapper);
    }
    if let Some(wrapper) = get_env("RUSTC_WORKSPACE_WRAPPER").filter(|value| !value.is_empty()) {
        environment.insert("RUSTC_WORKSPACE_WRAPPER".into(), wrapper);
    }
    // Cargo gives every shim its own working directory, so a relative
    // destination would scatter records across crate directories -- or fail
    // outright in a read-only registry checkout. Resolve it here, against the
    // directory the user typed it in, like every other path the shim receives.
    if let Some(log) = get_env(crate::session::BYPASS_LOG_ENV).filter(|value| !value.is_empty()) {
        environment.insert(
            crate::session::BYPASS_LOG_ENV.into(),
            absolute(working_dir, &log).display().to_string(),
        );
    }
    environment
}

/// Resolve the workspace root and target directory cargo will actually use.
///
/// Cargo is the only authority: the target directory can come from the
/// environment, a flag, or cargo's own configuration, and `--manifest-path` can
/// move the whole build elsewhere. Inference is kept as a fallback, and costs
/// only cache hits when it is wrong, since an unmapped path bypasses.
pub(super) fn resolve_roots(
    cargo: &std::ffi::OsStr,
    arguments: &[String],
    working_dir: &Path,
) -> Roots {
    resolve_roots_with(
        cargo,
        arguments,
        working_dir,
        std::env::var_os(CARGO_TARGET_DIR_ENV),
    )
}

/// The environment name cargo reads for the target directory. It outranks a
/// config-set `build.target-dir`, so both the probe and the fallback below have
/// to agree on one value for it.
pub(super) const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

/// [`resolve_roots`] with the ambient `CARGO_TARGET_DIR` passed in rather than
/// read here, so a caller can resolve as if the variable were unset.
pub(super) fn resolve_roots_with(
    cargo: &std::ffi::OsStr,
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<std::ffi::OsString>,
) -> Roots {
    let resolved = mbx_cache_cargo::resolve(cargo, arguments, working_dir, target_dir_env);
    Roots {
        workspace_members: None,
        workspace_root: resolved.workspace_root,
        target_dir: resolved.target_dir,
        build_dir: resolved.build_dir,
        target_dir_requested: resolved.target_dir_requested,
    }
}

/// Cargo resolves a relative directory against the invocation directory.
pub(super) fn absolute(working_dir: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        working_dir.join(path)
    }
}

/// Cargo options that belong before the subcommand and change what `cargo
/// metadata` would report. `-C` moves the whole invocation, and `--config` can
/// set `build.target-dir` outright, so a probe that drops them describes a
/// different tree than the one being built.
#[cfg(test)]
pub(super) const PROBE_GLOBAL_FLAGS: [&str; 3] = ["-C", "--config", "-Z"];

/// Collect the occurrences of `flags` from `arguments`, preserving order and
/// repeats. Cargo allows `--flag value`, `--flag=value`, and, for the short
/// forms, `-Zvalue`.
#[cfg(test)]
pub(super) fn forwarded_flags(arguments: &[String], flags: &[&str]) -> Vec<String> {
    let mut forwarded = Vec::new();
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        if let Some((flag, value)) = argument
            .split_once('=')
            .filter(|(flag, _)| flags.contains(flag))
        {
            forwarded.push(flag.to_string());
            forwarded.push(value.to_string());
        } else if flags.contains(&argument.as_str()) {
            if let Some(value) = remaining.next() {
                forwarded.push(argument.clone());
                forwarded.push(value.clone());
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

pub(super) fn cargo_roots(
    cargo: &std::ffi::OsStr,
    arguments: &[String],
    target_dir_env: Option<&std::ffi::OsStr>,
) -> Option<Roots> {
    cargo_roots_reported(cargo, arguments, target_dir_env).ok()
}

pub(super) fn cargo_roots_reported(
    cargo: &std::ffi::OsStr,
    arguments: &[String],
    target_dir_env: Option<&std::ffi::OsStr>,
) -> Result<Roots> {
    let working_dir = std::env::current_dir()?;
    if mbx_cache_cargo::is_remote_install(arguments) {
        return remote_install_roots(arguments, &working_dir, target_dir_env)
            .ok_or_else(|| jdx_err::err!("could not resolve remote install storage"));
    }
    let probe = super::shim::CargoProbe::new()?;
    probe.finish(
        mbx_cache_cargo::try_resolve_roots_with_members(
            cargo,
            arguments,
            &working_dir,
            target_dir_env.map(std::ffi::OsStr::to_os_string),
        )
        .map_err(Into::into),
    )
}

/// Roots for `cargo install` of a registry or Git package.
///
/// There is no workspace to find: the source is downloaded and built in a
/// directory Cargo creates and deletes. The workspace is a stable, empty
/// directory under the cache named for the package, which keeps its prediction
/// manifest and checkout record from one install to the next. The target is
/// the one the caller chose, or a placeholder that [`remote_install_scratch`]
/// replaces. Either way it counts as requested, so nothing is placed or moved
/// in the workspace.
fn remote_install_roots(
    arguments: &[String],
    working_dir: &Path,
    target_dir_env: Option<&std::ffi::OsStr>,
) -> Option<Roots> {
    let workspace_root = mbx_cache_cargo::cache_root()?
        .join("cargo-install")
        .join(mbx_cache_cargo::remote_install_name(arguments));
    std::fs::create_dir_all(&workspace_root).ok()?;
    let target_dir =
        mbx_cache_cargo::remote_install_target_dir(arguments, working_dir, target_dir_env)
            .unwrap_or_else(|| workspace_root.join("target"));
    Some(Roots {
        workspace_members: None,
        workspace_root,
        target_dir,
        build_dir: None,
        target_dir_requested: true,
    })
}

/// A directory for a remote install to build in, unless the caller named one.
///
/// Cargo would otherwise pick a fresh temporary directory the shim cannot map
/// out of its cache keys, so every install would key differently. The flag
/// outranks `CARGO_BUILD_TARGET_DIR` and `build.target-dir`.
fn remote_install_scratch(
    expanded: &[String],
    roots: &mut Roots,
    working_dir: &Path,
    target_dir_env: Option<&std::ffi::OsStr>,
) -> Result<Option<tempfile::TempDir>> {
    if !mbx_cache_cargo::is_remote_install(expanded) {
        return Ok(None);
    }
    // An alias such as `i = "install ripgrep"` reached here with the roots of
    // whatever project the caller stands in, since only the expansion shows it
    // is an install.
    *roots = remote_install_roots(expanded, working_dir, target_dir_env)
        .ok_or_else(|| jdx_err::err!("the mbx cache directory could not be located"))?;
    if mbx_cache_cargo::remote_install_target_dir(expanded, working_dir, target_dir_env).is_some() {
        return Ok(None);
    }
    let scratch = tempfile::Builder::new().prefix("mbx-install-").tempdir_in(
        roots
            .workspace_root
            .parent()
            .unwrap_or(&roots.workspace_root),
    )?;
    roots.target_dir = scratch.path().to_path_buf();
    Ok(Some(scratch))
}

#[cfg(test)]
pub(super) fn parse_cargo_roots(metadata: &[u8]) -> Option<Roots> {
    let metadata: serde_json::Value = serde_json::from_slice(metadata).ok()?;
    Some(Roots {
        workspace_members: None,
        workspace_root: PathBuf::from(metadata.get("workspace_root")?.as_str()?),
        target_dir: PathBuf::from(metadata.get("target_directory")?.as_str()?),
        build_dir: metadata
            .get("build_directory")
            .and_then(|value| value.as_str())
            .map(PathBuf::from),
        // What cargo reports has folded configuration in already, so it cannot
        // say whether anyone asked. The caller's flags, environment, and Cargo
        // configuration answer that, and `resolve_roots_with` reads them itself.
        target_dir_requested: false,
    })
}
/// Cargo's own compiler-process limit, when it narrows the scheduler pool.
///
/// The CLI wins over `CARGO_BUILD_JOBS`, including `default`, just as it does
/// in Cargo. Invalid values are left for Cargo to diagnose and do not make mbx
/// invent a second interpretation.
///
/// `cargo nextest` gives `-j` and `--jobs` to its own test threads and passes
/// `--build-jobs` to Cargo as `--jobs`, so for nextest only `--build-jobs` is
/// read. A test-thread count is not a limit on compilers, and taking it for
/// one would also cap the tests this build may hold permits for.
fn cargo_job_limit(arguments: &[String]) -> Option<u64> {
    cargo_job_limit_with(
        arguments,
        std::env::var("CARGO_BUILD_JOBS").ok().as_deref(),
        || std::thread::available_parallelism().map_or(1, |cpus| cpus.get() as u64),
    )
}

pub(super) fn cargo_job_limit_with(
    arguments: &[String],
    environment: Option<&str>,
    logical_cpus: impl FnOnce() -> u64,
) -> Option<u64> {
    let nextest = super::launch::cargo_subcommand(arguments) == Some("nextest");
    let arguments = mbx_cache_cargo::cargo_arguments(arguments);
    let mut selected = environment;
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        let value = if nextest {
            if argument == "--build-jobs" {
                index += 1;
                arguments.get(index).map(String::as_str)
            } else {
                argument.strip_prefix("--build-jobs=")
            }
        } else if argument == "-j" || argument == "--jobs" {
            index += 1;
            arguments.get(index).map(String::as_str)
        } else if let Some(value) = argument.strip_prefix("--jobs=") {
            Some(value)
        } else if let Some(value) = argument.strip_prefix("-j=") {
            Some(value)
        } else {
            argument
                .strip_prefix("-j")
                .filter(|value| !value.is_empty())
        };
        if value.is_some() {
            selected = value;
        }
        index += 1;
    }
    let jobs = selected?.parse::<i64>().ok()?;
    if jobs > 0 {
        return Some(jobs as u64);
    }
    if jobs < 0 {
        return i128::from(logical_cpus())
            .checked_add(i128::from(jobs))
            .filter(|jobs| *jobs > 0)
            .and_then(|jobs| u64::try_from(jobs).ok());
    }
    None
}
