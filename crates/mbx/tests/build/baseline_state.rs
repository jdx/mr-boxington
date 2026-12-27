//! Baseline incremental state: a local build compiles a workspace unit with
//! private rustc state the first time it compiles it and stores that result,
//! so the unit's first edit starts from state instead of creating it. The
//! state stays in the checkout; an edited unit stays private.
use super::shared_state::{
    convlib_outputs, forget_predictions_of, fresh_runner, latest_session_actions,
    write_converging_project,
};
use super::*;

/// What a local build sets when it says nothing about incremental state.
const LOCAL: [(&str, &str); 0] = [];

/// Learned reuse as it was before the baseline: nothing compiled with state
/// is stored.
const UNSTORED_STATE: [(&str, &str); 1] = [("MBX_SHARED_INCREMENTAL", "0")];

/// A library, a library above it, and a binary running both.
fn write_baseline_project(directory: &Path) {
    write_dependent_project(directory);
    std::fs::write(
        directory.join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled()); }\n",
    )
    .unwrap();
}

fn edit_base(project: &Path, value: u32) {
    std::fs::write(
        project.join("base/src/lib.rs"),
        format!(
            "#![doc = include_str!(\"../../README.md\")]\npub fn value() -> u32 {{ {value} }}\n"
        ),
    )
    .unwrap();
}

fn run_above(project: &Path) -> String {
    let binary = format!("target/debug/above{}", std::env::consts::EXE_SUFFIX);
    let output = Command::new(project.join(binary))
        .output()
        .expect("the built binary should run");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// One compilation the latest session recorded.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Compiled {
    krate: String,
    outcome: String,
    /// Where its rustc state came from, when it compiled with any.
    state: Option<String>,
}

/// Every compilation of the latest session in `store`, sorted.
fn latest_compilations(store: &Path) -> Vec<Compiled> {
    let mut streams = find_files(&store.join("actions/sessions/v1"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "jsonl")
    });
    streams.sort();
    let mut compiled: Vec<Compiled> =
        std::fs::read_to_string(streams.pop().expect("a build should record a session"))
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            // A rustc stdin/query bypass can carry a crate name (e.g.
            // Cargo's `___` probe). It is not one of the compiled units.
            .filter(|event| event["type"] == "action" && event["outcome"]["kind"] != "bypass")
            .filter_map(|event| {
                Some(Compiled {
                    krate: event["crate_name"].as_str()?.to_string(),
                    outcome: event["outcome"]["kind"].as_str()?.to_string(),
                    state: event["incremental_state"]["source"]
                        .as_str()
                        .map(str::to_string),
                })
            })
            .collect();
    compiled.sort();
    compiled
}

fn compiled(krate: &str, outcome: &str, state: Option<&str>) -> Compiled {
    Compiled {
        krate: krate.to_string(),
        outcome: outcome.to_string(),
        state: state.map(str::to_string),
    }
}

/// The names of the results `store` holds, which are their keys.
fn stored_results(store: &Path) -> Vec<String> {
    let mut names: Vec<String> = find_files(&store.join("actions/action-results"), |_| true)
        .into_iter()
        .filter_map(|path| Some(path.file_name()?.to_str()?.to_string()))
        .collect();
    names.sort();
    names
}

/// Units with finished rustc state in the checkout at `project`.
fn units_with_state(store: &Path, project: &Path) -> usize {
    let project = project.canonicalize().unwrap();
    incremental_checkouts(store)
        .into_iter()
        .filter(|(root, _)| root.canonicalize().is_ok_and(|root| root == project))
        .map(|(_, state)| {
            // rustc can keep more than one completed session per unit.
            finished_learned_sessions(&state)
                .iter()
                .filter_map(|session| session.parent())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        })
        .sum()
}

