use super::note;
use crate::config::{Config, SummaryStyle};
use crate::util::{format_duration, write_atomic};
use bytesize::ByteSize;
use jdx_err::Result;
use log::warn;
use mbx_cache_core::AgentStats;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Serialize)]
pub(super) struct StatsReport {
    version: u8,
    session_duration_ns: u64,
    wrapper_phases_ns: BTreeMap<String, u64>,
    lookups: u64,
    hits: u64,
    misses: u64,
    unconsulted: u64,
    incremental_compilations: u64,
    compiler_invocations_avoided: u64,
    estimated_compiler_duration_avoided_ns: u64,
    compiler: BTreeMap<String, CompilerStatsReport>,
    slow_compilations: Vec<SlowCompilationReport>,
    verifications: u64,
    divergences: u64,
    prefetched_actions: u64,
    predictions_loaded: u64,
    prefetch_runs: u64,
    bypasses: BTreeMap<String, u64>,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    background_uploads: u64,
    background_upload_failures: u64,
    remote_blob_pack_uploads: u64,
    remote_blob_pack_upload_blobs: u64,
    upload_drain_duration_ns: u64,
    stored_bytes: u64,
    restored_output_files: u64,
    restored_output_bytes: u64,
    reflinked_output_files: u64,
    reflinked_output_bytes: u64,
    hardlinked_output_files: u64,
    hardlinked_output_bytes: u64,
    copied_output_files: u64,
    copied_output_bytes: u64,
    reused_output_files: u64,
    reused_output_bytes: u64,
    remote_failures: u64,
    remote_skipped: u64,
    remote_absent_blobs: u64,
    remote_manifest_lookups: u64,
    remote_action_lookups: u64,
    remote_blob_requests: u64,
    remote_blob_pack_requests: u64,
    remote_blob_pack_blobs: u64,
    remote_manifest_lookup_duration_ns: u64,
    remote_action_lookup_duration_ns: u64,
    remote_blob_transfer_duration_ns: u64,
    local_cas_write_duration_ns: u64,
    prefetch_duration_ns: u64,
    materialization_duration_ns: u64,
    shared_state_restored_compilations: u64,
    private_state_existing_compilations: u64,
    private_state_cold_compilations: u64,
    shared_state_fetched_bytes: u64,
    shared_state_fetch_duration_ns: u64,
    shared_state_unpacked_bytes: u64,
    shared_state_unpack_duration_ns: u64,
    shared_state_packed_units: u64,
    shared_state_packed_bytes: u64,
    shared_state_pack_duration_ns: u64,
}

#[derive(Serialize)]
struct CompilerStatsReport {
    invocations: u64,
    duration_ns: u64,
}

#[derive(Serialize)]
struct SlowCompilationReport {
    crate_name: String,
    duration_ns: u64,
}

