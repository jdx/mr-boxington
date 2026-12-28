use super::*;

fn write_tree(root: &Path, files: &[(&str, &[u8])]) {
    for (name, contents) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
}

#[test]
fn a_lease_from_another_pid_namespace_does_not_block_a_compilation() {
    // Other tests restore OUT_DIR and clear the process-wide lease table.
    const CHILD_ENV: &str = "MBX_TEST_OUT_DIR_LEASE_COLLISION";
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "out_dir::tests::a_lease_from_another_pid_namespace_does_not_block_a_compilation",
                "--exact",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let digest = "tree";
    let leases = leases_dir(&root, digest);
    std::fs::create_dir_all(&leases).unwrap();
    let occupied = leases.join(format!("{}.lease", std::process::id()));
    std::fs::write(&occupied, b"another namespace's lease").unwrap();
    let mut other = fslock::LockFile::open(&occupied).unwrap();
    assert!(other.try_lock().unwrap());

    let acquiring_root = root.clone();
    let (sent, received) = std::sync::mpsc::channel();
    let acquiring = std::thread::spawn(move || {
        let result = lease(&acquiring_root, digest).and_then(|()| lease(&acquiring_root, digest));
        let _ = sent.send(result);
    });
    received
        .recv_timeout(Duration::from_secs(5))
        .expect("lease acquisition must not wait for another namespace")
        .unwrap();
    acquiring.join().unwrap();
    assert_eq!(std::fs::read_dir(&leases).unwrap().count(), 2);
    let own = std::fs::read_dir(&leases)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path != &occupied)
        .unwrap();
    let mut probe = fslock::LockFile::open(&own).unwrap();
    assert!(!probe.try_lock().unwrap());
    drop(probe);
    release(&root, digest);
    assert!(!own.exists());
    assert_eq!(
        std::fs::read(&occupied).unwrap(),
        b"another namespace's lease"
    );
    assert!(leased(&root, digest, false).unwrap());
    drop(other);
    assert!(!leased(&root, digest, true).unwrap());
    assert!(!occupied.exists());
}

#[test]
fn a_released_tree_can_be_leased_again_with_stale_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let digest = "tree";
    let leases = leases_dir(root, digest);
    lease(root, digest).unwrap();
    let stale = std::fs::read_dir(&leases)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // Restoring Cargo's OUT_DIR drops the locks but leaves their files behind.
    release_all_under(root);
    std::fs::write(&stale, b"a released lease").unwrap();
    lease(root, digest).unwrap();
    assert_eq!(std::fs::read_dir(&leases).unwrap().count(), 2);
    assert_eq!(std::fs::read(&stale).unwrap(), b"a released lease");
    release_all_under(root);
    assert!(!leased(root, digest, true).unwrap());
    assert_eq!(std::fs::read_dir(&leases).unwrap().count(), 0);
}

#[test]
fn identical_trees_at_different_paths_share_one_stable_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let first = directory.path().join("checkout-a/target/build/x/out");
    let second = directory.path().join("checkout-b/target/build/x/out");
    let files: &[(&str, &[u8])] = &[
        ("generated.rs", b"pub const VALUE: u32 = 7;\n"),
        ("nested/header.h", b"#define X 1\n"),
    ];
    write_tree(&first, files);
    write_tree(&second, files);

    let a = stabilize(&first, &root).unwrap().unwrap();
    let b = stabilize(&second, &root).unwrap().unwrap();

    assert_eq!(a, b, "the same bytes name the same directory");
    assert!(a.starts_with(&root));
    assert_eq!(
        std::fs::read(a.join("generated.rs")).unwrap(),
        b"pub const VALUE: u32 = 7;\n"
    );
    assert_eq!(
        std::fs::read(a.join("nested/header.h")).unwrap(),
        b"#define X 1\n"
    );
    assert!(
        std::fs::metadata(a.join("generated.rs"))
            .unwrap()
            .permissions()
            .readonly(),
        "the shared copy is read-only"
    );
    assert!(
        std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGING_PREFIX)),
        "no staging directory is left behind"
    );
}

#[test]
fn different_bytes_name_different_directories() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let first = directory.path().join("a/out");
    let second = directory.path().join("b/out");
    write_tree(
        &first,
        &[("generated.rs", b"pub const WHERE: &str = \"/a\";\n")],
    );
    write_tree(
        &second,
        &[("generated.rs", b"pub const WHERE: &str = \"/b\";\n")],
    );

    let a = stabilize(&first, &root).unwrap().unwrap();
    let b = stabilize(&second, &root).unwrap().unwrap();

    assert_ne!(a, b);
}

