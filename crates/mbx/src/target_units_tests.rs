// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use filetime::FileTime;
use std::collections::HashSet;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A moment before any test ran: a directory's creation time cannot be set,
/// and the rules read the earlier of that and the write time a test gives it.
fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// Write `files` below `directory`, then date every file and directory in it
/// `age` before [`now`], as a build that last read them then would leave them.
fn unit(directory: &Path, files: &[&str], age: Duration) {
    for file in files {
        let path = directory.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, file.as_bytes()).unwrap();
    }
    date(directory, FileTime::from_system_time(now() - age));
}

/// Date `directory` and every file and directory below it `time`.
fn date(directory: &Path, time: FileTime) {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
            crate::filetime_compat::set_file_times(entry.path(), time, time).unwrap();
        }
        crate::filetime_compat::set_file_times(&next, time, time).unwrap();
    }
}

/// [`super::prune`] with a ledger that measured `view` first, as collection's
/// does.
fn prune(view: &Path, max_age: Duration, now: SystemTime, dry_run: bool) -> UnitOutcome {
    prune_with(view, age_limit(max_age), now, dry_run)
}

fn prune_with(view: &Path, limits: UnitLimits, now: SystemTime, dry_run: bool) -> UnitOutcome {
    let mut ledger = Ledger::default();
    ledger.measure(view, &HashSet::new());
    super::prune(&profiles(view), limits, None, now, dry_run, &mut ledger)
}

fn age_limit(max_age: Duration) -> UnitLimits {
    UnitLimits {
        max_age: Some(max_age),
        max_executable_builds: None,
    }
}

fn profile(view: &Path) -> PathBuf {
    let profile = view.join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    profile
}

const NEW_UNIT: &[&str] = &[
    "fingerprint/lib-widget",
    "fingerprint/lib-widget.json",
    "out/libwidget-0123456789abcdef.rlib",
];

#[test]
fn removes_the_units_no_build_used_within_the_age_limit() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let stale = profile.join("build/widget/0123456789abcdef");
    let fresh = profile.join("build/widget/fedcba9876543210");
    let lonely = profile.join("build/gadget/0123456789abcdef");
    unit(&stale, NEW_UNIT, 40 * DAY);
    unit(&fresh, NEW_UNIT, 2 * DAY);
    unit(&lonely, NEW_UNIT, 40 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 2);
    assert!(outcome.removal.release.logical > 0);
    assert!(!stale.exists());
    assert!(fresh.join("out/libwidget-0123456789abcdef.rlib").is_file());
    assert!(
        !profile.join("build/gadget").exists(),
        "a package directory with no units left is removed"
    );
    assert!(
        std::fs::read_dir(&profile)
            .unwrap()
            .flatten()
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .starts_with(REMOVAL_PREFIX)),
        "nothing is left moved aside"
    );
}

#[test]
fn a_read_of_the_fingerprint_keeps_an_old_unit() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let used = profile.join("build/widget/0123456789abcdef");
    unit(&used, NEW_UNIT, 40 * DAY);
    // A fresh build reads the hash and writes nothing.
    crate::filetime_compat::set_file_atime(
        used.join("fingerprint/lib-widget"),
        FileTime::from_system_time(now() - DAY),
    )
    .unwrap();

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome, UnitOutcome::default());
    assert!(used.join("out/libwidget-0123456789abcdef.rlib").is_file());
}

#[test]
fn the_age_limit_allows_a_day_for_relatime() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let unit_directory = profile.join("build/widget/0123456789abcdef");
    unit(&unit_directory, NEW_UNIT, 30 * DAY + DAY / 2);

    assert_eq!(prune(view.path(), 30 * DAY, now(), false).removed_units, 0);
    assert!(unit_directory.exists());
}

#[test]
fn retires_an_unused_pre_1_100_layout_whole() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    unit(
        &profile.join(".fingerprint/widget-0123456789abcdef"),
        &["lib-widget", "lib-widget.json"],
        40 * DAY,
    );
    unit(
        &profile.join(".fingerprint/widget-fedcba9876543210"),
        &["build-script-build-script-build"],
        40 * DAY,
    );
    unit(
        &profile.join("deps"),
        &["libwidget-0123456789abcdef.rlib"],
        40 * DAY,
    );
    unit(
        &profile.join("build/widget-fedcba9876543210"),
        &["build-script-build", "out/generated.rs"],
        40 * DAY,
    );
    let current = profile.join("build/widget/0123456789abcdef");
    unit(&current, NEW_UNIT, DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 2);
    assert!(!profile.join(".fingerprint").exists());
    assert!(!profile.join("deps").exists());
    assert!(!profile.join("build/widget-fedcba9876543210").exists());
    assert!(
        current
            .join("out/libwidget-0123456789abcdef.rlib")
            .is_file()
    );
}

#[test]
fn keeps_a_pre_1_100_layout_any_build_still_uses() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    unit(
        &profile.join(".fingerprint/widget-0123456789abcdef"),
        &["lib-widget"],
        40 * DAY,
    );
    unit(
        &profile.join(".fingerprint/gadget-fedcba9876543210"),
        &["lib-gadget"],
        DAY,
    );
    unit(
        &profile.join("deps"),
        &["libwidget-0123456789abcdef.rlib"],
        40 * DAY,
    );

    assert_eq!(
        prune(view.path(), 30 * DAY, now(), false),
        UnitOutcome::default()
    );
    assert!(
        profile
            .join("deps/libwidget-0123456789abcdef.rlib")
            .is_file()
    );
}

#[test]
fn finds_profiles_below_a_target_triple() {
    let view = tempfile::tempdir().unwrap();
    let cross = profile(&view.path().join("aarch64-unknown-linux-gnu"));
    let stale = cross.join("build/widget/0123456789abcdef");
    unit(&stale, NEW_UNIT, 40 * DAY);

    assert_eq!(prune(view.path(), 30 * DAY, now(), false).removed_units, 1);
    assert!(!stale.exists());
}

#[test]
fn a_dry_run_reports_without_removing() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let stale = profile.join("build/widget/0123456789abcdef");
    unit(&stale, NEW_UNIT, 40 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), true);

    assert_eq!(outcome.removed_units, 1);
    assert!(outcome.removal.release.logical > 0);
    assert!(stale.join("out/libwidget-0123456789abcdef.rlib").is_file());
}

#[test]
fn finishes_a_removal_an_interrupted_collection_left() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let abandoned = profile.join(format!("{REMOVAL_PREFIX}1/0"));
    unit(&abandoned, NEW_UNIT, DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert!(!profile.join(format!("{REMOVAL_PREFIX}1")).exists());
    assert!(
        outcome.removal.release.logical > 0,
        "the leftover's bytes were counted in the view's size, so they count as freed"
    );
}

#[test]
fn finishes_a_pre_1_100_layout_an_interrupted_collection_left() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // `.fingerprint/` went first; the outputs it vouched for did not follow.
    unit(
        &profile.join("deps"),
        &["libwidget-0123456789abcdef.rlib"],
        DAY,
    );
    unit(
        &profile.join("build/widget-fedcba9876543210"),
        &["build-script-build"],
        DAY,
    );
    let current = profile.join("build/widget/0123456789abcdef");
    unit(&current, NEW_UNIT, DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert!(outcome.removal.release.logical > 0);
    assert!(!profile.join("deps").exists());
    assert!(!profile.join("build/widget-fedcba9876543210").exists());
    assert!(
        current
            .join("out/libwidget-0123456789abcdef.rlib")
            .is_file()
    );
}