impl From<&AgentStats> for StatsReport {
    fn from(stats: &AgentStats) -> Self {
        Self {
            version: 7,
            wrapper_phases_ns: stats.wrapper_phases_ns.clone(),
            session_duration_ns: stats.session_duration_ns,
            lookups: stats.lookups,
            hits: stats.hits,
            misses: cache_misses(stats),
            unconsulted: stats.unconsulted,
            incremental_compilations: incremental_compilations(stats),
            compiler_invocations_avoided: stats.hits,
            estimated_compiler_duration_avoided_ns: stats.avoided_compiler_duration_ns,
            compiler: stats
                .compiler
                .iter()
                .map(|(outcome, stats)| {
                    (
                        outcome.clone(),
                        CompilerStatsReport {
                            invocations: stats.invocations,
                            duration_ns: stats.duration_ns,
                        },
                    )
                })
                .collect(),
            slow_compilations: slow_compilations(stats)
                .into_iter()
                .map(|(crate_name, duration_ns)| SlowCompilationReport {
                    crate_name: crate_name.clone(),
                    duration_ns: *duration_ns,
                })
                .collect(),
            verifications: stats.verifications,
            divergences: stats.divergences,
            prefetched_actions: stats.prefetched_actions,
            predictions_loaded: stats.predictions_loaded,
            prefetch_runs: stats.prefetch_runs,
            bypasses: stats.bypasses.clone(),
            downloaded_bytes: stats.downloaded_bytes,
            uploaded_bytes: stats.uploaded_bytes,
            background_uploads: stats.background_uploads,
            background_upload_failures: stats.background_upload_failures,
            remote_blob_pack_uploads: stats.remote_blob_pack_uploads,
            remote_blob_pack_upload_blobs: stats.remote_blob_pack_upload_blobs,
            upload_drain_duration_ns: stats.upload_drain_duration_ns,
            stored_bytes: stats.stored_bytes,
            restored_output_files: stats.restored_output_files,
            restored_output_bytes: stats.restored_output_bytes,
            reflinked_output_files: stats.reflinked_output_files,
            reflinked_output_bytes: stats.reflinked_output_bytes,
            hardlinked_output_files: stats.hardlinked_output_files,
            hardlinked_output_bytes: stats.hardlinked_output_bytes,
            copied_output_files: stats.copied_output_files,
            copied_output_bytes: stats.copied_output_bytes,
            reused_output_files: stats.reused_output_files,
            reused_output_bytes: stats.reused_output_bytes,
            remote_failures: stats.remote_failures,
            remote_skipped: stats.remote_skipped,
            remote_absent_blobs: stats.remote_absent_blobs,
            remote_manifest_lookups: stats.remote_manifest_lookups,
            remote_action_lookups: stats.remote_action_lookups,
            remote_blob_requests: stats.remote_blob_requests,
            remote_blob_pack_requests: stats.remote_blob_pack_requests,
            remote_blob_pack_blobs: stats.remote_blob_pack_blobs,
            remote_manifest_lookup_duration_ns: stats.remote_manifest_lookup_duration_ns,
            remote_action_lookup_duration_ns: stats.remote_action_lookup_duration_ns,
            remote_blob_transfer_duration_ns: stats.remote_blob_transfer_duration_ns,
            local_cas_write_duration_ns: stats.local_cas_write_duration_ns,
            prefetch_duration_ns: stats.prefetch_duration_ns,
            materialization_duration_ns: stats.materialization_duration_ns,
            shared_state_restored_compilations: stats.shared_state_restored_compilations,
            private_state_existing_compilations: stats.private_state_existing_compilations,
            private_state_cold_compilations: stats.private_state_cold_compilations,
            shared_state_fetched_bytes: stats.shared_state_fetched_bytes,
            shared_state_fetch_duration_ns: stats.shared_state_fetch_duration_ns,
            shared_state_unpacked_bytes: stats.shared_state_unpacked_bytes,
            shared_state_unpack_duration_ns: stats.shared_state_unpack_duration_ns,
            shared_state_packed_units: stats.shared_state_packed_units,
            shared_state_packed_bytes: stats.shared_state_packed_bytes,
            shared_state_pack_duration_ns: stats.shared_state_pack_duration_ns,
        }
    }
}