#[test]
fn a_renamed_file_names_a_different_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let first = directory.path().join("a/out");
    let second = directory.path().join("b/out");
    write_tree(&first, &[("one.rs", b"x")]);
    write_tree(&second, &[("two.rs", b"x")]);

    assert_ne!(
        stabilize(&first, &root).unwrap(),
        stabilize(&second, &root).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn the_executable_bit_is_part_of_the_name_and_survives_the_copy() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let plain = directory.path().join("a/out");
    let executable = directory.path().join("b/out");
    write_tree(&plain, &[("tool", b"#!/bin/sh\n")]);
    write_tree(&executable, &[("tool", b"#!/bin/sh\n")]);
    // Set both: the umask decides what a new file gets.
    for (tree, mode) in [(&plain, 0o644), (&executable, 0o755)] {
        std::fs::set_permissions(tree.join("tool"), std::fs::Permissions::from_mode(mode)).unwrap();
    }

    let a = stabilize(&plain, &root).unwrap().unwrap();
    let b = stabilize(&executable, &root).unwrap().unwrap();

    assert_ne!(a, b);
    assert_eq!(
        std::fs::metadata(b.join("tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    assert_eq!(
        std::fs::metadata(a.join("tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
}

#[cfg(unix)]
#[test]
fn the_shared_copy_is_no_more_accessible_than_the_output() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("target/out");
    write_tree(
        &real,
        &[
            ("private.rs", b"const KEY: u8 = 1;"),
            ("public.rs", b"const OPEN: u8 = 1;"),
            ("keys/tool", b"#!/bin/sh"),
        ],
    );
    set(&real, 0o755);
    set(&real.join("private.rs"), 0o600);
    set(&real.join("public.rs"), 0o644);
    set(&real.join("keys"), 0o700);
    set(&real.join("keys/tool"), 0o750);

    let stable = stabilize(&real, &root).unwrap().unwrap();
    let expect = |when: &str| {
        for (path, expected) in [
            ("", 0o555),
            ("private.rs", 0o400),
            ("public.rs", 0o444),
            ("keys", 0o500),
            ("keys/tool", 0o550),
        ] {
            assert_eq!(mode(&stable.join(path)), expected, "{path} {when}");
        }
    };
    expect("as copied");

    // What an earlier release left behind.
    set(&stable.join("private.rs"), 0o444);
    set(&stable.join("keys"), 0o555);
    set(&stable.join("keys/tool"), 0o555);
    assert_eq!(
        stabilize(&real, &root).unwrap().as_deref(),
        Some(stable.as_path())
    );
    expect("once reused");
}

/// A setgid cache directory gives its own group to everything in it. That group
/// is not the one the build script's output let in.
#[cfg(unix)]
#[test]
fn the_cache_directorys_group_gets_no_access_meant_for_another_group() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("target/out");
    write_tree(
        &real,
        &[
            ("group.rs", b"const KEY: u8 = 1;"),
            ("public.rs", b"const OPEN: u8 = 1;"),
            ("tool", b"#!/bin/sh"),
            ("keys/public.rs", b"const KEY: u8 = 2;"),
        ],
    );
    set(&real, 0o755);
    set(&real.join("group.rs"), 0o640);
    set(&real.join("public.rs"), 0o644);
    // Executable by its group alone, and still executable in the copy.
    set(&real.join("tool"), 0o650);
    set(&real.join("keys"), 0o750);
    set(&real.join("keys/public.rs"), 0o644);

    // Any other group this user is in. Without one there is nothing to test.
    std::fs::create_dir(&root).unwrap();
    let own = std::fs::metadata(real.join("group.rs")).unwrap().gid();
    let groups = std::process::Command::new("id").arg("-G").output().unwrap();
    let Some(other) = String::from_utf8(groups.stdout)
        .unwrap()
        .split_whitespace()
        .filter_map(|group| group.parse::<u32>().ok())
        .find(|group| *group != own && chown(&root, None, Some(*group)).is_ok())
    else {
        return;
    };
    set(&root, 0o2770);

    let stable = stabilize(&real, &root).unwrap().unwrap();
    let expect = |when: &str| {
        for (path, expected) in [
            ("", 0o555),
            ("group.rs", 0o400),
            ("public.rs", 0o444),
            ("tool", 0o500),
            ("keys", 0o500),
            ("keys/public.rs", 0o444),
        ] {
            let path = stable.join(path);
            assert_eq!(std::fs::metadata(&path).unwrap().gid(), other);
            assert_eq!(mode(&path), expected, "{} {when}", path.display());
        }
    };
    expect("as copied");

    for (path, loosened) in [("group.rs", 0o440), ("tool", 0o550), ("keys", 0o550)] {
        set(&stable.join(path), loosened);
    }
    assert_eq!(
        stabilize(&real, &root).unwrap().as_deref(),
        Some(stable.as_path())
    );
    expect("once reused");
}

/// The group permissions of a file with an access control list are the most
/// that the users it names can have, not what its group can do.
#[cfg(target_os = "linux")]
#[test]
fn users_named_by_an_access_control_list_get_no_more_than_the_output_gives() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Lets user 1 read, and so does the mask, with `group` for the owning group.
    let add_list = |path: &Path, name: &std::ffi::CStr, group: u16| {
        const NO_ID: u32 = u32::MAX;
        let mut list = 2u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (0x01u16, 7u16, NO_ID), // the owner
            (0x02, 5, 1),           // a named user
            (0x04, group, NO_ID),   // the owning group
            (0x10, 5, NO_ID),       // the mask
            (0x20, 5, NO_ID),       // everyone else
        ] {
            list.extend(tag.to_le_bytes());
            list.extend(permissions.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: both strings are NUL-terminated and the length is the list's.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                list.as_ptr().cast(),
                list.len(),
                0,
            )
        };
        if result == 0 {
            return true;
        }
        let error = std::io::Error::last_os_error();
        assert_eq!(error.raw_os_error(), Some(libc::EOPNOTSUPP), "{error}");
        false
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("target/out");
    write_tree(
        &real,
        &[
            ("group.rs", b"const KEY: u8 = 1;"),
            ("listed.rs", b"const KEY: u8 = 2;"),
            ("public.rs", b"const OPEN: u8 = 1;"),
            ("keys/public.rs", b"const KEY: u8 = 3;"),
        ],
    );
    set(&real, 0o755);
    set(&real.join("group.rs"), 0o640);
    set(&real.join("public.rs"), 0o644);
    set(&real.join("keys"), 0o750);
    set(&real.join("keys/public.rs"), 0o644);
    std::fs::create_dir(&root).unwrap();
    if !add_list(&root, c"system.posix_acl_default", 5)
        // Keeps its own group out, though its mode says that it can read.
        || !add_list(&real.join("listed.rs"), c"system.posix_acl_access", 0)
    {
        // This filesystem has no such lists.
        return;
    }
    set(&real.join("listed.rs"), 0o644);

    let stable = stabilize(&real, &root).unwrap().unwrap();
    let copy = std::fs::File::open(stable.join("group.rs")).unwrap();
    assert!(has_access_list(&copy).unwrap(), "the copy inherits a list");
    let expect = |when: &str| {
        for (path, expected) in [
            ("", 0o555),
            ("group.rs", 0o400),
            ("listed.rs", 0o400),
            ("public.rs", 0o444),
            ("keys", 0o500),
            ("keys/public.rs", 0o444),
        ] {
            assert_eq!(mode(&stable.join(path)), expected, "{path} {when}");
        }
    };
    expect("as copied");

    for (path, loosened) in [("group.rs", 0o440), ("listed.rs", 0o444), ("keys", 0o550)] {
        set(&stable.join(path), loosened);
    }
    assert_eq!(
        stabilize(&real, &root).unwrap().as_deref(),
        Some(stable.as_path())
    );
    expect("once reused");
}

#[cfg(unix)]
#[test]
fn permissions_are_not_changed_through_a_symlink() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("real");
    let stable = directory.path().join("stable");
    let outside = directory.path().join("outside");
    write_tree(&real, &[("generated.rs", b"x")]);
    std::fs::create_dir(&stable).unwrap();
    std::fs::write(&outside, b"x").unwrap();
    std::fs::set_permissions(
        real.join("generated.rs"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = stable.join("generated.rs");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    withdraw_access(
        &real,
        &stable,
        &[(PathBuf::from("generated.rs"), false)],
        &[],
    );
    assert!(make_read_only(&link, &real.join("generated.rs")).is_err());

    let mode = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
}

#[cfg(unix)]
#[test]
fn a_tree_with_a_symlink_is_left_alone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("generated.rs", b"x")]);
    std::os::unix::fs::symlink("generated.rs", out.join("link.rs")).unwrap();

    assert_eq!(stabilize(&out, &root).unwrap(), None);
    assert!(!root.exists(), "nothing was copied");
}

