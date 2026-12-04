use super::*;
use std::path::PathBuf;

const VIEW: &str = "0123456789abcdef";

#[test]
fn a_path_inside_a_view_names_that_view() {
    let root = Path::new("/cache/targets/v1");
    let name = |path: &str| view_name(root, Path::new(path));

    assert_eq!(
        name(&format!("/cache/targets/v1/{VIEW}/debug/app")),
        Some(VIEW.into())
    );
    assert_eq!(
        name(&format!("/cache/targets/v1/{VIEW}")),
        Some(VIEW.into()),
        "a process holding the directory itself open"
    );
    assert_eq!(
        name(&format!("/cache/targets/v1/{VIEW}/debug/app (deleted)")),
        Some(VIEW.into()),
        "a binary a rebuild replaced while it ran"
    );
    assert_eq!(name(&format!("/cache/targets/v1/{VIEW}.lock")), None);
    assert_eq!(
        name(&format!(
            "/cache/targets/v1/{VIEW}{}1-x/debug/app",
            crate::target::REMOVAL_SUFFIX
        )),
        None,
        "a view already moved aside"
    );
    assert_eq!(name("/cache/targets/v1"), None);
    assert_eq!(name("/usr/bin/sleep"), None);
}

/// A view under a fresh root with one file in it, the root given the way
/// collection gives it.
fn view_with_file() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("v1");
    let view = root.join(VIEW);
    std::fs::create_dir_all(&view).unwrap();
    let file = view.join("artifact");
    std::fs::write(&file, b"output").unwrap();
    (directory, root, view)
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_this_process_has_open_marks_its_view() {
    let (_directory, root, view) = view_with_file();
    let _open = std::fs::File::open(view.join("artifact")).unwrap();

    let found = scan(&root);

    assert!(found.holds(&view));
    assert!(!found.holds(&root.join("fedcba9876543210")));
}

#[cfg(target_os = "linux")]
#[test]
fn a_link_in_the_root_path_is_followed() {
    let (directory, root, view) = view_with_file();
    let link = directory.path().join("linked");
    std::os::unix::fs::symlink(directory.path(), &link).unwrap();
    let _open = std::fs::File::open(view.join("artifact")).unwrap();

    assert!(scan(&link.join("v1")).holds(&link.join("v1").join(VIEW)));
    assert!(scan(&root).holds(&view));
}

/// A walk given up for time has not looked at every process, so it cannot
/// say that a directory mbx does not own is free: each one counts as in use
/// for this collection. The views are still collected, and a process table
/// that cannot be read at all, which the next collection will not read
/// either, holds nothing.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_walk_given_up_for_time_leaves_every_directory_outside_the_views_in_use() {
    let (directory, root, view) = view_with_file();
    let target = directory.path().join("widget/target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    let directories = [target.clone()];

    let passed = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let out_of_time = scan_all(Path::new(PROC_ROOT), &root, &directories, passed);
    assert!(out_of_time.holds_directory(&target));
    assert!(!out_of_time.holds(&view));

    let in_time = scan_all(
        Path::new(PROC_ROOT),
        &root,
        &directories,
        Instant::now() + SCAN_LIMIT,
    );
    assert!(!in_time.holds_directory(&target));

    #[cfg(target_os = "linux")]
    {
        let unreadable = scan_all(
            &directory.path().join("no-proc"),
            &root,
            &directories,
            Instant::now() + SCAN_LIMIT,
        );
        assert!(!unreadable.holds_directory(&target));
    }
}

/// The scan must never stand in the way of collecting views: a process table
/// it cannot read, a walk that runs out of time, or a root that does not
/// exist all leave no view in use, so their collection goes on as if the scan
/// had not run.
#[test]
fn a_scan_that_cannot_finish_finds_nothing_in_use() {
    let (directory, root, view) = view_with_file();
    let _open = std::fs::File::open(view.join("artifact")).unwrap();
    let later = Instant::now() + SCAN_LIMIT;

    let unreadable = scan_by(&directory.path().join("no-proc"), &root, later);
    let out_of_time = scan_by(Path::new(PROC_ROOT), &root, Instant::now());
    let no_root = scan_by(
        Path::new(PROC_ROOT),
        &directory.path().join("missing"),
        later,
    );

    for found in [unreadable, out_of_time, no_root] {
        assert!(!found.holds(&view), "{found:?}");
    }
}

/// `/proc/<pid>` entries this user does not own are passed over, and the
/// numbered entries the walk reads but finds unreadable are skipped without
/// ending it.
#[cfg(target_os = "linux")]
#[test]
fn unreadable_processes_are_skipped() {
    let (directory, root, view) = view_with_file();
    let proc_root = directory.path().join("proc");
    // A process whose details are gone, as for one that exited mid-walk.
    std::fs::create_dir_all(proc_root.join("1")).unwrap();
    // One that holds a file in the view.
    let open = proc_root.join("2").join("fd");
    std::fs::create_dir_all(&open).unwrap();
    std::os::unix::fs::symlink(view.join("artifact"), open.join("3")).unwrap();
    // Not a process at all.
    std::fs::create_dir_all(proc_root.join("self-ish")).unwrap();

    let found = scan_by(&proc_root, &root, Instant::now() + SCAN_LIMIT);

    assert!(found.holds(&view));
}

