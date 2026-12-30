use super::cache::{
    GcActionStoreReport, GcBuildServerReport, GcGeneratedReport, GcIncrementalReport, GcReport,
    GcTargetReport, print_json,
};
use crate::build_server::inputs as build_server;
use crate::config::{Config, RetentionSettings, SweepTriggers};
use crate::{store, target};
use bytesize::ByteSize;
use jdx_err::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Where the collector a build started leaves what it freed, for the next
/// build to say. Claimed by rename, so two builds finishing together cannot
/// both report it.
pub(super) const SWEEP_REPORT: &str = "gc/v1/last-sweep-report";

/// The detached collector's stderr: warnings a sweep logs have no terminal
/// to reach, and a sweep that never finished is diagnosed from here.
const SWEEP_LOG: &str = "gc/v1/sweep.log";

/// Held by a collector for as long as it sweeps. A build's due check is
/// unlocked and a zero interval makes every build due, so without this two
/// collectors could walk the same store at once and each report only its own
/// half; an automatic collector that finds it held has nothing left to do, and
/// an explicit `mbx gc` waits its turn.
const COLLECTOR_LOCK: &str = "gc/v1/collector.lock";

/// Where a finished collection leaves how much space the cache's disks had
/// free, for builds to measure what they have lost since. See [`FreeSpace`].
pub(super) const SWEEP_FREE_SPACE: &str = "gc/v1/last-sweep-free";

/// The longest a build waits between sweeps while a disk is short of
/// `gc.min_free_size`, or has lost more than `gc.max_growth_size` of free
/// space since the last collection. Several builds at once can fill a disk
/// well inside the usual hour, and a sweep that finds nothing left to free
/// costs a walk in a detached process, not time on a build. It is also the
/// least those sweeps wait for one another, so a burst of builds cannot start
/// a collector after every one of them.
pub(super) const LOW_DISK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// A low-disk sweep may need several passes over one tier, because links and
/// reflinks can make the physical space recovered smaller than the bytes
/// removed from a tree. The bound is per tier, so a tier that frees a little
/// on every pass cannot use up the rounds the shared store needs, and a disk
/// filled by unrelated data cannot make collection unbounded.
const LOW_DISK_ROUNDS_PER_TIER: usize = 4;

#[derive(usage_rs::Args)]
pub(super) struct GcArgs {
    /// Size the action store may occupy afterwards, such as `20GiB`.
    ///
    /// Defaults to `gc.max_size`. Managed targets, learned incremental state,
    /// and generated source trees are still collected to their own budgets.
    /// Incremental units expire individually. Over budget, mbx evicts units
    /// from deleted checkouts first, least recently used first within each
    /// group. Held rustc session locks protect units. In a checkout a
    /// build is using, only finished rustc sessions are removed, and units
    /// used in the last hour are kept unless they have expired, outgrown half
    /// the incremental budget, or the disk is short of `gc.min_free_size`.
    /// With `gc.max_total_size` set, incremental state and generated source
    /// trees default to a cap of 10% of the total, at least 10 GiB but never
    /// above the total; managed targets use what remains after them and the
    /// action store, whose share this flag caps.
    #[usage(long, value_name = "SIZE")]
    pub(super) max_size: Option<ByteSize>,
    /// Print a stable machine-readable report.
    #[usage(long)]
    pub(super) json: bool,
    /// Show what collection would remove without changing any files.
    ///
    /// While a disk has less free space than `gc.min_free_size`, a real run
    /// can remove a different amount than the preview, because it measures the
    /// disk again after each step. To free the cache disk, a real run can also
    /// evict more store objects than the action-store budget requires, and the
    /// preview never lists them.
    /// A preview does not probe rustc's session locks, so it can list a unit
    /// or session a compiler is still using; a real run keeps them.
    #[usage(long)]
    pub(super) dry_run: bool,
    /// Remove every cached Rust result built by this compiler version.
    ///
    /// Takes the release `rustc --version` prints, such as `1.97.1` or
    /// `1.99.0-nightly`, or the whole `rustc -vV` first line without `rustc`,
    /// such as `1.99.0-nightly (abc123def 2026-09-01)`, to pick one nightly.
    /// Unlike `gc.rustc_max_age`, this removes the version even if it was used
    /// a moment ago, and even if it is the newest one in the store. Objects
    /// that a remaining version also uses stay. Combine with `--dry-run` to
    /// see what it would remove.
    #[usage(long, value_name = "VERSION")]
    pub(super) rustc_version: Option<String>,
    /// Run the throttled sweep a build schedules, if one is due. Builds start
    /// this in the background; it is not meant to be typed.
    #[usage(long, hide = true)]
    pub(super) automatic: bool,
}

pub(super) fn run(
    config: &Config,
    max_bytes: u64,
    dry_run: bool,
    json: bool,
    rustc_version: Option<&str>,
    retention: &RetentionSettings,
) -> Result<()> {
    let selection = store::CompilerSelection {
        max_age: retention.rustc_max_age,
        release: rustc_version.map(str::to_owned),
    };
    let store = config.store_dir();
    let mut collector = collector_lock(&store)?;
    if !dry_run {
        collector.lock()?;
    }
    // Outside every combined budget: what a build server keeps for other
    // machines is held to its own. First, so the limits below see the disk
    // it gave back.
    let build_server = collect_build_server_first(config, retention, dry_run);
    let mut low_disk = None;
    let store_reserve = occupied_store_budget(config, retention, max_bytes);
    let (incremental_limit, incremental_budget) =
        incremental_limit(config, retention, store_reserve, &mut low_disk);
    let incremental_disk =
        incremental_disk(config, retention, low_disk.is_some(), incremental_budget);
    // The collector below remains the authority for store errors. Estimating
    // a combined budget must not prevent independent target collection when
    // the action store is damaged.
    let mut accounting_complete = true;
    let generated = collect_generated_first(
        config,
        incremental_limit,
        retention.target_max_age,
        dry_run,
        &mut accounting_complete,
    );
    let incremental = match crate::incremental::collect(
        &config.cache_dir.join("incremental"),
        incremental_limit.map(|share| share.saturating_sub(generated.remaining_bytes)),
        retention.incremental_max_age,
        dry_run,
        // A short disk takes the last hour's units too.
        incremental_disk,
        // The budget compilers check their state against.
        retention.incremental_max_bytes,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!("learned incremental state was not collected: {error}");
            let stats = crate::incremental::stats(&config.cache_dir.join("incremental"))
                .unwrap_or_else(|_| {
                    accounting_complete = false;
                    Default::default()
                });
            crate::incremental::PruneOutcome {
                remaining_directories: stats.directories,
                remaining_units: stats.units,
                remaining_bytes: stats.bytes,
                untracked_directories: stats.untracked_directories,
                ..crate::incremental::PruneOutcome::default()
            }
        }
    };
    // What survives counts against the combined budget the same as learned
    // incremental state: bytes on the disk the limit was set for.
    let reserved_bytes = incremental
        .remaining_bytes
        .saturating_add(generated.remaining_bytes);
    let (target_budget, running_programs) = target_limit(
        config,
        retention,
        store_reserve,
        reserved_bytes,
        &mut low_disk,
    );
    // Printed first, ahead of the removals it explains, but with them: after
    // everything is collected and the free space recorded, because printing
    // to a closed pipe ends the run.
    let mut low_disk_notice = Vec::new();
    if let Some(disk) = &low_disk
        && !json
    {
        low_disk_notice.push(disk.describe(dry_run));
        if dry_run {
            low_disk_notice.push(
                "a real run measures the disk again after each step, so it may remove fewer target directories"
                    .to_owned(),
            );
        }
    }
    let pruned = target::collect_by(
        &config.target.root,
        target_budget,
        retention.target_max_age,
        retention.target_early_removal(),
        &retention.target_precedence,
        running_programs,
        dry_run,
    );
    let projected_target_bytes = match &pruned {
        Ok(outcome) => Some(outcome.remaining_bytes),
        Err(_) if retention.max_total_bytes.is_some() => target::stats(&config.target.root)
            .ok()
            .map(|stats| stats.bytes),
        Err(_) => None,
    };
    let non_store_bytes = projected_target_bytes
        .filter(|_| accounting_complete)
        .map(|bytes| bytes.saturating_add(reserved_bytes));
    let store_budget = store_budget(retention, max_bytes, non_store_bytes);
    // Small and never load-bearing: a swept flight costs at most one
    // compilation that would have been a hit, so it is not part of the
    // budget arithmetic or the dry run's accounting.
    if !dry_run {
        crate::scheduler::prune_flights(&config.cache_dir);
        crate::scheduler::prune_test_history(&config.cache_dir);
        prune_probe_records(config);
    }
    // The stale-compiler pass runs first and deletes for real, so a budget
    // sweep that fails afterwards must still get credit for what it freed.
    let compilers_selected = selection.max_age.is_some() || selection.release.is_some();
    let mut named_failure = None;
    let sessions = retention.sessions();
    let (outcome, stale_bytes) = match (dry_run, compilers_selected) {
        (true, true) => (
            store::gc_dry_run_after_compilers_with_sessions(
                &store,
                store_budget,
                &selection,
                sessions,
            ),
            0,
        ),
        (true, false) => (
            store::gc_dry_run_with_sessions(&store, store_budget, sessions),
            0,
        ),
        (false, _) => {
            // A failed age-based pass is housekeeping the budget sweep covers.
            // A version the user named is the point of the run: sweep the
            // budget anyway, then report that the removal did not happen.
            let stale =
                checked_stale_compilers(&store, &selection, false).unwrap_or_else(|error| {
                    log::warn!("compiler versions were not collected: {error}");
                    if selection.release.is_some() {
                        named_failure = Some(error);
                    }
                    store::GcOutcome::default()
                });
            let stale_bytes = stale.removed_bytes;
            (
                store::gc_with_sessions(&store, store_budget, sessions)
                    .map(|outcome| with_stale_compilers(stale, outcome)),
                stale_bytes,
            )
        }
    };
    // Independent collections: a broken action store must not prevent the
    // command from freeing the usually much larger target directories.
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let mut freed_bytes = incremental.removed_bytes
                + generated.removed_bytes
                + build_server
                    .as_ref()
                    .map_or(0, |outcome| outcome.removed_bytes);
            let mut target_lines = Vec::new();
            match pruned {
                Ok(pruned) => {
                    // Credit what the targets gave back even though the store
                    // sweep failed: those bytes are gone from the disk either way.
                    freed_bytes = freed_bytes.saturating_add(pruned.freed_bytes());
                    if !json {
                        target_lines = target_removals(&pruned, dry_run);
                    }
                }
                Err(prune_error) => {
                    log::warn!("target directories were not collected: {prune_error}");
                }
            }
            let low_disk = if dry_run {
                // A dry run keeps the one-shot preview: it cannot measure the
                // physical bytes each hypothetical removal would return.
                LowDiskCollection::default()
            } else {
                collect_low_disk(config, retention)
            };
            let low_store_bytes = low_disk
                .store
                .as_ref()
                .map_or(0, |outcome| outcome.removed_bytes)
                .saturating_add(stale_bytes);
            freed_bytes = freed_bytes.saturating_add(low_disk.freed_target_bytes);
            record_collection(&store, low_store_bytes, freed_bytes, dry_run);
            if !dry_run {
                // Before the report, as below: printing to a closed pipe ends
                // the run, and the targets and private state are already gone.
                record_free_space(config);
            }
            if !json {
                for line in low_disk_notice.into_iter().chain(target_lines) {
                    println!("{line}");
                }
                print_incremental_removals(&incremental, dry_run);
                print_generated_removals(&generated, dry_run);
                print_build_server_removals(build_server.as_ref(), dry_run);
                for line in low_disk.lines {
                    println!("{line}");
                }
            }
            if !dry_run {
                // What the store holds is unknown, so its record stays as it
                // was; what the build server holds is not.
                if let Some(bytes) =
                    build_server_holding(build_server.as_ref(), low_disk.build_server.as_ref())
                {
                    build_server::record_holding(
                        &build_server::state_dir(&config.cache_dir),
                        bytes,
                    );
                }
                warn_if_still_low(config, retention);
            }
            return Err(error);
        }
    };
    let mut low_disk = if dry_run {
        // A dry run keeps the one-shot preview: it cannot measure the
        // physical bytes each hypothetical removal would return.
        LowDiskCollection::default()
    } else {
        collect_low_disk(config, retention)
    };
    let low_disk_freed = low_disk.freed_bytes();
    let mut report_outcome = outcome;
    if let Some(low_store) = low_disk.store.take() {
        add_gc_outcome(&mut report_outcome, low_store);
    }
    let target_freed_bytes = pruned
        .as_ref()
        .map_or(0, target::CollectionOutcome::freed_bytes)
        .saturating_add(incremental.removed_bytes)
        .saturating_add(generated.removed_bytes)
        .saturating_add(
            build_server
                .as_ref()
                .map_or(0, |outcome| outcome.removed_bytes),
        )
        .saturating_add(low_disk.freed_target_bytes);
    record_collection(
        &store,
        report_outcome.removed_bytes,
        target_freed_bytes,
        dry_run,
    );
    if !dry_run {
        // What the disks have free now is what later builds measure growth
        // from: without this, the space this run freed would hide as much
        // growth from them until the next automatic sweep. Recorded before
        // the report, which a failed target collection or a closed pipe ends
        // early with everything else already removed.
        record_free_space(config);
    }
    let final_non_store_bytes =
        remeasured_non_store_bytes(config, retention, non_store_bytes, low_disk_freed);
    if !dry_run {
        record_holdings(
            config,
            report_outcome.remaining_bytes,
            final_non_store_bytes,
            build_server_holding(build_server.as_ref(), low_disk.build_server.as_ref()),
        );
    }
    if let Some(warning) = total_budget_warning(
        retention,
        final_non_store_bytes.map(|bytes| report_outcome.remaining_bytes.saturating_add(bytes)),
        dry_run,
    ) {
        log::warn!("{warning}");
    }
    if json {
        let pruned = pruned?;
        print_json(&GcReport {
            version: 1,
            byte_accounting: "logical",
            max_bytes,
            max_total_bytes: retention.max_total_bytes,
            target_max_bytes: retention.target_max_bytes,
            incremental_max_bytes: retention.incremental_max_bytes,
            build_server_max_bytes: retention.build_server_max_bytes,
            dry_run,
            action_store: GcActionStoreReport {
                removed_objects: report_outcome.removed_objects,
                removed_action_results: report_outcome.removed_action_results,
                removed_checkout_records: report_outcome.removed_checkout_records,
                removed_task_manifests: report_outcome.removed_task_manifests,
                removed_session_streams: report_outcome.removed_session_streams,
                removed_bytes: report_outcome.removed_bytes,
                remaining_bytes: report_outcome.remaining_bytes,
            },
            targets: low_disk.target_report(&pruned),
            incremental: merged_incremental_report(&incremental, low_disk.incremental.as_ref()),
            generated: merged_generated_report(&generated, low_disk.generated.as_ref()),
            build_server: merged_build_server_report(
                build_server.as_ref(),
                low_disk.build_server.as_ref(),
            ),
        })?;
    } else {
        for line in low_disk_notice {
            println!("{line}");
        }
        print_gc_store_outcome(&report_outcome, dry_run);
        // This collection is independent of the managed-target walk below,
        // so report it even if that walk failed.
        print_incremental_removals(&incremental, dry_run);
        print_generated_removals(&generated, dry_run);
        print_build_server_removals(build_server.as_ref(), dry_run);
        let pruned = pruned?;
        for line in target_removals(&pruned, dry_run) {
            println!("{line}");
        }
        for line in low_disk.lines {
            println!("{line}");
        }
    }
    if !dry_run {
        warn_if_still_low(config, retention);
    }
    match named_failure {
        Some(error) => Err(error.wrap_err("the requested compiler version was not removed")),
        None => Ok(()),
    }
}