#[test]
fn the_scan_finds_a_mention_and_skips_what_is_not_source() {
    let directory = tempfile::tempdir().unwrap();
    let src = directory.path().join("src");
    write_tree(&src, &[("lib.rs", b"pub fn value() -> u32 { 1 }\n")]);
    assert!(!sources_mention_out_dir(&src));

    write_tree(
        &src,
        &[(
            "deep/generated.rs",
            b"include!(concat!(env!(\"OUT_DIR\"), \"/x.rs\"));\n",
        )],
    );
    assert!(sources_mention_out_dir(&src));

    // A mention under a target directory or in a non-Rust file is not the
    // crate reading it.
    let other = directory.path().join("other");
    write_tree(
        &other,
        &[
            ("target/debug/build/out/generated.rs", b"OUT_DIR"),
            ("notes.md", b"OUT_DIR"),
            (".hidden/lib.rs", b"OUT_DIR"),
            ("lib.rs", b"nothing"),
        ],
    );
    assert!(!sources_mention_out_dir(&other));
}

#[test]
fn unused_trees_are_collected_by_age_and_used_ones_kept() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let old = directory.path().join("a/out");
    let recent = directory.path().join("b/out");
    write_tree(&old, &[("generated.rs", b"old")]);
    write_tree(&recent, &[("generated.rs", b"recent")]);
    let old = stabilize(&old, &root).unwrap().unwrap();
    let old_bytes = 3 + std::fs::metadata(identity_path(&old)).unwrap().len();
    let recent = stabilize(&recent, &root).unwrap().unwrap();
    // The compilations that used them have exited.
    release_all_under(&root);
    let old_marker = marker_path(&root, &old.file_name().unwrap().to_string_lossy());
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&old_marker)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(long_ago))
        .unwrap();
    // A staging directory a dead process left is finished off too.
    let staging = root.join(format!("{STAGING_PREFIX}abc-1"));
    std::fs::create_dir(&staging).unwrap();
    std::fs::File::options()
        .read(true)
        .open(&staging)
        .ok()
        .map(|file| file.set_times(std::fs::FileTimes::new().set_modified(long_ago)));

    let dry = collect(&root, None, Some(Duration::from_secs(24 * 60 * 60)), true).unwrap();
    assert_eq!(dry.removed_directories, 1);
    assert!(old.exists(), "a dry run removes nothing");

    let outcome = collect(&root, None, Some(Duration::from_secs(24 * 60 * 60)), false).unwrap();

    assert_eq!(outcome.removed_directories, 1);
    assert_eq!(outcome.removed_bytes, old_bytes);
    assert_eq!(outcome.remaining_directories, 1);
    assert!(!old.exists());
    assert!(!old_marker.exists());
    assert!(recent.exists());
    assert_eq!(stats(&root).unwrap().remaining_directories, 1);
}

#[test]
fn a_use_refreshes_the_marker_at_most_hourly() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("generated.rs", b"x")]);
    let stable = stabilize(&out, &root).unwrap().unwrap();
    let marker = marker_path(&root, &stable.file_name().unwrap().to_string_lossy());
    let earlier = std::time::SystemTime::now() - Duration::from_secs(10 * 60);
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(earlier))
        .unwrap();

    stabilize(&out, &root).unwrap();
    let within_the_hour = std::fs::metadata(&marker).unwrap().modified().unwrap();
    assert!(
        within_the_hour <= earlier + Duration::from_secs(1),
        "ten minutes old is fresh enough"
    );

    let long_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(long_ago))
        .unwrap();
    stabilize(&out, &root).unwrap();
    assert!(
        std::fs::metadata(&marker).unwrap().modified().unwrap()
            > long_ago + Duration::from_secs(60),
        "two hours old is restamped"
    );
}

#[test]
fn a_tree_a_compilation_holds_a_lease_on_is_not_collected() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("generated.rs", b"x")]);
    let stable = stabilize(&out, &root).unwrap().unwrap();
    let digest = stable.file_name().unwrap().to_string_lossy().into_owned();
    // A lease of this test's own, standing in for the shim of another
    // process: the leases this process took above are shared with every
    // other test in it, and released by whichever of them finishes first.
    let mut compiling =
        fslock::LockFile::open(&leases_dir(&root, &digest).join("other.lease")).unwrap();
    compiling.lock().unwrap();
    let marker = marker_path(&root, &digest);
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(long_ago))
        .unwrap();

    let projected = collect(&root, None, Some(Duration::ZERO), true).unwrap();
    assert_eq!(projected.removed_directories, 0, "a dry run keeps it too");
    assert_eq!(projected.remaining_directories, 1);

    let outcome = collect(&root, None, Some(Duration::ZERO), false).unwrap();

    assert_eq!(outcome.removed_directories, 0, "a leased tree is kept");
    assert_eq!(outcome.remaining_directories, 1);
    assert!(stable.exists());

    // The compilations exit: their leases are nobody's, and the tree goes.
    drop(compiling);
    release_all_under(&root);
    let outcome = collect(&root, None, Some(Duration::ZERO), false).unwrap();

    assert_eq!(outcome.removed_directories, 1);
    assert!(!stable.exists());
    assert!(!leases_dir(&root, &digest).exists());
}

#[cfg(unix)]
#[test]
fn the_shared_copy_cannot_be_altered_through_its_directories() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("nested/generated.rs", b"x")]);
    for path in [out.clone(), out.join("nested")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let stable = stabilize(&out, &root).unwrap().unwrap();

    for path in [stable.clone(), stable.join("nested")] {
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o555,
            "{}",
            path.display()
        );
    }
    // Collection still removes it, opening the directories up first.
    release_all_under(&root);
    let marker = marker_path(&root, &stable.file_name().unwrap().to_string_lossy());
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(long_ago))
        .unwrap();
    collect(&root, None, Some(Duration::ZERO), false).unwrap();
    assert!(!stable.exists());
}

