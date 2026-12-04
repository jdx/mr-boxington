// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use filetime::FileTime;

const STABLE: &str = "rustc 1.100.1 (20ddd0171 2026-11-25)";
const BETA: &str = "rustc 1.101.0-beta.3 (0a1b2c3d4 2026-11-20)";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn limits() -> UnitLimits {
    UnitLimits {
        max_age: Some(30 * DAY),
        max_executable_builds: None,
    }
}

/// A checkout with the `target/` Cargo creates on a first build.
fn checkout(directory: &Path) -> (PathBuf, PathBuf) {
    let workspace = directory.join("widget");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(
        target.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
    (workspace, target)
}

fn date(directory: &Path, age: Duration) {
    let time = FileTime::from_system_time(SystemTime::now() - age);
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

/// A unit `version` built, last used `age` ago.
fn unit(target: &Path, hash: &str, version: (u64, &str), age: Duration) -> PathBuf {
    let unit = target.join("debug/build/widget").join(hash);
    std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
    std::fs::create_dir_all(unit.join("out")).unwrap();
    std::fs::write(unit.join("fingerprint/lib-widget"), hash).unwrap();
    std::fs::write(
        unit.join("fingerprint/lib-widget.json"),
        format!(
            r#"{{"rustc":{},"features":"[]","declared_features":"[]","target":3,"profile":7,"path":1,"deps":[],"local":[],"rustflags":[],"config":5,"compile_kind":0}}"#,
            version.0
        ),
    )
    .unwrap();
    let mut metadata = b"rust\0\0\0\x0b\0\0\x01\x02\0\0\x03\x04".to_vec();
    metadata.push(version.1.len() as u8);
    metadata.extend(version.1.as_bytes());
    std::fs::write(unit.join(format!("out/libwidget-{hash}.rmeta")), metadata).unwrap();
    date(&unit, age);
    unit
}

fn records(root: &Path) -> Vec<PathBuf> {
    directories(root)
}

/// [`super::note`] with nothing kept.
fn note(root: &Path, target: &Path, workspace: &Path) {
    super::note(root, target, workspace, &Precedence::default());
}

/// [`super::collect`] with nothing kept and no program running.
fn collect(
    root: &Path,
    limits: UnitLimits,
    compilers: &Compilers,
    now: SystemTime,
    dry_run: bool,
) -> UnitOutcome {
    guarded(root, limits, compilers, &[], false, dry_run, now)
}

/// [`super::collect`] with `target.keep` set to `keep`, and with a program
/// running from every target directory when `running`.
fn guarded(
    root: &Path,
    limits: UnitLimits,
    compilers: &Compilers,
    keep: &[&Path],
    running: bool,
    dry_run: bool,
    now: SystemTime,
) -> UnitOutcome {
    let precedence = Precedence {
        keep: keep.iter().map(|path| path.to_path_buf()).collect(),
        evict_first: Vec::new(),
    };
    super::collect(
        root,
        limits,
        compilers,
        Guards {
            precedence: &precedence,
            running: &mut |_| running,
        },
        now,
        dry_run,
    )
}

#[test]
fn a_build_into_a_plain_target_records_it_once_an_hour() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());

    note(&root, &target, &workspace);

    // Under its resolved path, which a scratch directory's own is not on
    // every system.
    assert_eq!(records(&root), [resolved(&target)]);
    let record = record_path(&root, &target);
    let written = read_record(&record).unwrap();
    assert_eq!(written.workspace_root, workspace);
    assert_eq!(written.workspace_roots, std::slice::from_ref(&workspace));

    // The builds of the next hour find the record and write nothing.
    let earlier = FileTime::from_system_time(SystemTime::now() - Duration::from_secs(59 * 60));
    crate::filetime_compat::set_file_times(&record, earlier, earlier).unwrap();
    note(&root, &target, &workspace);
    assert_eq!(
        FileTime::from_last_modification_time(&std::fs::metadata(&record).unwrap()),
        earlier
    );

    let earlier = FileTime::from_system_time(SystemTime::now() - Duration::from_secs(61 * 60));
    crate::filetime_compat::set_file_times(&record, earlier, earlier).unwrap();
    note(&root, &target, &workspace);
    assert_ne!(
        FileTime::from_last_modification_time(&std::fs::metadata(&record).unwrap()),
        earlier
    );
    assert_eq!(records(&root).len(), 1);
}

#[cfg(unix)]
#[test]
fn only_a_cargo_target_directory_of_the_users_own_is_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    std::fs::create_dir_all(&root).unwrap();
    let (workspace, target) = checkout(directory.path());

    // A directory a command named that holds nothing Cargo writes there.
    let untagged = directory.path().join("output");
    std::fs::create_dir_all(untagged.join("debug")).unwrap();
    note(&root, &untagged, &workspace);
    // A directory under the managed root, which views are collected from,
    // and a link to it, as the `target` of a managed view is.
    let (_, managed) = checkout(&root.join("v1"));
    note(&root, &managed, &workspace);
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&managed, &link).unwrap();
    note(&root, &link, &workspace);
    // A link that leads nowhere, and nothing at all.
    let dangling = directory.path().join("dangling");
    std::os::unix::fs::symlink(directory.path().join("gone"), &dangling).unwrap();
    note(&root, &dangling, &workspace);
    note(&root, &directory.path().join("absent"), &workspace);

    assert!(records(&root).is_empty());
    // `target` itself is one, so the fixture is not what kept them out.
    note(&root, &target, &workspace);
    assert_eq!(records(&root), [resolved(&target)]);
}

#[cfg(unix)]
#[test]
fn a_target_directory_named_by_a_link_is_recorded_as_the_directory_it_leads_to() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    // `CARGO_TARGET_DIR` naming a link to a directory on a bigger disk, in
    // every build there has been.
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    note(&root, &link, &workspace);

    assert_eq!(records(&root), [resolved(&target)]);
    let compilers = Compilers::gone([BETA]);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
    assert!(!unit.exists());
    assert!(link.is_symlink());
}