/// The first build compiles each workspace unit with state and stores it like
/// any other miss; the first edit then starts from that state, and is private
/// as before.
#[test]
fn a_first_build_leaves_state_the_first_edit_starts_from() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_baseline_project(project.path());

    let (cold, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &LOCAL,
    );
    assert_eq!(
        compiled_incrementally(&cold),
        0,
        "a baseline is stored, so it is not counted as kept private: {cold}"
    );
    assert!(count(&cold, "stored_bytes") > 0, "{cold}");
    assert_eq!(
        units_with_state(store.path(), project.path()),
        3,
        "each workspace unit should have compiled with state: {cold}"
    );
    assert!(
        latest_compilations(store.path())
            .iter()
            .all(|unit| unit.state.as_deref() == Some("cold")),
        "{:?}",
        latest_compilations(store.path())
    );
    let baseline = stored_results(store.path());

    edit_base(project.path(), 21);
    let (edited, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("edited.json"),
        &LOCAL,
    );
    assert_eq!(run_above(project.path()), "42");
    assert_eq!(
        compiled_incrementally(&edited),
        3,
        "the edited crate and both units above it stay private: {edited}"
    );
    assert_eq!(count(&edited, "stored_bytes"), 0, "{edited}");
    assert_eq!(
        stored_results(store.path()),
        baseline,
        "an edit must not add a result to the store"
    );
    assert!(
        latest_compilations(store.path())
            .iter()
            .all(|unit| unit.state.as_deref() == Some("existing")),
        "the first edit should start from the state the first build left: {:?}",
        latest_compilations(store.path())
    );
}

#[test]
fn primary_only_defers_dependency_state_until_its_first_edit() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_baseline_project(project.path());
    let build = |name: &str| {
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(name),
            &["build", "--offline", "-p", "above"],
            &[("MBX_BASELINE_PRIMARY_ONLY", "1")],
        )
    };
    build("cold.json");
    assert_eq!(units_with_state(store.path(), project.path()), 2);
    let cold = latest_compilations(store.path());
    assert_eq!(cold.len(), 3);
    for unit in cold {
        let expected = (unit.krate == "above").then_some("cold");
        assert_eq!(unit.state.as_deref(), expected, "{unit:?}");
    }

    std::fs::write(
        project.path().join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled() + 1); }\n",
    )
    .unwrap();
    let (edited, _) = build("primary.json");
    assert_eq!(compiled_incrementally(&edited), 1, "{edited}");
    let primary = latest_compilations(store.path());
    assert_eq!(primary.len(), 1);
    assert_eq!(primary[0].state.as_deref(), Some("existing"));

    edit_base(project.path(), 21);
    let (edited, _) = build("dependency.json");
    assert_eq!(run_above(project.path()), "43");
    assert_eq!(compiled_incrementally(&edited), 3, "{edited}");
    assert_eq!(units_with_state(store.path(), project.path()), 3);
}

#[test]
fn primary_only_respects_disabled_baselines_and_separates_dependency_keys() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let primary = ("MBX_BASELINE_PRIMARY_ONLY", "1");
    let build = |name: &str, settings: &[(&str, &str)]| {
        let project = tempfile::tempdir().unwrap();
        write_baseline_project(project.path());
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(name),
            &["build", "--offline", "-p", "above"],
            settings,
        );
        assert_eq!(run_above(project.path()), "0");
        project
    };
    let selected = build("selected.json", &[primary]);
    assert_eq!(units_with_state(store.path(), selected.path()), 2);
    let default = build("default.json", &LOCAL);
    let units = latest_compilations(store.path());
    assert!(
        units.iter().any(|unit| unit.krate == "base"
            && unit.state.as_deref() == Some("cold")
            && unit.outcome != "hit"),
        "{units:?}"
    );
    assert!(units_with_state(store.path(), default.path()) > 0);
    let disabled = build("disabled.json", &[primary, ("MBX_SHARED_INCREMENTAL", "0")]);
    assert_eq!(units_with_state(store.path(), disabled.path()), 0);
}

