//! A wrapped command holds a usage lease on its managed target directory for
//! as long as it runs, so collection cannot delete the executables a test,
//! bench, or run command is still using after Cargo has released its lock.
//!
//! On Linux these are `flock` locks, which belong to an open file description:
//! two files opened separately in one process conflict just as two processes
//! would, so most of these tests stand in for the wrapped command in-process.
//! Each test still runs in a process of its own: see [`in_own_process`].

// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use crate::config::TargetSettings;
use filetime::FileTime;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;

/// Tells a re-run of this test binary to hold a view's lease and wait.
const HOLD_VIEW_LOCK_ENV: &str = "MBX_TEST_HOLD_VIEW_LOCK";

/// Tells a re-run of this test binary that it is the process a test runs in.
const OWN_PROCESS_ENV: &str = "MBX_TEST_OWN_PROCESS";

/// The name the test harness knows a test by, from its module's
/// `module_path!()` and its function name.
///
/// `module_path!` starts with the crate's name, which the harness leaves out.
fn test_name(module: &str, test: &str) -> String {
    let module = module.split_once("::").map_or(module, |(_, rest)| rest);
    format!("{module}::{test}")
}

/// Run the rest of the calling test in a process of its own.
///
/// `flock` locks belong to the open file description, and a process that forks
/// hands the child a copy of every descriptor until it execs. The test binary
/// forks all the time -- `place` runs `git`, other tests run Cargo -- so in the
/// shared process a lease this test has just released can still be held for a
/// moment by an unrelated child, and a non-blocking reservation would find the
/// view in use. Alone in its process, the only children are this test's own,
/// and each is waited for before the next step.
///
/// `module` is the caller's `module_path!()`, so the sibling test module can
/// use this too. Returns true in that process, where the caller goes on with
/// the test, and false in the one that started it, where the caller returns.
pub(super) fn in_own_process(module: &str, test: &str) -> bool {
    if std::env::var_os(OWN_PROCESS_ENV).is_some() {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            test_name(module, test).as_str(),
            "--exact",
            "--test-threads=1",
        ])
        .env(OWN_PROCESS_ENV, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A name that matched nothing would run no test and still succeed.
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test} failed in its own process ({}):\n{stdout}\n{stderr}",
        output.status
    );
    false
}

fn lease_test_config(root: &Path, views: bool) -> Config {
    Config {
        cache_dir: root.join("cache"),
        shims_dir: root.join("cache").join("shims"),
        stats_report: None,
        ar_determinism: "auto".into(),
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
        cc: false,
        cc_store_path_specific: true,
        forward_compiler_notifications: true,
        wrap_existing_wrapper: false,
        remote: Default::default(),
        http: Default::default(),
        gc: Default::default(),
        scheduler: Default::default(),
        linker: Default::default(),
        target: TargetSettings {
            views,
            lanes: true,
            seed: false,
            root: root.join("targets"),
        },
    }
}

/// A checkout with the default target directory, ready to be managed.
fn lease_checkout(root: &Path, name: &str) -> PathBuf {
    let workspace = root.join(name);
    std::fs::create_dir_all(&workspace).unwrap();
    workspace
}

fn age_lease_view(root: &Path, workspace_root: &Path, updated_secs: u64) {
    let path = view_record_path(root, workspace_root);
    let mut record: ViewRecord = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record.updated_secs = updated_secs;
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
}

/// Place a managed target for a new checkout, give it some outputs, and date
/// its record far enough back that an age limit selects it.
///
/// No `.cargo-lock` is created anywhere: compilation has finished, so only a
/// usage lease can keep the view.
fn expired_view(root: &Path, config: &Config, name: &str) -> (PathBuf, PathBuf) {
    let workspace = lease_checkout(root, name);
    let view = place(
        config,
        &workspace,
        &workspace.join("target"),
        false,
        &ViewLease::acquire(&config.target.root, &workspace).unwrap(),
    )
    .unwrap();
    std::fs::write(view.join("artifact"), vec![0_u8; 4_096]).unwrap();
    age_lease_view(&config.target.root, &workspace, 1);
    (workspace, view)
}

/// Collect with an age limit every view set up by [`expired_view`] exceeds.
fn collect_expired(root: &Path) -> CollectionOutcome {
    collect(root, None, Some(Duration::from_secs(10)), false).unwrap()
}

/// Give a view an old Cargo layout whose executable still sits in `deps/`.
fn aged_old_layout_units(view: &Path) -> PathBuf {
    let profile = view.join("debug");
    let fingerprint = profile.join(".fingerprint/suite_issues");
    let binary = profile.join("deps/suite_issues-0123456789abcdef");
    std::fs::create_dir_all(&fingerprint).unwrap();
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    std::fs::write(fingerprint.join("lib-suite_issues"), b"fingerprint").unwrap();
    std::fs::write(&binary, b"test executable").unwrap();

    let old = FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
    );
    for path in [
        profile.as_path(),
        profile.join(".cargo-lock").as_path(),
        fingerprint.as_path(),
        fingerprint.join("lib-suite_issues").as_path(),
        binary.parent().unwrap(),
        binary.as_path(),
    ] {
        crate::filetime_compat::set_file_times(path, old, old).unwrap();
    }
    binary
}

#[test]
fn a_view_lease_keeps_units_until_command_finishes() {
    if !in_own_process(
        module_path!(),
        "a_view_lease_keeps_units_until_command_finishes",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");
    age_lease_view(&config.target.root, &workspace, now_secs());
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return;
    }
    let binary = aged_old_layout_units(&view);
    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    let preview = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        true,
    )
    .unwrap();
    assert_eq!(preview.removed_units, 0);
    assert!(binary.exists());

    let outcome = collect_expired(&config.target.root);
    assert_eq!(outcome.removed_units, 0);
    assert!(binary.exists());

    drop(lease);
    let outcome = collect_expired(&config.target.root);
    assert_eq!(outcome.removed_units, 1);
    assert!(!binary.exists());
}