#[test]
fn a_target_directory_made_by_hand_is_recorded_once_cargo_has_built_into_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let workspace = directory.path().join("checkout");
    // Cargo writes its tag only into a target directory it creates, so one
    // several checkouts share, made with `mkdir`, never gets it.
    let shared = directory.path().join("shared");
    std::fs::create_dir_all(shared.join("debug")).unwrap();
    note(&root, &shared, &workspace);
    assert!(records(&root).is_empty());

    std::fs::write(shared.join(".rustc_info.json"), b"{}").unwrap();
    note(&root, &shared, &workspace);
    assert_eq!(records(&root), [resolved(&shared)]);
}

#[test]
fn a_plain_target_loses_what_a_compiler_that_is_gone_built() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let gone = unit(&target, "0000000000000001", (12, BETA), DAY);
    let present = unit(&target, "0000000000000002", (11, STABLE), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
    assert_eq!(preview.removed_units, 1);
    assert!(preview.removal.release.logical > 0);
    assert!(gone.exists());

    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert!(!gone.exists());
    assert!(present.exists());
    assert!(target.join("CACHEDIR.TAG").is_file());
    assert_eq!(records(&root), [resolved(&target)]);
}

#[test]
fn a_plain_target_loses_units_no_build_has_used_for_the_age_limit() {
    let directory = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(directory.path()) {
        return;
    }
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let old = unit(&target, "0000000000000001", (11, STABLE), 40 * DAY);
    let recent = unit(&target, "0000000000000002", (11, STABLE), DAY);
    note(&root, &target, &workspace);

    let outcome = collect(
        &root,
        limits(),
        &Compilers::none(),
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome.removed_units, 1);
    assert!(!old.exists() && recent.exists());
}

/// A build mbx wraps keeps the incremental state of its own in the cache, and
/// in `mbx-incremental` at the top of the target directory when it cannot.
/// That state has a collection of its own and is not Cargo's to name, so a
/// target restored from a CI cache keeps it whatever its age.
#[test]
fn a_plain_target_keeps_the_incremental_state_mbx_put_in_it() {
    let directory = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(directory.path()) {
        return;
    }
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let old = unit(&target, "0000000000000001", (11, STABLE), 40 * DAY);
    let state = target.join("mbx-incremental/blake3/0123456789abcdef");
    std::fs::create_dir_all(state.join("s-hd2u8cmmq9-0ky5m1f-working")).unwrap();
    std::fs::write(
        state.join("s-hd2u8cmmq9-0ky5m1f-working/dep-graph.bin"),
        b"RSIC",
    )
    .unwrap();
    date(&target.join("mbx-incremental"), 40 * DAY);
    note(&root, &target, &workspace);

    let outcome = collect(
        &root,
        limits(),
        &Compilers::gone([STABLE]),
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome.removed_units, 1);
    assert!(!old.exists());
    assert!(
        state
            .join("s-hd2u8cmmq9-0ky5m1f-working/dep-graph.bin")
            .is_file()
    );
}

/// A unit in the layout Cargo used before 1.100, where a unit's fingerprint
/// is in `.fingerprint/` and its outputs are in `deps/` beside everyone
/// else's.
fn old_unit(target: &Path, hash: &str, version: (u64, &str), age: Duration) {
    let fingerprint = target
        .join("debug/.fingerprint")
        .join(format!("widget-{hash}"));
    std::fs::create_dir_all(&fingerprint).unwrap();
    std::fs::write(fingerprint.join("lib-widget"), hash).unwrap();
    std::fs::write(
        fingerprint.join("lib-widget.json"),
        format!(
            r#"{{"rustc":{},"features":"[]","declared_features":"[]","target":3,"profile":7,"path":1,"deps":[],"local":[],"rustflags":[],"config":5,"compile_kind":0}}"#,
            version.0
        ),
    )
    .unwrap();
    let deps = target.join("debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let mut metadata = b"rust\0\0\0\x0b\0\0\x01\x02\0\0\x03\x04".to_vec();
    metadata.push(version.1.len() as u8);
    metadata.extend(version.1.as_bytes());
    std::fs::write(deps.join(format!("libwidget-{hash}.rmeta")), metadata).unwrap();
    std::fs::write(deps.join(format!("libwidget-{hash}.rlib")), b"library").unwrap();
    std::fs::write(deps.join(format!("widget-{hash}.d")), b"dependencies").unwrap();
    date(&target.join("debug"), age);
}

/// What a person or a tool puts beside a program's libraries so it finds
/// them when it runs.
fn placed_in_deps(target: &Path) -> [PathBuf; 4] {
    let deps = target.join("debug/deps");
    std::fs::create_dir_all(deps.join("assets")).unwrap();
    let placed = [
        deps.join("SDL2.dll"),
        deps.join("libvendored.so"),
        // Named the way Cargo names a unit's output, for a unit there is not.
        deps.join("vendored-00112233aabbccdd.dll"),
        deps.join("assets/sprites.png"),
    ];
    for file in &placed {
        std::fs::write(file, b"the user's").unwrap();
    }
    placed
}

/// A profile of a 1.100 target has no `.fingerprint/`, which in a view marks
/// `deps/` as what an interrupted removal left.
#[test]
fn a_file_placed_in_deps_of_a_plain_target_stays() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let gone = unit(&target, "0000000000000001", (12, BETA), DAY);
    let placed = placed_in_deps(&target);
    date(&target.join("debug/deps"), 400 * DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
    assert_eq!(preview.removed_units, 1);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert!(!gone.exists());
    for file in &placed {
        assert!(file.is_file(), "{} was removed", file.display());
    }
}

#[test]
fn a_plain_target_in_the_old_layout_keeps_what_cargo_did_not_write() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    old_unit(&target, "0f1e2d3c4b5a6978", (12, BETA), DAY);
    let placed = placed_in_deps(&target);
    note(&root, &target, &workspace);

    // The only compiler that built anything here is gone.
    let outcome = collect(
        &root,
        limits(),
        &Compilers::gone([BETA]),
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome.removed_units, 1);
    let deps = target.join("debug/deps");
    assert!(!target.join("debug/.fingerprint").exists());
    for output in [
        "libwidget-0f1e2d3c4b5a6978.rmeta",
        "libwidget-0f1e2d3c4b5a6978.rlib",
        "widget-0f1e2d3c4b5a6978.d",
    ] {
        assert!(!deps.join(output).exists(), "{output} stayed");
    }
    for file in &placed {
        assert!(file.is_file(), "{} was removed", file.display());
    }
}