/// Another checkout restores the baseline, an edit in the first checkout does
/// not disturb that, and the first checkout gets the baseline back when its
/// sources return to it.
#[test]
fn a_second_checkout_hits_a_baseline_while_the_first_one_edits() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let third = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    for checkout in [&first, &second, &third] {
        write_baseline_project(checkout.path());
    }

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &LOCAL,
    );
    assert_eq!(units_with_state(store.path(), first.path()), 3);

    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LOCAL,
    );
    assert_eq!(count(&warm, "hits"), 3, "{warm}");
    assert_eq!(count(&warm, "misses"), 0, "{warm}");
    assert_eq!(run_above(second.path()), "0");
    assert_eq!(
        units_with_state(store.path(), second.path()),
        0,
        "a checkout that restored everything compiled nothing to keep state for"
    );

    edit_base(first.path(), 21);
    let (edited, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("first-edited.json"),
        &LOCAL,
    );
    assert_eq!(count(&edited, "stored_bytes"), 0, "{edited}");
    assert_eq!(run_above(first.path()), "42");

    let (late, _) = build_with(
        third.path(),
        store.path(),
        &reports.path().join("third.json"),
        &LOCAL,
    );
    assert_eq!(count(&late, "hits"), 3, "{late}");
    assert_eq!(count(&late, "misses"), 0, "{late}");
    assert_eq!(run_above(third.path()), "0");

    edit_base(first.path(), 0);
    let (reverted, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("first-reverted.json"),
        &LOCAL,
    );
    assert_eq!(
        count(&reverted, "hits"),
        3,
        "sources back at the baseline should restore it: {reverted}"
    );
    assert_eq!(compiled_incrementally(&reverted), 0, "{reverted}");
    assert_eq!(run_above(first.path()), "0");
}

/// A checkout moves to sources another checkout has built, in which a crate has
/// gained a module. Its own dep-info does not name the new file, so only the
/// other checkout's input list leads to the stored result.
#[test]
fn a_checkout_moving_to_a_commit_that_added_a_module_restores_it() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let build = |checkout: &Path, report: &str| {
        build_with(checkout, store.path(), &reports.path().join(report), &LOCAL).0
    };
    let add_module = |checkout: &Path, value: u32| {
        std::fs::write(
            checkout.join("base/src/lib.rs"),
            "#![doc = include_str!(\"../../README.md\")]\nmod added;\npub fn value() -> u32 { added::value() }\n",
        )
        .unwrap();
        std::fs::write(
            checkout.join("base/src/added.rs"),
            format!("pub fn value() -> u32 {{ {value} }}\n"),
        )
        .unwrap();
    };
    for checkout in [&first, &second] {
        write_baseline_project(checkout.path());
    }
    build(first.path(), "first.json");

    add_module(second.path(), 21);
    let stored = build(second.path(), "second.json");
    assert!(count(&stored, "stored_bytes") > 0, "{stored}");

    add_module(first.path(), 21);
    let moved = build(first.path(), "first-moved.json");
    assert_eq!(count(&moved, "hits"), 3, "{moved}");
    assert_eq!(count(&moved, "misses"), 0, "{moved}");
    assert_eq!(compiled_incrementally(&moved), 0, "{moved}");
    assert_eq!(run_above(first.path()), "42");

    // Contents nobody stored miss under either list, and stay private.
    add_module(first.path(), 22);
    let edited = build(first.path(), "first-edited.json");
    assert_eq!(compiled_incrementally(&edited), 3, "{edited}");
    assert_eq!(count(&edited, "stored_bytes"), 0, "{edited}");
    assert_eq!(run_above(first.path()), "44");
}