/// Compilation has finished, so Cargo holds no lock in the view, but the
/// wrapped command is still running the executables it built. Collection must
/// leave the view alone until the command releases its lease.
#[test]
fn a_view_a_wrapped_command_is_still_using_is_kept() {
    if !in_own_process(
        module_path!(),
        "a_view_a_wrapped_command_is_still_using_is_kept",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");

    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();
    assert!(
        view_lock_path(&view).exists(),
        "the lease lives in a lock file beside the view's record"
    );
    assert!(is_recorded(&config.target.root, &workspace));

    let outcome = collect_expired(&config.target.root);

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("artifact").exists());
    assert!(view_record_path(&config.target.root, &workspace).exists());
    assert!(is_recorded(&config.target.root, &workspace));

    // The command has finished: nothing protects the expired view any more.
    drop(lease);
    let outcome = collect_expired(&config.target.root);

    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
    assert!(is_recorded(&config.target.root, &workspace));
}

/// A command can start after collection has chosen what to remove. The lease
/// it takes in that window must still win over the removal.
#[test]
fn a_lease_taken_after_the_selection_is_kept() {
    if !in_own_process(module_path!(), "a_lease_taken_after_the_selection_is_kept") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");

    let mut lease = None;
    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {
            // The command arrives between the selection and the removal.
            lease = Some(ViewLease::acquire(&config.target.root, &workspace).unwrap());
        },
        |_| {},
        || {},
    )
    .unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("artifact").exists());

    let lease = lease.take().expect("the command took its lease");
    drop(lease);
    let outcome = collect_expired(&config.target.root);

    assert_eq!(outcome.removed_views, 1);
    assert!(!has_outputs(&view));
}

/// A command that arrives while collection holds the view exclusively must
/// wait, and by the time it gets its lease the view has been moved out of the
/// way. It must never see a directory that is being deleted under it.
#[test]
fn a_command_arriving_during_the_removal_waits_and_finds_the_view_gone() {
    if !in_own_process(
        module_path!(),
        "a_command_arriving_during_the_removal_waits_and_finds_the_view_gone",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = expired_view(directory.path(), &config, "project");

    let mut user: Option<JoinHandle<bool>> = None;
    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {},
        |directory: &Path| {
            let (refused, was_refused) = mpsc::channel();
            let directory = directory.to_path_buf();
            user = Some(std::thread::spawn(move || {
                let file = open_view_lock(&view_lock_path(&directory)).unwrap();
                refused
                    .send(matches!(
                        file.try_lock_shared(),
                        Err(std::fs::TryLockError::WouldBlock)
                    ))
                    .unwrap();
                // Blocks until collection releases its exclusive hold.
                file.lock_shared().unwrap();
                has_outputs(&directory)
            }));
            // Let collection go on only once the command has been turned
            // away, so the removal really does overlap its arrival.
            assert!(
                was_refused.recv().unwrap(),
                "collection holds the view exclusively"
            );
        },
        || {},
    )
    .unwrap();

    let user = user.take().expect("collection reserved the selected view");
    assert!(
        !user.join().unwrap(),
        "the view was moved aside before collection released it"
    );
    assert_eq!(outcome.removed_views, 1);
    assert!(!has_outputs(&view));
}

/// Two commands can use one view at once, such as `cargo test` and
/// `cargo run` in the same checkout. The view stays until both have finished.
#[test]
fn stacked_leases_keep_a_view_until_the_last_is_released() {
    if !in_own_process(
        module_path!(),
        "stacked_leases_keep_a_view_until_the_last_is_released",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");

    let first = ViewLease::acquire(&config.target.root, &workspace).unwrap();
    let second = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    let outcome = collect_expired(&config.target.root);
    assert_eq!(outcome.kept_active_views, 1);
    assert!(view.exists());

    drop(first);
    let outcome = collect_expired(&config.target.root);
    assert_eq!(
        outcome.kept_active_views, 1,
        "the second command still runs"
    );
    assert!(view.exists());

    drop(second);
    let outcome = collect_expired(&config.target.root);
    assert_eq!(outcome.removed_views, 1);
    assert!(!has_outputs(&view));
}

/// A command that is killed never gets to release its lease itself. The
/// operating system releases it with the process, so the view does not stay
/// pinned forever, while any other command still using it stays protected.
#[test]
fn a_lease_dies_with_its_process() {
    if let Some(path) = std::env::var_os(HOLD_VIEW_LOCK_ENV) {
        // The child: hold the lease until the parent kills this process.
        let file = open_view_lock(Path::new(&path)).unwrap();
        file.lock_shared().unwrap();
        // Written through the handle rather than `println!`, which the test
        // harness captures. The leading newline keeps the marker on a line of
        // its own whatever the harness has already printed.
        let mut out = std::io::stdout();
        out.write_all(b"\nheld\n").unwrap();
        out.flush().unwrap();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        drop(file);
        return;
    }
    // After the check above: the holder inherits this process's environment.
    if !in_own_process(module_path!(), "a_lease_dies_with_its_process") {
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            test_name(module_path!(), "a_lease_dies_with_its_process").as_str(),
            "--exact",
            "--test-threads=1",
        ])
        .env(HOLD_VIEW_LOCK_ENV, view_lock_path(&view))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Wait for the child to report that it holds the lease. The harness
    // prints its own lines first.
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        if output.read_line(&mut line).unwrap() == 0 {
            let status = child.wait().unwrap();
            panic!(
                "the child exited ({status}) without taking the lease; \
                 check that the test name it was given still matches"
            );
        }
        if line.trim_end() == "held" {
            break;
        }
    }

    let outcome = collect_expired(&config.target.root);
    assert_eq!(
        outcome.kept_active_views, 1,
        "the child's lease protects the view"
    );
    assert!(view.exists());

    let mine = ViewLease::acquire(&config.target.root, &workspace).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let outcome = collect_expired(&config.target.root);
    assert_eq!(
        outcome.kept_active_views, 1,
        "the command that is still running is still protected"
    );
    assert!(view.exists());

    drop(mine);
    let outcome = collect_expired(&config.target.root);
    assert_eq!(
        outcome.removed_views, 1,
        "the killed child's lease went with it"
    );
    assert!(!has_outputs(&view));
}