#[test]
fn finds_an_editors_profile_below_its_own_target_triple() {
    let view = tempfile::tempdir().unwrap();
    let nested = profile(&view.path().join("rust-analyzer/aarch64-unknown-linux-gnu"));
    let stale = nested.join("build/widget/0123456789abcdef");
    unit(&stale, NEW_UNIT, 40 * DAY);

    assert_eq!(prune(view.path(), 30 * DAY, now(), false).removed_units, 1);
    assert!(!stale.exists());
}

#[test]
fn a_directory_outside_any_profile_is_left_alone() {
    let view = tempfile::tempdir().unwrap();
    // No `.cargo-lock`: not a directory Cargo builds in.
    let stray = view.path().join("debug/build/widget/0123456789abcdef");
    unit(&stray, NEW_UNIT, 40 * DAY);

    assert_eq!(
        prune(view.path(), 30 * DAY, now(), false),
        UnitOutcome::default()
    );
    assert!(stray.exists());
}

#[cfg(unix)]
#[test]
fn a_unit_linked_from_outside_the_view_frees_nothing_on_disk() {
    let store = tempfile::tempdir().unwrap();
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let stale = profile.join("build/widget/0123456789abcdef");
    unit(&stale, NEW_UNIT, 40 * DAY);
    let output = stale.join("out/libwidget-0123456789abcdef.rlib");
    let object = store.path().join("object");
    std::fs::rename(&output, &object).unwrap();
    std::fs::hard_link(&object, &output).unwrap();
    let mut ledger = Ledger::default();
    ledger.measure(view.path(), &HashSet::new());
    let before = ledger.total();

    let outcome = super::prune(
        &profiles(view.path()),
        age_limit(30 * DAY),
        None,
        now(),
        false,
        &mut ledger,
    );

    let linked = std::fs::metadata(&object).unwrap().len();
    assert_eq!(outcome.removed_units, 1);
    assert_eq!(outcome.removal.deleted_files, NEW_UNIT.len() as u64);
    assert_eq!(outcome.removal.release.logical, before - ledger.total());
    assert_eq!(
        outcome.removal.release.physical,
        outcome.removal.release.logical - linked
    );
    assert!(object.is_file(), "the store keeps its object");
}

#[cfg(unix)]
#[test]
fn a_unit_removal_that_fails_partway_credits_only_what_went() {
    use std::os::unix::fs::PermissionsExt as _;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let stale = profile.join("build/widget/0123456789abcdef");
    unit(&stale, &[NEW_UNIT, &["out/locked/kept"]].concat(), 40 * DAY);
    let locked = stale.join("out/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut ledger = Ledger::default();
    ledger.measure(view.path(), &HashSet::new());
    let before = ledger.total();

    let outcome = super::prune(
        &profiles(view.path()),
        age_limit(30 * DAY),
        None,
        now(),
        false,
        &mut ledger,
    );

    let survivors = std::fs::read_dir(&profile)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(REMOVAL_PREFIX)
        })
        .expect("what survived stays moved aside")
        .path();
    let mut pending = vec![survivors.clone()];
    while let Some(next) = pending.pop() {
        if let Ok(listing) = std::fs::read_dir(&next) {
            for entry in listing.flatten() {
                let _ =
                    std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o755));
                pending.push(entry.path());
            }
        }
    }
    let left = crate::disk_usage::tree_bytes(&survivors);
    assert!(left > 0);
    assert_eq!(outcome.removed_units, 0, "the unit is not gone yet");
    assert_eq!(outcome.removal.release.logical, before - ledger.total());
    assert_eq!(
        ledger.total(),
        crate::disk_usage::tree_bytes(view.path()),
        "what survived is still counted"
    );
}

#[test]
fn pruning_does_not_refresh_directory_write_times() {
    for old_layout in [false, true] {
        let view = tempfile::tempdir().unwrap();
        let profile = profile(view.path());
        if old_layout {
            unit(
                &profile.join(".fingerprint/widget-0123456789abcdef"),
                &["lib-widget"],
                40 * DAY,
            );
            unit(&profile.join("deps"), &["libwidget.rlib"], 40 * DAY);
        } else {
            unit(
                &profile.join("build/widget/0123456789abcdef"),
                NEW_UNIT,
                40 * DAY,
            );
        }
        // A previous interrupted removal changes the profile too, even if
        // no ordinary units remain to prune on this pass.
        unit(
            &profile.join(format!("{REMOVAL_PREFIX}old")),
            &["leftover"],
            40 * DAY,
        );
        let time = FileTime::from_system_time(now() - 2 * DAY);
        for path in output_directories(&profile) {
            if path.is_dir() {
                filetime::set_file_mtime(&path, time).unwrap();
            }
        }
        let written = last_write(view.path()).unwrap();
        let outcome = prune(view.path(), 30 * DAY, now(), false);
        assert_eq!(outcome.removed_units, 1);
        assert_eq!(last_write(view.path()), Some(written));
        assert!(!profile.join("build/widget").exists());
        assert!(!profile.join("deps").exists());
        assert!(!profile.join(".fingerprint").exists());
        assert!(!profile.join(format!("{REMOVAL_PREFIX}old")).exists());
    }
}

#[cfg(unix)]
#[test]
fn preserving_write_times_does_not_follow_output_symlinks() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let outside = tempfile::tempdir().unwrap();
    let before = FileTime::from_unix_time(100, 0);
    let after = FileTime::from_unix_time(200, 0);
    for replace_directory in [false, true] {
        let output = profile.join("build");
        if replace_directory {
            std::fs::create_dir(&output).unwrap();
        } else {
            std::os::unix::fs::symlink(outside.path(), &output).unwrap();
        }
        filetime::set_file_mtime(outside.path(), before).unwrap();
        let preserved = PreserveWrites::new(&profile);
        if replace_directory {
            std::fs::remove_dir(&output).unwrap();
            std::os::unix::fs::symlink(outside.path(), &output).unwrap();
        }
        filetime::set_file_mtime(outside.path(), after).unwrap();
        drop(preserved);
        assert_eq!(
            FileTime::from_last_modification_time(&std::fs::metadata(outside.path()).unwrap()),
            after
        );
        std::fs::remove_file(&output).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn writes_through_an_output_symlink_do_not_count_as_view_activity() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), profile.join("incremental")).unwrap();
    let old = FileTime::from_unix_time(100, 0);
    filetime::set_file_mtime(&profile, old).unwrap();
    filetime::set_file_mtime(outside.path(), FileTime::from_unix_time(200, 0)).unwrap();
    let before = WriteTimes::read(view.path());
    assert_eq!(
        before.latest(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
    );
    filetime::set_file_mtime(outside.path(), FileTime::from_unix_time(300, 0)).unwrap();
    let after = WriteTimes::read(view.path());
    assert!(!after.changed_since(&before));
    assert_eq!(after.latest(), before.latest());
}