/// A checkout that restored its workspace crates compiled nothing, so it has
/// no state for them, but the restore recorded what their sources were. The
/// first edit there is an edit like any other: it creates the state, and the
/// edited crate and the units above it stay out of the store.
#[test]
fn the_first_edit_in_a_checkout_that_restored_its_crates_stays_private() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    for checkout in [&first, &second] {
        write_baseline_project(checkout.path());
    }
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &LOCAL,
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LOCAL,
    );
    assert_eq!(count(&warm, "hits"), 3, "{warm}");
    assert_eq!(units_with_state(store.path(), second.path()), 0);
    let baseline = stored_results(store.path());

    edit_base(second.path(), 21);
    let (edited, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second-edited.json"),
        &LOCAL,
    );
    assert_eq!(run_above(second.path()), "42");
    assert_eq!(
        compiled_incrementally(&edited),
        3,
        "the edited crate and both units above it stay private: {edited}"
    );
    assert_eq!(count(&edited, "stored_bytes"), 0, "{edited}");
    assert_eq!(
        stored_results(store.path()),
        baseline,
        "an edit in a checkout that restored its crates must not add a result to the store"
    );
    assert!(
        latest_compilations(store.path())
            .iter()
            .all(|unit| unit.state.as_deref() == Some("cold")),
        "there was no state to start from, so this edit creates it: {:?}",
        latest_compilations(store.path())
    );

    edit_base(second.path(), 22);
    let (again, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second-edited-again.json"),
        &LOCAL,
    );
    assert_eq!(run_above(second.path()), "44");
    assert_eq!(count(&again, "stored_bytes"), 0, "{again}");
    assert_eq!(stored_results(store.path()), baseline);
    assert!(
        latest_compilations(store.path())
            .iter()
            .all(|unit| unit.state.as_deref() == Some("existing")),
        "{:?}",
        latest_compilations(store.path())
    );
}

/// State past its budget is left for the collector and the unit compiles
/// without any. Its result is still looked up and stored under the key a
/// result compiled with state has, the key every lookup of a workspace unit
/// uses, so a checkout whose state is within its budget restores that result
/// instead of compiling the unit and everything above it again.
#[test]
fn a_baseline_past_its_state_budget_compiles_without_state_under_the_same_key() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    for checkout in [&first, &second] {
        write_baseline_project(checkout.path());
    }
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &LOCAL,
    );
    // An edit is private, so nothing in the store describes these sources.
    edit_base(first.path(), 21);
    let (edited, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("first-edited.json"),
        &LOCAL,
    );
    assert_eq!(count(&edited, "stored_bytes"), 0, "{edited}");
    assert_eq!(units_with_state(store.path(), first.path()), 3);

    // The same sources into an empty target directory would compile from that
    // state and be stored. With no budget left, the state is not used.
    wipe_target(first.path());
    let (rebuilt, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("first-over-budget.json"),
        &[("MBX_GC_INCREMENTAL_MAX_SIZE", "0B")],
    );
    assert_eq!(run_above(first.path()), "42");
    assert_eq!(compiled_incrementally(&rebuilt), 0, "{rebuilt}");
    assert!(count(&rebuilt, "stored_bytes") > 0, "{rebuilt}");
    assert_eq!(
        latest_compilations(store.path()),
        vec![
            compiled("above", "miss", None),
            compiled("above", "miss", None),
            compiled("base", "miss", None),
        ],
        "each unit should compile without state and be stored: {rebuilt}"
    );

    edit_base(second.path(), 21);
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LOCAL,
    );
    assert_eq!(
        count(&warm, "hits"),
        3,
        "a checkout that would compile with state looks up the same key: {warm}"
    );
    assert_eq!(count(&warm, "misses"), 0, "{warm}");
    assert_eq!(run_above(second.path()), "42");
}