/// Environment-wide, so it runs in one test with the others' state cleared.
#[test]
fn a_bypassed_compilation_gets_cargos_out_dir_back_and_holds_no_lease() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("target/build/x/out");
    write_tree(&real, &[("generated.rs", b"x")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let digest = stable.file_name().unwrap().to_string_lossy().into_owned();
    *ORIGINAL.lock().unwrap() = Some(real.clone().into_os_string());
    unsafe { std::env::set_var("OUT_DIR", &stable) };
    assert!(
        LEASES
            .lock()
            .unwrap()
            .keys()
            .any(|path| path.starts_with(leases_dir(&root, &digest)))
    );

    restore();

    assert_eq!(
        std::env::var_os("OUT_DIR").as_deref(),
        Some(real.as_os_str())
    );
    assert!(ORIGINAL.lock().unwrap().is_none());
    let _registrar = registrar(&root).unwrap();
    assert!(
        !leased(&root, &digest, true).unwrap(),
        "the lease went with the value"
    );
    unsafe { std::env::remove_var("OUT_DIR") };
}

#[cfg(unix)]
#[test]
fn a_name_that_spells_like_a_path_keeps_cargos_out_dir() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let nested = directory.path().join("a/out");
    let flat = directory.path().join("b/out");
    // `sub/dir` in one tree, a file literally named `sub\dir` in the other:
    // the same spelling with the separator replaced.
    write_tree(&nested, &[("sub/dir", b"")]);
    std::fs::create_dir_all(flat.join("sub")).unwrap();
    std::fs::write(flat.join("sub\\dir"), b"").unwrap();

    assert!(stabilize(&nested, &root).unwrap().is_some());
    assert_eq!(stabilize(&flat, &root).unwrap(), None);
}

#[test]
fn a_budget_evicts_the_least_recently_used_trees_first() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let mut trees = Vec::new();
    for (name, age_secs) in [("old", 300), ("older", 600), ("recent", 0)] {
        let out = directory.path().join(name).join("out");
        write_tree(&out, &[("generated.rs", format!("{name:>10}").as_bytes())]);
        let stable = stabilize(&out, &root).unwrap().unwrap();
        let marker = marker_path(&root, &stable.file_name().unwrap().to_string_lossy());
        let when = std::time::SystemTime::now() - Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
        trees.push((name, stable));
    }
    release_all_under(&root);

    let per_tree = 10 + std::fs::metadata(identity_path(&trees[0].1)).unwrap().len();
    // Generated bytes plus their identity: a budget for one and a half keeps one.
    let outcome = collect(&root, Some(per_tree + per_tree / 2), None, false).unwrap();

    assert_eq!(outcome.removed_directories, 2);
    assert_eq!(outcome.remaining_bytes, per_tree);
    for (name, stable) in &trees {
        assert_eq!(stable.exists(), *name == "recent", "{name}");
    }
}

#[test]
fn a_failed_copy_leaves_no_lease_behind() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("generated.rs", b"x")]);
    // The root is a file, so nothing can be copied under it.
    std::fs::write(&root, b"").unwrap();

    assert!(stabilize(&out, &root).is_err());
    assert!(
        LEASES.lock().unwrap().is_empty()
            || !LEASES.lock().unwrap().keys().any(|p| p.starts_with(&root))
    );
}

#[test]
fn leases_of_a_tree_that_is_gone_are_swept() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let out = directory.path().join("a/out");
    write_tree(&out, &[("generated.rs", b"x")]);
    let stable = stabilize(&out, &root).unwrap().unwrap();
    let digest = stable.file_name().unwrap().to_string_lossy().into_owned();
    release_all_under(&root);
    // The tree went without its leases, as when a copy failed after the
    // lease was taken and the process died.
    remove_tree(&stable).unwrap();
    assert!(leases_dir(&root, &digest).exists());

    collect(&root, None, None, false).unwrap();

    assert!(!leases_dir(&root, &digest).exists());
    assert!(!publish_lock_path(&root, &digest).exists());
}

#[test]
fn an_unlistable_root_measures_as_unknown_not_empty() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    std::fs::write(&root, b"not a directory").unwrap();

    assert_eq!(stats(&root), None);
    assert_eq!(
        stats(&directory.path().join("absent")),
        Some(PruneOutcome::default()),
        "a root that does not exist yet holds nothing"
    );
}

#[test]
fn a_collected_tree_leaves_no_half_removed_directory_under_its_name() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let source = directory.path().join("a/out");
    write_tree(&source, &[("generated.rs", b"one"), ("sub/two.rs", b"two")]);
    let stable = stabilize(&source, &root).unwrap().unwrap();
    release_all_under(&root);

    RetiredTree::retire(&stable)
        .unwrap()
        .unwrap()
        .remove()
        .unwrap();

    assert!(!stable.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|entry| retired::is_retired_name(&entry.file_name()))
        .collect();
    assert!(leftovers.is_empty(), "the renamed tree is deleted too");
}

#[test]
fn collection_releases_registrar_before_deleting_retired_sources() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let source = directory.path().join("source");
    write_tree(&source, &[("sub/generated.rs", b"generated")]);
    let stable = stabilize(&source, &root).unwrap().unwrap();
    let collected_bytes = 9 + std::fs::metadata(identity_path(&stable)).unwrap().len();
    release_all_under(&root);
    let held = registrar(&root).unwrap();
    let mut probe = fslock::LockFile::open(&root.join(REGISTRAR)).unwrap();
    assert!(!probe.try_lock().unwrap());
    drop(held);
    let mut retired = None;
    let outcome = collect_with(&root, Some(0), None, false, retired::sweep, || {
        assert!(
            probe.try_lock().unwrap(),
            "deletion must not hold the registrar"
        );
        probe.unlock().unwrap();
        assert!(!stable.exists());
        let path = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .find(|entry| retired::is_retired_name(&entry.file_name()))
            .unwrap()
            .path();
        assert!(path.join("sub/generated.rs").exists());
        assert!(!leases_dir(&root, &stable.file_name().unwrap().to_string_lossy()).exists());
        retired = Some(path);
        // A compilation may republish the same digest while the old tree
        // still awaits deletion. Only the detached name belongs to collection.
        assert_eq!(stabilize(&source, &root).unwrap(), Some(stable.clone()));
    })
    .unwrap();
    assert_eq!(outcome.removed_bytes, collected_bytes);
    assert!(!retired.unwrap().exists());
    assert!(stable.join("sub/generated.rs").exists());
    release_all_under(&root);
}