/// Report a finished session to stderr, and to a JSON file when configured.
pub(crate) fn display_stats(stats: &AgentStats, config: &Config, style: SummaryStyle) {
    if let Some(path) = &config.stats_report
        && let Err(error) = write_stats_report(path, stats)
    {
        warn!(
            "the statistics report could not be written to {}: {error}",
            path.display()
        );
    }
    match style.resolve(crate::policy::is_ci()) {
        SummaryStyle::Auto => unreachable!("auto summary was resolved"),
        SummaryStyle::Off => return,
        SummaryStyle::Short => {
            if should_display_short_stats(stats) {
                note(&short_summary(stats));
            }
            return;
        }
        SummaryStyle::Ci => {
            if should_display_short_stats(stats) {
                note(&ci_summary(stats));
            }
            return;
        }
        SummaryStyle::Full => {}
    }
    if !should_display_stats(stats) {
        return;
    }
    note(&format!(
        "mbx[cache]: {} hits, {} misses, {} prefetched; {} downloaded, {} uploaded, {} stored locally",
        stats.hits,
        cache_misses(stats),
        stats.prefetched_actions,
        ByteSize::b(stats.downloaded_bytes).display().iec(),
        ByteSize::b(stats.uploaded_bytes).display().iec(),
        ByteSize::b(stats.stored_bytes).display().iec(),
    ));
    if stats.remote_failures > 0 {
        // A remote cache that fails every request reports the same hits, misses
        // and bytes as one that was simply empty, and the warnings explaining
        // why scroll past hundreds of lines earlier. Without this line the
        // summary reads as "the remote had nothing for us" no matter which it
        // was, and a cache that has stopped working looks like a cold one.
        note(&format!(
            "mbx[cache]: the remote cache failed {} of its requests; this build ran without what it could not reach, and the warnings above say why",
            stats.remote_failures,
        ));
    }
    if stats.remote_skipped > 0 {
        // The outage was reported once, when it was found, and nothing was
        // printed for what it cost after that. This is where a build that ran
        // without its remote cache says how much it went without.
        note(&format!(
            "mbx[cache]: the remote cache was unreachable; {} lookups and uploads were skipped while it was, and this build ran without them",
            stats.remote_skipped,
        ));
    }
    if stats.remote_absent_blobs > 0 {
        note(&format!(
            "mbx[cache]: the remote cache no longer holds {} blobs that cached results name; the work that needed them ran again (a bucket that expires objects by age does this)",
            stats.remote_absent_blobs,
        ));
    }
    if stats.unconsulted > 0 {
        // A cold target directory hits this for everything it compiles, and
        // reporting only hits and misses there says "0 hits, 0 misses" -- which
        // reads as though the cache was asked and had nothing, rather than that
        // it was never asked. These compilations are still stored afterwards.
        note(&format!(
            "mbx[cache]: could not look up {} compilations: no usable dep-info from an earlier build and no prediction to derive an action key from",
            stats.unconsulted,
        ));
        if let Some(explanation) = compiler_change_note(stats) {
            note(&explanation);
        }
    }
    if !stats.bypasses.is_empty() {
        let total: u64 = stats.bypasses.values().sum();
        // Most frequent first: the head of this list is where the next win is.
        let mut reasons: Vec<_> = stats.bypasses.iter().collect();
        reasons.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
        let detail = reasons
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect::<Vec<_>>()
            .join(", ");
        note(&format!(
            "mbx[cache]: bypassed {total} compilations: {detail}"
        ));
    }
    if !stats.compiler.is_empty() || stats.avoided_compiler_duration_ns > 0 {
        let spent = stats.compiler.values().fold(0_u64, |total, compiler| {
            total.saturating_add(compiler.duration_ns)
        });
        let detail = stats
            .compiler
            .iter()
            .map(|(outcome, compiler)| {
                format!(
                    "{} {} in {}",
                    compiler.invocations,
                    outcome,
                    format_nanos(compiler.duration_ns)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        note(&format!(
            "mbx[cache]: compiler time: {} estimated avoided; {} spent ({detail})",
            format_nanos(stats.avoided_compiler_duration_ns),
            format_nanos(spent),
        ));
        if incremental_compilations(stats) > 0 {
            // The compiler-time line above already counts these; what it cannot
            // say is why they are absent from the store.
            note(&format!(
                "mbx[cache]: {} compilations kept their own incremental state, so they were not stored",
                incremental_compilations(stats)
            ));
        }
        let slow = slow_compilations(stats);
        if !slow.is_empty() {
            note(&format!(
                "mbx[cache]: slowest uncached crates: {}",
                slow.into_iter()
                    .map(|(name, duration)| format!("{name} {}", format_nanos(*duration)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if !stats.wrapper_phases_ns.is_empty() {
        note(&format!(
            "mbx[cache]: wrapper phases (cumulative, exclusive): {}",
            stats
                .wrapper_phases_ns
                .iter()
                .map(|(phase, ns)| format!("{phase} {}", format_nanos(*ns)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let remote_lookup_duration_ns = stats
        .remote_manifest_lookup_duration_ns
        .saturating_add(stats.remote_action_lookup_duration_ns);
    note(&format!(
        "mbx[cache]: timing: {} session, {} prefetch; cumulative {} remote lookup, {} blob transfer, {} CAS write, {} materialization",
        format_nanos(stats.session_duration_ns),
        format_nanos(stats.prefetch_duration_ns),
        format_nanos(remote_lookup_duration_ns),
        format_nanos(stats.remote_blob_transfer_duration_ns),
        format_nanos(stats.local_cas_write_duration_ns),
        format_nanos(stats.materialization_duration_ns),
    ));
    if stats.background_uploads > 0 || stats.background_upload_failures > 0 {
        let packed = if stats.remote_blob_pack_uploads > 0 {
            format!(
                " ({} of them in {} packs)",
                stats.remote_blob_pack_upload_blobs, stats.remote_blob_pack_uploads
            )
        } else {
            String::new()
        };
        note(&format!(
            "mbx[cache]: uploads: {} published{packed}, {} not published; {} waited for after the build",
            stats.background_uploads,
            stats.background_upload_failures,
            format_nanos(stats.upload_drain_duration_ns),
        ));
    }
    if stats.restored_output_files > 0 {
        note(&format!(
            "mbx[cache]: materialization: {} outputs ({}) reflinked, {} outputs ({}) hard linked, {} outputs ({}) copied, {} outputs ({}) already in place",
            stats.reflinked_output_files,
            ByteSize::b(stats.reflinked_output_bytes).display().iec(),
            stats.hardlinked_output_files,
            ByteSize::b(stats.hardlinked_output_bytes).display().iec(),
            stats.copied_output_files,
            ByteSize::b(stats.copied_output_bytes).display().iec(),
            stats.reused_output_files,
            ByteSize::b(stats.reused_output_bytes).display().iec(),
        ));
    }
    if stats.verifications > 0 {
        note(&format!(
            "mbx[cache]: qualification: {} verified, {} diverged",
            stats.verifications, stats.divergences,
        ));
    }
    if let Some(line) = shared_state_summary(stats) {
        note(&line);
    }
}

/// Where this build's incremental state came from and what it stored: the
/// compilations that started from state this checkout kept, from state an
/// earlier result carried, or from nothing, and the units whose state was
/// packed with their results.
///
/// The checkout's own state is counted too. On a persistent CI volume it is
/// how most compilations start, and a line that named only fetched state read
/// as though incremental reuse never happened there.
pub(super) fn shared_state_summary(stats: &AgentStats) -> Option<String> {
    if stats.shared_state_restored_compilations == 0
        && stats.private_state_existing_compilations == 0
        && stats.private_state_cold_compilations == 0
        && stats.shared_state_packed_units == 0
    {
        return None;
    }
    Some(format!(
        "mbx[cache]: incremental state: {} compilations started from this checkout's earlier state, {} from fetched state ({} fetched in {}, {} unpacked in {}), {} started empty; {} units packed ({} in {})",
        stats.private_state_existing_compilations,
        stats.shared_state_restored_compilations,
        ByteSize::b(stats.shared_state_fetched_bytes)
            .display()
            .iec(),
        format_nanos(stats.shared_state_fetch_duration_ns),
        ByteSize::b(stats.shared_state_unpacked_bytes)
            .display()
            .iec(),
        format_nanos(stats.shared_state_unpack_duration_ns),
        stats.private_state_cold_compilations,
        stats.shared_state_packed_units,
        ByteSize::b(stats.shared_state_packed_bytes).display().iec(),
        format_nanos(stats.shared_state_pack_duration_ns),
    ))
}

/// The one-line result leaves routine compiler probes out of both its bypass
/// count and its activity gate. Cargo and build scripts make these calls to
/// identify a compiler or feed it source, so a no-op build should remain a
/// no-op to somebody reading its output.
pub(super) fn short_summary(stats: &AgentStats) -> String {
    let unexpected_bypasses = unexpected_bypasses(stats);
    let mut outcomes = vec![
        format!("{} hits", stats.hits),
        format!("{} misses", cache_misses(stats)),
    ];
    if stats.unconsulted > 0 {
        outcomes.push(format!("{} not looked up", stats.unconsulted));
    }
    // Without this, an edit loop that compiled every unit from its own
    // incremental state reports "0 hits, 0 misses" and reads as though nothing
    // had happened. The full summary explains why they were not stored; the
    // one-liner at least has to admit they exist.
    if incremental_compilations(stats) > 0 {
        outcomes.push(format!("{} incremental", incremental_compilations(stats)));
    }
    if stats.prefetched_actions > 0 {
        outcomes.push(format!("{} prefetched", stats.prefetched_actions));
    }
    if unexpected_bypasses > 0 {
        outcomes.push(format!("{unexpected_bypasses} bypassed"));
    }
    if stats.verifications > 0 {
        outcomes.push(format!(
            "{} verified, {} diverged",
            stats.verifications, stats.divergences
        ));
    }
    if stats.remote_failures > 0 {
        outcomes.push(format!("{} remote failures", stats.remote_failures));
    }
    if stats.remote_skipped > 0 {
        outcomes.push(format!(
            "{} skipped while the remote was unreachable",
            stats.remote_skipped
        ));
    }
    if stats.remote_absent_blobs > 0 {
        outcomes.push(format!(
            "{} blobs gone from the remote",
            stats.remote_absent_blobs
        ));
    }
    format!(
        "mbx[cache]: {}; {} downloaded, {} uploaded, {} stored locally",
        outcomes.join(", "),
        ByteSize::b(stats.downloaded_bytes).display().iec(),
        ByteSize::b(stats.uploaded_bytes).display().iec(),
        ByteSize::b(stats.stored_bytes).display().iec(),
    )
}

/// These counters cover mbx objects, not a CI action's archive transfers or
/// artifacts Cargo found fresh before invoking a compiler wrapper.
pub(super) fn ci_summary(stats: &AgentStats) -> String {
    let mut lines =
        vec![short_summary(stats).replacen("mbx[cache]: ", "mbx[cache]: object cache: ", 1)];
    lines.push(format!(
        "mbx[cache]: {} session; {} estimated compiler time avoided (summed across compilations)",
        format_nanos(stats.session_duration_ns),
        format_nanos(stats.avoided_compiler_duration_ns),
    ));
    if stats.unconsulted > 0 {
        lines.push(format!(
            "mbx[cache]: {} compilations had no usable prior inputs or matching prediction for a lookup",
            stats.unconsulted,
        ));
        if let Some(explanation) = compiler_change_note(stats) {
            lines.push(explanation);
        }
    }
    let mut bypasses = stats
        .bypasses
        .iter()
        .filter(|(kind, _)| !routine_probe(kind))
        .collect::<Vec<_>>();
    bypasses.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
    if !bypasses.is_empty() {
        lines.push(format!(
            "mbx[cache]: bypass reasons: {}",
            bypasses
                .into_iter()
                .map(|(kind, count)| format!("{count} {kind}"))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if stats.background_upload_failures > 0 {
        lines.push(format!(
            "mbx[cache]: {} background uploads were not published; see warnings above",
            stats.background_upload_failures,
        ));
    }
    if let Some(line) = shared_state_summary(stats) {
        lines.push(line);
    }
    lines.push(
        "mbx[cache]: Cargo artifact reuse and CI cache archive transfers are not included above"
            .to_string(),
    );
    lines.join("\n")
}

/// Identify compiler discovery and stdin probes that are routine build traffic.
fn routine_probe(kind: &str) -> bool {
    matches!(
        kind,
        "compiler-query" | "standard-input" | "cc-compiler-query" | "cc-standard-input"
    )
}

/// Count bypasses worth reporting, excluding routine compiler probes.
pub(crate) fn unexpected_bypasses(stats: &AgentStats) -> u64 {
    stats
        .bypasses
        .iter()
        .filter(|(kind, _)| !routine_probe(kind))
        .map(|(_, count)| count)
        .sum()
}

/// Show short and CI reports only for cache activity or failures, so compiler
/// probes alone do not turn a no-op build into a cache report.
pub(super) fn should_display_short_stats(stats: &AgentStats) -> bool {
    stats.lookups > 0
        || stats.unconsulted > 0
        || incremental_compilations(stats) > 0
        || stats.prefetched_actions > 0
        || stats.stores > 0
        || stats.verifications > 0
        || stats.downloaded_bytes > 0
        || stats.uploaded_bytes > 0
        || stats.background_uploads > 0
        || stats.background_upload_failures > 0
        || unexpected_bypasses(stats) > 0
        || stats.avoided_compiler_duration_ns > 0
        || stats.remote_failures > 0
        || stats.remote_skipped > 0
}

/// Explain compilations that went without a lookup because the compiler
/// changed since their kind was recorded.
///
/// "No prediction to derive an action key from" reads as an empty store, and
/// for a warm store that just watched its compiler change underneath it -- a
/// CI runner image updating its preinstalled toolchain is the common way --
/// that reading sends people hunting for restore failures.
///
/// Counted per compilation by the agent, from what earlier builds recorded
/// each kind of compilation with, rather than guessed from how much of the
/// manifest matched. The manifest is shared by every Cargo command in a
/// workspace, so its size says nothing about this build: the first Clippy run
/// after `cargo test` matches none of it with the compiler unchanged, and a
/// toolchain change after both have run matches none of a manifest twice the
/// size of either build.
pub(super) fn compiler_change_note(stats: &AgentStats) -> Option<String> {
    let total: u64 = stats.compiler_changes.values().sum();
    if total == 0 {
        return None;
    }
    let mut recorded = BTreeMap::<&str, u64>::new();
    let mut current = BTreeMap::<&str, u64>::new();
    for ((before, now), count) in &stats.compiler_changes {
        *recorded.entry(before).or_default() += count;
        *current.entry(now).or_default() += count;
    }
    Some(format!(
        "mbx[cache]: {total} of them were recorded by earlier builds only with {}, and this build uses {}; predictions do not carry over to another compiler (a toolchain update does this)",
        compiler_list(recorded),
        compiler_list(current),
    ))
}

/// One compiler by name; several, most frequent first, with their counts.
fn compiler_list(compilers: BTreeMap<&str, u64>) -> String {
    if compilers.len() == 1 {
        return compilers.into_keys().collect();
    }
    let mut compilers = compilers.into_iter().collect::<Vec<_>>();
    compilers.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(right.0)));
    compilers
        .into_iter()
        .map(|(compiler, count)| format!("{compiler} ({count})"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the cache took part in this build at all.
///
/// A run that never consulted or stored anything -- `cargo --help`, a build
/// cargo declined -- has nothing to report and should not be counted as a
/// build in the lifetime totals.
pub(crate) fn session_was_active(stats: &AgentStats) -> bool {
    should_display_stats(stats)
}

pub(super) fn should_display_stats(stats: &AgentStats) -> bool {
    stats.lookups > 0
        || stats.unconsulted > 0
        || stats.stores > 0
        || stats.verifications > 0
        || stats.downloaded_bytes > 0
        || stats.uploaded_bytes > 0
        // An action result published on its own moves no payload bytes, and is
        // still the whole of what a session did.
        || stats.background_uploads > 0
        || !stats.bypasses.is_empty()
        || !stats.compiler.is_empty()
        || stats.avoided_compiler_duration_ns > 0
        // A session that reached a remote cache and got nothing but failures has
        // nothing else to report, and is the session most worth reporting.
        || stats.remote_failures > 0
        || stats.remote_skipped > 0
}

pub(super) fn write_stats_report(path: &Path, stats: &AgentStats) -> Result<()> {
    let mut report = serde_json::to_vec_pretty(&StatsReport::from(stats))?;
    report.push(b'\n');
    write_atomic(path, &report)
}

fn format_nanos(nanoseconds: u64) -> String {
    format_duration(std::time::Duration::from_nanos(nanoseconds))
}

fn slow_compilations(stats: &AgentStats) -> Vec<(&String, &u64)> {
    let mut slow = stats.slow_compilations.iter().collect::<Vec<_>>();
    slow.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
    slow.truncate(5);
    slow
}

/// Compilations that consulted the cache and had to compile anyway.
///
/// Counted from the compiler invocations the adapters record, not from
/// `lookups`, because one compilation may probe more than one action key: a
/// crate that reads a portable environment value is looked up under both its
/// portable and its literal key. Deriving misses by subtraction counted the
/// second probe as a miss of its own, so a crate that hit on its literal key
/// was reported as a hit and a miss at once, and a crate that missed both was
/// reported twice. This is the number the per-action ledger holds, which is
/// what `mbx explain` reads back.
///
/// An incremental compilation counts when its lookup missed, and not when it
/// never made one: those are separate outcomes now rather than one word
/// covering both. Keeping private incremental state is reported beside this
/// rather than instead of it, because it says what became of the result, not
/// what the cache was asked.
pub(crate) fn cache_misses(stats: &AgentStats) -> u64 {
    stats
        .compiler
        .get("miss")
        .map_or(0, |compiler| compiler.invocations)
}

/// Compilations that kept private incremental state, and so were not stored.
pub(super) fn incremental_compilations(stats: &AgentStats) -> u64 {
    stats.incremental_compilations
}