/// A CI build keeps no baseline state. With shared incremental state off it
/// compiles without state and stores under the keys a verifying build looks
/// up; with it on, as CI has it by default, every unit packs its state under
/// keys of its own. A local build restores those results without fetching
/// their state.
#[test]
fn a_ci_build_keeps_no_baseline_state_and_a_local_build_restores_its_results() {
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_baseline_project(project.path());

    let plain = tempfile::tempdir().unwrap();
    let (stats, _) = build_with(
        project.path(),
        plain.path(),
        &reports.path().join("ci-plain.json"),
        &[("CI", "true"), ("MBX_SHARED_INCREMENTAL", "0")],
    );
    assert_eq!(units_with_state(plain.path(), project.path()), 0, "{stats}");
    assert!(
        latest_compilations(plain.path())
            .iter()
            .all(|unit| unit.state.is_none()),
        "{:?}",
        latest_compilations(plain.path())
    );
    let ci_plain = stored_results(plain.path());
    assert_eq!(ci_plain.len(), 3, "{ci_plain:?}");
    wipe_target(project.path());
    let (verified, stderr) = build_with(
        project.path(),
        plain.path(),
        &reports.path().join("ci-plain-verified.json"),
        &[("CI", "true"), ("MBX_VERIFY", "1")],
    );
    assert_eq!(
        count(&verified, "verifications"),
        3,
        "a CI result compiled without state is under the key verification reads: {verified}"
    );
    // The MSVC linker stamps each executable it writes, so on Windows the one
    // binary among the three differs between two links of the same inputs.
    // Nothing else may differ there, and nothing at all elsewhere.
    let relinked = u64::from(cfg!(windows));
    assert!(
        count(&verified, "divergences") <= relinked,
        "{verified}\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .filter(|line| line.contains("shadow verification diverged"))
            .all(|line| line.contains(".exe has different contents")
                || line.contains(".pdb has different contents")),
        "{stderr}"
    );

    let shared = tempfile::tempdir().unwrap();
    wipe_target(project.path());
    let (stats, _) = build_with(
        project.path(),
        shared.path(),
        &reports.path().join("ci-shared.json"),
        &[("CI", "true")],
    );
    assert_eq!(
        stats["shared_state_packed_units"].as_u64(),
        Some(3),
        "{stats}"
    );
    let ci_shared = stored_results(shared.path());
    assert_eq!(ci_shared.len(), 3, "{ci_shared:?}");
    assert!(
        ci_shared.iter().all(|key| !ci_plain.contains(key)),
        "results compiled with state keep keys of their own"
    );

    // A developer's machine reading what CI stored: no target directory and
    // no state of its own.
    fresh_runner(project.path(), shared.path());
    let (local, _) = build_with(
        project.path(),
        shared.path(),
        &reports.path().join("local.json"),
        &LOCAL,
    );
    assert_eq!(count(&local, "hits"), 3, "{local}");
    assert_eq!(
        local["shared_state_restored_compilations"]
            .as_u64()
            .unwrap_or(0),
        0,
        "a local build fetches no state: {local}"
    );
    assert_eq!(units_with_state(shared.path(), project.path()), 0);
    assert_eq!(stored_results(shared.path()), ci_shared);
    assert_eq!(run_above(project.path()), "0");
}

/// A local build packs no state, and a verifying build finds none of its
/// workspace results to compare: verification reads the keys of results
/// compiled without state.
#[test]
fn a_local_baseline_carries_no_state_and_is_not_what_verification_reads() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_baseline_project(project.path());

    let (stats, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("local.json"),
        &LOCAL,
    );
    assert_eq!(
        stats["shared_state_packed_units"].as_u64().unwrap_or(0),
        0,
        "{stats}"
    );
    assert_eq!(stored_results(store.path()).len(), 3);

    wipe_target(project.path());
    let (verified, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("verified.json"),
        &[("MBX_VERIFY", "1")],
    );
    assert_eq!(count(&verified, "verifications"), 0, "{verified}");
    assert_eq!(count(&verified, "divergences"), 0, "{verified}");
    assert_eq!(run_above(project.path()), "0");

    // A CI runner reading what the local build stored restores it.
    fresh_runner(project.path(), store.path());
    let (ci, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("ci.json"),
        &[("CI", "true")],
    );
    assert_eq!(count(&ci, "hits"), 3, "{ci}");
    assert_eq!(run_above(project.path()), "0");
}