/// Cargo names a pre-1.100 unit's fingerprints, its outputs and its build
/// directory with one hash. A name that only has the shape, with a hash
/// `.fingerprint/` does not list, is not something Cargo wrote for a unit
/// that is going.
#[test]
fn an_old_layout_takes_from_a_plain_target_only_what_its_fingerprints_name() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    old_unit(&target, "0f1e2d3c4b5a6978", (12, BETA), DAY);
    let debug = target.join("debug");
    let built = debug.join("build/widget-0f1e2d3c4b5a6978");
    let vendored = [
        debug.join("deps/vendored-00112233aabbccdd.dll"),
        debug.join("deps/libvendored-00112233aabbccdd.rlib"),
        debug.join("build/vendored-00112233aabbccdd/out/libvendored.a"),
    ];
    std::fs::create_dir_all(built.join("out")).unwrap();
    std::fs::write(built.join("out/generated.rs"), b"generated").unwrap();
    for file in &vendored {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"the user's").unwrap();
    }
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);

    assert_eq!(outcome.removed_units, 1);
    assert!(!debug.join(".fingerprint").exists());
    assert!(!debug.join("deps/libwidget-0f1e2d3c4b5a6978.rlib").exists());
    assert!(!built.exists());
    for file in &vendored {
        assert!(file.is_file(), "{} was removed", file.display());
    }
}

#[test]
fn an_unused_old_layout_in_a_plain_target_keeps_what_cargo_did_not_write() {
    let directory = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(directory.path()) {
        return;
    }
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let placed = placed_in_deps(&target);
    old_unit(&target, "0f1e2d3c4b5a6978", (11, STABLE), 40 * DAY);
    note(&root, &target, &workspace);

    let outcome = collect(
        &root,
        limits(),
        &Compilers::none(),
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome.removed_units, 1);
    assert!(!target.join("debug/.fingerprint").exists());
    assert!(
        !target
            .join("debug/deps/libwidget-0f1e2d3c4b5a6978.rlib")
            .exists()
    );
    for file in &placed {
        assert!(file.is_file(), "{} was removed", file.display());
    }
}

#[cfg(unix)]
#[test]
fn a_linked_build_directory_in_a_plain_target_is_not_followed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    // `debug/build` moved to a bigger disk, where another target directory
    // keeps its units.
    let elsewhere = directory.path().join("elsewhere");
    let unit = unit(&elsewhere, "0000000000000001", (12, BETA), 40 * DAY);
    std::os::unix::fs::symlink(elsewhere.join("debug/build"), target.join("debug/build")).unwrap();
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    for dry_run in [true, false] {
        let outcome = collect(&root, limits(), &compilers, SystemTime::now(), dry_run);
        assert_eq!(outcome, UnitOutcome::default());
    }
    assert!(unit.join("fingerprint/lib-widget").is_file());
    assert!(target.join("debug/build").is_symlink());
}

#[cfg(unix)]
#[test]
fn a_linked_fingerprint_directory_in_a_plain_target_judges_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    old_unit(&target, "0f1e2d3c4b5a6978", (11, BETA), 40 * DAY);
    let elsewhere = directory.path().join("elsewhere");
    let fingerprints = target.join("debug/.fingerprint");
    std::fs::rename(&fingerprints, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &fingerprints).unwrap();
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    for dry_run in [true, false] {
        let outcome = collect(&root, limits(), &compilers, SystemTime::now(), dry_run);
        assert_eq!(outcome, UnitOutcome::default());
    }
    assert!(fingerprints.is_symlink());
    assert!(
        elsewhere
            .join("widget-0f1e2d3c4b5a6978/lib-widget")
            .is_file()
    );
    assert!(
        target
            .join("debug/deps/libwidget-0f1e2d3c4b5a6978.rlib")
            .is_file()
    );
}

#[test]
fn a_plain_target_is_never_removed_however_old() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), 400 * DAY);
    note(&root, &target, &workspace);
    date(&target, 400 * DAY);

    collect(
        &root,
        limits(),
        &Compilers::gone([BETA]),
        SystemTime::now(),
        false,
    );

    assert!(!unit.exists());
    assert!(target.join("debug/.cargo-lock").is_file());
    assert!(target.join("CACHEDIR.TAG").is_file());
}

#[test]
fn a_plain_target_a_build_holds_is_left_for_the_next_collection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    let mut cargo = fslock::LockFile::open(&target.join("debug/.cargo-lock")).unwrap();
    assert!(cargo.try_lock().unwrap());
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());

    cargo.unlock().unwrap();
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
}

#[cfg(unix)]
#[test]
fn a_target_that_stopped_being_one_is_not_touched() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    // The path now leads somewhere else: the directory was moved and a link
    // left in its place.
    let moved = directory.path().join("moved");
    std::fs::rename(&target, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &target).unwrap();
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    assert!(moved.join("debug/build/widget/0000000000000001").exists());

    // Or it lost what Cargo wrote at its top.
    std::fs::remove_file(&target).unwrap();
    std::fs::rename(&moved, &target).unwrap();
    std::fs::remove_file(target.join("CACHEDIR.TAG")).unwrap();
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
    assert_eq!(records(&root).len(), 1, "it may be a target again tomorrow");
}