pub(super) fn merged_incremental_report(
    initial: &crate::incremental::PruneOutcome,
    low_disk: Option<&crate::incremental::PruneOutcome>,
) -> GcIncrementalReport {
    let last = low_disk.unwrap_or(initial);
    GcIncrementalReport {
        removed_units: initial
            .removed_units
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_units)),
        remaining_units: last.remaining_units,
        skipped_active_units: last.skipped_active_units,
        removed_sessions: initial
            .removed_sessions
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_sessions)),
        // A unit trimmed by both passes is one unit.
        session_units: low_disk.map_or(initial.session_units.len(), |outcome| {
            initial.session_units.union(&outcome.session_units).count()
        }) as u64,
        kept_hot_units: last.kept_hot_units,
        removed_directories: initial
            .removed_directories
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_directories)),
        removed_bytes: initial
            .removed_bytes
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_bytes)),
        remaining_directories: last.remaining_directories,
        remaining_bytes: last.remaining_bytes,
        skipped_active_directories: last.skipped_active_directories,
        untracked_directories: last.untracked_directories,
    }
}

fn merged_generated_report(
    initial: &crate::out_dir::PruneOutcome,
    low_disk: Option<&crate::out_dir::PruneOutcome>,
) -> GcGeneratedReport {
    let last = low_disk.unwrap_or(initial);
    GcGeneratedReport {
        removed_directories: initial
            .removed_directories
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_directories)),
        removed_bytes: initial
            .removed_bytes
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_bytes)),
        remaining_directories: last.remaining_directories,
        remaining_bytes: last.remaining_bytes,
    }
}

pub(super) fn merged_build_server_report(
    initial: Option<&build_server::PruneOutcome>,
    low_disk: Option<&build_server::PruneOutcome>,
) -> GcBuildServerReport {
    let mut total = initial.cloned().unwrap_or_default();
    if let Some(low_disk) = low_disk {
        total.add(low_disk);
    }
    GcBuildServerReport {
        removed_inputs: total.removed_inputs,
        removed_sandboxes: total.removed_sandboxes,
        removed_bytes: total.removed_bytes,
        remaining_inputs: total.remaining_inputs,
        remaining_bytes: total.remaining_bytes,
    }
}

/// [`collect_build_server_with`] to a fixed limit.
#[cfg(test)]
pub(super) fn collect_build_server(
    config: &Config,
    max_bytes: Option<u64>,
    dry_run: bool,
) -> Option<build_server::PruneOutcome> {
    collect_build_server_with(config, dry_run, |_| max_bytes)
}

/// What build-server inputs to record for other accounts: the size the last
/// collection left, but only once it saw every input. Unknown or partial, the
/// earlier record stands rather than a figure too small.
pub(super) fn build_server_holding(
    initial: Option<&build_server::PruneOutcome>,
    low_disk: Option<&build_server::PruneOutcome>,
) -> Option<u64> {
    low_disk
        .or(initial)
        .filter(|outcome| outcome.unlisted == 0)
        .map(|outcome| outcome.remaining_bytes)
}

/// Collect what this machine keeps as a build server: inputs past their age
/// or the size `limit` gives, least recently used first, and sandboxes that
/// processes which died left. `None` on a machine that has never served.
///
/// A real run waits for a server that is collecting them already, so what it
/// reports is what is there, and asks for the limit only then, so a prune
/// that finished meanwhile does not skew what the limit measures. A failure
/// is logged and counts as nothing freed.
fn collect_build_server_with(
    config: &Config,
    dry_run: bool,
    limit: impl FnOnce(&Path) -> Option<u64>,
) -> Option<build_server::PruneOutcome> {
    let state = build_server::state_dir(&config.cache_dir);
    if !state.is_dir() {
        return None;
    }
    let _lock = if dry_run {
        None
    } else {
        Some(build_server::lock(&state, true)?)
    };
    let max_bytes = limit(&state);
    match build_server::collect(
        &state,
        max_bytes,
        Some(build_server::INPUT_RETENTION),
        dry_run,
    ) {
        Ok(outcome) => {
            if outcome.unlisted > 0 {
                log::warn!(
                    "{} build-server input directories under {} could not be listed; what they hold is not counted{}",
                    outcome.unlisted,
                    state.display(),
                    if dry_run { "" } else { " or collected" }
                );
            }
            Some(outcome)
        }
        Err(error) => {
            log::warn!("build-server inputs were not collected: {error:#}");
            build_server::stats(&state)
        }
    }
}

fn print_build_server_removals(outcome: Option<&build_server::PruneOutcome>, dry_run: bool) {
    for line in build_server_removal_lines(outcome, dry_run) {
        println!("{line}");
    }
}

/// One line describing what a sweep freed of a build server's inputs.
pub(super) fn build_server_removal_lines(
    outcome: Option<&build_server::PruneOutcome>,
    dry_run: bool,
) -> Vec<String> {
    let Some(outcome) = outcome.filter(|outcome| outcome.removed_anything()) else {
        return Vec::new();
    };
    let verb = if dry_run { "would remove" } else { "removed" };
    let sandboxes = match outcome.removed_sandboxes {
        0 => String::new(),
        1 => " and 1 abandoned sandbox".to_owned(),
        count => format!(" and {count} abandoned sandboxes"),
    };
    vec![format!(
        "{verb} {} build-server inputs{sandboxes} ({} logical); {} inputs ({} logical) remain",
        outcome.removed_inputs,
        ByteSize::b(outcome.removed_bytes).display().iec(),
        outcome.remaining_inputs,
        ByteSize::b(outcome.remaining_bytes).display().iec(),
    )]
}

pub(super) fn merged_target_report(
    initial: &target::CollectionOutcome,
    low_disk: Option<&target::CollectionOutcome>,
) -> GcTargetReport {
    let last = low_disk.unwrap_or(initial);
    GcTargetReport {
        removed_directories: initial
            .removed_views
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_views)),
        removed_bytes: initial
            .removed_bytes
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_bytes)),
        removed_units: initial
            .removed_units
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_units)),
        removed_unit_bytes: initial
            .removed_unit_bytes
            .saturating_add(low_disk.map_or(0, |outcome| outcome.removed_unit_bytes)),
        released_bytes: initial
            .released_bytes
            .saturating_add(low_disk.map_or(0, |outcome| outcome.released_bytes)),
        remaining_directories: last.remaining_views,
        remaining_bytes: last.remaining_bytes,
        kept_active_directories: last.kept_active_views,
    }
}