/// A baseline compiled beside a stored result for the same key differs from
/// it byte for byte, as any compilation with state does. Its outputs converge
/// on the stored result, so the units linking it still hit.
#[test]
fn a_baseline_compiled_beside_a_stored_result_converges_so_dependents_hit() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_converging_project(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
        &LOCAL,
    );
    let stored_rlibs = convlib_outputs(project.path(), "rlib");
    assert!(!stored_rlibs.is_empty());

    fresh_runner(project.path(), store.path());
    assert!(forget_predictions_of(store.path(), "convlib") > 0);
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
        &LOCAL,
    );

    let actions = latest_session_actions(store.path());
    let outcomes_of = |krate: &str, kind: &str| {
        actions
            .iter()
            .filter(|(name, unit_kind, _)| name == krate && unit_kind == kind)
            .map(|(_, _, outcome)| outcome.clone())
            .collect::<Vec<_>>()
    };
    let convlib = outcomes_of("convlib", "lib");
    assert!(
        !convlib.is_empty() && convlib.iter().all(|outcome| outcome != "hit"),
        "the library should compile without its prediction: {actions:?}"
    );
    assert_eq!(convlib_outputs(project.path(), "rlib"), stored_rlibs);
    assert_eq!(outcomes_of("app", "bin"), ["hit"], "{actions:?}");
}

/// `shared_incremental = false` asks that nothing compiled with state is
/// stored, so learned reuse works as it did: no state until the first edit,
/// and results under the keys a build without state uses.
#[test]
fn shared_incremental_off_keeps_learned_reuse_without_a_baseline() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_baseline_project(project.path());

    let (cold, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &UNSTORED_STATE,
    );
    assert!(count(&cold, "stored_bytes") > 0, "{cold}");
    assert_eq!(units_with_state(store.path(), project.path()), 0, "{cold}");

    edit_base(project.path(), 21);
    let (edited, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("edited.json"),
        &UNSTORED_STATE,
    );
    assert_eq!(compiled_incrementally(&edited), 3, "{edited}");
    assert!(
        latest_compilations(store.path())
            .iter()
            .all(|unit| unit.state.as_deref() == Some("cold")),
        "{:?}",
        latest_compilations(store.path())
    );

    // The two kinds of build do not restore each other's workspace units.
    edit_base(project.path(), 0);
    wipe_target(project.path());
    let (local, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("local.json"),
        &LOCAL,
    );
    assert_eq!(count(&local, "hits"), 0, "{local}");
    assert_eq!(run_above(project.path()), "0");
}

/// A path dependency outside the workspace is not a workspace unit: it gets
/// no baseline state and is stored as before.
#[test]
fn a_path_dependency_outside_the_workspace_gets_no_baseline_state() {
    let store = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::create_dir_all(outside.join("src")).unwrap();
    std::fs::write(
        outside.join("Cargo.toml"),
        "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(outside.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"inside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\noutside = { path = \"../outside\" }\n",
    )
    .unwrap();
    std::fs::write(
        project.join("src/lib.rs"),
        "pub fn doubled() -> u32 { outside::value() * 2 }\n",
    )
    .unwrap();
    generate_lockfile(&project);

    let (cold, _) = build_with(
        &project,
        store.path(),
        &reports.path().join("cold.json"),
        &LOCAL,
    );
    assert_eq!(
        latest_compilations(store.path()),
        vec![
            compiled("inside", "unconsulted", Some("cold")),
            compiled("outside", "unconsulted", None),
        ],
        "{cold}"
    );
    assert_eq!(units_with_state(store.path(), &project), 1, "{cold}");
}