/// A library mapped from a view, such as a proc-macro an editor's
/// rust-analyzer loaded, marks it like an open file does. Lines without a
/// path, and paths elsewhere, do not.
#[cfg(target_os = "linux")]
#[test]
fn a_mapped_file_marks_its_view() {
    let (directory, root, view) = view_with_file();
    let other = root.join("fedcba9876543210");
    let process = directory.path().join("proc").join("7");
    std::fs::create_dir_all(&process).unwrap();
    let library = view.join("debug/deps/libmacro.so");
    std::fs::write(
        process.join("maps"),
        format!(
            "55d0c0000000-55d0c0001000 r--p 00000000 08:01 1 /usr/lib/libc.so.6\n\
             7f0000000000-7f0000001000 rw-p 00000000 00:00 0 \n\
             7f0000002000-7f0000003000 r-xp 00001000 08:01 2 {}\n\
             7fff00000000-7fff00001000 rw-p 00000000 00:00 0 [stack]",
            library.display()
        ),
    )
    .unwrap();

    let found = scan_by(
        &directory.path().join("proc"),
        &root,
        Instant::now() + SCAN_LIMIT,
    );

    assert!(found.holds(&view));
    assert!(!found.holds(&other));
}

/// A target directory mbx does not manage is anywhere, so it is matched by
/// its whole path, and found whether or not there is a views root at all.
#[cfg(target_os = "linux")]
#[test]
fn a_mapped_file_marks_the_plain_target_directory_it_is_in() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("widget/target");
    let other = directory.path().join("gadget/target");
    let beside = directory.path().join("widget/target-old");
    for target in [&target, &other, &beside] {
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
    }
    let process = directory.path().join("proc").join("7");
    std::fs::create_dir_all(process.join("fd")).unwrap();
    std::fs::write(
        process.join("maps"),
        format!(
            "7f0000002000-7f0000003000 r-xp 00001000 08:01 2 {}\n",
            target.join("debug/deps/libmacro.so").display()
        ),
    )
    .unwrap();
    // A name that only starts like the directory's is another directory.
    std::os::unix::fs::symlink(beside.join("debug/app"), process.join("fd/3")).unwrap();
    let directories = [target.clone(), other.clone(), beside.clone()];

    let found = scan_all(
        &directory.path().join("proc"),
        &directory.path().join("no-views"),
        &directories,
        Instant::now() + SCAN_LIMIT,
    );

    assert!(found.holds_directory(&target));
    assert!(!found.holds_directory(&other));
    assert!(found.holds_directory(&beside));
    assert!(!found.holds_directory(&directory.path().join("absent")));

    let nothing = scan_all(
        &directory.path().join("proc"),
        &directory.path().join("no-views"),
        &directories[1..2],
        Instant::now() + SCAN_LIMIT,
    );
    assert!(!nothing.holds_directory(&target));
}

/// One recorded target directory can lie inside another. A program running
/// from the inner one marks both, whichever is listed first.
#[cfg(target_os = "linux")]
#[test]
fn a_file_in_a_nested_plain_target_directory_marks_both_directories() {
    let directory = tempfile::tempdir().unwrap();
    let outer = directory.path().join("widget/target");
    let inner = outer.join("llvm-cov-target");
    std::fs::create_dir_all(inner.join("debug")).unwrap();
    let process = directory.path().join("proc").join("7");
    std::fs::create_dir_all(process.join("fd")).unwrap();
    std::os::unix::fs::symlink(inner.join("debug/app"), process.join("fd/3")).unwrap();

    for directories in [
        [outer.clone(), inner.clone()],
        [inner.clone(), outer.clone()],
    ] {
        let found = scan_all(
            &directory.path().join("proc"),
            &directory.path().join("no-views"),
            &directories,
            Instant::now() + SCAN_LIMIT,
        );
        assert!(found.holds_directory(&outer));
        assert!(found.holds_directory(&inner));
    }
}

/// A plain target directory reached through a link is found under the path
/// processes report, and asked for by either name.
#[cfg(target_os = "linux")]
#[test]
fn a_file_this_process_has_open_marks_its_plain_target_directory() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("widget/target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/app"), b"program").unwrap();
    let link = directory.path().join("linked");
    std::os::unix::fs::symlink(directory.path().join("widget"), &link).unwrap();
    let recorded = [link.join("target")];

    let idle = scan_with(&directory.path().join("no-views"), &recorded);
    assert!(!idle.holds_directory(&target));

    let _open = std::fs::File::open(target.join("debug/app")).unwrap();
    let found = scan_with(&directory.path().join("no-views"), &recorded);
    assert!(found.holds_directory(&target));
    assert!(found.holds_directory(&recorded[0]));
}
