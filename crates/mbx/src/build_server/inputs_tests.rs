use super::*;

const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Set when a file or directory was last used and changed.
fn last_used(path: &Path, ago: Duration) {
    let at = filetime::FileTime::from_system_time(SystemTime::now() - ago);
    crate::filetime_compat::set_file_times(path, at, at).unwrap();
}

/// A stored input of `bytes` bytes, last used `ago`.
fn input(state: &Path, name: &str, bytes: usize, ago: Duration) -> PathBuf {
    let path = inputs_dir(state).join(&name[..2]).join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, vec![7; bytes]).unwrap();
    last_used(&path, ago);
    path
}

fn sandbox(state: &Path, name: &str, ago: Duration) -> PathBuf {
    let path = work_dir(state).join(name);
    std::fs::create_dir_all(path.join("r0/src")).unwrap();
    std::fs::write(path.join("r0/src/out.rmeta"), [1; 16]).unwrap();
    last_used(&path, ago);
    path
}

#[test]
fn inputs_past_the_budget_go_least_recently_used_first() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let oldest = input(state, "aa-oldest", 100, 5 * DAY);
    let older = input(state, "bb-older", 100, 3 * DAY);
    let newer = input(state, "cc-newer", 100, 2 * HOUR);
    let newest = input(state, "aa-newest", 100, HOUR);

    let outcome = collect(state, Some(250), Some(INPUT_RETENTION), false).unwrap();

    assert!(
        !oldest.exists() && !older.exists(),
        "the two used least lately go"
    );
    assert!(newer.exists() && newest.exists(), "the rest fit the budget");
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_inputs: 2,
            removed_sandboxes: 0,
            removed_bytes: 200,
            remaining_inputs: 2,
            remaining_bytes: 200,
            unlisted: 0,
        }
    );
}

#[test]
fn an_input_unused_past_the_age_goes_whatever_the_budget() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let stale = input(state, "aa-stale", 10, INPUT_RETENTION + DAY);
    let fresh = input(state, "bb-fresh", 10, DAY);

    let outcome = collect(state, None, Some(INPUT_RETENTION), false).unwrap();

    assert!(!stale.exists());
    assert!(fresh.exists());
    assert_eq!(outcome.removed_inputs, 1);
    assert_eq!(outcome.remaining_bytes, 10);
}

#[test]
fn a_dry_run_projects_the_collection_and_removes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let old = input(state, "aa-old", 100, 3 * DAY);
    let new = input(state, "bb-new", 100, HOUR);
    let abandoned = sandbox(state, "job-abandoned", 2 * DAY);

    let projected = collect(state, Some(150), Some(INPUT_RETENTION), true).unwrap();
    assert_eq!(projected.removed_inputs, 1);
    assert_eq!(projected.removed_sandboxes, 1);
    assert_eq!(
        projected.removed_bytes, 116,
        "the input and the sandbox's own file"
    );
    assert_eq!(projected.remaining_bytes, 100);
    assert!(old.exists() && new.exists() && abandoned.exists());
    assert!(
        !state.join(PRUNED).exists(),
        "a dry run is not a prune a server could skip its own for"
    );

    let measured = stats(state).unwrap();
    assert_eq!(measured.remaining_inputs, 2);
    assert_eq!(measured.remaining_bytes, 200);
    assert_eq!(measured.removed_bytes, 0, "a measurement removes nothing");

    let collected = collect(state, Some(150), Some(INPUT_RETENTION), false).unwrap();
    assert_eq!(
        collected, projected,
        "the dry run said what a real run does"
    );
    assert!(!old.exists() && new.exists() && !abandoned.exists());
}

#[test]
fn abandoned_sandboxes_and_transfers_go_and_live_ones_stay() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let abandoned = sandbox(state, "job-abandoned", 2 * DAY);
    let running = sandbox(state, "job-running", HOUR);
    let ended = input(state, ".tmpEnded", 30, 2 * HOUR);
    let receiving = input(state, ".tmpReceiving", 30, Duration::ZERO);

    let outcome = collect(state, Some(0), Some(INPUT_RETENTION), false).unwrap();

    assert!(!abandoned.exists() && running.exists());
    assert!(!ended.exists() && receiving.exists());
    assert_eq!(
        outcome.removed_inputs, 0,
        "neither transfer is an input yet"
    );
    assert_eq!(outcome.removed_sandboxes, 1);
    assert_eq!(outcome.removed_bytes, 16 + 30);
    assert_eq!(outcome.remaining_bytes, 30, "the transfer still under way");
}