/// A command that fails by panicking unwinds through its lease, and the view
/// becomes collectable again.
#[test]
fn a_panicking_thread_releases_its_lease() {
    if !in_own_process(module_path!(), "a_panicking_thread_releases_its_lease") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");

    let (held, was_held) = mpsc::channel();
    let root = config.target.root.clone();
    let checkout = workspace.clone();
    let command = std::thread::spawn(move || {
        let _lease = ViewLease::acquire(&root, &checkout).unwrap();
        held.send(()).unwrap();
        panic!("the command failed while holding its lease");
    });
    was_held.recv().unwrap();
    assert!(command.join().is_err());

    let outcome = collect_expired(&config.target.root);

    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
}

/// An explicit clean of one checkout must not delete outputs a command in that
/// checkout is still running. Once the command finishes, the clean works.
#[test]
fn remove_workspace_keeps_a_view_in_use() {
    if !in_own_process(module_path!(), "remove_workspace_keeps_a_view_in_use") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let workspace = lease_checkout(directory.path(), "project");
    let view = place(
        &config,
        &workspace,
        &workspace.join("target"),
        false,
        &ViewLease::acquire(&config.target.root, &workspace).unwrap(),
    )
    .unwrap();
    std::fs::write(view.join("artifact"), vec![0_u8; 4_096]).unwrap();
    let record = view_record_path(&config.target.root, &workspace);
    let link = workspace.join("target");

    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    assert_eq!(
        remove_workspace(&config.target.root, &workspace).unwrap(),
        RemoveOutcome::Active
    );
    assert!(view.join("artifact").exists());
    assert!(record.exists());
    assert_eq!(std::fs::read_link(&link).unwrap(), view);

    drop(lease);

    assert!(matches!(
        remove_workspace(&config.target.root, &workspace).unwrap(),
        RemoveOutcome::Removed(bytes) if bytes > 0
    ));
    assert!(!has_outputs(&view));
    assert!(!record.exists());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert_eq!(
        remove_workspace(&config.target.root, &workspace).unwrap(),
        RemoveOutcome::Missing
    );
}

/// A lease protects only its own checkout's view. Collection still frees the
/// space held by views nobody is using.
#[test]
fn unrelated_views_are_collected_while_another_is_in_use() {
    if !in_own_process(
        module_path!(),
        "unrelated_views_are_collected_while_another_is_in_use",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (busy_workspace, busy) = expired_view(directory.path(), &config, "busy");
    let (_idle_workspace, idle) = expired_view(directory.path(), &config, "idle");

    let _lease = ViewLease::acquire(&config.target.root, &busy_workspace).unwrap();
    let outcome = collect_expired(&config.target.root);

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 1);
    assert!(busy.join("artifact").exists());
    assert!(!has_outputs(&idle));
}

/// A preview must say what a real run would do. A view a command is using
/// would be kept, so the dry run reports it as kept rather than as removed,
/// and it asks without touching anything: a view that never had a lock file
/// does not get one from a preview.
#[test]
fn a_dry_run_reports_a_view_in_use_without_creating_its_lock_file() {
    if !in_own_process(
        module_path!(),
        "a_dry_run_reports_a_view_in_use_without_creating_its_lock_file",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (busy_workspace, busy) = expired_view(directory.path(), &config, "busy");
    let (_idle_workspace, idle) = expired_view(directory.path(), &config, "idle");
    // Model a view placed by a version that did not yet take leases.
    std::fs::remove_file(view_lock_path(&idle)).unwrap();

    let lease = ViewLease::acquire(&config.target.root, &busy_workspace).unwrap();
    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        true,
    )
    .unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 1, "the idle view would be removed");
    assert!(busy.exists() && idle.exists(), "a dry run removes nothing");
    assert!(
        !view_lock_path(&idle).exists(),
        "a dry run does not create a lock file for a view that had none"
    );

    drop(lease);
    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        true,
    )
    .unwrap();
    assert_eq!(outcome.kept_active_views, 0);
    assert_eq!(outcome.removed_views, 2);
}

/// The record goes while the reservation is still held. A command waiting for
/// its lease therefore finds neither the directory nor a record when it gets
/// through, and the record it writes for its fresh view is not the one
/// collection removes.
#[test]
fn a_command_waiting_on_the_removal_keeps_the_record_it_writes() {
    if !in_own_process(
        module_path!(),
        "a_command_waiting_on_the_removal_keeps_the_record_it_writes",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");
    let record = view_record_path(&config.target.root, &workspace);
    let lock = view_lock_path(&view);

    let mut waiting: Option<JoinHandle<PathBuf>> = None;
    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {},
        |_| {
            // The command arrives while collection holds the view: it waits
            // for its lease, then places the checkout as a wrapper would.
            let (root, workspace, config) = (
                config.target.root.clone(),
                workspace.clone(),
                config.clone(),
            );
            let (started, ready) = mpsc::channel();
            waiting = Some(std::thread::spawn(move || {
                started.send(()).unwrap();
                let _lease = ViewLease::acquire(&root, &workspace).unwrap();
                place(
                    &config,
                    &workspace,
                    &workspace.join("target"),
                    false,
                    &ViewLease::acquire(&config.target.root, &workspace).unwrap(),
                )
                .unwrap()
            }));
            ready.recv().unwrap();
        },
        || {
            // Between the directory and the record: the reservation is still
            // held, so the waiting command cannot have written anything yet.
            let probe = open_view_lock(&lock).unwrap();
            assert!(
                matches!(
                    probe.try_lock_shared(),
                    Err(std::fs::TryLockError::WouldBlock)
                ),
                "the record is removed under the reservation"
            );
            assert!(!record.exists() || read_view_record(&record).is_some());
        },
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 1);
    let placed = waiting.unwrap().join().unwrap();
    assert_eq!(placed, view);
    assert!(view.exists(), "the waiting command placed a fresh view");
    assert!(
        is_recorded(&config.target.root, &workspace),
        "the record the waiting command wrote survives the collection"
    );
}