/// Generated trees get the first, small claim on the shared incremental
/// budget: at most their current bytes or one tenth of the share. Incremental
/// units then use the remainder, so busy incremental state cannot starve them.
fn collect_generated_first(
    config: &Config,
    share: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
    accounting_complete: &mut bool,
) -> crate::out_dir::PruneOutcome {
    let budget = share.map(|share| {
        let cap = share / 10;
        crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT))
            .map_or(cap, |stats| stats.remaining_bytes.min(cap))
    });
    collect_generated(config, budget, max_age, dry_run, accounting_complete)
}

/// Collect the stable copies of build-script output nothing has used lately.
///
/// Aged like target directories: a copy is only ever reached through a
/// compilation in some checkout, so what keeps a checkout's target also keeps
/// what its compilations read. A failure is logged and counts as nothing
/// freed; the trees are small beside what the rest of a sweep handles.
fn collect_generated(
    config: &Config,
    max_bytes: Option<u64>,
    max_age: Option<std::time::Duration>,
    dry_run: bool,
    accounting_complete: &mut bool,
) -> crate::out_dir::PruneOutcome {
    match crate::out_dir::collect(
        &config.cache_dir.join(crate::out_dir::ROOT),
        max_bytes,
        max_age,
        dry_run,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!("generated source trees were not collected: {error}");
            // Still on the disk, so still against the budget: measure what
            // remains rather than let a failed walk count as empty space. A
            // root that cannot be listed cannot be measured either, and the
            // sweep goes on without the number rather than not at all, since
            // one unreadable directory must not stop every other collection.
            match crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT)) {
                Some(outcome) => outcome,
                None => {
                    *accounting_complete = false;
                    log::warn!("generated source trees could not be measured");
                    crate::out_dir::PruneOutcome::default()
                }
            }
        }
    }
}

fn print_generated_removals(outcome: &crate::out_dir::PruneOutcome, dry_run: bool) {
    for line in generated_removal_lines(outcome, dry_run) {
        println!("{line}");
    }
}

/// One line describing the generated source trees a sweep freed.
fn generated_removal_lines(outcome: &crate::out_dir::PruneOutcome, dry_run: bool) -> Vec<String> {
    if outcome.removed_directories == 0 {
        return Vec::new();
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    vec![format!(
        "{verb} {} generated source trees ({} logical); {} logical remain",
        outcome.removed_directories,
        ByteSize::b(outcome.removed_bytes).display().iec(),
        ByteSize::b(outcome.remaining_bytes).display().iec(),
    )]
}

fn generated_removals(outcome: &crate::out_dir::PruneOutcome, dry_run: bool) -> String {
    generated_removal_lines(outcome, dry_run)
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn print_incremental_removals(outcome: &crate::incremental::PruneOutcome, dry_run: bool) {
    for line in incremental_removal_lines(outcome, dry_run) {
        println!("{line}");
    }
}

pub(super) fn incremental_removal_lines(
    outcome: &crate::incremental::PruneOutcome,
    dry_run: bool,
) -> Vec<String> {
    if outcome.removed_directories == 0
        && outcome.removed_units == 0
        && outcome.removed_sessions == 0
        && outcome.kept_hot_units == 0
        && outcome.skipped_active_units == 0
        && outcome.skipped_active_directories == 0
        && outcome.untracked_directories == 0
    {
        return Vec::new();
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = vec![format!(
        "{verb} {} learned incremental units and {} checkout directories ({} logical); {} units ({} logical) remain",
        outcome.removed_units,
        outcome.removed_directories,
        ByteSize::b(outcome.removed_bytes).display().iec(),
        outcome.remaining_units,
        ByteSize::b(outcome.remaining_bytes).display().iec(),
    )];
    if outcome.removed_sessions > 0 {
        lines.push(format!(
            "{verb} {} sessions from {} learned incremental units in live checkouts",
            outcome.removed_sessions,
            outcome.session_units.len()
        ));
    }
    if outcome.kept_hot_units > 0 {
        lines.push(format!(
            "kept {} learned incremental units used in the last hour",
            outcome.kept_hot_units
        ));
    }
    if outcome.skipped_active_units > 0 || outcome.skipped_active_directories > 0 {
        lines.push(format!(
            "kept {} learned incremental units used by active builds ({} active checkouts)",
            outcome.skipped_active_units, outcome.skipped_active_directories
        ));
    }
    if outcome.untracked_directories > 0 {
        lines.push(format!(
            "kept {} learned incremental directories with unreadable checkout records",
            outcome.untracked_directories
        ));
    }
    lines
}

/// Add what a collection reclaimed to this machine's lifetime totals.
///
/// A dry run reclaimed nothing, so it contributes nothing.
pub(super) fn record_collection(store: &Path, store_bytes: u64, target_bytes: u64, dry_run: bool) {
    if dry_run || (store_bytes == 0 && target_bytes == 0) {
        return;
    }
    crate::savings::record_quietly(
        store,
        &crate::savings::Delta {
            freed_store_bytes: store_bytes,
            freed_target_bytes: target_bytes,
            ..crate::savings::Delta::default()
        },
    );
}

pub(super) fn print_gc_store_outcome(outcome: &store::GcOutcome, dry_run: bool) {
    let prefix = if dry_run { "would have " } else { "" };
    println!("{prefix}{}", evictions(outcome));
    if outcome.removed_checkout_records > 0 {
        println!(
            "{prefix}dropped {} stale checkout records",
            outcome.removed_checkout_records
        );
    }
    if outcome.removed_task_manifests > 0 {
        println!(
            "{prefix}dropped {} unclaimed task manifests",
            outcome.removed_task_manifests
        );
    }
    if outcome.removed_session_streams > 0 {
        println!(
            "{prefix}dropped {} session event streams",
            outcome.removed_session_streams
        );
    }
}

/// The lines describing the target directories and unused build units a
/// sweep freed; none when it freed neither.
/// "1 whose checkout is gone", "2 whose checkouts are gone".
fn checkouts(count: u64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 whose checkout {one}")
    } else {
        format!("{count} whose checkouts {many}")
    }
}

pub(super) fn target_removals(outcome: &target::CollectionOutcome, dry_run: bool) -> Vec<String> {
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = Vec::new();
    let mut kept_alone = None;
    let mut kept = String::new();
    if outcome.removed_untracked_views > 0 {
        kept.push_str(&format!(
            ", {} without a record",
            outcome.removed_untracked_views
        ));
    }
    if outcome.kept_active_views > 0 {
        kept.push_str(&format!(
            ", {} kept because {} may be in use",
            outcome.kept_active_views,
            if outcome.kept_active_views == 1 {
                "it"
            } else {
                "they"
            }
        ));
    }
    if outcome.removed_views > 0 {
        lines.push(format!(
            "{verb} {} target directories ({} logical, {} and {}{kept}); {} logical remain",
            outcome.removed_views,
            ByteSize::b(outcome.removed_bytes).display().iec(),
            checkouts(outcome.removed_stale_views, "is gone", "are gone"),
            checkouts(
                outcome.removed_live_views,
                "may still exist",
                "may still exist"
            ),
            ByteSize::b(outcome.remaining_bytes).display().iec(),
        ));
    } else {
        if outcome.removed_bytes > 0 {
            // Only what an interrupted collection left moved aside.
            lines.push(format!(
                "{verb} target directories an interrupted collection left ({} logical)",
                ByteSize::b(outcome.removed_bytes).display().iec(),
            ));
        }
        if outcome.kept_active_views > 0 {
            // Said on its own when nothing else went, so a collection that
            // could not free a directory somebody is using does not look like
            // one that found nothing to do. It comes last: the released figure
            // below belongs to a removal.
            kept_alone = Some(format!(
                "kept {} target directories in use by running commands",
                outcome.kept_active_views
            ));
        }
    }
    if outcome.removed_units > 0 {
        lines.push(format!(
            "{verb} {} unused build units from live target directories ({} logical)",
            outcome.removed_units,
            ByteSize::b(outcome.removed_unit_bytes).display().iec(),
        ));
    } else if outcome.removed_unit_bytes > 0 {
        // Only what an interrupted collection left: no units to count, but
        // space freed all the same.
        lines.push(format!(
            "{verb} build units an interrupted collection left in live target directories ({} logical)",
            ByteSize::b(outcome.removed_unit_bytes).display().iec(),
        ));
    }
    // Files linked from elsewhere, such as the shared store, stay on disk.
    // The figure covers every removal, so it joins a line only when that
    // line is the whole of what was removed.
    if outcome.released_bytes != outcome.freed_bytes() {
        let released = ByteSize::b(outcome.released_bytes).display().iec();
        match lines.as_mut_slice() {
            [] => {}
            [only] => only.push_str(&format!(", {released} released on disk")),
            _ => {
                let freed = ByteSize::b(outcome.freed_bytes()).display().iec();
                lines.push(if dry_run {
                    format!("{released} of the {freed} logical to remove would be released on disk")
                } else {
                    format!("{released} of the {freed} logical removed was released on disk")
                });
            }
        }
    }
    lines.extend(kept_alone);
    lines
}

/// One line describing what a sweep evicted.
///
/// Shared so the explicit command and the automatic sweep cannot drift into
/// describing the same outcome two different ways.
/// Drop the results of compiler versions `gc.rustc_max_age` has aged out.
///
/// Failure is logged and forgotten: the budget sweep that follows is the
/// store's main collection and must still run.
fn stale_compilers(
    store: &Path,
    selection: &store::CompilerSelection,
    dry_run: bool,
) -> store::GcOutcome {
    checked_stale_compilers(store, selection, dry_run).unwrap_or_else(|error| {
        log::warn!("stale compiler versions were not collected: {error}");
        store::GcOutcome::default()
    })
}

fn checked_stale_compilers(
    store: &Path,
    selection: &store::CompilerSelection,
    dry_run: bool,
) -> Result<store::GcOutcome> {
    if selection.max_age.is_none() && selection.release.is_none() {
        return Ok(store::GcOutcome::default());
    }
    store::gc_compilers(store, selection, dry_run)
}

/// Fold the budget sweep's outcome into the stale-compiler pass that ran first.
fn with_stale_compilers(
    mut stale: store::GcOutcome,
    outcome: store::GcOutcome,
) -> store::GcOutcome {
    add_gc_outcome(&mut stale, outcome);
    stale
}

pub(super) fn evictions(outcome: &store::GcOutcome) -> String {
    format!(
        "evicted {} objects and {} action results ({} logical); {} logical remain",
        outcome.removed_objects,
        outcome.removed_action_results,
        ByteSize::b(outcome.removed_bytes).display().iec(),
        ByteSize::b(outcome.remaining_bytes).display().iec(),
    )
}

/// What an automatic sweep freed, and the lines that say so.
#[derive(Debug, Default)]
pub(super) struct Sweep {
    pub(super) delta: crate::savings::Delta,
    /// One line per collection that removed something, without the `mbx[gc]`
    /// prefix: a sweep that evicted nothing says nothing.
    pub(super) lines: Vec<String>,
}

/// Keep the store inside its budget, at most once per [`sweep_interval`].
///
/// A sweep that fails is logged and forgotten: the build that scheduled it
/// is already over, and its exit status is the build's answer, not the
/// collector's. What it freed is returned so the lifetime totals can count it.
/// The caller holds the collector lock across the due check, body, and stamp.
/// Only a returning body records completion, and with it the free space
/// growth is measured from: a collector killed when a sandboxed build exits
/// leaves the next build free to retry.
pub(super) fn sweep_store(config: &Config, retention: &RetentionSettings) -> Sweep {
    if !config.gc.auto {
        return Sweep::default();
    }
    let store = config.store_dir();
    if !store::sweep_is_due(&store, sweep_interval(config, retention)) {
        return Sweep::default();
    }
    start_sweep_log(&store);
    let sweep = run_sweep_body(config, retention);
    if let Err(error) = store::record_sweep(&store) {
        log::warn!("failed to record the completed sweep: {error}");
    }
    record_free_space(config);
    sweep
}

/// Run every collection belonging to one automatic sweep.
/// Forget remembered Cargo lookups for checkouts that no longer exist.
fn prune_probe_records(config: &Config) {
    let store = config.store_dir();
    // A lookup does not say which volume its checkout was on, so the checkout's
    // own record does. This runs before the store sweep removes that record.
    let volumes = store::checkout_volumes(&store);
    mbx_cache_cargo::prune_probe_records(
        &config.cache_dir,
        |path| {
            let volume = path.ancestors().find_map(|root| volumes.get(root));
            store::recorded_checkout_is_live(&store, path, volume.and_then(Option::as_deref))
        },
        false,
    );
}

pub(super) fn run_sweep_body(config: &Config, retention: &RetentionSettings) -> Sweep {
    #[cfg(test)]
    if std::env::var_os("MBX_TEST_SWEEP_BODY").is_some() {
        eprintln!("sweep body entered");
        let mut command = String::new();
        std::io::stdin().read_line(&mut command).unwrap();
        assert_ne!(command.trim(), "panic", "test collector panic");
    }
    let mut sweep = Sweep::default();
    let build_server = collect_build_server_first(config, retention, false);
    let pruned = prune_targets(config, retention, config.gc.max_bytes);
    sweep.delta.freed_target_bytes = pruned.freed_bytes.saturating_add(
        build_server
            .as_ref()
            .map_or(0, |outcome| outcome.removed_bytes),
    );
    sweep
        .lines
        .extend(build_server_removal_lines(build_server.as_ref(), false));
    sweep.lines.extend(pruned.removals);
    let non_store_bytes = pruned.remaining_bytes.or_else(|| {
        let target_bytes = target::stats(&config.target.root).ok()?.bytes;
        let incremental_bytes = crate::incremental::stats(&config.cache_dir.join("incremental"))
            .ok()?
            .bytes;
        let generated_bytes =
            crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT))?.remaining_bytes;
        Some(
            target_bytes
                .saturating_add(incremental_bytes)
                .saturating_add(generated_bytes),
        )
    });
    let store_budget = store_budget(retention, config.gc.max_bytes, non_store_bytes);
    crate::scheduler::prune_flights(&config.cache_dir);
    crate::scheduler::prune_test_history(&config.cache_dir);
    prune_probe_records(config);
    let selection = store::CompilerSelection {
        max_age: retention.rustc_max_age,
        release: None,
    };
    let stale = stale_compilers(&config.store_dir(), &selection, false);
    let outcome =
        match store::gc_with_sessions(&config.store_dir(), store_budget, retention.sessions()) {
            Ok(outcome) => with_stale_compilers(stale, outcome),
            Err(error) => {
                log::warn!("the store was not swept: {error}");
                // The budget sweep did not measure the store, so measure it here
                // rather than report the empty default as what remains.
                let remaining =
                    store::stats(&config.store_dir()).map_or(0, |stats| stats.total_bytes());
                with_stale_compilers(
                    stale,
                    store::GcOutcome {
                        remaining_bytes: remaining,
                        ..store::GcOutcome::default()
                    },
                )
            }
        };
    sweep.delta.freed_store_bytes = outcome.removed_bytes;
    if outcome.removed_bytes > 0 {
        sweep.lines.push(evictions(&outcome));
    }

    // Budget-driven collection above is only an estimate of physical relief.
    // The loop measures the disk after every logical pass and reaches the
    // shared store only after private state and targets stop freeing bytes.
    let low_disk = collect_low_disk(config, retention);
    let low_disk_freed = low_disk.freed_bytes();
    let low_store_freed = low_disk
        .store
        .as_ref()
        .map_or(0, |outcome| outcome.removed_bytes);
    let mut report_outcome = outcome;
    if let Some(low_store) = low_disk.store {
        add_gc_outcome(&mut report_outcome, low_store);
    }
    sweep.delta.freed_target_bytes = sweep
        .delta
        .freed_target_bytes
        .saturating_add(low_disk.freed_target_bytes);
    sweep.delta.freed_store_bytes = sweep
        .delta
        .freed_store_bytes
        .saturating_add(low_store_freed);
    sweep.lines.extend(low_disk.lines);

    let non_store_bytes =
        remeasured_non_store_bytes(config, retention, non_store_bytes, low_disk_freed);
    let warning_remaining =
        non_store_bytes.map(|bytes| report_outcome.remaining_bytes.saturating_add(bytes));
    if let Some(warning) = total_budget_warning(retention, warning_remaining, false) {
        log::warn!("{warning}");
        sweep.lines.push(warning);
    }
    record_holdings(
        config,
        report_outcome.remaining_bytes,
        non_store_bytes,
        build_server_holding(build_server.as_ref(), low_disk.build_server.as_ref()),
    );
    warn_if_still_low(config, retention);
    sweep
}