#[test]
fn a_server_prunes_once_it_has_received_past_its_budget_and_leaves_headroom() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    for (index, ago) in [5, 4, 3, 2, 1].into_iter().enumerate() {
        input(state, &format!("{index:02}-input"), 100, ago * HOUR);
    }
    assert!(
        prune_due(state, Some(1000)),
        "a server that never pruned walks the store once"
    );
    assert_eq!(
        prune(state, Some(1000)).unwrap().removed_inputs,
        0,
        "500 bytes fit"
    );
    assert!(!prune_due(state, Some(1000)), "nothing received since");

    record_added(state, 300);
    assert!(!prune_due(state, Some(1000)), "800 bytes still fit");
    record_added(state, 300);
    assert!(prune_due(state, Some(1000)), "1100 bytes do not");
    assert!(
        !prune_due(state, None),
        "without a budget only the day passing makes a prune due"
    );

    // The store holds 500 bytes, not the 1100 the server estimated: only
    // what is there counts once it walks it, and it goes to a tenth under.
    let outcome = prune(state, Some(400)).unwrap();
    assert_eq!(outcome.removed_inputs, 2, "to 300 bytes, under the 360");
    assert_eq!(outcome.remaining_bytes, 300);
    assert!(!prune_due(state, Some(400)));
    assert!(
        !state.join(ADDED).exists(),
        "what was added is counted in the walk"
    );
}

#[test]
fn a_prune_another_server_is_running_is_left_to_it() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let old = input(state, "aa-old", 100, DAY);
    let _held = lock(state, false).unwrap();
    assert!(prune(state, Some(0)).is_none());
    assert!(old.exists());
}

#[test]
fn a_machine_that_never_served_has_nothing_to_collect_and_gets_no_directory() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join(STATE_DIR);
    assert_eq!(
        collect(&state, Some(0), Some(INPUT_RETENTION), false).unwrap(),
        PruneOutcome::default()
    );
    assert!(lock(&state, true).is_none());
    assert!(!state.exists());
}

#[cfg(unix)]
#[test]
fn an_input_linked_elsewhere_loses_only_its_name_in_the_store() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let stored = input(state, "aa-claimed", 64, DAY);
    let claimed = directory.path().join("claimed");
    std::fs::hard_link(&stored, &claimed).unwrap();

    let outcome = collect(state, Some(0), Some(INPUT_RETENTION), false).unwrap();

    assert!(!stored.exists());
    assert_eq!(std::fs::read(&claimed).unwrap(), vec![7; 64]);
    assert_eq!(outcome.removed_inputs, 1);
}

#[cfg(unix)]
#[test]
fn an_abandoned_sandbox_gives_back_each_file_once_whatever_its_names() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let job = sandbox(state, "job-abandoned", 2 * DAY);
    // An input the store already evicted, which the job claimed and laid out.
    std::fs::create_dir_all(job.join("claimed")).unwrap();
    std::fs::write(job.join("claimed/evicted"), [2; 40]).unwrap();
    std::fs::hard_link(job.join("claimed/evicted"), job.join("r0/src/lib.rs")).unwrap();
    // An input the store evicts in the same collection: counted once, there.
    let stored = input(state, "aa-stored", 50, 3 * DAY);
    std::fs::hard_link(&stored, job.join("claimed/stored")).unwrap();
    // An input the store keeps: removing the job gives nothing back for it.
    let kept = input(state, "bb-kept", 70, HOUR);
    std::fs::hard_link(&kept, job.join("claimed/kept")).unwrap();
    last_used(&job, 2 * DAY);

    let projected = collect(state, None, Some(2 * DAY), true).unwrap();
    let outcome = collect(state, None, Some(2 * DAY), false).unwrap();

    assert!(!job.exists() && !stored.exists() && kept.exists());
    assert_eq!(outcome.removed_inputs, 1);
    assert_eq!(outcome.removed_sandboxes, 1);
    assert_eq!(outcome.removed_bytes, 16 + 40 + 50);
    assert_eq!(projected, outcome, "a dry run counts the same");
}