#[test]
fn retired_sources_are_hidden_and_swept_even_without_limits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let retired = root.join(format!("{}.retired-123-leftover", "a".repeat(64)));
    write_tree(&retired, &[("sub/generated.rs", b"leftover")]);
    make_directory_read_only(&retired.join("sub"), &retired).unwrap();
    make_directory_read_only(&retired, &retired).unwrap();
    let measured = stats(&root).unwrap();
    assert_eq!(measured.remaining_directories, 0);
    assert_eq!(measured.remaining_bytes, 8);
    assert!(retired.exists());
    let outcome = collect(&root, None, None, false).unwrap();
    assert_eq!(outcome.removed_bytes, 8);
    assert_eq!(outcome.removed_directories, 1);
    assert!(!retired.exists());
}

#[test]
fn failed_retired_source_deletion_stays_counted_until_retry() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let retired = root.join(format!("{}.retired-123-leftover", "a".repeat(64)));
    write_tree(&retired, &[("sub/generated.rs", b"leftover")]);
    let outcome = collect_with(
        &root,
        Some(0),
        None,
        false,
        |root| {
            retired::sweep_with(root, |_| {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            })
        },
        || panic!("retired trees must not enter normal collection"),
    )
    .unwrap();
    assert_eq!(outcome.remaining_directories, 0);
    assert_eq!(outcome.remaining_bytes, 8);
    assert_eq!(outcome.removed_bytes, 0);
    assert_eq!(stats(&root).unwrap().remaining_bytes, 8);
    let outcome = collect(&root, None, None, false).unwrap();
    assert_eq!(outcome.removed_bytes, 8);
    assert_eq!(outcome.remaining_bytes, 0);
    assert!(!retired.exists());
}

#[test]
fn limited_preview_sweeps_retired_sources_before_budgeting_live_trees() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let live = root.join("b".repeat(64));
    let retired = root.join(format!("{}.retired-123-leftover", "a".repeat(64)));
    write_tree(&live, &[("generated.rs", b"keep")]);
    write_tree(&retired, &[("generated.rs", b"leftover")]);
    assert_eq!(stats(&root).unwrap().remaining_bytes, 12);

    let preview = collect(&root, Some(4), None, true).unwrap();
    assert_eq!(preview.remaining_bytes, 4);
    assert_eq!(preview.remaining_directories, 1);
    assert_eq!(preview.removed_bytes, 8);
    assert_eq!(preview.removed_directories, 1);
    assert!(live.exists());
    assert!(retired.exists());

    let actual = collect(&root, Some(4), None, false).unwrap();
    assert_eq!(actual.remaining_bytes, preview.remaining_bytes);
    assert_eq!(actual.remaining_directories, preview.remaining_directories);
    assert_eq!(actual.removed_bytes, preview.removed_bytes);
    assert_eq!(actual.removed_directories, preview.removed_directories);
    assert!(live.exists());
    assert!(!retired.exists());
}

#[test]
fn partial_retired_source_deletion_credits_freed_bytes_and_counts_survivors() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let retired = root.join(format!("{}.retired-123-leftover", "a".repeat(64)));
    write_tree(
        &retired,
        &[("removed.rs", b"removed"), ("survivor.rs", b"keep")],
    );
    let outcome = collect_with(
        &root,
        Some(0),
        None,
        false,
        |root| {
            retired::sweep_with(root, |tree| {
                std::fs::remove_file(tree.path().join("removed.rs"))?;
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            })
        },
        || panic!("retired trees must not enter normal collection"),
    )
    .unwrap();
    assert_eq!(outcome.removed_bytes, 7);
    assert_eq!(outcome.removed_directories, 0);
    assert_eq!(outcome.remaining_bytes, 4);
    assert_eq!(stats(&root).unwrap().remaining_bytes, 4);
    assert!(retired.join("survivor.rs").exists());
}

#[test]
fn displayed_output_names_cargos_out_dir_not_the_stable_copy() {
    let stable = "/cache/out-dirs/v1/abc";
    let original = "/work/target/debug/build/x-1/out";
    let text = swap_paths(
        b"{\"file_name\":\"/cache/out-dirs/v1/abc/gen.rs\"}\n --> /cache/out-dirs/v1/abc/gen.rs:1:29\n",
        stable,
        original,
    );
    assert_eq!(
        String::from_utf8(text).unwrap(),
        "{\"file_name\":\"/work/target/debug/build/x-1/out/gen.rs\"}\n --> /work/target/debug/build/x-1/out/gen.rs:1:29\n"
    );
}

#[test]
fn displayed_json_stays_valid_for_windows_roots() {
    let text = swap_paths(
        b"{\"file_name\":\"/cache/abc/gen.rs\"}\n",
        "/cache/abc",
        "C:\\work\\target\\out",
    );
    let value: serde_json::Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(value["file_name"], "C:\\work\\target\\out/gen.rs");
}

#[test]
fn a_backslash_in_a_unix_root_is_not_a_separator() {
    let stable = "/cache/a\\b";
    let original = "/work/out";
    let unrelated = b"see /cache/a/b/x\n";
    assert_eq!(swap_stable(unrelated, stable, original, false), unrelated);
    assert_eq!(
        swap_stable(unrelated, stable, original, true),
        b"see /work/out/x\n"
    );
}