/// Leave a record of what this cache occupies after a collection, for other
/// accounts on the machine whose collections find their disk still short.
/// See [`crate::shared_disk`].
fn record_holdings(
    config: &Config,
    store_bytes: u64,
    non_store_bytes: Option<u64>,
    build_server_bytes: Option<u64>,
) {
    let Some(root) = crate::shared_disk::root() else {
        return;
    };
    if let Some(bytes) = build_server_bytes {
        // A record of its own, which a server's own prune keeps current.
        build_server::record_holding(&build_server::state_dir(&config.cache_dir), bytes);
    }
    let mut cache_bytes = store_bytes;
    let mut targets = None;
    if let Some(non_store) = non_store_bytes {
        if crate::util::same_disk(&config.cache_dir, &config.target.root) {
            cache_bytes = cache_bytes.saturating_add(non_store);
        } else {
            // Targets on a disk of their own count against that disk.
            let target_bytes = target::stats(&config.target.root).map_or(0, |stats| stats.bytes);
            cache_bytes = cache_bytes.saturating_add(non_store.saturating_sub(target_bytes));
            targets = crate::shared_disk::Holding::at(&config.target.root, target_bytes);
        }
    }
    let holdings: Vec<_> = crate::shared_disk::Holding::at(&config.cache_dir, cache_bytes)
        .into_iter()
        .chain(targets)
        .collect();
    crate::shared_disk::record(&root, &holdings);
}

/// Begin the sweep log again for the collector holding the sweep lock.
///
/// The parent opened it for appending so a speculative collector could not
/// erase an earlier one's warnings; the one that swept owns it from here.
fn start_sweep_log(store: &Path) {
    if let Ok(log) = std::fs::OpenOptions::new()
        .write(true)
        .open(store.join(SWEEP_LOG))
    {
        let _ = log.set_len(0);
    }
}

/// Start the sweep a finished build leaves behind, in a process of its own.
///
/// The walk of every managed target and the whole store is the slowest thing
/// mbx does after a build, and on a machine with many checkouts it takes
/// longer than the edit-loop build that happened to come due: measured at
/// twelve seconds added to a two-second build. Nothing the build printed
/// depends on it, so the build exits and the collector runs on without a
/// terminal. What it frees is written for the next build to report, and the
/// lifetime totals are updated by the collector itself.
///
/// The due check here is unlocked, so two builds finishing together may both
/// start a collector; the collector lock lets exactly one sweep. It reads the
/// sweep stamp, the free space the last collection recorded, and the disks:
/// nothing it does walks the cache.
/// A collector that cannot be started sweeps in this process instead, as
/// builds always did, so a machine where spawning fails is still collected.
pub(super) fn schedule_sweep(config: &Config, retention: &RetentionSettings) {
    if !config.gc.auto {
        return;
    }
    let store = config.store_dir();
    if !store::sweep_is_due(&store, config.gc.interval.min(LOW_DISK_INTERVAL))
        || !store::sweep_is_due(&store, sweep_interval(config, retention))
    {
        return;
    }
    if let Err(error) = spawn_collector(config) {
        log::debug!("the automatic sweep runs in the foreground: {error:#}");
        if let Err(error) = run_automatic(config, retention) {
            log::warn!("the store was not swept: {error:#}");
        }
    }
}

/// Start a detached collector after a real compiler miss finds a disk short
/// of `gc.min_free_size`, or the cache's disks more than `gc.max_growth_size`
/// fuller than the last collection left them.
///
/// A build that runs for an hour, or a dozen that overlap, would otherwise
/// reach neither check until one of them ended.
/// The probes and spawner are parameters so the decision stays cheap to test;
/// the shim supplies the real functions and swallows every failure at its
/// boundary. The collector checks whether a sweep is due under its lock, so
/// concurrent shims can race here without sweeping in the foreground.
pub(crate) fn schedule_sweep_after_compile(
    config: &Config,
    triggers: SweepTriggers,
    disk_space: &dyn Fn(&Path) -> Option<crate::util::DiskSpace>,
    spawn: &dyn Fn(&Config) -> Result<()>,
) {
    if !config.gc.auto {
        return;
    }

    let interval = config.gc.interval.min(LOW_DISK_INTERVAL);
    if !store::sweep_is_due(&config.store_dir(), interval) {
        return;
    }
    let cache = disk_space(&config.cache_dir);
    // `None` when the two cannot be compared. A target root that may be a
    // disk of its own is still probed for being short: asking that of one
    // disk twice changes no answer.
    let same_disk = crate::util::same_disk_if_known(&config.cache_dir, &config.target.root);
    let targets = (config.target.views && same_disk != Some(true))
        .then(|| disk_space(&config.target.root))
        .flatten();
    let short = triggers.min_free.is_some_and(|min_free| {
        [cache, targets]
            .into_iter()
            .flatten()
            .any(|space| space.available < min_free.bytes(space.total))
    });
    // The recorded free space is read only for a disk with room: a short one
    // is due whatever it has lost.
    let grown = || {
        grown_past(config, triggers.max_growth_bytes, || FreeSpace {
            cache: cache.map(|space| space.available),
            // As `FreeSpace::measure` has it: only a disk known to be apart.
            targets: targets
                .filter(|_| same_disk == Some(false))
                .map(|space| space.available),
        })
    };
    if !(short || grown()) {
        return;
    }

    if let Err(error) = spawn(config) {
        log::debug!("the collector could not be started after a compilation: {error:#}");
    }
}

pub(crate) fn spawn_collector(config: &Config) -> Result<()> {
    let executable = std::env::current_exe().wrap_err("failed to locate mbx")?;
    spawn_collector_from(&executable, config)
}