/// A preview must not promise more than a real run would do. A lease a real
/// run could not check makes it keep the view, so the dry run reports that
/// view as kept too, rather than as one it would remove.
#[test]
#[cfg(unix)]
fn a_dry_run_keeps_a_view_whose_lease_it_cannot_check() {
    use std::os::unix::fs::PermissionsExt as _;
    if !in_own_process(
        module_path!(),
        "a_dry_run_keeps_a_view_whose_lease_it_cannot_check",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");
    // A lock file nobody may open. Running as root sees through the mode, in
    // which case there is nothing here to check.
    drop(ViewLease::acquire(&config.target.root, &workspace).unwrap());
    let lock = view_lock_path(&view);
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
    if open_view_lock(&lock).is_ok() {
        return;
    }

    let preview = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(10)),
        true,
    )
    .unwrap();
    let real = collect_expired(&config.target.root);

    assert_eq!(preview.kept_active_views, 1);
    assert_eq!(preview.removed_views, 0);
    assert_eq!(real.kept_active_views, 1, "the real run keeps it too");
    assert!(view.exists());
}

/// A retired directory whose files could not all be deleted is still partly
/// on the disk. The view is gone from the path a build can reach, but what is
/// still there is reported as remaining rather than freed, until the next
/// collection finishes the job. Each file is credited as it goes, so what
/// the first collection freed is not credited again by the second.
#[test]
#[cfg(unix)]
fn a_deletion_that_fails_after_the_rename_keeps_its_bytes_in_the_total() {
    use std::os::unix::fs::PermissionsExt as _;
    if !in_own_process(
        module_path!(),
        "a_deletion_that_fails_after_the_rename_keeps_its_bytes_in_the_total",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = expired_view(directory.path(), &config, "project");
    // A directory nothing can list cannot be emptied, so removing the tree
    // fails once the rename has succeeded. It sits in a profile's output
    // directory, which the search for Cargo's locks does not enter, and the
    // byte count skips what it cannot read: only the deletion is affected.
    std::fs::create_dir_all(view.join("debug/deps")).unwrap();
    std::fs::write(view.join("debug/.cargo-lock"), b"").unwrap();
    let sealed = view.join("debug/deps/sealed");
    std::fs::create_dir(&sealed).unwrap();
    std::fs::write(sealed.join("inside"), b"x").unwrap();
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
    // The fixture represents old outputs, including the directories just
    // created above; recent Cargo directory writes now count as use.
    for path in [view.join("debug"), view.join("debug/deps")] {
        filetime::set_file_mtime(path, FileTime::from_unix_time(1, 0)).unwrap();
    }
    let unseal = |root: &Path| {
        for entry in std::fs::read_dir(views_root(root)).unwrap().flatten() {
            let sealed = entry.path().join("debug/deps/sealed");
            if sealed.exists() {
                let _ = std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755));
            }
        }
    };

    let outcome = collect_expired(&config.target.root);
    let aside = std::fs::read_dir(views_root(&config.target.root))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains(REMOVAL_SUFFIX))
        });
    // What the failed deletion left, measured the way collection measures.
    let left = aside.as_deref().map_or(0, tree_bytes);
    unseal(&config.target.root);
    let Some(aside) = aside else {
        // Running as root: the deletion went through, so there is nothing to
        // account for here.
        assert!(!has_outputs(&view));
        return;
    };

    assert!(!has_outputs(&view), "the view is gone from its path");
    assert!(aside.exists(), "what could not be deleted is still aside");
    assert_eq!(outcome.removed_views, 1);
    // Deletion may have freed some files before it failed; whichever way it
    // went, every byte is either freed or remaining, and what remains is what
    // is still on the disk.
    assert_eq!(outcome.remaining_bytes, left);
    assert_eq!(outcome.removed_bytes + outcome.remaining_bytes, 4_096);
    assert_eq!(outcome.released_bytes, outcome.removed_bytes);

    // The next collection finishes the job, crediting only what survived:
    // nothing the first one freed is counted again.
    let survivors = tree_bytes(&aside);
    let next = collect_expired(&config.target.root);
    assert!(!aside.exists());
    assert_eq!(next.removed_bytes, survivors);
    assert_eq!(next.remaining_bytes, 0);
}

/// A separate process either holds or probes a lock and reports before waiting
/// for its parent. The timeout bounds failures without guessing scheduling.
struct LockProcess {
    child: std::process::Child,
    held: bool,
}

impl LockProcess {
    fn start(path: &Path, mode: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "target::lease_tests::replacement_lock_process",
                "--exact",
                "--nocapture",
            ])
            .env("MBX_TEST_REPLACEMENT_LOCK", path)
            .env("MBX_TEST_REPLACEMENT_MODE", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if line == "held" || line == "busy" {
                    let _ = send.send(line == "held");
                    return;
                }
            }
        });
        let held = match receive.recv_timeout(Duration::from_secs(15)) {
            Ok(held) => held,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("lock helper did not report: {error}");
            }
        };
        Self { child, held }
    }
}