#[cfg(unix)]
#[test]
fn inputs_that_cannot_all_be_listed_have_no_size_but_are_still_collected() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    input(state, "aa-listed", 10, HOUR);
    let hidden = input(state, "bb-hidden", 10, 3 * DAY);
    let shard = hidden.parent().unwrap();
    std::fs::set_permissions(shard, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(shard).is_ok() {
        // Running as root, which reads it regardless.
        std::fs::set_permissions(shard, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let measured = stats(state);
    let projected = collect(state, Some(0), None, true);
    let collected = collect(state, Some(0), None, false);
    std::fs::set_permissions(shard, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(measured, None, "a part is not reported as the whole");
    let projected = projected.unwrap();
    assert_eq!(
        (projected.removed_inputs, projected.unlisted),
        (1, 1),
        "a dry run projects what it can list, and says what it could not"
    );
    let collected = collected.unwrap();
    assert_eq!(
        (collected.removed_inputs, collected.unlisted),
        (1, 1),
        "a collection still removes what it can list"
    );
    assert!(hidden.exists());
}

#[cfg(unix)]
#[test]
fn accounts_sharing_a_cache_can_all_take_the_lock_and_read_the_stamp() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    input(state, "aa-input", 10, HOUR);
    let lock = lock(state, false).unwrap();
    collect(state, None, Some(DAY), false).unwrap();
    drop(lock);

    // What any file created under this process's umask gets.
    let reference = state.join("reference");
    std::fs::write(&reference, b"").unwrap();
    let shared = std::fs::metadata(&reference).unwrap().permissions().mode() & 0o777;
    for name in [LOCK, PRUNED] {
        let mode = std::fs::metadata(state.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, shared, "{name} follows the umask");
    }
}

#[test]
fn a_sandbox_a_compilation_still_holds_stays_however_old() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let running = sandbox(state, "job-running-for-days", 3 * DAY);
    let held = hold(&running).unwrap();
    last_used(&running, 3 * DAY);
    let ended = sandbox(state, "job-ended", 3 * DAY);
    drop(hold(&ended).unwrap());
    last_used(&ended, 3 * DAY);

    let outcome = collect(state, None, Some(INPUT_RETENTION), false).unwrap();

    assert!(running.exists(), "its compilation is still running");
    assert!(!ended.exists(), "its compilation let go");
    assert_eq!(outcome.removed_sandboxes, 1);
    drop(held);
}

#[test]
fn a_collection_that_was_interrupted_leaves_the_next_prune_due() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    input(state, "aa-input", 100, HOUR);
    prune(state, Some(1000)).unwrap();
    record_added(state, 2000);
    assert!(prune_due(state, Some(1000)));

    // What a collection does before its walk, and nothing after.
    let _ = std::fs::remove_file(state.join(ADDED));
    let _ = std::fs::remove_file(state.join(PRUNED));

    assert!(
        prune_due(state, Some(1000)),
        "the additions it cleared are not forgotten"
    );
}

#[cfg(unix)]
#[test]
fn a_file_two_abandoned_sandboxes_share_is_counted_once_whether_dry_or_real() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    let first = sandbox(state, "job-first", 2 * DAY);
    let second = sandbox(state, "job-second", 2 * DAY);
    // An input the store already evicted, claimed by both.
    std::fs::write(first.join("shared"), [3; 64]).unwrap();
    std::fs::hard_link(first.join("shared"), second.join("shared")).unwrap();
    last_used(&first, 2 * DAY);
    last_used(&second, 2 * DAY);

    let projected = collect(state, None, Some(INPUT_RETENTION), true).unwrap();
    let outcome = collect(state, None, Some(INPUT_RETENTION), false).unwrap();

    assert_eq!(outcome.removed_sandboxes, 2);
    assert_eq!(outcome.removed_bytes, 16 + 16 + 64);
    assert_eq!(projected, outcome);
}

#[cfg(unix)]
#[test]
fn a_shard_that_links_elsewhere_is_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("state");
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("aa-precious"), [1; 10]).unwrap();
    std::fs::create_dir_all(inputs_dir(&state)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, inputs_dir(&state).join("aa")).unwrap();

    let outcome = collect(&state, Some(0), Some(Duration::ZERO), false).unwrap();

    assert!(elsewhere.join("aa-precious").exists());
    assert_eq!(outcome.removed_inputs, 0);
}

#[test]
fn a_stamp_with_no_size_leaves_the_prune_due() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path();
    input(state, "aa-input", 100, HOUR);
    // What an older server wrote: a fresh stamp and nothing in it.
    std::fs::write(state.join(PRUNED), b"").unwrap();

    assert!(prune_due(state, Some(1000)), "nothing was measured");
    assert!(
        !prune_due(state, None),
        "only the day counts with no budget"
    );
}