/// Start the collector from `executable`, which must be the `mbx` binary
/// itself. A compiler shim passes the session's binary because its own
/// executable is the shim, and a shim started with `gc --automatic` would run
/// as a shim and never sweep.
pub(crate) fn spawn_collector_from(executable: &Path, config: &Config) -> Result<()> {
    // The collector reads its configuration for itself, so the cache it was
    // started for is named absolutely: a relative `MBX_CACHE_DIR` would resolve
    // against the collector's working directory, and that is not the
    // checkout. The checkout is left as the working directory of nothing here,
    // because a process holding it open would stop it being renamed or
    // removed on Windows.
    let cache_dir =
        std::path::absolute(&config.cache_dir).wrap_err("failed to resolve the cache directory")?;
    let store = cache_dir.join("actions");
    let log_path = store.join(SWEEP_LOG);
    // A full disk can prevent the first sweep log from being created. The
    // collector still needs to run to free the space that caused the failure.
    // Its stderr is discarded when creating or opening the log fails.
    let stderr =
        match std::fs::create_dir_all(log_path.parent().expect("the sweep log has a parent")) {
            Ok(()) => {
                // Appended, not truncated: a collector that loses the lock must
                // not erase what the one that swept had to say. The winner starts
                // the log afresh.
                match std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log_path)
                {
                    Ok(log) => Some(log),
                    Err(error) => {
                        log::debug!("failed to open {}: {error}", log_path.display());
                        None
                    }
                }
            }
            Err(error) => {
                log::debug!(
                    "failed to create {}: {error}",
                    log_path
                        .parent()
                        .expect("the sweep log has a parent")
                        .display()
                );
                None
            }
        };
    let mut command = Command::new(executable);
    command
        .args(["gc", "--automatic"])
        .current_dir(&cache_dir)
        .env("MBX_CACHE_DIR", &cache_dir)
        // The build may have arrived through the Cargo shim. The collector is
        // an mbx command even when current_exe() is a hardlink named cargo;
        // removing the mode alone would still let argv[0] select the shim.
        .env("MBX_CARGO_SHIM_MODE", "0")
        .env_remove("MBX_CARGO_SHIM_PATH");
    crate::detached::spawn(&mut command, stderr).wrap_err("failed to start the collector")
}

pub(super) fn collector_lock(store: &Path) -> Result<fslock::LockFile> {
    let path = store.join(COLLECTOR_LOCK);
    std::fs::create_dir_all(path.parent().expect("the collector lock has a parent"))?;
    Ok(mbx_cache_core::open_shared_lock(&path)?)
}

/// The sweep a build scheduled: `mbx gc --automatic`.
///
/// Records the throttle stamp after the sweep returns, counts what it freed
/// toward the lifetime totals, and leaves the description for the next build.
/// A panic hook also records the stamp before an abort, so crashes wait their
/// turn while collectors killed by a sandbox exiting can retry on the next
/// build, and the free space with it, as every sweep that stamps does. Its
/// own stderr is the sweep log.
pub(super) fn run_automatic(config: &Config, retention: &RetentionSettings) -> Result<()> {
    let store = config.store_dir();
    let mut collector = collector_lock(&store)?;
    if !collector.try_lock()? {
        log::debug!("another collector is sweeping the store");
        return Ok(());
    }
    // A collector that panics records the sweep, so a crash waits its turn
    // instead of repeating on every build. Release builds abort on a panic and
    // run no drop guard, but they do run the hook. The previous hook still
    // prints the panic, and comes back afterwards: when the collector cannot
    // be spawned, this runs inside the build's own process.
    let previous: std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync> =
        std::panic::take_hook().into();
    let chained = std::sync::Arc::clone(&previous);
    let panic_store = store.clone();
    let panic_config = config.clone();
    std::panic::set_hook(Box::new(move |info| {
        let _ = store::record_sweep(&panic_store);
        // With the stamp, as a sweep that returns leaves them: growth is
        // measured from whatever this one freed before it stopped, and a
        // record older than the stamp would keep counting growth the crashed
        // sweep was started for, and repeat the crash every few minutes.
        record_free_space(&panic_config);
        chained(info);
    }));
    let sweep = sweep_store(config, retention);
    std::panic::set_hook(Box::new(move |info| previous(info)));
    log::debug!(
        "the automatic sweep freed {} target bytes and {} store bytes: {:?}",
        sweep.delta.freed_target_bytes,
        sweep.delta.freed_store_bytes,
        sweep.lines
    );
    let mut delta = sweep.delta;
    delta.auto_pruned_bytes = delta
        .freed_target_bytes
        .saturating_add(delta.freed_store_bytes);
    if delta != crate::savings::Delta::default() {
        crate::savings::record_quietly(&store, &delta);
    }
    if sweep.lines.is_empty() {
        return Ok(());
    }
    // Appended: a report nobody has printed yet is not this sweep's to
    // replace, and the next build says both.
    let report = format!(
        "{FINISHED_PREFIX}{}\n{}\n{END_MARKER}\n",
        utc_timestamp(),
        sweep.lines.join("\n")
    );
    let path = store.join(SWEEP_REPORT);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, report.as_bytes()))
        .wrap_err_with(|| format!("failed to write {}", path.display()))
}

/// What the last background sweep freed, said once.
///
/// The report is claimed by renaming it away before it is read, so of two
/// builds finishing at the same moment, the one whose rename succeeds prints
/// it and the other finds nothing. The collector lock is held for the read,
/// and is what a running collector holds while it appends.
pub(super) fn take_sweep_report(store: &Path) -> Vec<String> {
    // A collector appends while it holds the lock. Reading under it would
    // catch a report half written; a held lock means the report keeps until
    // the next build, which is when the collector would have been done anyway.
    let Ok(mut collector) = collector_lock(store) else {
        return Vec::new();
    };
    if !collector.try_lock().unwrap_or(false) {
        return Vec::new();
    }
    let path = store.join(SWEEP_REPORT);
    let claimed = claimed_report_path(&path);
    if std::fs::rename(&path, &claimed).is_err() {
        return Vec::new();
    }
    let report = std::fs::read_to_string(&claimed).unwrap_or_default();
    let _ = std::fs::remove_file(&claimed);
    // Each sweep's report sits between a line with the time it finished and
    // an end line; reports from older versions have neither.
    let mut source = "an earlier background collection".to_owned();
    report
        .lines()
        .filter_map(|line| {
            if let Some(time) = line.strip_prefix(FINISHED_PREFIX) {
                source = format!("an earlier background collection (finished {time})");
                return None;
            }
            // An older version may append an undated report after this one.
            if line == END_MARKER {
                source = "an earlier background collection".to_owned();
                return None;
            }
            (!line.trim().is_empty()).then(|| format!("{source}: {line}"))
        })
        .collect()
}

const FINISHED_PREFIX: &str = "# finished ";
const END_MARKER: &str = "# end";

fn utc_timestamp() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M UTC")
        .to_string()
}

fn claimed_report_path(report: &Path) -> PathBuf {
    report.with_extension(format!("claimed-{}", std::process::id()))
}

/// What one target collection left behind, and what it reclaimed.
pub(super) struct PruneReport {
    /// `None` when collection failed, so a caller sizing a combined budget
    /// knows to measure rather than assume.
    remaining_bytes: Option<u64>,
    pub(super) freed_bytes: u64,
    /// The lines describing removed target directories and units.
    pub(super) removals: Vec<String>,
}

/// Collect managed targets as the other half of a due automatic sweep.
pub(super) fn prune_targets(
    config: &Config,
    retention: &RetentionSettings,
    store_reserve: u64,
) -> PruneReport {
    // A target directory whose checkout is gone is the largest thing
    // collection ever frees, and walking for it on every build would be the
    // slowest, so callers keep this inside the store sweep's throttle.
    let mut low_disk = None;
    let store_reserve = occupied_store_budget(config, retention, store_reserve);
    let (incremental_limit, incremental_budget) =
        incremental_limit(config, retention, store_reserve, &mut low_disk);
    let incremental_disk =
        incremental_disk(config, retention, low_disk.is_some(), incremental_budget);
    let mut accounting_complete = true;
    let generated = collect_generated_first(
        config,
        incremental_limit,
        retention.target_max_age,
        false,
        &mut accounting_complete,
    );
    let incremental = crate::incremental::collect(
        &config.cache_dir.join("incremental"),
        incremental_limit.map(|share| share.saturating_sub(generated.remaining_bytes)),
        retention.incremental_max_age,
        false,
        // A short disk takes the last hour's units too.
        incremental_disk,
        // The budget compilers check their state against.
        retention.incremental_max_bytes,
    );
    let (incremental_bytes, incremental_remaining) = match incremental {
        Ok(outcome) => (outcome.removed_bytes, outcome.remaining_bytes),
        Err(error) => {
            log::warn!("learned incremental state was not collected: {error}");
            let remaining = crate::incremental::stats(&config.cache_dir.join("incremental"))
                .map_or_else(
                    |_| {
                        accounting_complete = false;
                        0
                    },
                    |stats| stats.bytes,
                );
            (0, remaining)
        }
    };
    if generated.removed_directories > 0 {
        crate::session::note(&format!(
            "mbx[gc]: {}",
            generated_removals(&generated, false)
        ));
    }
    let incremental_bytes = incremental_bytes.saturating_add(generated.removed_bytes);
    let incremental_remaining = incremental_remaining.saturating_add(generated.remaining_bytes);
    let (target_budget, running_programs) = target_limit(
        config,
        retention,
        store_reserve,
        incremental_remaining,
        &mut low_disk,
    );
    let mut report = match target::collect_by(
        &config.target.root,
        target_budget,
        retention.target_max_age,
        retention.target_early_removal(),
        &retention.target_precedence,
        running_programs,
        false,
    ) {
        Ok(pruned) => {
            log::debug!(
                "target collection removed {} directories ({} abandoned) and kept {}",
                pruned.removed_views,
                pruned.removed_stale_views,
                pruned.remaining_views
            );
            PruneReport {
                remaining_bytes: accounting_complete
                    .then_some(pruned.remaining_bytes.saturating_add(incremental_remaining)),
                freed_bytes: pruned.freed_bytes().saturating_add(incremental_bytes),
                removals: target_removals(&pruned, false),
            }
        }
        Err(error) => {
            log::warn!("target directories were not collected: {error}");
            PruneReport {
                remaining_bytes: None,
                freed_bytes: incremental_bytes,
                removals: Vec::new(),
            }
        }
    };
    // Said only beside something it explains: a disk nothing here can relieve
    // would otherwise repeat the same line after every low-disk sweep.
    if let Some(disk) = low_disk
        && report.freed_bytes > 0
    {
        report.removals.insert(0, disk.describe(false));
    }
    report
}

#[derive(Debug, Default)]
pub(super) struct LowDiskCollection {
    pub(super) build_server: Option<build_server::PruneOutcome>,
    incremental: Option<crate::incremental::PruneOutcome>,
    generated: Option<crate::out_dir::PruneOutcome>,
    pub(super) targets: Option<target::CollectionOutcome>,
    store: Option<store::GcOutcome>,
    freed_target_bytes: u64,
    /// Whether `lines` already says what the store kept for pending exports,
    /// so a later round over the same store does not say it again.
    reported_kept_exports: bool,
    pub(super) lines: Vec<String>,
}