#[test]
fn the_record_of_a_target_that_is_gone_is_dropped() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    note(&root, &target, &workspace);

    // `cargo clean`.
    std::fs::remove_dir_all(&target).unwrap();
    collect(&root, limits(), &Compilers::none(), SystemTime::now(), true);
    assert_eq!(records(&root).len(), 1, "a preview changes nothing");
    collect(
        &root,
        limits(),
        &Compilers::none(),
        SystemTime::now(),
        false,
    );

    assert!(records(&root).is_empty());
}

/// A second checkout that builds into the target directory of the first.
fn second_checkout(directory: &Path) -> PathBuf {
    let other = directory.join("gadget");
    std::fs::create_dir_all(&other).unwrap();
    other
}

#[test]
fn a_build_from_another_checkout_is_recorded_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let other = second_checkout(directory.path());

    note(&root, &target, &workspace);
    note(&root, &target, &other);
    note(&root, &target, &workspace);

    let written = read_record(&record_path(&root, &target)).unwrap();
    assert_eq!(written.workspace_root, other, "the hour has not passed");
    assert_eq!(written.workspace_roots, [workspace, other]);
}

#[test]
fn target_keep_keeps_a_plain_target_a_kept_checkout_builds_into() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let other = second_checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    // The kept checkout built first; another one wrote the record last.
    note(&root, &target, &workspace);
    note(&root, &target, &other);
    let compilers = Compilers::gone([BETA]);
    let collect = |keep: &[&Path], dry_run| {
        guarded(
            &root,
            limits(),
            &compilers,
            keep,
            false,
            dry_run,
            SystemTime::now(),
        )
    };

    for dry_run in [true, false] {
        assert_eq!(collect(&[&workspace], dry_run), UnitOutcome::default());
        assert_eq!(collect(&[&other], dry_run), UnitOutcome::default());
        assert_eq!(
            collect(&[Path::new("widget")], dry_run),
            UnitOutcome::default(),
            "a relative entry"
        );
    }
    assert!(unit.exists());
    // An entry for a checkout that does not build into it keeps nothing.
    let elsewhere = directory.path().join("elsewhere");
    assert_eq!(collect(&[&elsewhere], true).removed_units, 1);
    assert_eq!(collect(&[&elsewhere], false).removed_units, 1);
    assert!(!unit.exists());
}

#[cfg(unix)]
#[test]
fn target_keep_naming_a_target_directory_through_a_link_keeps_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let real = directory.path().join("real");
    let (workspace, target) = checkout(&real);
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);
    // The record names the directory by its resolved path; the entry names
    // it the way its owner does, through a link above it or one to it.
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let collect = |keep: &Path, dry_run| {
        guarded(
            &root,
            limits(),
            &compilers,
            &[keep],
            false,
            dry_run,
            SystemTime::now(),
        )
    };

    for entry in [alias.join("widget/target"), alias.join("widget"), link] {
        for dry_run in [true, false] {
            assert_eq!(
                collect(&entry, dry_run),
                UnitOutcome::default(),
                "{}",
                entry.display()
            );
        }
    }
    assert!(unit.exists());
    // An entry for another directory, through the same link, keeps nothing.
    assert_eq!(collect(&alias.join("gadget"), false).removed_units, 1);
    assert!(!unit.exists());
}

#[test]
fn target_keep_naming_a_shared_target_directory_keeps_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, _) = checkout(directory.path());
    // One directory for every checkout, outside all of them.
    let shared = directory.path().join("shared-target");
    std::fs::create_dir_all(shared.join("debug")).unwrap();
    std::fs::write(shared.join(".rustc_info.json"), b"{}").unwrap();
    std::fs::write(shared.join("debug/.cargo-lock"), b"").unwrap();
    let unit = unit(&shared, "0000000000000001", (12, BETA), DAY);
    note(&root, &shared, &workspace);
    let compilers = Compilers::gone([BETA]);

    let kept = guarded(
        &root,
        limits(),
        &compilers,
        &[&shared],
        false,
        false,
        SystemTime::now(),
    );
    assert_eq!(kept, UnitOutcome::default());
    assert!(unit.exists());

    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
}

/// A checkout on a volume that is not mounted is missing, and comes back.
#[test]
fn a_kept_checkout_that_is_missing_still_keeps_the_target_it_built_into() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let other = second_checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    note(&root, &target, &other);
    let compilers = Compilers::gone([BETA]);
    let collect = |keep: &[&Path], dry_run| {
        guarded(
            &root,
            limits(),
            &compilers,
            keep,
            false,
            dry_run,
            SystemTime::now(),
        )
    };

    let unmounted = directory.path().join("unmounted");
    std::fs::rename(&other, &unmounted).unwrap();
    for dry_run in [true, false] {
        assert_eq!(collect(&[&other], dry_run), UnitOutcome::default());
    }
    assert!(unit.exists());
    // An entry for a checkout that never built into it keeps nothing.
    let elsewhere = directory.path().join("elsewhere");
    assert_eq!(collect(&[&elsewhere], false).removed_units, 1);
    assert!(!unit.exists());
}

#[test]
fn the_record_keeps_a_missing_checkout_only_while_target_keep_names_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let kept = second_checkout(directory.path());
    let deleted = directory.path().join("doodad");
    std::fs::create_dir_all(&deleted).unwrap();
    note(&root, &target, &deleted);
    note(&root, &target, &kept);
    std::fs::remove_dir_all(&deleted).unwrap();
    std::fs::rename(&kept, directory.path().join("unmounted")).unwrap();

    // Another checkout builds into the directory while both are missing.
    let precedence = Precedence {
        keep: vec![kept.clone()],
        evict_first: Vec::new(),
    };
    super::note(&root, &target, &workspace, &precedence);

    let written = read_record(&record_path(&root, &target)).unwrap();
    assert_eq!(written.workspace_roots, [kept, workspace]);
}