#[cfg(target_os = "linux")]
#[test]
fn a_noop_prune_does_not_change_directory_ctime() {
    use std::os::unix::fs::MetadataExt as _;
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let metadata = std::fs::metadata(&profile).unwrap();
    let before = (metadata.ctime(), metadata.ctime_nsec());
    // Cross the coarse kernel-clock tick too, so the old unconditional
    // timestamp write would be visible in ctime.
    std::thread::sleep(Duration::from_millis(20));
    let outcome = prune(view.path(), 30 * DAY, now(), false);
    assert_eq!(outcome.removed_units, 0);
    let metadata = std::fs::metadata(&profile).unwrap();
    assert_eq!((metadata.ctime(), metadata.ctime_nsec()), before);
}

#[test]
fn top_level_doc_writes_are_activity_without_a_locked_profile() {
    let view = tempfile::tempdir().unwrap();
    let doc = view.path().join("doc");
    std::fs::create_dir(&doc).unwrap();
    filetime::set_file_mtime(&doc, FileTime::from_unix_time(100, 0)).unwrap();
    let before = WriteTimes::read(view.path());
    filetime::set_file_mtime(&doc, FileTime::from_unix_time(200, 0)).unwrap();
    let after = WriteTimes::read(view.path());
    assert!(after.changed_since(&before));
    assert_eq!(
        after.latest(),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(200))
    );
}

const HOUR: Duration = Duration::from_secs(60 * 60);

/// The default limits: units unused for 30 days, and all but the newest build
/// of each executable.
fn superseded(keep: usize) -> UnitLimits {
    UnitLimits {
        max_age: Some(30 * DAY),
        max_executable_builds: Some(keep),
    }
}

/// A 1.100 unit at `build/<package>/<hash>` whose fingerprint is `kind`, last
/// used `age` ago, holding `output`, marked executable when `runs`.
fn executable_build(
    profile: &Path,
    package: &str,
    hash: &str,
    kind: &str,
    output: &str,
    runs: bool,
    age: Duration,
) -> PathBuf {
    let directory = profile.join("build").join(package).join(hash);
    let output = if runs && cfg!(windows) && !output.contains('.') {
        format!("{output}.exe")
    } else {
        output.to_string()
    };
    unit(
        &directory,
        &[
            &format!("fingerprint/{kind}"),
            &format!("fingerprint/{kind}.json"),
            &format!("fingerprint/dep-{kind}"),
            &format!("out/{output}"),
        ],
        age,
    );
    #[cfg(unix)]
    if runs {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            directory.join("out").join(&output),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    directory
}

fn test_binary(profile: &Path, hash: &str, age: Duration) -> PathBuf {
    executable_build(
        profile,
        "widget",
        hash,
        "test-lib-widget",
        &format!("widget-{hash}"),
        true,
        age,
    )
}

#[test]
fn removes_test_binaries_a_newer_build_replaced() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let newest = test_binary(&profile, "0000000000000001", HOUR);
    let replaced = test_binary(&profile, "0000000000000002", 3 * DAY);
    let oldest = test_binary(&profile, "0000000000000003", 10 * DAY);
    let library = profile.join("build/widget/0000000000000004");
    unit(
        &library,
        &[
            "fingerprint/lib-widget",
            "fingerprint/lib-widget.json",
            "out/libwidget-0000000000000004.rlib",
        ],
        10 * DAY,
    );

    let outcome = prune_with(view.path(), superseded(1), now(), false);

    assert_eq!(outcome.removed_units, 2);
    assert!(newest.is_dir(), "the newest build stays");
    assert!(!replaced.exists());
    assert!(!oldest.exists());
    assert!(library.is_dir(), "a library is not an executable");
}

#[test]
fn a_dry_run_reports_replaced_test_binaries_and_keeps_them() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    test_binary(&profile, "0000000000000001", HOUR);
    let replaced = test_binary(&profile, "0000000000000002", 3 * DAY);

    let outcome = prune_with(view.path(), superseded(1), now(), true);

    assert_eq!(outcome.removed_units, 1);
    assert!(outcome.removal.release.logical > 0);
    assert!(replaced.is_dir());
}

#[test]
fn a_replaced_build_used_within_a_day_stays() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let newest = test_binary(&profile, "0000000000000001", HOUR);
    // Within a day of use, plus the day relatime may leave its access time
    // behind: a checkout switching between two feature sets uses both.
    let alternate = test_binary(&profile, "0000000000000002", 40 * HOUR);

    let outcome = prune_with(view.path(), superseded(1), now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(newest.is_dir());
    assert!(alternate.is_dir());
}

#[test]
fn keeps_the_configured_number_of_builds() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let newest = test_binary(&profile, "0000000000000001", HOUR);
    let previous = test_binary(&profile, "0000000000000002", 3 * DAY);
    let oldest = test_binary(&profile, "0000000000000003", 10 * DAY);

    let outcome = prune_with(view.path(), superseded(2), now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert!(newest.is_dir());
    assert!(previous.is_dir());
    assert!(!oldest.exists());
}

#[test]
fn each_executable_keeps_its_own_newest_build() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let tests = test_binary(&profile, "0000000000000001", 10 * DAY);
    let integration = executable_build(
        &profile,
        "widget",
        "0000000000000002",
        "test-integration-test-api",
        "api-0000000000000002",
        true,
        3 * DAY,
    );
    let program = executable_build(
        &profile,
        "widget",
        "0000000000000003",
        "bin-widget",
        "widget",
        true,
        5 * DAY,
    );
    let example = executable_build(
        &profile,
        "widget",
        "0000000000000004",
        "example-demo",
        "demo",
        true,
        5 * DAY,
    );

    let outcome = prune_with(view.path(), superseded(1), now(), false);

    assert_eq!(outcome.removed_units, 0);
    for unit in [tests, integration, program, example] {
        assert!(unit.is_dir(), "{} stays", unit.display());
    }
}

#[test]
fn a_check_unit_without_an_executable_is_never_replaced() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let newest = test_binary(&profile, "0000000000000001", HOUR);
    // `cargo check --tests` writes the same fingerprint name with metadata
    // only. It is a different unit from the test binary, not an older build
    // of it.
    let checked = executable_build(
        &profile,
        "widget",
        "0000000000000002",
        "test-lib-widget",
        "libwidget-0000000000000002.rmeta",
        false,
        10 * DAY,
    );

    let outcome = prune_with(view.path(), superseded(1), now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(newest.is_dir());
    assert!(checked.is_dir());
}

#[test]
fn without_a_build_limit_replaced_executables_wait_for_the_age_limit() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    test_binary(&profile, "0000000000000001", HOUR);
    let replaced = test_binary(&profile, "0000000000000002", 10 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(replaced.is_dir());
}

#[test]
fn a_build_limit_alone_leaves_other_units_and_the_old_layout() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let library = profile.join("build/widget/0000000000000004");
    unit(&library, NEW_UNIT, 400 * DAY);
    unit(
        &profile,
        &[
            ".fingerprint/widget-0123456789abcdef/lib-widget",
            "deps/libwidget.rlib",
        ],
        400 * DAY,
    );
    test_binary(&profile, "0000000000000001", HOUR);
    let replaced = test_binary(&profile, "0000000000000002", 3 * DAY);

    let limits = UnitLimits {
        max_age: None,
        max_executable_builds: Some(1),
    };
    let outcome = prune_with(view.path(), limits, now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert!(!replaced.exists());
    assert!(library.is_dir());
    assert!(profile.join(".fingerprint").is_dir());
    assert!(profile.join("deps").is_dir());
}

