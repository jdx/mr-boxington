// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use filetime::FileTime;
use std::collections::HashSet;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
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