/// Checkouts that built after a missing one that `target.keep` names, more
/// than the record holds. `keeping` is whether the entry is in the config.
fn record_after_many_builds(keeping: bool) -> (PathBuf, Vec<PathBuf>) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (_, target) = checkout(directory.path());
    let kept = second_checkout(directory.path());
    note(&root, &target, &kept);
    if keeping {
        // Missing from here on, and never able to build again.
        std::fs::rename(&kept, directory.path().join("unmounted")).unwrap();
    }
    let precedence = Precedence {
        keep: if keeping {
            vec![kept.clone()]
        } else {
            Vec::new()
        },
        evict_first: Vec::new(),
    };
    for number in 0..=MAX_CHECKOUTS {
        let other = directory.path().join(format!("other-{number}"));
        std::fs::create_dir_all(&other).unwrap();
        super::note(&root, &target, &other, &precedence);
    }
    let written = read_record(&record_path(&root, &target)).unwrap();
    (kept, written.workspace_roots)
}

#[test]
fn a_kept_missing_checkout_is_not_the_first_name_the_cap_drops() {
    let (kept, roots) = record_after_many_builds(true);
    assert!(roots.contains(&kept), "{roots:?}");
    assert_eq!(roots.len(), MAX_CHECKOUTS);

    // The same builds without the entry drop it as the oldest.
    let (kept, roots) = record_after_many_builds(false);
    assert!(!roots.contains(&kept), "{roots:?}");
    assert_eq!(roots.len(), MAX_CHECKOUTS);
}

/// `<directory>/link` leads to `<directory>/vol`, and `vol/app` is a checkout.
#[cfg(unix)]
fn checkout_behind_a_link(directory: &Path) -> PathBuf {
    let app = directory.join("vol/app");
    std::fs::create_dir_all(&app).unwrap();
    std::os::unix::fs::symlink("vol", directory.join("link")).unwrap();
    app
}

/// Unmount the volume: the link is left leading nowhere.
#[cfg(unix)]
fn unmount(directory: &Path) {
    std::fs::rename(directory.join("vol"), directory.join("away")).unwrap();
}

#[cfg(unix)]
#[test]
fn target_keep_through_a_link_that_dangles_keeps_the_checkout_on_the_volume() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (_, target) = checkout(directory.path());
    let other = second_checkout(directory.path());
    let app = checkout_behind_a_link(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &app);
    unmount(directory.path());

    // The entry is written through the link the record does not use.
    let entry = directory.path().join("link/app");
    let precedence = Precedence {
        keep: vec![entry.clone()],
        evict_first: Vec::new(),
    };
    super::note(&root, &target, &other, &precedence);
    let written = read_record(&record_path(&root, &target)).unwrap();
    assert_eq!(written.workspace_roots, [app, other]);

    let compilers = Compilers::gone([BETA]);
    for dry_run in [true, false] {
        let outcome = guarded(
            &root,
            limits(),
            &compilers,
            &[&entry],
            false,
            dry_run,
            SystemTime::now(),
        );
        assert_eq!(outcome, UnitOutcome::default());
    }
    assert!(unit.exists());
    let elsewhere = directory.path().join("elsewhere");
    let outcome = guarded(
        &root,
        limits(),
        &compilers,
        &[&elsewhere],
        false,
        false,
        SystemTime::now(),
    );
    assert_eq!(outcome.removed_units, 1);
}

#[cfg(unix)]
#[test]
fn target_keep_naming_the_volume_keeps_a_checkout_recorded_through_a_dangling_link() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (_, target) = checkout(directory.path());
    let other = second_checkout(directory.path());
    let app = checkout_behind_a_link(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    let named_through_the_link = directory.path().join("link/app");
    note(&root, &target, &named_through_the_link);
    unmount(directory.path());

    let entry = app;
    let precedence = Precedence {
        keep: vec![entry.clone()],
        evict_first: Vec::new(),
    };
    super::note(&root, &target, &other, &precedence);
    let written = read_record(&record_path(&root, &target)).unwrap();
    assert_eq!(written.workspace_roots, [named_through_the_link, other]);

    let compilers = Compilers::gone([BETA]);
    let outcome = guarded(
        &root,
        limits(),
        &compilers,
        &[&entry],
        false,
        false,
        SystemTime::now(),
    );
    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
}

#[cfg(unix)]
#[test]
fn followed_follows_links_whether_or_not_they_lead_anywhere() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(directory.path()).unwrap();
    std::fs::create_dir_all(base.join("a/b")).unwrap();

    // What exists is what `canonicalize` says.
    assert_eq!(followed(&base.join("a/b")), base.join("a/b"));
    assert_eq!(followed(&base.join("a/./b/../b")), base.join("a/b"));
    // A relative link, a chain of two, and an absolute one.
    symlink("a", base.join("one")).unwrap();
    symlink("one", base.join("two")).unwrap();
    symlink(base.join("a"), base.join("absolute")).unwrap();
    for name in ["one", "two", "absolute"] {
        let path = base.join(name).join("b");
        assert_eq!(followed(&path), std::fs::canonicalize(&path).unwrap());
        assert_eq!(followed(&path), base.join("a/b"));
    }
    symlink("../a", base.join("a/up")).unwrap();
    assert_eq!(followed(&base.join("a/up/b")), base.join("a/b"));
    // A link to nothing is followed, and what is past it is named.
    symlink("missing/deeper", base.join("dangling")).unwrap();
    symlink("dangling", base.join("through")).unwrap();
    assert_eq!(
        followed(&base.join("through/app")),
        base.join("missing/deeper/app")
    );
    assert_eq!(
        followed(&base.join("nothing/app")),
        base.join("nothing/app")
    );
    // A loop of links ends.
    symlink("second", base.join("first")).unwrap();
    symlink("first", base.join("second")).unwrap();
    assert!(followed(&base.join("first/app")).starts_with(&base));
}