/// Run Cargo itself on `project`, building into `target`, away from any
/// wrapper or target directory the test run was given.
#[cfg(unix)]
fn real_cargo(project: &Path, target: &Path, args: &[&str]) {
    real_cargo_in(project, target, args, &[]);
}

fn real_cargo_in(project: &Path, target: &Path, args: &[&str], environment: &[(&str, &str)]) {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = std::process::Command::new(cargo);
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("MBX_") || name.starts_with("CARGO_BUILD_") {
            command.env_remove(&*name);
        }
    }
    let output = command
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target)
        .envs(environment.iter().copied())
        .current_dir(project)
        .args(args)
        .args(["--offline", "--quiet"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Cargo's own output rather than files written to look like it: a test
/// binary and a program built under two feature sets, and the same tests
/// under `cargo check`, which links nothing.
#[cfg(unix)]
#[test]
fn real_cargo_builds_replaced_by_another_feature_set_are_found() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("widget");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
    )
    .unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    let lib = project.join("src/lib.rs");
    std::fs::write(&lib, "#[test]\nfn adds() { assert_eq!(1 + 1, 2); }\n").unwrap();
    let target = root.path().join("target");
    let package = target.join("debug/build/widget");
    let units = || subdirectories(&package).into_iter().collect::<HashSet<_>>();

    real_cargo(&project, &target, &["build"]);
    real_cargo(&project, &target, &["test", "--no-run"]);
    real_cargo(&project, &target, &["check", "--tests"]);
    let first = units();
    if first.is_empty() {
        // An older Cargo, whose layout keeps no unit directories.
        return;
    }
    // An edit builds the same units again in place.
    std::fs::write(&lib, "#[test]\nfn adds() { assert_eq!(2 + 2, 4); }\n").unwrap();
    real_cargo(&project, &target, &["test", "--no-run"]);
    assert_eq!(units(), first);

    let week_ago = FileTime::from_system_time(SystemTime::now() - 7 * DAY);
    for unit in &first {
        date(unit, week_ago);
    }
    real_cargo(&project, &target, &["build", "--features", "extra"]);
    real_cargo(
        &project,
        &target,
        &["test", "--no-run", "--features", "extra"],
    );
    assert!(units().len() > first.len());

    let (removed, doomed) = unused(
        &target.join("debug"),
        None,
        Some((1, SystemTime::now() - DAY)),
        None,
    );
    assert_eq!(removed, 3);
    assert!(doomed.iter().all(|unit| first.contains(unit)), "{doomed:?}");
    let mut replaced: Vec<_> = doomed.iter().map(|unit| executable_unit(unit)).collect();
    replaced.sort();
    assert_eq!(
        replaced,
        [
            Some("bin-widget".to_string()),
            Some("test-bin-widget".to_string()),
            Some("test-lib-widget".to_string()),
        ]
    );
}

/// The replaced rule dates a unit's arrival by its directory's write time,
/// which only holds while Cargo leaves that time alone when it builds the
/// unit again in place or finds it fresh.
#[cfg(unix)]
#[test]
fn real_cargo_leaves_the_arrival_time_of_a_unit_it_uses_or_builds_again() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("widget");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    std::fs::write(project.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    let lib = project.join("src/lib.rs");
    std::fs::write(&lib, "pub fn one() -> u8 { 1 }\n").unwrap();
    let target = root.path().join("target");
    let package = target.join("debug/build/widget");
    let arrivals = || {
        subdirectories(&package)
            .into_iter()
            .map(|unit| {
                let arrived = arrival(&unit).unwrap();
                (unit, arrived)
            })
            .collect::<BTreeMap<_, _>>()
    };

    real_cargo(&project, &target, &["build"]);
    real_cargo(&project, &target, &["test", "--no-run"]);
    let first = arrivals();
    if first.is_empty() || std::fs::metadata(&package).unwrap().created().is_err() {
        // An older Cargo, whose layout keeps no unit directories, or a
        // filesystem that records no creation time.
        return;
    }

    // Fresh, then built again in place after an edit.
    real_cargo(&project, &target, &["build"]);
    assert_eq!(arrivals(), first);
    std::fs::write(&lib, "pub fn one() -> u8 { 2 - 1 }\n").unwrap();
    std::fs::write(project.join("build.rs"), "fn main() { let _ = 1; }\n").unwrap();
    real_cargo(&project, &target, &["build"]);
    real_cargo(&project, &target, &["test", "--no-run"]);
    assert_eq!(arrivals(), first);
}

/// The replaced rule for incremental state counts on each unit keeping at
/// most one state, named after the crate it compiles.
#[test]
fn real_cargo_keeps_at_most_one_incremental_state_for_each_unit_that_compiles() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("widget");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    std::fs::write(project.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn one() -> u8 { 1 }\n").unwrap();
    let target = root.path().join("target");
    let profile = target.join("debug");
    for args in [&["build"][..], &["test", "--no-run"], &["check"]] {
        real_cargo_in(&project, &target, args, &[("CARGO_INCREMENTAL", "1")]);
    }
    let units = subdirectories(&profile.join("build/widget"))
        .into_iter()
        .map(|path| Unit {
            path,
            used: SystemTime::now(),
            facts: None,
            reason: None,
        })
        .collect::<Vec<_>>();
    if units.is_empty() {
        // An older Cargo, whose layout keeps no unit directories.
        return;
    }
    let compiled = compiled(units.iter());
    let mut states = BTreeMap::<String, usize>::new();
    for state in subdirectories(&profile.join("incremental")) {
        let name = state.file_name().unwrap().to_str().unwrap();
        *states
            .entry(name.rsplit_once('-').unwrap().0.to_string())
            .or_default() += 1;
    }
    // The library and the program, each built, checked and built for tests,
    // and the one build script.
    assert_eq!(
        states.keys().collect::<Vec<_>>(),
        ["build_script_build", "widget"]
    );
    for (name, states) in states {
        let live = compiled
            .iter()
            .filter(|stem| stem.ends_with(&format!("_{name}")))
            .count();
        assert!(
            states > 0 && states <= live,
            "{name}: {states} states, {live} units"
        );
    }
}

const STABLE: &str = "rustc 1.100.1 (20ddd0171 2026-11-25)";
const BETA: &str = "rustc 1.101.0-beta.3 (0a1b2c3d4 2026-11-20)";