#[derive(Clone, Copy)]
enum LowDiskTier {
    BuildServer,
    Incremental,
    Generated,
    Targets,
    Store,
}

/// Keep collecting the next private tier while the disk is short and each
/// round removes something.
///
/// The disk probe is deliberately between every round. A target restored by
/// reflink or hardlink can lose a large logical tree while returning only a
/// few physical blocks, so one logical budget adjustment cannot stand in for
/// the disk measurement. For the same reason a round counts as progress when
/// it deleted anything, not when it freed logical bytes: a round that removed
/// only files the store still links frees nothing on paper or on disk, and
/// the next one reaches candidates that do. The shared store is last because
/// every checkout pays for a miss there.
///
/// A build server's inputs are first: losing one costs a client a transfer of
/// a source file or some metadata over the network, where every other tier
/// costs a compilation.
pub(super) fn collect_low_disk(
    config: &Config,
    retention: &RetentionSettings,
) -> LowDiskCollection {
    let mut collection = LowDiskCollection::default();
    for tier in [
        LowDiskTier::BuildServer,
        LowDiskTier::Incremental,
        LowDiskTier::Generated,
        LowDiskTier::Targets,
        LowDiskTier::Store,
    ] {
        collect_low_disk_tier(config, retention, tier, &mut collection);
    }
    collection
}

fn collect_low_disk_tier(
    config: &Config,
    retention: &RetentionSettings,
    tier: LowDiskTier,
    collection: &mut LowDiskCollection,
) {
    for _ in 0..LOW_DISK_ROUNDS_PER_TIER {
        let Some(shortfall) =
            low_disk_for_tier(config, retention, tier).map(|disk| disk.shortfall())
        else {
            return;
        };
        let progressed = match tier {
            LowDiskTier::BuildServer => {
                collect_low_disk_build_server(config, shortfall, collection)
            }
            LowDiskTier::Incremental => {
                collect_low_disk_incremental(config, retention, shortfall, collection)
            }
            LowDiskTier::Generated => {
                collect_low_disk_generated(config, retention, shortfall, collection)
            }
            LowDiskTier::Targets => {
                collect_low_disk_targets(config, retention, shortfall, collection)
            }
            LowDiskTier::Store => collect_low_disk_store(config, retention, shortfall, collection),
        };
        if !progressed {
            return;
        }
    }
}

fn low_disk_for_tier(
    config: &Config,
    retention: &RetentionSettings,
    tier: LowDiskTier,
) -> Option<LowDisk> {
    match tier {
        LowDiskTier::BuildServer
        | LowDiskTier::Incremental
        | LowDiskTier::Generated
        | LowDiskTier::Store => low_disk(retention, &config.cache_dir),
        LowDiskTier::Targets => low_disk(retention, &config.target.root),
    }
}

fn collect_low_disk_build_server(
    config: &Config,
    shortfall: u64,
    collection: &mut LowDiskCollection,
) -> bool {
    let state = build_server::state_dir(&config.cache_dir);
    if !state.is_dir() {
        return false;
    }
    let mut measured = true;
    let Some(outcome) = collect_build_server_with(config, false, |state| {
        let usage = build_server::listable(state).map(|stats| stats.remaining_bytes);
        measured = usage.is_some();
        // Unmeasured, take nothing: collecting to zero would take everything.
        Some(usage.map_or(u64::MAX, |usage| usage.saturating_sub(shortfall)))
    }) else {
        return false;
    };
    if !measured {
        log::warn!("build-server inputs could not be measured during low-disk collection");
    }
    let progressed = outcome.removed_anything();
    collection.freed_target_bytes = collection
        .freed_target_bytes
        .saturating_add(outcome.removed_bytes);
    collection
        .lines
        .extend(build_server_removal_lines(Some(&outcome), false));
    match &mut collection.build_server {
        Some(total) => total.add(&outcome),
        None => collection.build_server = Some(outcome),
    }
    progressed
}

fn collect_low_disk_incremental(
    config: &Config,
    retention: &RetentionSettings,
    shortfall: u64,
    collection: &mut LowDiskCollection,
) -> bool {
    let root = config.cache_dir.join("incremental");
    let Some(usage) = crate::incremental::stats(&root)
        .ok()
        .map(|stats| stats.bytes)
    else {
        log::warn!("learned incremental state could not be measured during low-disk collection");
        return false;
    };
    let limit = usage.saturating_sub(shortfall);
    // State that was in use during the sweep before this one may be over the
    // budget too.
    let store_reserve = occupied_store_budget(config, retention, config.gc.max_bytes);
    let budget = incremental_budget(retention, store_reserve);
    // The disk is short: the last hour's units go too.
    let outcome = match crate::incremental::collect(
        &root,
        Some(limit),
        retention.incremental_max_age,
        false,
        incremental_disk(config, retention, true, budget),
        retention.incremental_max_bytes,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!("learned incremental state was not collected: {error}");
            return false;
        }
    };
    let freed = outcome.removed_bytes;
    let progressed = incremental_progressed(&outcome);
    collection.freed_target_bytes = collection.freed_target_bytes.saturating_add(freed);
    collection
        .lines
        .extend(incremental_removal_lines(&outcome, false));
    collection.add_incremental(outcome);
    progressed
}

/// Whether a low-disk round over learned incremental state deleted anything.
/// A session removed only in part still trims its unit, and freed bytes are
/// progress whatever counted them.
pub(super) fn incremental_progressed(outcome: &crate::incremental::PruneOutcome) -> bool {
    outcome.removed_bytes > 0
        || outcome.removed_units > 0
        || outcome.removed_directories > 0
        || !outcome.session_units.is_empty()
}

fn collect_low_disk_generated(
    config: &Config,
    retention: &RetentionSettings,
    shortfall: u64,
    collection: &mut LowDiskCollection,
) -> bool {
    let root = config.cache_dir.join(crate::out_dir::ROOT);
    let Some(usage) = crate::out_dir::stats(&root).map(|stats| stats.remaining_bytes) else {
        log::warn!("generated source trees could not be measured during low-disk collection");
        return false;
    };
    let limit = usage.saturating_sub(shortfall);
    let outcome = match crate::out_dir::collect(&root, Some(limit), retention.target_max_age, false)
    {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!("generated source trees were not collected: {error}");
            return false;
        }
    };
    let freed = outcome.removed_bytes;
    let progressed = outcome.removed_directories > 0;
    collection.freed_target_bytes = collection.freed_target_bytes.saturating_add(freed);
    collection
        .lines
        .extend(generated_removal_lines(&outcome, false));
    collection.add_generated(outcome);
    progressed
}

pub(super) fn collect_low_disk_targets(
    config: &Config,
    retention: &RetentionSettings,
    shortfall: u64,
    collection: &mut LowDiskCollection,
) -> bool {
    let Some(usage) = target::stats(&config.target.root)
        .ok()
        .map(|stats| stats.bytes)
    else {
        log::warn!("managed target directories could not be measured during low-disk collection");
        return false;
    };
    let limit = usage.saturating_sub(shortfall);
    // A short disk outranks a program running from a target, the same as it
    // outranks a target built a moment ago (jdx/mr-boxington#872): only a
    // lease or Cargo's lock keeps a view here. That is decided for views,
    // which mbx owns and this collection removes whole. A target directory
    // mbx does not manage loses the same units as in any other collection,
    // and a program running from it still keeps it.
    let outcome = match target::collect_by(
        &config.target.root,
        Some(limit),
        retention.target_max_age,
        retention.target_early_removal(),
        &retention.target_precedence,
        target::RunningPrograms::Ignore,
        false,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!("target directories were not collected: {error}");
            return false;
        }
    };
    let freed = outcome.freed_bytes();
    // A partial deletion, or one of files the store still links, frees
    // little but still moves the next round on to other candidates.
    let progressed = outcome.removed_anything();
    collection.freed_target_bytes = collection.freed_target_bytes.saturating_add(freed);
    collection.lines.extend(target_removals(&outcome, false));
    collection.add_targets(outcome);
    progressed
}

fn collect_low_disk_store(
    config: &Config,
    retention: &RetentionSettings,
    shortfall: u64,
    collection: &mut LowDiskCollection,
) -> bool {
    let store = config.store_dir();
    let Some(usage) = store::stats(&store).ok().map(|stats| stats.total_bytes()) else {
        log::warn!("the shared store could not be measured during low-disk collection");
        return false;
    };
    let limit = usage.saturating_sub(shortfall);
    // A CI job's results wait in the store for the export in its post step,
    // and a build still running has not yet recorded which ones are its own.
    // Taking them would not make this machine more usable for that job, only
    // cost it the build it just ran, so they are not part of what a short
    // disk can claim. `gc.store_reserve_size` still stops the store from
    // taking the last of the disk.
    let swept = match store::gc_for_free_space(&store, limit, retention.sessions()) {
        Ok(swept) => swept,
        Err(error) => {
            log::warn!("the store was not swept: {error}");
            return false;
        }
    };
    let kept_export_objects = swept.kept_export_objects;
    let kept_export_bytes = swept.kept_export_bytes;
    let export_run_active = swept.export_run_active;
    let export_lock_probe_failed = swept.export_lock_probe_failed;
    let export_result_unreadable = swept.export_result_unreadable;
    let outcome = swept.collected;
    // Worth a line only when keeping them is why the shortfall was not freed.
    if kept_export_objects > 0
        && outcome.remaining_bytes > limit
        && !collection.reported_kept_exports
    {
        collection.reported_kept_exports = true;
        let why = if export_run_active {
            "while another process holds the export group lease".to_string()
        } else if export_lock_probe_failed {
            "because the export group lease could not be checked".to_string()
        } else if export_result_unreadable {
            "because a result an export group recorded could not be read".to_string()
        } else {
            format!(
                "that export groups recorded in the last {} hours and have not exported yet",
                store::PENDING_EXPORT_GRACE.as_secs() / 3600
            )
        };
        collection.lines.push(format!(
            "kept {} shared cache objects ({} logical) {why}",
            kept_export_objects,
            ByteSize::b(kept_export_bytes).display().iec(),
        ));
    }
    let freed = outcome.removed_bytes;
    let removed_objects = outcome.removed_objects;
    let removed_action_results = outcome.removed_action_results;
    let progressed = removed_objects + removed_action_results > 0;
    if let Some(total) = &mut collection.store {
        add_gc_outcome(total, outcome);
    } else {
        collection.store = Some(outcome);
    }
    if freed > 0 {
        collection.lines.push(format!(
            "evicted {} shared cache objects and {} action results below gc.max_size because the disk was under gc.min_free_size ({} logical freed)",
            removed_objects,
            removed_action_results,
            ByteSize::b(freed).display().iec(),
        ));
    }
    progressed
}

fn add_gc_outcome(total: &mut store::GcOutcome, outcome: store::GcOutcome) {
    total.removed_objects = total
        .removed_objects
        .saturating_add(outcome.removed_objects);
    total.removed_action_results = total
        .removed_action_results
        .saturating_add(outcome.removed_action_results);
    total.removed_checkout_records = total
        .removed_checkout_records
        .saturating_add(outcome.removed_checkout_records);
    total.removed_task_manifests = total
        .removed_task_manifests
        .saturating_add(outcome.removed_task_manifests);
    total.removed_session_streams = total
        .removed_session_streams
        .saturating_add(outcome.removed_session_streams);
    total.removed_bytes = total.removed_bytes.saturating_add(outcome.removed_bytes);
    total.remaining_bytes = outcome.remaining_bytes;
}