/// `<base>/link` leads to `<base>/vol`, which holds the worktree
/// `app/wt/w1`; the checkout is recorded through the link.
#[cfg(unix)]
fn worktree_behind_a_link() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(directory.path()).unwrap();
    std::fs::create_dir_all(base.join("vol/app/wt/w1")).unwrap();
    std::os::unix::fs::symlink("vol", base.join("link")).unwrap();
    let recorded = base.join("link/app/wt/w1");
    (directory, base, recorded)
}

#[cfg(unix)]
#[test]
fn a_deeper_evict_entry_by_the_volume_outweighs_a_keep_through_a_dangling_link() {
    let (_directory, base, recorded) = worktree_behind_a_link();
    // Entries are resolved at each collection, as collection does.
    let precedence = || {
        with_resolved_entries(&Precedence {
            keep: vec![base.join("link/app")],
            evict_first: vec![base.join("vol/app/wt")],
        })
    };
    assert!(!kept(&precedence(), &recorded), "mounted");
    unmount(&base);
    assert!(!kept(&precedence(), &recorded), "not mounted");
}

#[cfg(unix)]
#[test]
fn a_deeper_keep_entry_by_the_volume_outweighs_an_evict_through_a_dangling_link() {
    let (_directory, base, recorded) = worktree_behind_a_link();
    // Entries are resolved at each collection, as collection does.
    let precedence = || {
        with_resolved_entries(&Precedence {
            keep: vec![base.join("vol/app/wt")],
            evict_first: vec![base.join("link/app")],
        })
    };
    assert!(kept(&precedence(), &recorded), "mounted");
    unmount(&base);
    assert!(kept(&precedence(), &recorded), "not mounted");
}

#[test]
fn a_plain_target_a_running_program_uses_is_left_for_the_next_collection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);
    let collect = |running, dry_run| {
        guarded(
            &root,
            limits(),
            &compilers,
            &[],
            running,
            dry_run,
            SystemTime::now(),
        )
    };

    assert_eq!(collect(true, true), UnitOutcome::default());
    assert_eq!(collect(true, false), UnitOutcome::default());
    assert!(unit.exists());

    assert_eq!(collect(false, false).removed_units, 1);
}

#[test]
fn a_plain_target_a_command_holds_is_left_for_the_next_collection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    // Cargo has finished and let its lock go; the command is running the
    // tests it built.
    let command = lease(&root, &target).unwrap();
    let another = lease(&root, &target).unwrap();
    let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
    assert_eq!(preview, UnitOutcome::default());
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    drop(another);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default(), "one command still runs");
    assert!(unit.exists());

    drop(command);
    let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
    assert_eq!(preview.removed_units, 1);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
    assert!(!unit.exists());
}

#[test]
fn a_command_takes_the_lease_before_its_target_directory_exists() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let target = directory.path().join("widget/target");

    // A first build: nothing is recorded, and Cargo has made nothing yet.
    let first = lease(&root, &target).unwrap();
    // A second command builds, finishes and records the directory.
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);

    let compilers = Compilers::gone([BETA]);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
    drop(first);
}

#[cfg(unix)]
#[test]
fn a_directory_under_the_managed_root_has_no_lease_of_its_own_however_it_is_reached() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let view = root.join("v1/0123456789abcdef");
    std::fs::create_dir_all(&view).unwrap();
    // The `target` of a checkout with a managed view.
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&view, &link).unwrap();
    // A link that leads nowhere names no directory.
    let dangling = directory.path().join("dangling");
    std::os::unix::fs::symlink(directory.path().join("absent"), &dangling).unwrap();

    assert!(lease(&root, &link).is_none());
    assert!(lease(&root, &view).is_none());
    assert!(lease(&root, &root.join("v1/fedcba9876543210")).is_none());
    assert!(lease(&root, &dangling).is_none());
    assert!(
        !records_dir(&root).exists(),
        "no lock file is left for any of them"
    );
}

#[test]
fn a_directory_named_with_a_parent_step_has_the_lease_of_the_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);
    let lock = lock_path(&root, &target);

    // `--target-dir ../target` from `widget/src`, and from a directory that
    // is not there, which no lookup can step back out of.
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    for spelling in ["src/../target", "absent/../target", "./target"] {
        let command = lease(&root, &workspace.join(spelling)).unwrap();
        // Which file a lease is on can be asked on Unix only. Elsewhere the
        // collections below say it, by what they leave.
        assert!(still_at(&command, &lock), "{spelling}");
        let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
        assert_eq!(preview, UnitOutcome::default(), "{spelling}");
        let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
        assert_eq!(outcome, UnitOutcome::default(), "{spelling}");
        assert!(unit.exists(), "{spelling}");
    }

    // And the directory is recorded once, whichever way a build named it.
    note(&root, &workspace.join("src/../target"), &workspace);
    assert_eq!(records(&root), [resolved(&target)]);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
}

#[cfg(unix)]
#[test]
fn a_directory_reached_through_a_link_has_the_lease_of_the_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let real = directory.path().join("real");
    let (workspace, target) = checkout(&real);
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);
    let lock = lock_path(&root, &target);
    // The checkout under a second name, as a home directory on another
    // volume has, and a link to the target directory itself.
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    for named in [alias.join("widget/target"), link] {
        let command = lease(&root, &named).unwrap();
        assert!(command.is_at(&lock), "{}", named.display());
        let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
        assert_eq!(preview, UnitOutcome::default(), "{}", named.display());
        let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
        assert_eq!(outcome, UnitOutcome::default(), "{}", named.display());
        assert!(unit.exists(), "{}", named.display());
    }

    // A build through the second name adds no second record.
    let through = alias.join("widget");
    note(&root, &through.join("target"), &through);
    assert_eq!(records(&root), [resolved(&target)]);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
}