/// What a fingerprint says about the build that made a unit.
#[derive(Clone, Copy)]
struct Build {
    /// Cargo's hash of the compiler's version, and the version itself.
    compiler: (u64, &'static str),
    features: &'static str,
    profile: u64,
}

fn build() -> Build {
    Build {
        compiler: (11, STABLE),
        features: "[]",
        profile: 7,
    }
}

/// The start of a `.rmeta` file as `version` writes it.
fn rmeta(version: &str) -> Vec<u8> {
    let mut bytes = b"rust\0\0\0\x0b".to_vec();
    bytes.extend([0, 0, 1, 2, 0, 0, 3, 4]);
    bytes.push(version.len() as u8);
    bytes.extend(version.as_bytes());
    bytes.extend(b"\0the rest of the metadata");
    bytes
}

/// A 1.100 unit as Cargo and the compiler leave it: a fingerprint naming the
/// build, and metadata whose header names the compiler. Dated `age` before
/// [`now`].
fn built(directory: &Path, kind: &str, build: Build, age: Duration) {
    let hash = directory.file_name().unwrap().to_str().unwrap();
    let fingerprint = directory.join("fingerprint");
    let out = directory.join("out");
    std::fs::create_dir_all(&fingerprint).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(fingerprint.join(kind), hash).unwrap();
    std::fs::write(
        fingerprint.join(format!("{kind}.json")),
        format!(
            r#"{{"rustc":{},"features":"{}","declared_features":"[]","target":3,"profile":{},"path":{},"deps":[],"local":[],"rustflags":[],"config":5,"compile_kind":0}}"#,
            build.compiler.0,
            build.features,
            build.profile,
            u64::from_str_radix(&hash[..8], 16).unwrap_or(1),
        ),
    )
    .unwrap();
    std::fs::write(
        out.join(format!("libwidget-{hash}.rmeta")),
        rmeta(build.compiler.1),
    )
    .unwrap();
    date(directory, FileTime::from_system_time(now() - age));
}

/// A crate's incremental state as `version` writes it, last written `age`
/// before [`now`].
fn state(profile: &Path, name: &str, version: &str, age: Duration) -> PathBuf {
    let directory = profile.join("incremental").join(name);
    let session = directory.join("s-hd2u8cmmq9-0ky5m1f-working");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(directory.join("s-hd2u8cmmq9-0ky5m1f.lock"), b"").unwrap();
    let release = version.strip_prefix("rustc ").unwrap();
    let mut header = b"RSIC\0\0".to_vec();
    header.push(release.len() as u8);
    header.extend(release.as_bytes());
    header.extend(b"the dependency graph");
    std::fs::write(session.join("dep-graph.bin"), header).unwrap();
    date(&directory, FileTime::from_system_time(now() - age));
    directory
}

fn prune_by(
    view: &Path,
    limits: UnitLimits,
    compilers: &Compilers,
    access_times: bool,
    dry_run: bool,
) -> UnitOutcome {
    let mut ledger = Ledger::default();
    ledger.measure(view, &HashSet::new());
    super::prune_by(
        &profiles(view),
        limits,
        compilers,
        Scope {
            access_times,
            managed: true,
            locked: None,
        },
        now(),
        dry_run,
        &mut ledger,
    )
}

fn count(outcome: &UnitOutcome, reason: Reason) -> u64 {
    outcome.reasons.get(&reason).map_or(0, |tally| tally.count)
}

#[test]
fn a_unit_a_newer_build_of_the_crate_replaced_goes_after_a_week() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // The lockfile moved the crate forward twice: three builds for the same
    // profile, features and compiler.
    let oldest = profile.join("build/widget/0000000000000001");
    let older = profile.join("build/widget/0000000000000002");
    let newest = profile.join("build/widget/0000000000000003");
    built(&oldest, "lib-widget", build(), 20 * DAY);
    built(&older, "lib-widget", build(), 5 * DAY);
    built(&newest, "lib-widget", build(), DAY / 24);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert_eq!(count(&outcome, Reason::Replaced), 1);
    assert!(!oldest.exists());
    assert!(
        older.exists(),
        "a branch on the older lockfile may come back within the week"
    );
    assert!(newest.exists());
}

#[test]
fn units_a_build_uses_together_replace_none_of_each_other() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // Two versions of one crate in the same lockfile, last built before a
    // holiday. Both are read by every build, so neither is newer.
    let one = profile.join("build/widget/0000000000000001");
    let two = profile.join("build/widget/0000000000000002");
    built(&one, "lib-widget", build(), 20 * DAY);
    built(&two, "lib-widget", build(), 20 * DAY - DAY / 2);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(one.exists() && two.exists());
}

/// Date the unit directory itself, as the build that first made the unit
/// `age` before [`now`] left it. Later builds read and rewrite what is inside
/// and leave this time alone.
fn arrived(directory: &Path, age: Duration) {
    let time = FileTime::from_system_time(now() - age);
    crate::filetime_compat::set_file_times(directory, time, time).unwrap();
}

#[test]
fn a_unit_that_was_there_while_another_was_in_use_does_not_replace_it() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // One lockfile, two builds of the crate with the same profile, features
    // and compiler: `cargo build` uses one every day, `cargo test` the other
    // every other week. Both were first built on the same day.
    let tested = profile.join("build/widget/0000000000000001");
    let built_daily = profile.join("build/widget/0000000000000002");
    built(&tested, "lib-widget", build(), 10 * DAY);
    built(&built_daily, "lib-widget", build(), DAY / 24);
    arrived(&tested, 25 * DAY);
    arrived(&built_daily, 25 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(tested.exists() && built_daily.exists());

    // The lockfile moves: a third build arrives after the last test run.
    let successor = profile.join("build/widget/0000000000000003");
    built(&successor, "lib-widget", build(), DAY / 24);
    arrived(&successor, 9 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(count(&outcome, Reason::Replaced), 1);
    assert!(!tested.exists(), "nothing has used it since its successor");
    assert!(built_daily.exists(), "used within the week");
    assert!(successor.exists());
}

#[test]
fn a_unit_whose_arrival_cannot_be_dated_after_the_last_use_replaces_nothing() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // The newer unit arrived at the very moment the older was last used,
    // which is no evidence that the older one was left behind.
    let older = profile.join("build/widget/0000000000000001");
    let newer = profile.join("build/widget/0000000000000002");
    built(&older, "lib-widget", build(), 20 * DAY);
    built(&newer, "lib-widget", build(), DAY / 24);
    arrived(&newer, 20 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(older.exists() && newer.exists());
}

#[test]
fn a_build_for_other_features_a_profile_or_a_compiler_replaces_nothing() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // Built ten days ago and not since: the checkout has been on a branch
    // with another feature set, on a check, and on beta.
    let kept = profile.join("build/widget/0000000000000001");
    built(&kept, "lib-widget", build(), 10 * DAY);
    let others = [
        Build {
            features: "[\\\"extra\\\"]",
            ..build()
        },
        Build {
            profile: 8,
            ..build()
        },
        Build {
            compiler: (12, BETA),
            ..build()
        },
    ];
    for (index, other) in others.into_iter().enumerate() {
        let unit = profile.join(format!("build/widget/000000000000001{index}"));
        built(&unit, "lib-widget", other, DAY / 24);
    }

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(kept.exists());
}

#[test]
fn a_fingerprint_that_cannot_be_read_is_never_replaced() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let unread = profile.join("build/widget/0000000000000001");
    let newer = profile.join("build/widget/0000000000000002");
    // The fields of some other Cargo.
    unit(&unread, NEW_UNIT, 20 * DAY);
    std::fs::write(
        unread.join("fingerprint/lib-widget.json"),
        r#"{"rustc":11,"features":"[]"}"#,
    )
    .unwrap();
    date(&unread, FileTime::from_system_time(now() - 20 * DAY));
    built(&newer, "lib-widget", build(), DAY / 24);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(unread.exists());
}