impl LowDiskCollection {
    pub(super) fn target_report(&self, initial: &target::CollectionOutcome) -> GcTargetReport {
        merged_target_report(initial, self.targets.as_ref())
    }

    fn add_incremental(&mut self, outcome: crate::incremental::PruneOutcome) {
        let mut total = self.incremental.take().unwrap_or_default();
        total.removed_directories = total
            .removed_directories
            .saturating_add(outcome.removed_directories);
        total.removed_bytes = total.removed_bytes.saturating_add(outcome.removed_bytes);
        total.removed_units = total.removed_units.saturating_add(outcome.removed_units);
        total.remaining_units = outcome.remaining_units;
        total.skipped_active_units = outcome.skipped_active_units;
        total.removed_sessions = total
            .removed_sessions
            .saturating_add(outcome.removed_sessions);
        total.session_units.extend(outcome.session_units);
        total.kept_hot_units = outcome.kept_hot_units;
        total.remaining_directories = outcome.remaining_directories;
        total.remaining_bytes = outcome.remaining_bytes;
        total.skipped_active_directories = outcome.skipped_active_directories;
        total.untracked_directories = outcome.untracked_directories;
        self.incremental = Some(total);
    }

    fn add_generated(&mut self, outcome: crate::out_dir::PruneOutcome) {
        let mut total = self.generated.take().unwrap_or_default();
        total.removed_directories = total
            .removed_directories
            .saturating_add(outcome.removed_directories);
        total.removed_bytes = total.removed_bytes.saturating_add(outcome.removed_bytes);
        total.remaining_directories = outcome.remaining_directories;
        total.remaining_bytes = outcome.remaining_bytes;
        self.generated = Some(total);
    }

    fn add_targets(&mut self, outcome: target::CollectionOutcome) {
        let mut total = self.targets.take().unwrap_or_default();
        total.removed_views = total.removed_views.saturating_add(outcome.removed_views);
        total.removed_bytes = total.removed_bytes.saturating_add(outcome.removed_bytes);
        total.removed_stale_views = total
            .removed_stale_views
            .saturating_add(outcome.removed_stale_views);
        total.removed_live_views = total
            .removed_live_views
            .saturating_add(outcome.removed_live_views);
        total.removed_untracked_views = total
            .removed_untracked_views
            .saturating_add(outcome.removed_untracked_views);
        total.kept_active_views = outcome.kept_active_views;
        total.removed_units = total.removed_units.saturating_add(outcome.removed_units);
        total.removed_unit_bytes = total
            .removed_unit_bytes
            .saturating_add(outcome.removed_unit_bytes);
        total.released_bytes = total.released_bytes.saturating_add(outcome.released_bytes);
        total.deleted_files = total.deleted_files.saturating_add(outcome.deleted_files);
        total.remaining_bytes = outcome.remaining_bytes;
        total.remaining_views = outcome.remaining_views;
        self.targets = Some(total);
    }

    fn freed_bytes(&self) -> u64 {
        self.store
            .as_ref()
            .map_or(0, |outcome| outcome.removed_bytes)
            .saturating_add(self.freed_target_bytes)
    }
}

/// What the managed data outside the store occupies after collection.
///
/// Measured again only when the low-disk loop removed something. Otherwise
/// the measurement taken before the store sweep is still right, and walking
/// every target and learned incremental tree again would cost every sweep
/// for a warning that only `gc.max_total_size` asks for.
fn remeasured_non_store_bytes(
    config: &Config,
    retention: &RetentionSettings,
    before: Option<u64>,
    low_disk_freed: u64,
) -> Option<u64> {
    if retention.max_total_bytes.is_none() || low_disk_freed == 0 {
        return before;
    }
    current_non_store_bytes(config).or(before)
}

fn current_non_store_bytes(config: &Config) -> Option<u64> {
    let target = target::stats(&config.target.root).ok()?.bytes;
    let incremental = crate::incremental::stats(&config.cache_dir.join("incremental"))
        .ok()?
        .bytes;
    let generated =
        crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT))?.remaining_bytes;
    Some(target.saturating_add(incremental).saturating_add(generated))
}

/// A disk found with less free space than `gc.min_free_size` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LowDisk {
    path: PathBuf,
    available: u64,
    min_free: u64,
}

impl LowDisk {
    pub(super) fn shortfall(&self) -> u64 {
        self.min_free.saturating_sub(self.available)
    }

    pub(super) fn describe(&self, dry_run: bool) -> String {
        let verb = if dry_run {
            "would collect"
        } else {
            "collecting"
        };
        format!(
            "{} free on the disk holding {}, under the {} minimum; {verb} build-server inputs, private state and managed targets past their budgets, then shared cache objects if the cache disk is short",
            ByteSize::b(self.available).display().iec(),
            self.path.display(),
            ByteSize::b(self.min_free).display().iec(),
        )
    }
}

/// The disk holding `path`, when it is short of the configured free space.
///
/// `None` also when there is no minimum or the disk cannot be measured: a
/// probe that fails is no reason to delete anything.
pub(super) fn low_disk(retention: &RetentionSettings, path: &Path) -> Option<LowDisk> {
    let min_free = retention.min_free?;
    let space = crate::util::disk_space(path)?;
    let disk = LowDisk {
        path: path.to_path_buf(),
        available: space.available,
        min_free: min_free.bytes(space.total),
    };
    (disk.shortfall() > 0).then_some(disk)
}

/// How long sweeps wait for one another: `gc.interval`, or less while a disk
/// the sweep could relieve is short of space, or the cache's disks have lost
/// more than `gc.max_growth_size` of free space since the last collection.
pub(super) fn sweep_interval(config: &Config, retention: &RetentionSettings) -> Duration {
    let low = low_disk(retention, &config.cache_dir).is_some()
        || (config.target.views && low_disk(retention, &config.target.root).is_some());
    let early = low
        || grown_past(config, retention.max_growth_bytes, || {
            FreeSpace::measure(config, &crate::util::disk_space)
        });
    if early {
        config.gc.interval.min(LOW_DISK_INTERVAL)
    } else {
        config.gc.interval
    }
}

/// What the disks a sweep collects have free: the cache disk, and the managed
/// target root's when that is a disk of its own.
///
/// This is the growth signal behind `gc.max_growth_size`. Nothing counts what
/// builds write: the store, managed targets, and learned incremental state
/// are each sized by walking them, which is a sweep's work and not a build's,
/// and the compiler writes most of it without mbx seeing a byte. The free
/// space of the disks they are on moves with all three and costs one probe,
/// which the low-disk check already makes. A collection records it when it
/// finishes, and a build compares.
///
/// It is the disk's measure and not the cache's. Space something else takes
/// counts as growth, and costs a sweep that finds nothing to collect; space
/// freed since the last collection hides as much growth until the next
/// sweep records again. Neither can do worse than a sweep every
/// [`LOW_DISK_INTERVAL`] or one every `gc.interval`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FreeSpace {
    /// `None` when the disk could not be measured.
    pub(super) cache: Option<u64>,
    /// `None` also when managed targets are off, or not known to be on a
    /// disk other than the cache's: one disk measured twice would lose every
    /// byte twice.
    pub(super) targets: Option<u64>,
}

impl FreeSpace {
    pub(super) fn measure(
        config: &Config,
        disk_space: &dyn Fn(&Path) -> Option<crate::util::DiskSpace>,
    ) -> Self {
        let available = |path: &Path| disk_space(path).map(|space| space.available);
        Self {
            cache: available(&config.cache_dir),
            targets: (config.target.views
                && crate::util::same_disk_if_known(&config.cache_dir, &config.target.root)
                    == Some(false))
            .then(|| available(&config.target.root))
            .flatten(),
        }
    }

    /// The free space lost between `self` and `now`, summed over the disks
    /// measured both times. A disk with more free space than before has lost
    /// none, and does not make up for the other.
    pub(super) fn lost(self, now: Self) -> u64 {
        let lost = |before: Option<u64>, now: Option<u64>| match (before, now) {
            (Some(before), Some(now)) => before.saturating_sub(now),
            _ => 0,
        };
        lost(self.cache, now.cache).saturating_add(lost(self.targets, now.targets))
    }

    /// Fields of a fixed width, so that writing over the last record in
    /// place leaves nothing of it behind. The third names the target root
    /// the second was measured at.
    fn encode(self, target_root: &Path) -> String {
        let field = |bytes: Option<u64>| bytes.map_or_else(|| "-".to_owned(), |b| b.to_string());
        let root = self
            .targets
            .map_or_else(|| "-".to_owned(), |_| root_name(target_root));
        format!(
            "{:>20} {:>20} {root:>64}\n",
            field(self.cache),
            field(self.targets)
        )
    }

    /// The target disk's free space is read only from a record made for
    /// `target_root`. Every root shares the cache disk, but a build given a
    /// `target.root` of its own may keep its targets on a disk the last
    /// collector never measured, and the difference between two disks is not
    /// growth.
    fn decode(record: &str, target_root: &Path) -> Self {
        let mut fields = record.split_whitespace();
        let mut bytes = || fields.next().and_then(|field| field.parse().ok());
        let (cache, targets) = (bytes(), bytes());
        let same_root = fields.next() == Some(root_name(target_root).as_str());
        Self {
            cache,
            targets: targets.filter(|_| same_root),
        }
    }

    /// Written over the previous record in place, without truncation or a
    /// temporary file, like the sweep stamp: it must still be refreshed on a
    /// disk with no room for one. Collectors are serialized by their lock, so
    /// there is one writer; a build reads without it, and the worst a read
    /// that raced this write can cost is one collector that finds no sweep due.
    pub(super) fn record(self, store: &Path, target_root: &Path) -> std::io::Result<()> {
        let path = store.join(SWEEP_FREE_SPACE);
        std::fs::create_dir_all(path.parent().expect("the free-space record has a parent"))?;
        let mut record = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        std::io::Write::write_all(&mut record, self.encode(target_root).as_bytes())
    }

    /// What the last finished collection recorded, as far as it compares with
    /// a measurement taken for `target_root`; `None` when none has, as in a
    /// store last swept by an mbx that kept no record.
    pub(super) fn recorded(store: &Path, target_root: &Path) -> Option<Self> {
        std::fs::read_to_string(store.join(SWEEP_FREE_SPACE))
            .ok()
            .map(|record| Self::decode(&record, target_root))
    }
}

/// A target root as the free-space record names it: a digest, for its fixed
/// width.
///
/// Of the absolute path, because the processes that read and write the record
/// spell one root differently. A build and `mbx gc` hold `target.root` as
/// configuration resolved it, relative when the cache directory is; a compiler
/// shim is handed the absolute form, and a detached collector is started with
/// an absolute cache directory. They all resolve it against the directory the
/// build or `mbx gc` was started in, so the absolute form is the same for
/// each. Spellings that still differ, such as one through a symbolic link,
/// name two roots and compare the cache disk alone.
fn root_name(target_root: &Path) -> String {
    let absolute = std::path::absolute(target_root);
    let root = absolute.as_deref().unwrap_or(target_root);
    mbx_cache_core::CacheDigest::blake3(root.to_string_lossy().as_bytes()).hash
}