#[cfg(unix)]
#[test]
fn a_record_whose_path_now_runs_through_a_link_is_not_cleaned_through() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    note(&root, &target, &workspace);
    let compilers = Compilers::gone([BETA]);

    // The checkout was moved to another volume and a link left in its
    // place. A build through the link holds the lease of where it leads,
    // which is not the one this record names.
    let moved = directory.path().join("moved");
    std::fs::rename(&workspace, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &workspace).unwrap();
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    assert_ne!(lock_path(&root, &moved.join("target")), {
        let recorded = records(&root).remove(0);
        records_dir(&root).join(format!(
            "{}.lock",
            CacheDigest::blake3(recorded.to_string_lossy().as_bytes()).hash
        ))
    });

    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());

    // The next build records it where it is, and it is cleaned from there.
    note(&root, &target, &moved);
    assert!(records(&root).contains(&resolved(&moved.join("target"))));
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);
    assert_eq!(outcome.removed_units, 1);
    assert!(!unit.exists());
}

#[cfg(unix)]
#[test]
fn the_lock_file_of_a_target_that_is_gone_is_removed_unless_a_command_holds_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    note(&root, &target, &workspace);
    let lock = lock_path(&root, &target);
    let held = lease(&root, &target).unwrap();
    // A scratch target directory a command built into, never recorded.
    let scratch = directory.path().join("scratch");
    drop(lease(&root, &scratch).unwrap());
    let stray = lock_path(&root, &scratch);
    assert!(lock.exists() && stray.exists());
    std::fs::remove_dir_all(&target).unwrap();

    collect(&root, limits(), &Compilers::none(), SystemTime::now(), true);
    assert!(stray.exists(), "a preview changes nothing");
    collect(
        &root,
        limits(),
        &Compilers::none(),
        SystemTime::now(),
        false,
    );
    assert!(records(&root).is_empty());
    assert!(!stray.exists());
    assert!(lock.exists(), "its command is still running");
    assert!(held.is_at(&lock));

    drop(held);
    collect(
        &root,
        limits(),
        &Compilers::none(),
        SystemTime::now(),
        false,
    );
    assert!(!lock.exists());
}

#[cfg(unix)]
#[test]
fn a_lease_on_a_lock_file_that_was_removed_is_not_one() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (_, target) = checkout(directory.path());
    let lock = lock_path(&root, &target);

    // What a command holds when collection removed the file between the
    // command opening it and locking it.
    let stale = ViewLease::share(&lock).unwrap();
    std::fs::remove_file(&lock).unwrap();
    assert!(!stale.is_at(&lock));
    // The command takes the lease again, on the file collection will ask.
    let lease = lease(&root, &target).unwrap();
    assert!(lease.is_at(&lock));
    assert!(!stale.is_at(&lock));
    assert!(crate::target::lock_in_use(&lock));
}

#[test]
fn a_checkout_recorded_while_a_collection_reads_the_records_is_honoured() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let other = second_checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), DAY);
    note(&root, &target, &workspace);
    let precedence = Precedence {
        keep: vec![other.clone()],
        evict_first: Vec::new(),
    };

    // A command in a checkout `target.keep` names builds into the directory,
    // records it and exits after the records were read and before the lease
    // was taken.
    let outcome = super::collect(
        &root,
        limits(),
        &Compilers::gone([BETA]),
        Guards {
            precedence: &precedence,
            running: &mut |_| {
                super::note(&root, &target, &other, &precedence);
                false
            },
        },
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
}

#[test]
fn a_lease_that_cannot_be_taken_does_not_pass_for_one_not_needed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (_, target) = checkout(directory.path());
    // No lock file can be made where the records belong.
    let records = records_dir(&root);
    std::fs::create_dir_all(records.parent().unwrap()).unwrap();
    std::fs::write(&records, b"").unwrap();

    // A command goes on without one.
    assert!(lease(&root, &target).is_none());
    // A move does not.
    assert!(lease_alone(&root, &target).is_err());
    // A directory under the root needs none, and may move.
    assert!(matches!(
        lease_alone(&root, &root.join("v1/0123456789abcdef")),
        Ok(None)
    ));
}

#[test]
fn a_directory_that_holds_its_checkout_or_the_home_directory_is_not_a_plain_target() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let home = directory.path().join("home");
    std::fs::create_dir_all(home.join("src")).unwrap();
    // `CARGO_TARGET_DIR=$HOME`: Cargo writes its record there.
    std::fs::write(home.join(".rustc_info.json"), b"{}").unwrap();
    std::fs::write(workspace.join(".rustc_info.json"), b"{}").unwrap();
    let checkouts = [workspace.clone()];
    let cleanable = |target_dir: &Path, home: &Path| {
        cleanable_from(&root, target_dir, &checkouts, Some(home.to_path_buf()))
    };

    assert!(cleanable(&target, &home));
    assert!(!cleanable(&home, &home));
    assert!(!cleanable(&workspace, &home), "the checkout itself");
    // A parent of the home directory.
    std::fs::write(directory.path().join(".rustc_info.json"), b"{}").unwrap();
    assert!(!cleanable(directory.path(), &home));
    // One that holds mbx's own root.
    assert!(!cleanable(
        directory.path(),
        &directory.path().join("nobody")
    ));
    // A target directory inside the home directory is the usual case.
    assert!(cleanable(&target, directory.path()));

    note(&root, &workspace, &workspace);
    assert!(records(&root).is_empty());
}