#[cfg(unix)]
#[test]
fn replaced_executables_follow_their_own_limit() {
    use std::os::unix::fs::PermissionsExt as _;
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let old = profile.join("build/widget/0000000000000001");
    let new = profile.join("build/widget/0000000000000002");
    for (unit, age) in [(&old, 20 * DAY), (&new, DAY / 24)] {
        built(unit, "bin-widget", build(), age);
        let program = unit.join("out/widget-0123456789abcdef");
        std::fs::write(&program, b"program").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        date(unit, FileTime::from_system_time(now() - age));
    }

    // No limit on builds of an executable: every one is kept for the age limit.
    let outcome = prune(view.path(), 30 * DAY, now(), false);
    assert_eq!(outcome.removed_units, 0);

    let outcome = prune_with(
        view.path(),
        UnitLimits {
            max_age: Some(30 * DAY),
            max_executable_builds: Some(1),
        },
        now(),
        false,
    );
    assert_eq!(count(&outcome, Reason::Superseded), 1);
    assert!(!old.exists() && new.exists());
}

#[test]
fn what_a_compiler_that_is_gone_built_goes_however_recently_it_was_used_before_then() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let beta = Build {
        compiler: (12, BETA),
        ..build()
    };
    let gone = profile.join("build/widget/0000000000000001");
    let gone_too = profile.join("build/gadget/0000000000000002");
    let present = profile.join("build/widget/0000000000000003");
    built(&gone, "lib-widget", beta, DAY / 24);
    built(&gone_too, "lib-gadget", beta, DAY / 24);
    // A build script's run leaves no metadata; its compiler is known from
    // the other units with the same hash.
    std::fs::remove_dir_all(gone_too.join("out")).unwrap();
    built(&present, "lib-widget", build(), DAY / 24);
    let beta_state = state(&profile, "widget-1a2b3c", BETA, DAY / 24);
    let stable_state = state(&profile, "widget-4d5e6f", STABLE, DAY / 24);

    // Access times are not needed, so this works where they are not kept.
    let outcome = prune_by(
        view.path(),
        age_limit(30 * DAY),
        &Compilers::gone([BETA]),
        false,
        false,
    );

    assert_eq!(count(&outcome, Reason::CompilerGone), 2);
    assert_eq!(count(&outcome, Reason::IncrementalCompilerGone), 1);
    assert_eq!(outcome.removed_units, 3);
    assert!(!gone.exists() && !gone_too.exists() && !beta_state.exists());
    assert!(present.exists() && stable_state.exists());
    assert!(profile.join("incremental").is_dir());
}

/// A target shared with a container: this machine's beta left two days ago,
/// and the container still builds with it.
#[test]
fn what_a_compiler_that_is_gone_built_stays_while_a_build_elsewhere_uses_it() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let beta = Build {
        compiler: (12, BETA),
        ..build()
    };
    let used_since = profile.join("build/widget/0000000000000001");
    let left = profile.join("build/gadget/0000000000000002");
    built(&used_since, "lib-widget", beta, HOUR);
    built(&left, "lib-gadget", beta, 3 * DAY);
    let written_since = state(&profile, "widget-1a2b3c", BETA, HOUR);
    let left_state = state(&profile, "gadget-4d5e6f", BETA, 3 * DAY);
    let at = |ago: Duration| {
        (now() - ago)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let compilers = Compilers::gone_since([BETA], at(2 * DAY), at(Duration::ZERO));

    for access_times in [false, true] {
        let outcome = prune_by(
            view.path(),
            age_limit(30 * DAY),
            &compilers,
            access_times,
            true,
        );
        assert_eq!(count(&outcome, Reason::CompilerGone), 1);
        assert_eq!(count(&outcome, Reason::IncrementalCompilerGone), 1);
    }
    let outcome = prune_by(view.path(), age_limit(30 * DAY), &compilers, true, false);

    assert_eq!(outcome.removed_units, 2);
    assert!(!left.exists() && !left_state.exists());
    assert!(used_since.exists() && written_since.exists());
}

/// `relatime` refreshes an access time at most once a day, so a unit still
/// in use can show a last use from before its compiler went missing for a
/// day after that.
#[test]
fn a_unit_dated_by_access_times_waits_a_day_more_for_its_compiler() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let unit = profile.join("build/widget/0000000000000001");
    built(
        &unit,
        "lib-widget",
        Build {
            compiler: (12, BETA),
            ..build()
        },
        3 * DAY,
    );
    let at = |ago: Duration| {
        (now() - ago)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let missing = |since: Duration| Compilers::gone_since([BETA], at(since), at(Duration::ZERO));
    let removed = |compilers: &Compilers, access_times: bool| {
        prune_by(
            view.path(),
            age_limit(30 * DAY),
            compilers,
            access_times,
            true,
        )
        .removed_units
    };

    assert_eq!(removed(&missing(DAY + HOUR), false), 1);
    assert_eq!(removed(&missing(DAY + HOUR), true), 0);
    assert_eq!(removed(&missing(2 * DAY), true), 1);
}

#[test]
fn a_unit_whose_compiler_cannot_be_told_is_kept() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let beta = Build {
        compiler: (12, BETA),
        ..build()
    };
    // No metadata anywhere names the compiler behind this hash.
    let unnamed = profile.join("build/widget/0000000000000001");
    built(&unnamed, "lib-widget", beta, DAY);
    std::fs::remove_dir_all(unnamed.join("out")).unwrap();
    // Two units share a hash and name different compilers.
    let mixed = Build {
        compiler: (13, BETA),
        ..build()
    };
    let one = profile.join("build/gadget/0000000000000002");
    let two = profile.join("build/gadget/0000000000000003");
    built(&one, "lib-gadget", mixed, DAY);
    built(
        &two,
        "lib-gadget",
        Build {
            compiler: (13, STABLE),
            ..mixed
        },
        DAY,
    );
    // State whose header is not the compiler's.
    let unreadable = state(&profile, "widget-1a2b3c", BETA, DAY);
    std::fs::write(
        unreadable.join("s-hd2u8cmmq9-0ky5m1f-working/dep-graph.bin"),
        b"not a header",
    )
    .unwrap();
    date(&unreadable, FileTime::from_system_time(now() - DAY));

    let outcome = prune_by(
        view.path(),
        age_limit(30 * DAY),
        &Compilers::gone([BETA]),
        true,
        false,
    );

    assert_eq!(outcome.removed_units, 0);
    assert!(unnamed.exists() && one.exists() && two.exists() && unreadable.exists());
}

#[test]
fn no_compiler_is_judged_when_no_limit_is_set() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let unit = profile.join("build/widget/0000000000000001");
    built(
        &unit,
        "lib-widget",
        Build {
            compiler: (12, BETA),
            ..build()
        },
        DAY,
    );

    let outcome = prune_by(
        view.path(),
        UnitLimits::default(),
        &Compilers::gone([BETA]),
        true,
        false,
    );

    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
}