#[test]
fn damaged_or_legacy_trees_fall_back_without_touching_a_leased_tree() {
    for damage in [
        "missing",
        "truncated",
        "same-size",
        "extra",
        "legacy-damaged",
        "type",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("out-dirs");
        let real = directory.path().join("real");
        write_tree(&real, &[("generated.rs", b"pub const VALUE: u32 = 7;\n")]);
        let stable = stabilize(&real, &root).unwrap().unwrap();
        let digest = stable.file_name().unwrap().to_str().unwrap();
        // An independent reader keeps a lease, even when this shim falls back.
        let held_path = leases_dir(&root, digest).join("other-reader.lease");
        let mut reader = mbx_cache_core::open_shared_lock(&held_path).unwrap();
        reader.lock().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let file = stable.join("generated.rs");
        #[cfg(windows)]
        {
            let mut permissions = std::fs::metadata(&file).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&file, permissions).unwrap();
        }
        match damage {
            "missing" => std::fs::remove_file(&file).unwrap(),
            "truncated" | "same-size" => {
                // Remove and recreate instead of writing through read-only permissions.
                std::fs::remove_file(&file).unwrap();
                let contents: &[u8] = if damage == "truncated" {
                    b""
                } else {
                    b"pub const VALUE: u32 = 9;\n"
                };
                std::fs::write(&file, contents).unwrap();
            }
            "extra" => std::fs::write(stable.join("unexpected"), b"extra").unwrap(),
            "legacy-damaged" => {
                std::fs::remove_file(identity_path(&stable)).unwrap();
                std::fs::remove_file(&file).unwrap();
            }
            "type" => {
                std::fs::remove_file(&file).unwrap();
                std::fs::create_dir(&file).unwrap();
            }
            _ => unreachable!(),
        }
        let before = tree_bytes(&stable);
        let other_root = root.clone();
        let other_real = real.clone();
        let result = std::thread::spawn(move || stabilize(&other_real, &other_root))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(result, None, "{damage}");
        assert!(stable.is_dir(), "must not replace or retire {damage}");
        assert_eq!(tree_bytes(&stable), before, "must not repair {damage}");
        if damage == "same-size" {
            assert_eq!(
                std::fs::read(&file).unwrap(),
                b"pub const VALUE: u32 = 9;\n"
            );
        }
        assert!(leased(&root, digest, false).unwrap());
        assert_eq!(
            collect(&root, None, Some(Duration::ZERO), false)
                .unwrap()
                .removed_directories,
            0
        );
        drop(reader);
        release_all_under(&root);
        assert_eq!(
            collect(&root, None, Some(Duration::ZERO), false)
                .unwrap()
                .removed_directories,
            1
        );
        assert!(!identity_path(&stable).exists());
        let fresh = stabilize(&real, &root).unwrap().unwrap();
        assert_eq!(fresh, stable);
        assert_eq!(
            std::fs::read(fresh.join("generated.rs")).unwrap(),
            b"pub const VALUE: u32 = 7;\n"
        );
        release_all_under(&root);
    }
}

/// Run explicitly with MBX_TEST_OUT_DIR_BENCH pointing at a real generated tree.
#[test]
#[ignore]
fn measure_out_dir_validation() {
    let real = PathBuf::from(std::env::var_os("MBX_TEST_OUT_DIR_BENCH").expect("benchmark tree"));
    let cache = tempfile::tempdir().unwrap();
    let stable = stabilize(&real, cache.path()).unwrap().unwrap();
    let mut manifest = Vec::new();
    let mut files = Vec::new();
    let mut directories = Vec::new();
    assert!(
        describe_tree(
            &real,
            Path::new(""),
            &mut manifest,
            &mut files,
            &mut directories
        )
        .unwrap()
    );
    let started = std::time::Instant::now();
    for _ in 0..100 {
        assert!(validate_tree(&stable, &real, &manifest).unwrap());
    }
    eprintln!(
        "{}: {} files, {} directories, {} bytes; full validation mean {:?}",
        real.display(),
        files.len(),
        directories.len(),
        tree_bytes(&real),
        started.elapsed() / 100
    );
    release_all_under(cache.path());
}

#[test]
fn a_valid_legacy_tree_is_verified_and_adopted_without_changing_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"pub const VALUE: u32 = 7;\n")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let recorded = std::fs::read(identity_path(&stable)).unwrap();
    std::fs::remove_file(identity_path(&stable)).unwrap();
    let modified = std::fs::metadata(stable.join("generated.rs"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(stabilize(&real, &root).unwrap(), Some(stable.clone()));
    assert_eq!(std::fs::read(identity_path(&stable)).unwrap(), recorded);
    assert_eq!(
        std::fs::metadata(stable.join("generated.rs"))
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    release_all_under(&root);
}

#[test]
fn identity_bytes_count_toward_stats_and_eviction_of_empty_generated_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    for index in 0..100 {
        write_tree(&real, &[(&format!("empty-{index}"), b"")]);
    }
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let bytes = std::fs::metadata(identity_path(&stable)).unwrap().len();
    assert!(bytes > 1000, "identity dominates an empty-file tree");
    assert_eq!(stats(&root).unwrap().remaining_bytes, bytes);
    release_all_under(&root);
    let preview = collect(&root, Some(bytes - 1), None, true).unwrap();
    assert_eq!(preview.removed_bytes, bytes);
    assert_eq!(preview.remaining_bytes, 0);
    assert_eq!(preview.removed_directories, 1);
    assert!(stable.exists());
    assert_eq!(
        collect(&root, Some(bytes - 1), None, false).unwrap(),
        preview
    );
    assert!(!identity_path(&stable).exists());
    assert_eq!(stats(&root).unwrap().remaining_bytes, 0);
}

#[test]
fn orphaned_identities_are_counted_and_collected_without_a_lease_directory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    std::fs::create_dir_all(&root).unwrap();
    let digest = "a".repeat(64);
    let stable = root.join(&digest);
    let record = identity_path(&stable);
    // Model a failed publication or an older collector removing the tree
    // and lease directory while leaving the record behind.
    std::fs::write(&record, b"record").unwrap();
    assert!(!leases_dir(&root, &digest).exists());
    assert_eq!(stats(&root).unwrap().remaining_bytes, 6);
    assert!(record.exists(), "stats must only measure");
    let lease_path = leases_dir(&root, &digest).join("publisher.lease");
    std::fs::create_dir_all(lease_path.parent().unwrap()).unwrap();
    let mut publisher = mbx_cache_core::open_shared_lock(&lease_path).unwrap();
    publisher.lock().unwrap();
    assert_eq!(
        collect(&root, Some(0), None, false)
            .unwrap()
            .remaining_bytes,
        6
    );
    assert!(record.exists(), "an active publisher keeps its record");
    drop(publisher);
    std::fs::remove_file(lease_path).unwrap();
    std::fs::remove_dir(leases_dir(&root, &digest)).unwrap();
    assert!(!leases_dir(&root, &digest).exists());
    let preview = collect(&root, Some(0), None, true).unwrap();
    assert_eq!(preview.removed_bytes, 6);
    assert_eq!(preview.removed_directories, 0);
    assert_eq!(preview.remaining_bytes, 0);
    assert!(record.exists());
    // Sweep orphaned records even with no age or size limit, like stale leases.
    assert_eq!(collect(&root, None, None, false).unwrap(), preview);
    assert!(!record.exists());
}