/// Record what the cache's disks have free as a collection finishes.
///
/// A failure costs only the early sweep: the older record is removed where
/// it can be, so growth is not measured until a collection records it again,
/// and `gc.interval` still brings the next one.
fn record_free_space(config: &Config) {
    let free = FreeSpace::measure(config, &crate::util::disk_space);
    let store = config.store_dir();
    if let Err(error) = free.record(&store, &config.target.root) {
        log::debug!("the free space after collection was not recorded: {error}");
        // An older record would outlive the sweep stamp written beside it.
        // If it already shows more growth than the limit, every build would
        // find a sweep due as soon as one is allowed, with nothing new to
        // collect. Without a record, growth is not measured at all.
        let _ = std::fs::remove_file(store.join(SWEEP_FREE_SPACE));
    }
}

/// Whether the cache's disks have lost more than `max_growth` of free space
/// since the last collection recorded them. Never without a record to compare
/// with: a store nothing has swept is due anyway. The disks are measured
/// only once there is one.
fn grown_past(config: &Config, max_growth: Option<u64>, free: impl FnOnce() -> FreeSpace) -> bool {
    let Some(max_growth) = max_growth else {
        return false;
    };
    FreeSpace::recorded(&config.store_dir(), &config.target.root)
        .is_some_and(|recorded| recorded.lost(free()) > max_growth)
}

/// A budget lowered far enough that collecting `usage` down to it frees
/// `shortfall`. Only ever lower than the budget it was given.
pub(super) fn relieve(budget: Option<u64>, usage: u64, shortfall: u64) -> Option<u64> {
    if shortfall == 0 {
        return budget;
    }
    let relieved = usage.saturating_sub(shortfall);
    Some(budget.map_or(relieved, |budget| budget.min(relieved)))
}

/// How many times the first collection of build-server inputs goes back to a
/// disk that is still short.
const BUILD_SERVER_RELIEF_ROUNDS: usize = 8;

/// The collection of build-server inputs that comes before every other tier:
/// to their budget, and on a short disk until the disk has the space or no
/// input is left to take.
///
/// Removing an input a running compilation still links frees nothing, so a
/// real run measures the disk again after each round rather than trusting
/// what it removed. A dry run cannot see the disk change and takes one round.
fn collect_build_server_first(
    config: &Config,
    retention: &RetentionSettings,
    dry_run: bool,
) -> Option<build_server::PruneOutcome> {
    let collect =
        || collect_build_server_with(config, dry_run, |_| build_server_limit(config, retention));
    let mut total = collect()?;
    if dry_run {
        return Some(total);
    }
    for _ in 1..BUILD_SERVER_RELIEF_ROUNDS {
        if total.remaining_inputs == 0 || low_disk(retention, &config.cache_dir).is_none() {
            break;
        }
        let Some(round) = collect() else {
            break;
        };
        let progressed = round.removed_anything();
        total.add(&round);
        if !progressed {
            break;
        }
    }
    Some(total)
}

/// The budget build-server inputs are collected to, lowered while the cache
/// disk is short of space. They go before every other tier: losing one costs
/// a transfer, not a compilation.
pub(super) fn build_server_limit(config: &Config, retention: &RetentionSettings) -> Option<u64> {
    let budget = retention.build_server_max_bytes;
    let Some(disk) = low_disk(retention, &config.cache_dir) else {
        return budget;
    };
    let state = build_server::state_dir(&config.cache_dir);
    if !state.is_dir() {
        return budget;
    }
    // Unmeasured, the budget alone: no reason to take every input.
    let Some(usage) = build_server::listable(&state).map(|stats| stats.remaining_bytes) else {
        return budget;
    };
    relieve(budget, usage, disk.shortfall())
}

/// The budget learned incremental state and generated source trees are
/// collected to, lowered while the cache disk is short of space.
///
/// Per-checkout state goes first because it is private: a checkout that loses
/// it recompiles its own crates, while every checkout reads the shared store.
///
/// Also returns the budget before that, for the reason a removal records.
fn incremental_limit(
    config: &Config,
    retention: &RetentionSettings,
    store_reserve: u64,
    low: &mut Option<LowDisk>,
) -> (Option<u64>, Option<u64>) {
    let budget = incremental_budget(retention, store_reserve);
    let Some(disk) = low_disk(retention, &config.cache_dir) else {
        return (budget, budget);
    };
    // Measured only on a short disk: a walk ordinary sweeps do not pay for.
    let usage = crate::incremental::stats(&config.cache_dir.join("incremental"))
        .map_or(0, |stats| stats.bytes)
        .saturating_add(
            crate::out_dir::stats(&config.cache_dir.join(crate::out_dir::ROOT))
                .map_or(0, |stats| stats.remaining_bytes),
        );
    let limit = relieve(budget, usage, disk.shortfall());
    low.get_or_insert(disk);
    (limit, budget)
}

/// What collection of learned incremental state is told about the disk.
///
/// On a short one, that includes where the size settings alone would stop:
/// `budget`, less the generated sources that share it. A short disk takes more
/// of those than the budget would, so what the budget would leave is previewed
/// before any are collected.
fn incremental_disk(
    config: &Config,
    retention: &RetentionSettings,
    short: bool,
    budget: Option<u64>,
) -> crate::incremental::Disk {
    if !short {
        return crate::incremental::Disk::Ample;
    }
    crate::incremental::Disk::Short {
        size_limit: budget.map(|budget| {
            let generated = collect_generated_first(
                config,
                Some(budget),
                retention.target_max_age,
                true,
                // The collection itself reports what it cannot measure.
                &mut true,
            );
            budget.saturating_sub(generated.remaining_bytes)
        }),
    }
}

/// The managed-target budget, lowered while the target disk is short of
/// space after the collections before it.
///
/// Measured again rather than carried over: the targets may be on another
/// disk, and on the same one, what learned incremental state gave back already
/// shows. A dry run's disk shows nothing freed, and what the steps before
/// would free is not credited either: removing a reflinked copy frees less
/// than its logical size, by an amount nothing short of removing it can tell.
/// The preview is the most a real run could remove.
///
/// Also says whether a program running from a target keeps it. Under the
/// budget alone it does; once the target disk is short of `gc.min_free_size`
/// it does not, as jdx/mr-boxington#872 settled for recently built targets:
/// a full disk fails every build on it, while the program can be started
/// again after a rebuild.
fn target_limit(
    config: &Config,
    retention: &RetentionSettings,
    store_reserve: u64,
    incremental_reserve: u64,
    low: &mut Option<LowDisk>,
) -> (Option<u64>, target::RunningPrograms) {
    let budget = target_budget(retention, store_reserve, incremental_reserve);
    let Some(disk) = low_disk(retention, &config.target.root) else {
        return (budget, target::RunningPrograms::Spare);
    };
    let usage = target::stats(&config.target.root).map_or(0, |stats| stats.bytes);
    let limit = relieve(budget, usage, disk.shortfall());
    low.get_or_insert(disk);
    (limit, target::RunningPrograms::Ignore)
}

/// Say when collection could not bring a disk back above its minimum.
///
/// Active state and explicitly kept targets are protected, so a disk filled by
/// something else can stay short after collection has removed everything it
/// is allowed to remove.
fn warn_if_still_low(config: &Config, retention: &RetentionSettings) {
    let cache = low_disk(retention, &config.cache_dir);
    // The target root is its own disk only when it is not the cache's, and
    // then it can be short on its own account.
    let target = (!crate::util::same_disk(&config.cache_dir, &config.target.root))
        .then(|| low_disk(retention, &config.target.root))
        .flatten();
    for disk in cache.into_iter().chain(target) {
        // Another account's cache is the usual something else on a shared
        // machine, and only that account can collect it.
        let others = crate::shared_disk::root()
            .map(|root| crate::shared_disk::neighbors(&root, &disk.path))
            .unwrap_or_default();
        let others = crate::shared_disk::describe(&others, std::time::SystemTime::now())
            .map(|others| format!("; {others}"))
            .unwrap_or_default();
        log::warn!(
            "the disk holding {} still has {} free after collection, under the {} minimum; collection removed everything it is allowed to remove (active state and explicitly kept targets are retained), so something else may be using the disk{others}",
            disk.path.display(),
            ByteSize::b(disk.available).display().iec(),
            ByteSize::b(disk.min_free).display().iec(),
        );
    }
}

/// Reserve only occupied store space, capped at what its own sweep will keep.
/// An empty store must not evict warm targets merely because it could grow.
/// If measurement fails, keep the former conservative allowance; the store
/// collector still reports the error without blocking independent cleanup.
pub(super) fn occupied_store_budget(
    config: &Config,
    retention: &RetentionSettings,
    max_bytes: u64,
) -> u64 {
    if retention.max_total_bytes.is_none() {
        return max_bytes;
    }
    store::stats(&config.store_dir()).map_or(max_bytes, |stats| stats.total_bytes().min(max_bytes))
}

fn total_budget_warning(
    retention: &RetentionSettings,
    remaining: Option<u64>,
    dry_run: bool,
) -> Option<String> {
    let budget = retention.max_total_bytes?;
    let Some(remaining) = remaining else {
        return Some("could not measure all managed data; gc.max_total_size could not be verified and no space was budgeted for the action store".to_string());
    };
    if remaining <= budget {
        return None;
    }
    let verb = if dry_run { "would remain" } else { "remain" };
    Some(format!(
        "{} logical {verb} after collection, over gc.max_total_size ({}); active, kept, or untracked state can prevent reaching this collection target",
        ByteSize::b(remaining).display().iec(),
        ByteSize::b(budget).display().iec(),
    ))
}

pub(super) fn target_budget(
    retention: &RetentionSettings,
    store_reserve: u64,
    incremental_reserve: u64,
) -> Option<u64> {
    retention
        .max_total_bytes
        .map_or(retention.target_max_bytes, |total| {
            let combined = total.saturating_sub(store_reserve.saturating_add(incremental_reserve));
            Some(
                retention
                    .target_max_bytes
                    .map_or(combined, |target| target.min(combined)),
            )
        })
}

/// Bound incremental state independently and inside the space left after the
/// action-store reserve in a combined budget.
pub(super) fn incremental_budget(retention: &RetentionSettings, store_reserve: u64) -> Option<u64> {
    retention
        .max_total_bytes
        .map_or(retention.incremental_max_bytes, |total| {
            let combined = total.saturating_sub(store_reserve);
            Some(
                retention
                    .incremental_max_bytes
                    .map_or(combined, |incremental| incremental.min(combined)),
            )
        })
}

pub(super) fn store_budget(
    retention: &RetentionSettings,
    max_bytes: u64,
    non_store_bytes: Option<u64>,
) -> u64 {
    retention.max_total_bytes.map_or(max_bytes, |total| {
        // Unknown occupancy cannot establish any room for shared objects.
        // Independent cleanup still proceeds, and the sweep reports that the
        // combined budget could not be verified rather than claiming zero use.
        non_store_bytes.map_or(0, |bytes| max_bytes.min(total.saturating_sub(bytes)))
    })
}