#[test]
fn a_target_directory_inside_a_plain_target_is_not_cleaned_through_it() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, _) = checkout(directory.path());
    // One directory several projects build into, each under its own name,
    // that a build was once pointed at directly.
    let builds = directory.path().join("builds");
    std::fs::create_dir_all(builds.join("debug")).unwrap();
    std::fs::write(builds.join(".rustc_info.json"), b"{}").unwrap();
    std::fs::write(builds.join("debug/.cargo-lock"), b"").unwrap();
    let own = unit(&builds, "0000000000000001", (12, BETA), DAY);
    let cross = builds.join("x86_64-unknown-linux-gnu");
    std::fs::create_dir_all(cross.join("debug")).unwrap();
    std::fs::write(cross.join("debug/.cargo-lock"), b"").unwrap();
    let cross_unit = unit(&cross, "0000000000000002", (12, BETA), DAY);
    // Three levels down, where a profile of this directory could also be.
    let nested = builds.join("gadget/target");
    std::fs::create_dir_all(nested.join("debug")).unwrap();
    std::fs::write(nested.join("CACHEDIR.TAG"), b"Signature: 8a47\n").unwrap();
    std::fs::write(nested.join("debug/.cargo-lock"), b"").unwrap();
    let theirs = unit(&nested, "0000000000000003", (12, BETA), DAY);
    note(&root, &builds, &workspace);

    let compilers = Compilers::gone([BETA]);
    let preview = collect(&root, limits(), &compilers, SystemTime::now(), true);
    assert_eq!(preview.removed_units, 2);
    let outcome = collect(&root, limits(), &compilers, SystemTime::now(), false);

    assert_eq!(outcome.removed_units, 2);
    assert!(!own.exists() && !cross_unit.exists());
    assert!(theirs.exists());
}

#[test]
fn nothing_is_removed_when_no_limit_is_set() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, BETA), 400 * DAY);
    note(&root, &target, &workspace);

    let outcome = collect(
        &root,
        UnitLimits::default(),
        &Compilers::gone([BETA]),
        SystemTime::now(),
        false,
    );

    assert_eq!(outcome, UnitOutcome::default());
    assert!(unit.exists());
}

/// The whole path a scheduled collection takes: the compilers recorded under
/// the root, and a plain target a build noted.
#[test]
fn collection_cleans_a_recorded_plain_target() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    // Last used by beta three days ago, before it left.
    let gone = unit(&target, "0000000000000001", (12, BETA), 3 * DAY);
    let present = unit(&target, "0000000000000002", (11, STABLE), DAY);
    note(&root, &target, &workspace);
    // Beta was installed four days ago and has been missing for two.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let toolchains = directory.path().join("rustup/toolchains");
    let (stable, beta) = (
        toolchains.join("stable/bin/rustc"),
        toolchains.join("beta/bin/rustc"),
    );
    let installed = |compilers: &[(&PathBuf, &str)]| {
        compilers
            .iter()
            .map(|(path, version)| ((*path).clone(), Some(version.to_string())))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let both = installed(&[(&stable, STABLE), (&beta, BETA)]);
    let one = installed(&[(&stable, STABLE)]);
    for (machine, at) in [
        (&both, now - 4 * DAY.as_secs()),
        (&one, now - 2 * DAY.as_secs()),
    ] {
        crate::compilers::refresh_with(
            &root,
            machine.keys().cloned(),
            |path| machine.get(path).cloned().flatten(),
            at,
            true,
        );
    }
    crate::compilers::pretend_installed(one);

    let outcome = crate::target::collect(&root, None, Some(30 * DAY), false).unwrap();

    assert_eq!(outcome.removed_units, 1);
    assert!(outcome.removed_unit_bytes > 0);
    assert!(!gone.exists() && present.exists());
}

/// The whole collection, with the scan of running programs it really makes:
/// a test binary still running from the directory after its build has ended
/// holds no lock of Cargo's and no lease.
#[cfg(target_os = "linux")]
#[test]
fn collection_leaves_a_plain_target_a_program_is_running_from() {
    let directory = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(directory.path()) {
        return;
    }
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, STABLE), 40 * DAY);
    note(&root, &target, &workspace);
    std::fs::write(target.join("debug/widget-test"), b"program").unwrap();

    let running = std::fs::File::open(target.join("debug/widget-test")).unwrap();
    let preview = crate::target::collect(&root, None, Some(30 * DAY), true).unwrap();
    assert_eq!(preview.removed_units, 0);
    let outcome = crate::target::collect(&root, None, Some(30 * DAY), false).unwrap();
    assert_eq!(outcome.removed_units, 0);
    assert!(unit.exists());

    drop(running);
    let outcome = crate::target::collect(&root, None, Some(30 * DAY), false).unwrap();
    assert_eq!(outcome.removed_units, 1);
    assert!(!unit.exists());
}

/// A disk short of space lets collection take a view a program is running
/// from. A target directory mbx does not manage is not taken whole and frees
/// that disk of nothing more than any other collection would, so the program
/// keeps it there too.
#[cfg(target_os = "linux")]
#[test]
fn a_low_disk_collection_leaves_a_plain_target_a_program_is_running_from() {
    let directory = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(directory.path()) {
        return;
    }
    let root = directory.path().join("targets");
    let (workspace, target) = checkout(directory.path());
    let unit = unit(&target, "0000000000000001", (12, STABLE), 40 * DAY);
    note(&root, &target, &workspace);
    std::fs::write(target.join("debug/widget-test"), b"program").unwrap();
    let low_disk = || {
        crate::target::collect_by(
            &root,
            Some(0),
            Some(30 * DAY),
            None,
            &Precedence::default(),
            crate::target::RunningPrograms::Ignore,
            false,
        )
        .unwrap()
    };

    let running = std::fs::File::open(target.join("debug/widget-test")).unwrap();
    assert_eq!(low_disk().removed_units, 0);
    assert!(unit.exists());

    drop(running);
    assert_eq!(low_disk().removed_units, 1);
    assert!(!unit.exists());
}