#[test]
fn the_old_layout_goes_whole_once_every_compiler_that_built_it_is_gone() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let old_unit = |name: &str, hash: &str, compiler: (u64, &str)| {
        let fingerprint = profile.join(format!(".fingerprint/{name}-{hash}"));
        std::fs::create_dir_all(&fingerprint).unwrap();
        std::fs::write(
            fingerprint.join(format!("lib-{name}.json")),
            format!(
                r#"{{"rustc":{},"features":"[]","declared_features":"[]","target":3,"profile":7,"path":1,"deps":[],"local":[],"rustflags":[],"config":5,"compile_kind":0}}"#,
                compiler.0
            ),
        )
        .unwrap();
        date(&fingerprint, FileTime::from_system_time(now() - DAY));
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        std::fs::write(
            profile.join(format!("deps/lib{name}-{hash}.rmeta")),
            rmeta(compiler.1),
        )
        .unwrap();
    };
    old_unit("widget", "0123456789abcdef", (12, BETA));
    old_unit("gadget", "fedcba9876543210", (11, STABLE));
    let limits = age_limit(30 * DAY);

    // One unit's compiler is still installed, and `deps/` is shared.
    let outcome = prune_by(view.path(), limits, &Compilers::gone([BETA]), true, false);
    assert_eq!(outcome.removed_units, 0);
    assert!(profile.join("deps").exists());

    let outcome = prune_by(
        view.path(),
        limits,
        &Compilers::gone([BETA, STABLE]),
        true,
        false,
    );
    assert_eq!(outcome.removed_units, 2);
    assert_eq!(count(&outcome, Reason::CompilerGone), 2);
    assert!(!profile.join(".fingerprint").exists());
    assert!(!profile.join("deps").exists());
}

#[test]
fn incremental_state_goes_when_stale_or_left_behind() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // Not written for longer than the age limit.
    let stale = state(&profile, "gadget-000001", STABLE, 40 * DAY);
    // The crate's version was bumped ten days ago, and its builds have
    // written state under a new name since.
    let left_behind = state(&profile, "widget-000001", STABLE, 10 * DAY);
    let current = state(&profile, "widget-000002", STABLE, DAY / 24);
    // Another compiler's state for the same crate is another build.
    let other_compiler = state(&profile, "widget-000003", BETA, 10 * DAY);
    // A crate nobody has edited: nothing newer exists to replace its state.
    let quiet = state(&profile, "doodad-000001", STABLE, 10 * DAY);
    // Left behind too recently to be sure.
    let recent = state(&profile, "widget-000004", STABLE, 5 * DAY);

    let preview = prune_by(
        view.path(),
        age_limit(30 * DAY),
        &Compilers::none(),
        false,
        true,
    );
    assert_eq!(preview.removed_units, 2);
    assert!(preview.reasons[&Reason::StaleIncremental].bytes > 0);
    assert!(stale.exists() && left_behind.exists());
    let written = |directory: &Path| {
        FileTime::from_last_modification_time(&std::fs::metadata(directory).unwrap())
    };
    let before = (written(&profile), written(&profile.join("incremental")));

    // Dated by writes, so it works where access times are not kept.
    let outcome = prune_by(
        view.path(),
        age_limit(30 * DAY),
        &Compilers::none(),
        false,
        false,
    );

    assert_eq!(count(&outcome, Reason::StaleIncremental), 1);
    assert_eq!(count(&outcome, Reason::ReplacedIncremental), 1);
    assert!(!stale.exists() && !left_behind.exists());
    assert!(current.exists() && other_compiler.exists() && quiet.exists() && recent.exists());
    assert_eq!(
        (written(&profile), written(&profile.join("incremental"))),
        before,
        "removing state is not a build writing to the profile"
    );
}

#[cfg(unix)]
#[test]
fn incremental_state_of_each_crate_a_unit_still_compiles_stays() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // A package whose library and program are both crates named `widget`.
    // Only `main.rs` has been edited for ten days, so only the program's
    // state has been written since.
    built(
        &profile.join("build/widget/0000000000000001"),
        "lib-widget",
        build(),
        DAY / 24,
    );
    built(
        &profile.join("build/widget/0000000000000002"),
        "bin-widget",
        build(),
        DAY / 24,
    );
    let library = state(&profile, "widget-000001", STABLE, 10 * DAY);
    let program = state(&profile, "widget-000002", STABLE, DAY / 24);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(library.exists() && program.exists());

    // A third state, from before a version bump, is one more than the two
    // units can use, and the one written longest ago is taken to be it.
    let left_behind = state(&profile, "widget-000003", STABLE, 12 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(count(&outcome, Reason::ReplacedIncremental), 1);
    assert!(!left_behind.exists());
    assert!(library.exists() && program.exists());
}

#[test]
fn the_build_script_of_one_package_does_not_replace_the_state_of_another() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // Every build script is a crate named `build_script_build`.
    for package in ["widget", "gadget"] {
        built(
            &profile.join(format!("build/{package}/0000000000000001")),
            "build-script-build-script-build",
            build(),
            DAY / 24,
        );
        // Running the script compiles nothing and keeps no state.
        built(
            &profile.join(format!("build/{package}/0000000000000002")),
            "run-build-script-build-script-build",
            build(),
            DAY / 24,
        );
    }
    let quiet = state(&profile, "build_script_build-000001", STABLE, 10 * DAY);
    let edited = state(&profile, "build_script_build-000002", STABLE, DAY / 24);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(quiet.exists() && edited.exists());

    let left_behind = state(&profile, "build_script_build-000003", STABLE, 12 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(count(&outcome, Reason::ReplacedIncremental), 1);
    assert!(!left_behind.exists());
    assert!(quiet.exists() && edited.exists());
}

#[test]
fn incremental_state_beside_the_pre_1_100_layout_is_never_called_replaced() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    // That layout keeps no unit directories to count, so nothing says how
    // many states of a name its builds still use.
    unit(
        &profile.join(".fingerprint/widget-0123456789abcdef"),
        &["lib-widget", "lib-widget.json"],
        DAY / 24,
    );
    let older = state(&profile, "widget-000001", STABLE, 10 * DAY);
    let newer = state(&profile, "widget-000002", STABLE, DAY / 24);
    let stale = state(&profile, "widget-000003", STABLE, 40 * DAY);

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(count(&outcome, Reason::ReplacedIncremental), 0);
    assert_eq!(count(&outcome, Reason::StaleIncremental), 1);
    assert!(older.exists() && newer.exists() && !stale.exists());
}

#[cfg(unix)]
#[test]
fn incremental_state_is_never_called_replaced_where_units_lie_behind_a_link() {
    // `build/` moved to another disk, and one package's directory moved.
    for moved in ["build", "build/widget"] {
        let view = tempfile::tempdir().unwrap();
        let profile = profile(view.path());
        let outside = tempfile::tempdir().unwrap();
        // The two units that compile `widget`, which are not listed through
        // the link, so nothing says how many states of the name are in use.
        let package = match moved {
            "build" => outside.path().join("widget"),
            _ => outside.path().to_path_buf(),
        };
        built(
            &package.join("0000000000000001"),
            "lib-widget",
            build(),
            DAY / 24,
        );
        built(
            &package.join("0000000000000002"),
            "test-lib-widget",
            build(),
            DAY / 24,
        );
        built(
            &profile.join("build/gadget/0000000000000003"),
            "lib-gadget",
            build(),
            DAY / 24,
        );
        if moved == "build" {
            std::fs::remove_dir_all(profile.join("build")).unwrap();
        }
        std::os::unix::fs::symlink(outside.path(), profile.join(moved)).unwrap();
        let older = state(&profile, "widget-000001", STABLE, 10 * DAY);
        let newer = state(&profile, "widget-000002", STABLE, DAY / 24);
        let stale = state(&profile, "widget-000003", STABLE, 40 * DAY);

        let outcome = prune(view.path(), 30 * DAY, now(), false);

        assert_eq!(count(&outcome, Reason::ReplacedIncremental), 0, "{moved}");
        assert_eq!(count(&outcome, Reason::StaleIncremental), 1, "{moved}");
        assert!(
            older.exists() && newer.exists() && !stale.exists(),
            "{moved}"
        );
        assert!(package.join("0000000000000001").exists(), "{moved}");
    }
}