#[test]
fn orphan_records_are_swept_before_budgeting_live_trees() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"keep")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    release_all_under(&root);
    let live_bytes = stats(&root).unwrap().remaining_bytes;
    let orphan = identity_path(&root.join("f".repeat(64)));
    std::fs::write(&orphan, b"orphan").unwrap();
    assert_eq!(stats(&root).unwrap().remaining_bytes, live_bytes + 6);
    let preview = collect(&root, Some(live_bytes), None, true).unwrap();
    assert_eq!(preview.removed_directories, 0);
    assert_eq!(preview.removed_bytes, 6);
    assert_eq!(preview.remaining_bytes, live_bytes);
    assert_eq!(
        collect(&root, Some(live_bytes), None, false).unwrap(),
        preview
    );
    assert!(stable.exists());
    assert!(!orphan.exists());
}

#[cfg(unix)]
#[test]
fn a_fifo_identity_falls_back_without_waiting_for_a_writer() {
    use std::os::unix::{
        ffi::OsStrExt as _,
        fs::{FileTypeExt as _, OpenOptionsExt as _},
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"generated")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let record = identity_path(&stable);
    std::fs::remove_file(&record).unwrap();
    let name = std::ffi::CString::new(record.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path; mkfifo only creates that entry.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sent, received) = std::sync::mpsc::channel();
    let held_root = root.clone();
    let held_record = record.clone();
    let validating = std::thread::spawn(move || {
        // Exercise the open itself, modeling replacement after the path stat.
        let opened = open_identity(&held_record).unwrap();
        assert!(opened.metadata().unwrap().file_type().is_fifo());
        drop(opened);
        sent.send(stabilize(&real, &held_root)).unwrap();
    });
    let result = received.recv_timeout(Duration::from_secs(2));
    let rescue = if matches!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
        // Keep a writer available until the worker exits, even if a loaded
        // runner delays a broken blocking open until after this timeout.
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&record)
                .unwrap(),
        )
    } else {
        None
    };
    validating.join().unwrap();
    drop(rescue);
    assert_eq!(
        result
            .expect("identity validation blocked on a FIFO")
            .unwrap(),
        None
    );
    assert!(stable.is_dir());
    assert!(
        std::fs::symlink_metadata(record)
            .unwrap()
            .file_type()
            .is_fifo()
    );
    release_all_under(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn an_oversized_identity_falls_back_without_allocating_its_length() {
    use std::os::unix::process::CommandExt as _;
    const CHILD_ENV: &str = "MBX_TEST_OVERSIZED_IDENTITY";
    if std::env::var_os(CHILD_ENV).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "out_dir::tests::an_oversized_identity_falls_back_without_allocating_its_length",
                "--exact",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1");
        // SAFETY: the child only calls setrlimit before exec, without taking
        // locks or allocating. The limit protects the host if validation regresses.
        unsafe {
            child.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 512 * 1024 * 1024,
                    rlim_max: 512 * 1024 * 1024,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"generated")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let record = identity_path(&stable);
    // Sparse: large logical length without consuming the same disk space.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&record)
        .unwrap()
        .set_len(2 * 1024 * 1024 * 1024)
        .unwrap();
    assert_eq!(stabilize(&real, &root).unwrap(), None);
    assert!(stable.is_dir());
    assert_eq!(
        std::fs::metadata(record).unwrap().len(),
        2 * 1024 * 1024 * 1024
    );
    release_all_under(&root);
}

#[test]
fn oversized_shared_files_are_rejected_before_content_hashing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"generated")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&stable, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let extra = stable.join("extra");
    std::fs::File::create(&extra)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    assert!(
        !same_layout(&real, &stable).unwrap(),
        "extra paths fail metadata validation"
    );
    assert_eq!(stabilize(&real, &root).unwrap(), None);
    std::fs::remove_file(extra).unwrap();
    let grown = stable.join("generated.rs");
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(&grown).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&grown, permissions).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&grown, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(grown)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    assert!(
        !same_layout(&real, &stable).unwrap(),
        "length changes fail metadata validation"
    );
    assert_eq!(stabilize(&real, &root).unwrap(), None);
    release_all_under(&root);
}

#[cfg(unix)]
#[test]
fn a_dangling_digest_symlink_falls_back_without_replacing_its_identity() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"generated")]);
    let stable = stabilize(&real, &root).unwrap().unwrap();
    let record = identity_path(&stable);
    let original = b"existing identity must not be replaced".to_vec();
    std::fs::write(&record, &original).unwrap();
    remove_tree(&stable).unwrap();
    std::os::unix::fs::symlink(directory.path().join("missing"), &stable).unwrap();
    assert_eq!(stabilize(&real, &root).unwrap(), None);
    assert!(
        std::fs::symlink_metadata(&stable)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(record).unwrap(), original);
    release_all_under(&root);
}

#[test]
fn an_orphan_skipped_while_leased_waits_for_the_next_accounted_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("out-dirs");
    let real = directory.path().join("real");
    write_tree(&real, &[("generated.rs", b"generated")]);
    stabilize(&real, &root).unwrap().unwrap();
    release_all_under(&root);
    let digest = "f".repeat(64);
    let record = identity_path(&root.join(&digest));
    std::fs::write(&record, b"orphan").unwrap();
    let lease_path = leases_dir(&root, &digest).join("publisher.lease");
    std::fs::create_dir_all(lease_path.parent().unwrap()).unwrap();
    let mut lock = mbx_cache_core::open_shared_lock(&lease_path).unwrap();
    lock.lock().unwrap();
    let mut publisher = Some(lock);
    let outcome = collect_with(&root, Some(0), None, false, retired::sweep, || {
        // The first sweep saw a publisher; it exits before lease cleanup.
        drop(publisher.take());
    })
    .unwrap();
    assert!(publisher.is_none());
    assert!(
        record.exists(),
        "lease cleanup must not delete accounted records"
    );
    assert_eq!(outcome.remaining_bytes, 6);
    assert_eq!(stats(&root).unwrap().remaining_bytes, 6);
    let next = collect(&root, None, None, false).unwrap();
    assert_eq!(next.removed_bytes, 6);
    assert_eq!(next.remaining_bytes, 0);
    assert!(!record.exists());
}