impl Drop for LockProcess {
    fn drop(&mut self) {
        // Kill also bounds cleanup if the helper stops responding.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn replacement_lock_process() {
    let Some(path) = std::env::var_os("MBX_TEST_REPLACEMENT_LOCK") else {
        return;
    };
    let mode = std::env::var("MBX_TEST_REPLACEMENT_MODE").unwrap();
    let file = open_view_lock(Path::new(&path)).unwrap();
    let held = if mode == "shared" {
        file.try_lock_shared().is_ok()
    } else {
        file.try_lock().is_ok()
    };
    let mut output = std::io::stdout();
    output
        .write_all(if held { b"\nheld\n" } else { b"\nbusy\n" })
        .unwrap();
    output.flush().unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    drop(file);
}

#[test]
fn replacement_respects_a_reserved_missing_old_view() {
    if !in_own_process(
        module_path!(),
        "replacement_respects_a_reserved_missing_old_view",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let first = lease_test_config(&directory.path().join("first"), true);
    let second = lease_test_config(&directory.path().join("second"), true);
    let workspace = lease_checkout(directory.path(), "project");
    let old = view_dir(&first.target.root, &workspace);
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    record_view(&first.target.root, &workspace).unwrap();
    symlink_dir(&old, &workspace.join("target")).unwrap();
    // The record still identifies a missing view under the previous root.
    let holder = LockProcess::start(&view_lock_path(&old), "exclusive");
    assert!(holder.held);
    let lease = ViewLease::acquire(&second.target.root, &workspace).unwrap();
    assert!(
        place(
            &second,
            &workspace,
            &workspace.join("target"),
            false,
            &lease
        )
        .is_none()
    );
    assert_eq!(std::fs::read_link(workspace.join("target")).unwrap(), old);
    assert!(!view_dir(&second.target.root, &workspace).exists());
}

#[test]
fn replacement_keeps_reservation_after_releasing_cargo_locks() {
    if !in_own_process(
        module_path!(),
        "replacement_keeps_reservation_after_releasing_cargo_locks",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let first = lease_test_config(&directory.path().join("first"), true);
    let second = lease_test_config(&directory.path().join("second"), true);
    let workspace = lease_checkout(directory.path(), "project");
    let old = place(
        &first,
        &workspace,
        &workspace.join("target"),
        false,
        &ViewLease::acquire(&first.target.root, &workspace).unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(old.join("debug")).unwrap();
    let cargo = old.join("debug/.cargo-lock");
    std::fs::write(&cargo, b"").unwrap();
    let lease = ViewLease::acquire(&second.target.root, &workspace).unwrap();
    let new = place_with(
        &second,
        &workspace,
        &workspace.join("target"),
        false,
        &lease,
        || {
            assert!(
                !LockProcess::start(&view_lock_path(&old), "exclusive").held,
                "the old reservation must survive until prepare_view finishes"
            );
            assert!(
                LockProcess::start(&cargo, "exclusive").held,
                "Cargo's lock must be released before a Windows rename"
            );
            assert!(!remove_dangling_link(&first.target.root, &workspace).unwrap());
            assert_eq!(
                std::fs::read_link(workspace.join("target")).unwrap(),
                view_dir(&second.target.root, &workspace)
            );
        },
    )
    .unwrap();
    assert!(new.exists());
    assert!(LockProcess::start(&view_lock_path(&old), "exclusive").held);
}

#[test]
fn replacement_of_a_missing_view_keeps_the_old_reservation() {
    if !in_own_process(
        module_path!(),
        "replacement_of_a_missing_view_keeps_the_old_reservation",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let first = lease_test_config(&directory.path().join("first"), true);
    let second = lease_test_config(&directory.path().join("second"), true);
    let workspace = lease_checkout(directory.path(), "project");
    let old = view_dir(&first.target.root, &workspace);
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    record_view(&first.target.root, &workspace).unwrap();
    symlink_dir(&old, &workspace.join("target")).unwrap();
    let lease = ViewLease::acquire(&second.target.root, &workspace).unwrap();
    place_with(
        &second,
        &workspace,
        &workspace.join("target"),
        false,
        &lease,
        || {
            assert!(!LockProcess::start(&view_lock_path(&old), "exclusive").held);
            assert!(!remove_dangling_link(&first.target.root, &workspace).unwrap());
            assert_eq!(
                std::fs::read_link(workspace.join("target")).unwrap(),
                view_dir(&second.target.root, &workspace)
            );
        },
    )
    .unwrap();
}

#[test]
fn wholesale_reservation_refuses_a_command_using_the_target() {
    if !in_own_process(
        module_path!(),
        "wholesale_reservation_refuses_a_command_using_the_target",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let workspace = lease_checkout(directory.path(), "project");
    let view = view_dir(&config.target.root, &workspace);
    let holder = LockProcess::start(&view_lock_path(&view), "shared");
    assert!(holder.held);
    assert!(
        ViewLease::reserve(&config.target.root, &workspace)
            .unwrap()
            .is_none()
    );
    drop(holder);
    assert!(
        ViewLease::reserve(&config.target.root, &workspace)
            .unwrap()
            .is_some()
    );
}

#[test]
fn adoption_keeps_the_callers_lease_until_the_command_finishes() {
    if !in_own_process(
        module_path!(),
        "adoption_keeps_the_callers_lease_until_the_command_finishes",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let workspace = lease_checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"outputs").unwrap();
    let lease = ViewLease::reserve(&config.target.root, &workspace)
        .unwrap()
        .unwrap();

    let outcome = adopt_existing(&config, &workspace, &target, false, &lease).unwrap();
    let view = outcome.managed.unwrap();
    assert_eq!(std::fs::read(view.join("artifact")).unwrap(), b"outputs");
    assert_eq!(
        remove_workspace(&config.target.root, &workspace).unwrap(),
        RemoveOutcome::Active,
        "adoption must leave the command's lease held"
    );
    assert!(view.join("artifact").is_file());

    drop(lease);
    assert!(
        ViewLease::reserve(&config.target.root, &workspace)
            .unwrap()
            .is_some()
    );
}

#[test]
fn adoption_reservation_protects_the_record_and_move() {
    if !in_own_process(
        module_path!(),
        "adoption_reservation_protects_the_record_and_move",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let workspace = lease_checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"outputs").unwrap();
    let lease = ViewLease::reserve(&config.target.root, &workspace)
        .unwrap()
        .unwrap();
    let view = view_dir(&config.target.root, &workspace);
    let outcome = adopt_existing_with(
        &config,
        &workspace,
        &target,
        false,
        || {
            assert!(!LockProcess::start(&view_lock_path(&view), "exclusive").held);
            assert_eq!(
                remove_workspace(&config.target.root, &workspace).unwrap(),
                RemoveOutcome::Active
            );
            let placed = place(&config, &workspace, &target, false, &lease);
            assert!(!remove_dangling_link(&config.target.root, &workspace).unwrap());
            assert_eq!(
                remove_workspace(&config.target.root, &workspace).unwrap(),
                RemoveOutcome::Active
            );
            assert_eq!(std::fs::read_link(&target).unwrap(), view);
            placed
        },
        &lease,
    )
    .unwrap();
    assert_eq!(outcome.managed, Some(view.clone()));
    assert_eq!(std::fs::read(view.join("artifact")).unwrap(), b"outputs");
}

#[test]
fn link_view_accepts_a_concurrently_created_matching_link() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = lease_checkout(directory.path(), "project");
    let managed = view_dir(&directory.path().join("targets"), &workspace);
    let target = workspace.join("target");
    let outcome = link_view_with(&target, &managed, &workspace, || {
        symlink_dir(&managed, &target).unwrap();
    })
    .unwrap();
    assert!(matches!(outcome, Link::Existing));
    assert_eq!(std::fs::read_link(&target).unwrap(), managed);
}

#[test]
fn restore_reservation_protects_placement_and_workspace_state() {
    if !in_own_process(
        module_path!(),
        "restore_reservation_protects_placement_and_workspace_state",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let workspace = lease_checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"restored outputs").unwrap();
    let store = config.store_dir();
    std::fs::create_dir_all(&store).unwrap();
    let additions = crate::workspace_state::capture(
        &store,
        &[mbx_cache_store::WorkspaceTarget {
            workspace_root: workspace.clone(),
            target_dir: target.clone(),
        }],
    )
    .unwrap();
    std::fs::remove_dir_all(&target).unwrap();
    let lease = ViewLease::reserve(&config.target.root, &workspace)
        .unwrap()
        .unwrap();
    let view = view_dir(&config.target.root, &workspace);
    let restored = crate::workspace_state::restore_with(
        &config,
        &store,
        &additions.attachments[crate::workspace_state::ATTACHMENT],
        &workspace,
        &target,
        false,
        &lease,
        || {
            assert!(!LockProcess::start(&view_lock_path(&view), "exclusive").held);
            // Placement has made the link and empty view. Even a missing view
            // at this point must not let a dangling-link cleaner remove it.
            std::fs::remove_dir(&view).unwrap();
            assert!(!remove_dangling_link(&config.target.root, &workspace).unwrap());
            assert_eq!(
                remove_workspace(&config.target.root, &workspace).unwrap(),
                RemoveOutcome::Active
            );
            assert_eq!(std::fs::read_link(&target).unwrap(), view);
        },
    )
    .unwrap();
    assert!(restored.is_some());
    assert_eq!(
        std::fs::read(view.join("artifact")).unwrap(),
        b"restored outputs"
    );
}

#[test]
#[cfg(unix)]
fn dropping_a_lease_unlocks_descriptors_that_share_its_open_file() {
    if !in_own_process(
        module_path!(),
        "dropping_a_lease_unlocks_descriptors_that_share_its_open_file",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let workspace = lease_checkout(directory.path(), "workspace");
    let lease = ViewLease::acquire(&root, &workspace).unwrap();
    // A duplicate refers to the same open file description as an inherited fd.
    let inherited = lease._file.try_clone().unwrap();
    assert!(ViewLease::reserve(&root, &workspace).unwrap().is_none());
    drop(lease);
    assert!(
        ViewLease::reserve(&root, &workspace).unwrap().is_some(),
        "dropping the command's lease must unlock even while another descriptor lives"
    );
    drop(inherited);
}

/// Copy `sleep` into `view` and start it there, the way a benchmark harness
/// runs `target/debug/app` with no mbx command around it: no lease, and no
/// Cargo lock once the build is over.
///
/// The copy keeps its name, since `sleep` can be a multi-call binary that
/// reads which tool it is from how it was invoked.
#[cfg(target_os = "linux")]
fn run_from_view(view: &Path) -> Program {
    let sleep = ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .map(Path::new)
        .find(|path| path.exists())
        .expect("a sleep binary to run");
    let binary = view.join("debug/sleep");
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::copy(sleep, &binary).unwrap();
    // Not on the test's own output: `in_own_process` reads that to its end,
    // which a program left running would hold open.
    let child = Command::new(&binary)
        .arg("600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Program(child)
}

/// A program started by [`run_from_view`], stopped when dropped, so a failed
/// assertion does not leave it running.
#[cfg(target_os = "linux")]
struct Program(std::process::Child);

#[cfg(target_os = "linux")]
impl Program {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
impl Drop for Program {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A budget collection with nothing else holding the view: the checkout is
/// live and its record old, so only the budget selects it.
#[cfg(target_os = "linux")]
fn collect_to_nothing(root: &Path, programs: RunningPrograms) -> CollectionOutcome {
    collect_by(
        root,
        Some(0),
        None,
        None,
        &Precedence::default(),
        programs,
        false,
    )
    .unwrap()
}

/// The original report: a harness ran `target/debug/<bin>` for a long time,
/// a build elsewhere triggered collection, and every later run of the binary
/// failed because its target directory was gone.
#[cfg(target_os = "linux")]
#[test]
fn a_program_running_from_a_view_keeps_it_from_a_budget() {
    if !in_own_process(
        module_path!(),
        "a_program_running_from_a_view_keeps_it_from_a_budget",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = expired_view(directory.path(), &config, "project");
    let (_idle_workspace, idle) = expired_view(directory.path(), &config, "idle");
    let mut program = run_from_view(&view);

    let preview = collect_by(
        &config.target.root,
        Some(0),
        None,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        true,
    )
    .unwrap();
    let outcome = collect_to_nothing(&config.target.root, RunningPrograms::Spare);

    assert_eq!(preview.kept_active_views, 1, "{preview:?}");
    assert_eq!(outcome.kept_active_views, 1, "{outcome:?}");
    assert_eq!(outcome.removed_views, 1, "an unrelated view still goes");
    assert!(!has_outputs(&idle));
    assert!(view.join("debug/sleep").exists());
    assert!(is_recorded(&config.target.root, &workspace));

    program.stop();
    let outcome = collect_to_nothing(&config.target.root, RunningPrograms::Spare);

    assert_eq!(outcome.kept_active_views, 0, "{outcome:?}");
    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
}

/// A disk short of `gc.min_free_size` outranks a program run by hand, as it
/// outranks a target built a moment ago: the view goes, and on Linux the
/// program itself keeps running from the unlinked file.
#[cfg(target_os = "linux")]
#[test]
fn a_short_disk_collects_a_view_a_program_runs_from() {
    if !in_own_process(
        module_path!(),
        "a_short_disk_collects_a_view_a_program_runs_from",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = expired_view(directory.path(), &config, "project");
    let mut program = run_from_view(&view);

    let outcome = collect_to_nothing(&config.target.root, RunningPrograms::Ignore);

    assert_eq!(outcome.kept_active_views, 0, "{outcome:?}");
    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
    assert!(program.0.try_wait().unwrap().is_none(), "still running");
}

/// A program can use a view without running from it: a suite reading
/// fixtures it built there, or a tool holding a log open. Open is enough.
#[cfg(target_os = "linux")]
#[test]
fn a_view_with_a_file_a_program_has_open_is_kept() {
    if !in_own_process(
        module_path!(),
        "a_view_with_a_file_a_program_has_open_is_kept",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = expired_view(directory.path(), &config, "project");
    let open = std::fs::File::open(view.join("artifact")).unwrap();

    let outcome = collect_to_nothing(&config.target.root, RunningPrograms::Spare);

    assert_eq!(outcome.kept_active_views, 1, "{outcome:?}");
    assert!(view.join("artifact").exists());

    drop(open);
    let outcome = collect_to_nothing(&config.target.root, RunningPrograms::Spare);

    assert_eq!(outcome.removed_live_views, 1, "{outcome:?}");
    assert!(!has_outputs(&view));
}

/// A view that lost its record, whose contents last changed `days_ago` days
/// ago: what a collector that predates leases leaves behind.
fn unrecorded_view(root: &Path, config: &Config, name: &str, days_ago: u64) -> (PathBuf, PathBuf) {
    let (workspace, view) = expired_view(root, config, name);
    std::fs::remove_file(view_record_path(&config.target.root, &workspace)).unwrap();
    let then = FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(days_ago * 24 * 60 * 60),
    );
    let mut pending = vec![view.clone()];
    let mut all = Vec::new();
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            pending.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        all.push(path);
    }
    for path in all {
        crate::filetime_compat::set_file_mtime(&path, then).unwrap();
    }
    (workspace, view)
}

fn collect_aged(root: &Path, dry_run: bool) -> CollectionOutcome {
    collect(root, None, Some(Duration::from_secs(24 * 60 * 60)), dry_run).unwrap()
}

#[test]
fn a_view_without_a_record_is_counted() {
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_kept, _) = expired_view(directory.path(), &config, "recorded");
    let (_lost, view) = unrecorded_view(directory.path(), &config, "lost", 3);

    let stats = stats(&config.target.root).unwrap();

    assert_eq!(stats.views, 2);
    assert_eq!(stats.untracked, 1);
    assert!(stats.bytes >= 2 * 4_096, "both directories are sized");
    assert!(view.exists());
}

#[test]
fn names_that_are_not_views_are_not_counted_or_collected() {
    if !in_own_process(
        module_path!(),
        "names_that_are_not_views_are_not_counted_or_collected",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let views = views_root(&config.target.root);
    std::fs::create_dir_all(views.join("scratch")).unwrap();
    std::fs::create_dir_all(views.join(format!("{}.extra", view_key(Path::new("/x"))))).unwrap();
    std::fs::write(views.join(view_key(Path::new("/y"))), b"a file").unwrap();

    assert_eq!(stats(&config.target.root).unwrap().untracked, 0);
    let outcome = collect(&config.target.root, Some(0), None, false).unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert!(views.join("scratch").is_dir());
}

#[test]
fn an_old_view_without_a_record_is_collected_by_an_age_limit() {
    if !in_own_process(
        module_path!(),
        "an_old_view_without_a_record_is_collected_by_an_age_limit",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);

    // No limit, no collection: the same as for a checkout that is still there.
    let outcome = collect(&config.target.root, None, None, false).unwrap();
    assert_eq!(outcome.removed_views, 0);
    assert!(view.exists());

    // A preview reports it and changes nothing.
    let outcome = collect_aged(&config.target.root, true);
    assert_eq!(outcome.removed_untracked_views, 1);
    assert!(view.join("artifact").exists());

    let outcome = collect_aged(&config.target.root, false);
    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.removed_untracked_views, 1);
    assert_eq!(outcome.removed_live_views, 0);
    assert!(!has_outputs(&view));
    assert_eq!(stats(&config.target.root).unwrap().untracked, 0);
}

#[test]
fn a_view_without_a_record_is_collected_by_a_budget() {
    if !in_own_process(
        module_path!(),
        "a_view_without_a_record_is_collected_by_a_budget",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 0);

    let outcome = collect(&config.target.root, Some(0), None, false).unwrap();

    assert_eq!(outcome.removed_untracked_views, 1);
    assert!(!has_outputs(&view));
}

#[test]
fn a_view_without_a_record_that_changed_recently_is_kept() {
    if !in_own_process(
        module_path!(),
        "a_view_without_a_record_that_changed_recently_is_kept",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);
    // One file written an hour ago is all the evidence a build needs to leave.
    std::fs::write(view.join("fresh"), b"new").unwrap();

    let outcome = collect_aged(&config.target.root, false);

    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("fresh").exists());
}

#[test]
fn a_view_without_a_record_under_a_lease_is_kept() {
    if !in_own_process(
        module_path!(),
        "a_view_without_a_record_under_a_lease_is_kept",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);
    let held = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    let outcome = collect_aged(&config.target.root, false);

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("artifact").exists());

    drop(held);
    let outcome = collect_aged(&config.target.root, false);
    assert_eq!(outcome.removed_untracked_views, 1);
    assert!(!has_outputs(&view));
}

/// A build placing the checkout while collection holds the reservation can
/// only be one that took no lease. Its record must survive with its directory.
#[test]
fn a_record_written_during_the_removal_keeps_the_directory() {
    if !in_own_process(
        module_path!(),
        "a_record_written_during_the_removal_keeps_the_directory",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);

    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::from_secs(24 * 60 * 60)),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {},
        |_| record_view(&config.target.root, &workspace).unwrap(),
        || {},
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.kept_active_views, 1);
    assert!(view.join("artifact").exists());
    assert!(view_record_path(&config.target.root, &workspace).exists());
}

/// A build that took no lease can write to the directory after its age was
/// read and finish before the reservation. Its outputs must not go on the
/// strength of the old age.
#[test]
fn a_view_without_a_record_written_after_selection_is_kept() {
    if !in_own_process(
        module_path!(),
        "a_view_without_a_record_written_after_selection_is_kept",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);

    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::from_secs(24 * 60 * 60)),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {},
        |directory: &Path| std::fs::write(directory.join("late"), b"built").unwrap(),
        || {},
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.kept_active_views, 1);
    assert!(view.join("late").exists());
}

/// Taking and releasing Cargo's lock rewrites its file, which must not be
/// read as a build's change when deciding whether the directory is old.
#[test]
fn an_old_view_without_a_record_holding_a_cargo_lock_file_is_collected() {
    if !in_own_process(
        module_path!(),
        "an_old_view_without_a_record_holding_a_cargo_lock_file_is_collected",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 3);
    let lock = view.join("debug/.cargo-lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, b"").unwrap();
    let then = FileTime::from_system_time(
        std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
    );
    for path in [lock.parent().unwrap(), lock.as_path(), view.as_path()] {
        crate::filetime_compat::set_file_mtime(path, then).unwrap();
    }

    let outcome = collect_aged(&config.target.root, false);

    assert_eq!(outcome.removed_untracked_views, 1, "{outcome:?}");
    assert!(!has_outputs(&view));
}

/// The sweep's clock is read before the walk, so a write that lands after it
/// has a time past `now`. It must still count as a change.
#[test]
fn a_write_past_the_sweeps_clock_keeps_a_view_without_a_record() {
    if !in_own_process(
        module_path!(),
        "a_write_past_the_sweeps_clock_keeps_a_view_without_a_record",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = lease_test_config(directory.path(), true);
    let (_workspace, view) = unrecorded_view(directory.path(), &config, "lost", 0);

    let outcome = collect_with(
        &config.target.root,
        Some(0),
        None,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs().saturating_sub(100),
        |_| {},
        |_| {},
        || {},
        |directory: &Path| {
            let late = directory.join("late");
            std::fs::write(&late, b"built").unwrap();
            let after =
                FileTime::from_system_time(std::time::SystemTime::now() + Duration::from_secs(50));
            crate::filetime_compat::set_file_mtime(&late, after).unwrap();
        },
        || {},
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("late").exists());
}

// Collection may leave an empty placeholder; old outputs must be gone.
fn has_outputs(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

#[test]
fn unused_lock_files_are_pruned_but_not_those_still_wanted() {
    if !in_own_process(
        module_path!(),
        "unused_lock_files_are_pruned_but_not_those_still_wanted",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let views = views_root(root.path());
    std::fs::create_dir_all(&views).unwrap();
    let name = |tag: &str| tag.repeat(64);
    let lock = |tag: &str| views.join(format!("{}.lock", name(tag)));
    for tag in ["a", "b", "c", "d"] {
        std::fs::write(lock(tag), b"").unwrap();
    }
    // `b` still has its directory, `c` its record, and `d` is in use.
    std::fs::create_dir(views.join(name("b"))).unwrap();
    std::fs::write(views.join(format!("{}.json", name("c"))), b"{}").unwrap();
    let held = ViewLease::share(&lock("d")).unwrap();

    prune_unused_locks(root.path());

    assert!(!lock("a").exists());
    assert!(lock("b").exists());
    assert!(lock("c").exists());
    assert!(lock("d").exists());
    drop(held);
}

#[test]
fn a_lock_file_opened_but_not_yet_locked_survives_pruning() {
    if !in_own_process(
        module_path!(),
        "a_lock_file_opened_but_not_yet_locked_survives_pruning",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let workspace = Path::new("/workspace/gone");
    let lock = view_lock_path(&view_dir(root.path(), workspace));

    // A command has opened the file and not locked it yet.
    let opened = open_gated_lock(&lock, true).unwrap().unwrap();
    prune_unused_locks(root.path());
    assert!(lock.exists(), "a file opened for locking must stay");
    let locked = opened.file.try_lock_shared();
    let file = opened.finish();
    locked.unwrap();
    let lease = ViewLease { _file: file };
    #[cfg(unix)]
    assert!(lease.is_at(&lock));
    drop(lease);

    // Once it is released, the unused file goes and a rebuild makes a new one.
    prune_unused_locks(root.path());
    assert!(!lock.exists());
    let lease = ViewLease::acquire(root.path(), workspace).unwrap();
    assert!(lock.exists());
    drop(lease);
}

#[test]
fn a_reservation_does_not_wait_for_a_pruning_sweep() {
    if !in_own_process(
        module_path!(),
        "a_reservation_does_not_wait_for_a_pruning_sweep",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let workspace = Path::new("/workspace/busy");
    let directory = view_dir(root.path(), workspace);
    std::fs::create_dir_all(views_root(root.path())).unwrap();
    let gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(views_root(root.path()).join(COORDINATION))
        .unwrap();
    gate.lock().unwrap();

    assert!(try_reserve_view(&directory).is_none());

    gate.unlock().unwrap();
    assert!(try_reserve_view(&directory).is_some());
}