#[cfg(unix)]
#[test]
fn incremental_state_behind_a_link_is_left_alone() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let outside = tempfile::tempdir().unwrap();
    let elsewhere = outside.path().join("debug");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let stale = state(&elsewhere, "widget-000001", STABLE, 40 * DAY);
    std::os::unix::fs::symlink(elsewhere.join("incremental"), profile.join("incremental")).unwrap();

    let outcome = prune(view.path(), 30 * DAY, now(), false);

    assert_eq!(outcome.removed_units, 0);
    assert!(stale.exists());
}

#[test]
fn without_access_times_no_unit_is_removed_for_disuse() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let old = profile.join("build/widget/0000000000000001");
    let new = profile.join("build/widget/0000000000000002");
    built(&old, "lib-widget", build(), 40 * DAY);
    built(&new, "lib-widget", build(), DAY / 24);

    let outcome = prune_by(
        view.path(),
        UnitLimits {
            max_age: Some(30 * DAY),
            max_executable_builds: Some(1),
        },
        &Compilers::none(),
        false,
        false,
    );

    assert_eq!(outcome.removed_units, 0);
    assert!(old.exists() && new.exists());
}

/// The compiler's version and Cargo's fingerprint are read from files whose
/// format no one promises. This builds with the toolchain running the tests,
/// so a release that changes either shows up here, as units that are kept.
#[test]
fn real_cargo_units_and_incremental_state_name_their_compiler() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("widget");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"widget\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn two() -> u8 { 2 }\n").unwrap();
    let target = root.path().join("target");
    let profile = target.join("debug");
    // A build mbx wraps turns Cargo's incremental compilation off, and these
    // tests may run inside one.
    real_cargo_in(&project, &target, &["build"], &[("CARGO_INCREMENTAL", "1")]);
    let units = subdirectories(&profile.join("build/widget"));
    if units.is_empty() {
        // An older Cargo, whose layout keeps no unit directories.
        return;
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let version = std::process::Command::new(rustc)
        .arg("-V")
        .current_dir(&project)
        .output()
        .unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let version = version.lines().next().unwrap();

    let all = Rules {
        managed: true,
        access_times: true,
        unused_since: None,
        superseded: None,
        replaced_since: None,
        outdated: None,
        stale_incremental_since: None,
        replaced_incremental_since: None,
        compilers: Some(&Compilers::gone([version])),
    };
    let doomed = doomed(&profile, &all, &mut Versions::default());
    let paths = doomed
        .iter()
        .map(|doomed| doomed.path.clone())
        .collect::<HashSet<_>>();
    for unit in &units {
        assert!(paths.contains(unit), "{version}: {unit:?} in {paths:?}");
    }
    let states = subdirectories(&profile.join("incremental"));
    assert!(!states.is_empty());
    for state in &states {
        assert!(paths.contains(state), "{version}: {state:?} in {paths:?}");
    }

    let none = Rules {
        compilers: Some(&Compilers::gone(["rustc 1.0.0 (a59de37e9 2015-05-13)"])),
        ..all
    };
    assert!(
        super::doomed(&profile, &none, &mut Versions::default()).is_empty(),
        "another compiler leaving takes nothing this one built"
    );
}

const LOCKED: &str = r#"
[[package]]
name = "dep"
version = "1.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

/// A Cargo 1.100 unit of `dep` that `version` of its registry sources built,
/// last used `age` before [`now`].
fn locked_unit(profile: &Path, unit: &str, version: &str, age: Duration) -> PathBuf {
    let directory = profile.join("build/dep").join(unit);
    std::fs::create_dir_all(directory.join("fingerprint")).unwrap();
    std::fs::create_dir_all(directory.join("out")).unwrap();
    std::fs::write(directory.join("fingerprint/lib-dep"), unit).unwrap();
    std::fs::write(directory.join("fingerprint/lib-dep.json"), r#"{"deps":[]}"#).unwrap();
    std::fs::write(
        directory.join(format!("out/dep-{unit}.d")),
        format!("out: /home/me/.cargo/registry/src/index.crates.io-1/dep-{version}/src/lib.rs\n"),
    )
    .unwrap();
    date(&directory, FileTime::from_system_time(now() - age));
    directory
}

fn prune_locked(
    view: &Path,
    limits: UnitLimits,
    compilers: &Compilers,
    locked: &LockedPackages,
) -> UnitOutcome {
    let mut ledger = Ledger::default();
    ledger.measure(view, &HashSet::new());
    super::prune_by(
        &profiles(view),
        limits,
        compilers,
        Scope {
            access_times: false,
            managed: true,
            locked: Some(locked),
        },
        now(),
        false,
        &mut ledger,
    )
}

#[test]
fn a_version_the_lockfile_dropped_goes_with_no_limit_and_no_access_times() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let old = locked_unit(&profile, "0000000000000001", "1.0.0", 3 * DAY);
    let new = locked_unit(&profile, "0000000000000002", "1.1.0", 3 * DAY);
    let recent = locked_unit(&profile, "0000000000000003", "1.0.0", DAY / 24);
    let locked = LockedPackages::parse(LOCKED).unwrap();
    let no_limits = UnitLimits {
        max_age: None,
        max_executable_builds: None,
    };

    let outcome = prune_locked(view.path(), no_limits, &Compilers::none(), &locked);

    assert_eq!(count(&outcome, Reason::Outdated), 1);
    assert_eq!(outcome.removed_units, 1);
    assert!(!old.exists());
    assert!(new.exists(), "the lockfile names this version");
    assert!(recent.exists(), "a build used it within the grace period");
}

#[test]
fn the_lockfile_rule_and_a_compiler_that_is_gone_each_take_their_own() {
    let view = tempfile::tempdir().unwrap();
    let profile = profile(view.path());
    let beta = Build {
        compiler: (12, BETA),
        ..build()
    };
    let old = locked_unit(&profile, "0000000000000001", "1.0.0", 3 * DAY);
    let new = locked_unit(&profile, "0000000000000002", "1.1.0", 3 * DAY);
    let gone = profile.join("build/widget/0000000000000003");
    let present = profile.join("build/widget/0000000000000004");
    built(&gone, "lib-widget", beta, DAY / 24);
    built(&present, "lib-widget", build(), DAY / 24);
    let locked = LockedPackages::parse(LOCKED).unwrap();

    let outcome = prune_locked(
        view.path(),
        age_limit(30 * DAY),
        &Compilers::gone([BETA]),
        &locked,
    );

    assert_eq!(count(&outcome, Reason::Outdated), 1);
    assert_eq!(count(&outcome, Reason::CompilerGone), 1);
    assert_eq!(outcome.removed_units, 2);
    assert!(!old.exists() && !gone.exists());
    assert!(new.exists() && present.exists());
}