#[test]
fn a_crate_that_may_assemble_an_untracked_file_is_found() {
    let directory = tempfile::tempdir().unwrap();
    let (tree, sources) = (
        directory.path().join("tree"),
        directory.path().join("sources"),
    );
    let old = "/work/target/debug/build/app-0123456789abcdef/out";
    let new = "/work/target/debug/build/app/0123456789abcdef/out";
    let clean = b"pub const A: u8 = 1; // built for wasm\n";
    let reset = || {
        write_tree(
            &tree,
            &[
                ("nested/generated.rs", clean),
                // An object file whose debug info names where it was compiled.
                (
                    "native.o",
                    format!("\x7fELF\0{old}\0{new}\0")
                        .bytes()
                        .chain([0xe8, 0xff])
                        .collect::<Vec<_>>()
                        .as_slice(),
                ),
            ],
        );
        write_tree(&sources, &[("main.rs", clean), ("nested/module.rs", clean)]);
    };
    let found = |out_dir: &str, value: &str| {
        UntrackedAssembly::from_out_dir(Path::new(out_dir), &tree).is_none_or(|assembly| {
            assembly.possible_with(
                &sources.join("main.rs"),
                &tree,
                &[],
                [("BLOB".into(), value.into())].into_iter(),
            )
        })
    };
    reset();
    for out_dir in [old, new] {
        assert!(!found(out_dir, "/work/target/debug/build/other/out"));
        assert!(found(out_dir, &format!("{out_dir}/blob")));
        assert!(found(out_dir, &format!("/private{out_dir}/blob")));
    }
    assert!(found("/", ""), "a unit without a name cannot be ruled out");

    for text in [
        r#"const BLOB: &str = "C:\\t\\build\\app\\0123456789abcdef\\out\\blob";"#,
        // rustc accepts a zero byte in a source file.
        "const ZERO: &[u8] = b\"\0\"; // /t/build/app/0123456789abcdef/out",
        "core::arch::global_asm!(blob!());",
        "use core::arch::{global_asm as assemble};",
        "asm!(\".incbin \\\"blob\\\"\")",
    ] {
        for file in [
            tree.join("nested/generated.rs"),
            sources.join("nested/module.rs"),
        ] {
            reset();
            assert!(!found(new, ""));
            std::fs::write(&file, text).unwrap();
            assert!(found(new, ""), "{text} in {}", file.display());
        }
    }

    // Too large to be split into tokens, whatever its assembly is.
    reset();
    let split = format!(
        "use core::arch::{{asm\nas assemble}};{}",
        " ".repeat(crate::assembly::SOURCE_LIMIT as usize)
    );
    let file = sources.join("nested/module.rs");
    std::fs::write(&file, split).unwrap();
    let assembly = UntrackedAssembly::from_out_dir(Path::new(new), &tree.join("digest")).unwrap();
    assert!(assembly.in_files(&[file]));

    // Assembly that cannot read a file.
    for text in [
        "use core::arch::asm; fn f() { unsafe { asm!(\"nop\") } }",
        "fn f() { unsafe { std::arch::asm!(\"call {0}\", in(reg) address, options(noreturn)) } }",
    ] {
        for file in [
            tree.join("nested/generated.rs"),
            sources.join("nested/module.rs"),
        ] {
            reset();
            std::fs::write(&file, text).unwrap();
            assert!(!found(new, ""), "{text} in {}", file.display());
            std::fs::write(&file, format!("{text}; // {new}")).unwrap();
            assert!(found(new, ""), "the unit is still looked for");
        }
    }

    // A file compiled from somewhere else, as dep-info lists it.
    let elsewhere = directory.path().join("shared.inc");
    let assembly = UntrackedAssembly::from_out_dir(Path::new(new), &tree.join("digest")).unwrap();
    std::fs::write(&elsewhere, clean).unwrap();
    let listed = [
        elsewhere.clone(),
        directory.path().join("deleted.rs"),
        tree.join("digest/of/an/earlier/build.rs"),
    ];
    assert!(!assembly.in_files(&listed));
    std::fs::write(&elsewhere, "core::arch::global_asm!(blob!());").unwrap();
    assert!(assembly.in_files(&listed));

    reset();
    std::fs::remove_dir_all(&sources).unwrap();
    assert!(found(new, ""), "sources that cannot be read are not clean");
}

#[test]
fn without_dep_info_assembly_from_another_file_counts() {
    let assembles = |sources: &[(&str, &str)]| {
        let directory = tempfile::tempdir().unwrap();
        for (name, text) in sources {
            std::fs::write(directory.path().join(name), text).unwrap();
        }
        super::may_assemble_an_untracked_file(&directory.path().join("lib.rs"))
    };
    let included = "core::arch::global_asm!(include_str!(\"../asm/start.s\"));";
    let embedded = "core::arch::global_asm!(\".incbin \\\"blob\\\"\");";
    assert!(assembles(&[
        ("lib.rs", "mod start;"),
        ("start.rs", included)
    ]));
    assert!(assembles(&[("lib.rs", embedded)]));
    let nop = "pub fn f() { unsafe { core::arch::asm!(\"nop\") } }";
    let text = "pub const TEXT: &str = include_str!(\"a.txt\");";
    assert!(!assembles(&[("lib.rs", nop), ("text.rs", text)]));
    assert!(!assembles(&[("lib.rs", "// .incbin")]));
    let field = "pub fn g(c: &Cfg) -> u8 { if c.include { 1 } else { 0 } }";
    assert!(!assembles(&[("lib.rs", nop), ("config.rs", field)]));
}

/// An earlier build's dep-info can list a file that has since become a pipe,
/// which nothing may ever write to.
#[cfg(unix)]
#[test]
fn a_listed_pipe_is_not_opened() {
    use std::os::unix::ffi::OsStrExt as _;
    let directory = tempfile::tempdir().unwrap();
    let pipe = directory.path().join("old.txt");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path; mkfifo only creates that entry.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let source = directory.path().join("lib.rs");
    std::fs::write(
        &source,
        "core::arch::global_asm!(\".incbin \\\"blob\\\"\");",
    )
    .unwrap();
    let link = directory.path().join("link.rs");
    std::os::unix::fs::symlink(&source, &link).unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    // Left behind if it blocks, so that the test fails instead of waiting.
    std::thread::spawn(move || {
        let _ = sent.send([
            super::assembles_an_untracked_file(std::slice::from_ref(&pipe)),
            super::assembles_an_untracked_file(&[pipe, link]),
        ]);
    });
    assert_eq!(
        received.recv_timeout(Duration::from_secs(10)),
        Ok([false, true])
    );
}
