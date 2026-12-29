// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use crate::config::TargetSettings;

fn test_config(root: &Path, views: bool) -> Config {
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
fn checkout(root: &Path, name: &str) -> PathBuf {
    let workspace = root.join(name);
    std::fs::create_dir_all(&workspace).unwrap();
    workspace
}

#[test]
fn places_the_default_target_directory_under_the_managed_root() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");

    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();

    assert!(managed.is_absolute(), "the shim maps only absolute roots");
    assert!(managed.starts_with(views_root(&config.target.root)));
    assert!(managed.is_dir());
    assert_eq!(
        std::fs::read_link(workspace.join("target")).unwrap(),
        managed,
        "the workspace should still have a target directory to reach"
    );
    assert_eq!(stats(&config.target.root).unwrap().views, 0);
}

#[test]
fn junction_reparse_names_handles_drive_verbatim_and_unc_paths() {
    let encode = |value: &str| value.encode_utf16().collect::<Vec<u16>>();
    for (input, expected_sub, expected_print) in [
        (r"C:\views\abc", r"\??\C:\views\abc", r"C:\views\abc"),
        (r"\??\C:\views\abc", r"\??\C:\views\abc", r"C:\views\abc"),
        (r"\\?\C:\views\abc", r"\??\C:\views\abc", r"C:\views\abc"),
        (
            r"\\server\share\views\abc",
            r"\??\UNC\server\share\views\abc",
            r"\\server\share\views\abc",
        ),
        (
            r"\\?\UNC\server\share\views\abc",
            r"\??\UNC\server\share\views\abc",
            r"\\server\share\views\abc",
        ),
        (
            r"\\?\unc\server\share\views\abc",
            r"\??\UNC\server\share\views\abc",
            r"\\server\share\views\abc",
        ),
        (
            r"\\?\Unc\server\share\views\abc",
            r"\??\UNC\server\share\views\abc",
            r"\\server\share\views\abc",
        ),
        (
            r"\??\unc\server\share\views\abc",
            r"\??\UNC\server\share\views\abc",
            r"\\server\share\views\abc",
        ),
    ] {
        let (sub, print) = junction_reparse_names(&encode(input));
        assert_eq!(sub, encode(expected_sub), "substitute name for {input}");
        assert_eq!(print, encode(expected_print), "print name for {input}");
    }
}

#[test]
fn windows_link_target_comparison_normalizes_verbatim_and_case() {
    let encode = |value: &str| value.encode_utf16().collect::<Vec<u16>>();
    for (left, right) in [
        (r"C:\views\abc", r"\\?\C:\views\abc"),
        (r"C:\views\abc", r"\??\C:\views\abc"),
        (r"c:\Views\abc\", r"C:\views\abc"),
        (r"C:/views/abc", r"\\?\C:\views\abc"),
        (
            r"\\server\share\views\abc",
            r"\\?\UNC\server\share\views\abc",
        ),
        (
            r"\\SERVER\share\views\abc",
            r"\\?\unc\server\share\views\abc",
        ),
    ] {
        assert!(
            same_windows_path_utf16(&encode(left), &encode(right)),
            "expected {left} and {right} to match"
        );
    }
    assert!(!same_windows_path_utf16(
        &encode(r"C:\views\abc"),
        &encode(r"C:\views\def")
    ));
}

#[test]
fn windows_verbatim_wide_nul_prefixes_drive_unc_and_rejects_nul() {
    let encode = |value: &str| value.encode_utf16().collect::<Vec<u16>>();
    let encode_nul = |value: &str| {
        value
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let long_path = format!(r"C:\{}\target", "a".repeat(300));
    let long_expected = format!(r"\\?\{long_path}");
    for (input, expected) in [
        (r"C:\views\target", r"\\?\C:\views\target"),
        (r"C:/views/target", r"\\?\C:\views\target"),
        (r"\\?\C:\views\target", r"\\?\C:\views\target"),
        (r"\??\C:\views\target", r"\\?\C:\views\target"),
        (r"\\server\share\target", r"\\?\UNC\server\share\target"),
        (
            r"\??\unc\server\share\target",
            r"\\?\UNC\server\share\target",
        ),
        (long_path.as_str(), long_expected.as_str()),
    ] {
        assert_eq!(
            windows_verbatim_wide_nul(&encode(input)).unwrap(),
            encode_nul(expected),
            "verbatim encoding for {input}"
        );
    }
    let with_nul = vec![b'C' as u16, b':' as u16, 0, b'a' as u16];
    let error = windows_verbatim_wide_nul(&with_nul).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn junction_reparse_buffer_encodes_layout_and_rejects_oversized_paths() {
    const MOUNT_POINT_TAG: u32 = 0xA000_0003;
    const MAX_REPARSE_BYTES: usize = 16 * 1024;

    let target: Vec<u16> = r"C:\a".encode_utf16().collect();
    let buffer = junction_reparse_buffer(&target, MOUNT_POINT_TAG, MAX_REPARSE_BYTES).unwrap();
    let sub_bytes = r"\??\C:\a".len() * 2;
    let print_bytes = r"C:\a".len() * 2;
    let reparse_data_length = 8 + sub_bytes + 2 + print_bytes + 2;
    assert_eq!(buffer.len(), 8 + reparse_data_length);
    assert_eq!(
        u32::from_le_bytes(buffer[0..4].try_into().unwrap()),
        MOUNT_POINT_TAG
    );
    assert_eq!(
        u16::from_le_bytes(buffer[4..6].try_into().unwrap()) as usize,
        reparse_data_length
    );
    assert_eq!(u16::from_le_bytes(buffer[6..8].try_into().unwrap()), 0);
    assert_eq!(u16::from_le_bytes(buffer[8..10].try_into().unwrap()), 0);
    assert_eq!(
        u16::from_le_bytes(buffer[10..12].try_into().unwrap()) as usize,
        sub_bytes
    );
    assert_eq!(
        u16::from_le_bytes(buffer[12..14].try_into().unwrap()) as usize,
        sub_bytes + 2
    );
    assert_eq!(
        u16::from_le_bytes(buffer[14..16].try_into().unwrap()) as usize,
        print_bytes
    );
    assert_eq!(
        &buffer[16 + sub_bytes..16 + sub_bytes + 2],
        &0u16.to_le_bytes()
    );
    assert_eq!(&buffer[buffer.len() - 2..], &0u16.to_le_bytes());

    let oversized = vec![b'a' as u16; MAX_REPARSE_BYTES / 2];
    let error =
        junction_reparse_buffer(&oversized, MOUNT_POINT_TAG, MAX_REPARSE_BYTES).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[cfg(windows)]
#[test]
fn falls_back_to_a_junction_only_when_symlink_privilege_is_missing() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD};

    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("managed");
    let link = directory.path().join("target");
    let denied = std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
    let error = junction_on_privilege_error(&source, &link, Err(denied)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    assert!(!link.exists());

    let no_privilege = || {
        Err(std::io::Error::from_raw_os_error(
            ERROR_PRIVILEGE_NOT_HELD as i32,
        ))
    };
    junction_on_privilege_error(&source, &link, no_privilege()).unwrap();
    assert_eq!(std::fs::read_link(&link).unwrap(), source);

    std::fs::create_dir(&source).unwrap();
    std::fs::write(link.join("artifact"), b"cached").unwrap();
    let existing_error = junction_on_privilege_error(&source, &link, no_privilege()).unwrap_err();
    assert_eq!(existing_error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(source.join("artifact")).unwrap(), b"cached");
    remove_link(&link).unwrap();
    assert!(source.join("artifact").is_file());
}

#[cfg(windows)]
#[test]
fn restore_backup_removes_a_managed_junction() {
    let directory = tempfile::tempdir().unwrap();
    let managed = directory.path().join("managed");
    let target_dir = directory.path().join("target");
    let backup = directory.path().join("target-backup");
    std::fs::create_dir(&managed).unwrap();
    std::fs::create_dir(&backup).unwrap();
    std::fs::write(backup.join("old"), b"keep-me").unwrap();
    create_junction(&managed, &target_dir).unwrap();

    restore_backup(&target_dir, &managed, &backup).unwrap();
    assert_eq!(std::fs::read(target_dir.join("old")).unwrap(), b"keep-me");
    assert!(managed.is_dir());
}

#[cfg(windows)]
#[test]
fn existing_junction_to_empty_view_is_not_treated_as_real_directory() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let managed = view_dir(&config.target.root, &workspace);
    std::fs::create_dir_all(&managed).unwrap();
    create_junction(&managed, &target).unwrap();

    let metadata = std::fs::symlink_metadata(&target).unwrap();
    assert!(is_directory_link(&target, &metadata));
    assert!(!is_real_dir(&target, &metadata));
    assert!(!can_remove_existing(&config, &workspace, &target, false));

    assert!(adopt_existing(&config, &workspace, &target, false).is_err());
    assert!(managed.is_dir());
    assert!(same_link_target(
        &std::fs::read_link(&target).unwrap(),
        &managed
    ));
    assert_eq!(place(&config, &workspace, &target, false).unwrap(), managed);
}

#[test]
fn concurrent_retirements_get_distinct_staging_paths() {
    let directory = tempfile::tempdir().unwrap();
    let view = directory.path().join("v1/0123456789abcdef");

    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| removal_path(&view));
        let second = scope.spawn(|| removal_path(&view));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(first, second);
}

#[test]
fn target_link_shortcut_requires_an_unambiguous_file_pattern() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join(".gitignore");
    assert!(!target_explicitly_ignored(workspace.path()));
    for (rules, expected) in [
        // Directory-only patterns do not match a symlink.
        ("target/\n", false),
        ("/target/\n", false),
        // Safe unrelated negations after `/target` or `target`.
        ("!/target\ntarget\n", true),
        ("/target\r\n!.env.sample\r\n", true),
        (
            "/target\nfuzz/corpus/*/*\n!fuzz/corpus/*/basic\n!fuzz/corpus/*/invalid_algorithm\n",
            true,
        ),
        ("/target\n!/foo/bar\n", true),
        ("/target\n!docs/readme.md\n", true),
        ("/target\n!README.md\n", true),
        ("/target\n!target-extra/foo\n", true),
        ("target\n!foo/*\n", true),
        ("/target\n!foo/\n", true),
        // Dangerous negations that must still defer to `git check-ignore`.
        ("target\n!target\n", false),
        ("target\n!/target\n", false),
        ("/target\n!target/\n", false),
        ("/target\n!/target/\n", false),
        ("/target\n!target/foo\n", false),
        ("/target\n!Target \n", false),
        ("/target\n!*\n", false),
        ("/target\n!t*\n", false),
        ("/target\n!/t*\n", false),
        ("/target\n!*target\n", false),
        ("/target\n![t]arget\n", false),
        ("/target\n!t?rget\n", false),
        ("/target\n!**/*\n", false),
        ("/target\n!**/target\n", false),
        ("/target\n!t\\arget\n", false),
        ("/target\n!foo/bar\\ \n", false),
        ("/target\n!\n", false),
        ("/target\n!/\n", false),
        ("/target\n!//foo\n", false),
        ("/target\n!./target\n", false),
        ("/target\n!../target\n", false),
    ] {
        std::fs::write(&path, rules).unwrap();
        assert_eq!(
            target_explicitly_ignored(workspace.path()),
            expected,
            "{rules:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_gitignore_cannot_prove_the_target_is_ignored() {
    let workspace = tempfile::tempdir().unwrap();
    let rules = workspace.path().join("rules");
    std::fs::write(&rules, "/target\n").unwrap();
    std::os::unix::fs::symlink(rules, workspace.path().join(".gitignore")).unwrap();
    assert!(!target_explicitly_ignored(workspace.path()));
}

#[cfg(unix)]
#[test]
fn a_directory_only_gitignore_still_hides_the_managed_link() {
    let directory = tempfile::tempdir().unwrap();
    let spelling = tempfile::tempdir().unwrap();
    let repository = spelling.path().join("repository");
    symlink_dir(directory.path(), &repository).unwrap();
    let workspace = checkout(&repository, "project");
    assert!(
        Command::new("git")
            .current_dir(directory.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(repository.join(".gitignore"), "target/\n").unwrap();
    let config = test_config(directory.path(), true);

    place(&config, &workspace, &workspace.join("target"), false).unwrap();

    assert_eq!(
        std::fs::read_to_string(repository.join(".gitignore")).unwrap(),
        "target/\n",
        "mbx should not change a tracked project file"
    );
    assert!(
        Command::new("git")
            .current_dir(&repository)
            .args(["check-ignore", "--quiet", "--no-index", "--"])
            .arg("project/target")
            .status()
            .unwrap()
            .success(),
        "the repository-local exclude should match the symlink"
    );
    let exclude = std::fs::read_to_string(directory.path().join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|line| line == "/project/target"));
}

#[test]
fn placing_a_target_directory_twice_reaches_the_same_one() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");

    let first = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    let second = place(&config, &workspace, &workspace.join("target"), false).unwrap();

    assert_eq!(first, second);
    assert_eq!(stats(&config.target.root).unwrap().views, 0);
}

#[test]
fn changing_roots_preserves_a_target_while_cargo_is_writing_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    let first = test_config(&directory.path().join("first"), true);
    let second = test_config(&directory.path().join("second"), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let old = place(&first, &workspace, &target, false).unwrap();
    let fingerprint = old.join("release/.fingerprint/example-hash");
    std::fs::create_dir_all(&fingerprint).unwrap();
    let mut cargo_lock = fslock::LockFile::open(&old.join("release/.cargo-lock")).unwrap();
    cargo_lock.lock().unwrap();

    assert!(place(&second, &workspace, &target, false).is_none());

    assert_eq!(std::fs::read_link(&target).unwrap(), old);
    // Cargo may retain the resolved old path while consuming rustc's output.
    std::fs::write(fingerprint.join("output-lib-example"), b"warning\n").unwrap();
    assert!(old.with_extension("json").is_file());
}

#[test]
fn replaces_an_outdated_managed_target_link() {
    let directory = tempfile::tempdir().unwrap();
    let first = test_config(&directory.path().join("first"), true);
    let second = test_config(&directory.path().join("second"), true);
    let workspace = checkout(directory.path(), "project");
    let old = place(&first, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(old.join("artifact"), b"outputs").unwrap();
    // A finished build leaves its lock file behind. Nothing holds it, so the
    // view moves -- and it only can if placement stopped holding it too.
    std::fs::create_dir_all(old.join("release")).unwrap();
    std::fs::write(old.join("release/.cargo-lock"), b"").unwrap();

    let new = place(&second, &workspace, &workspace.join("target"), false).unwrap();

    assert_ne!(old, new);
    assert_eq!(std::fs::read_link(workspace.join("target")).unwrap(), new);
    assert!(new.join("artifact").is_file(), "the old view should move");
    assert!(new.join("release/.cargo-lock").is_file());
    assert!(!old.exists(), "the old root must not retain an orphan");
    assert_eq!(stats(&first.target.root).unwrap(), ViewStats::default());
    assert_eq!(stats(&second.target.root).unwrap().views, 1);
}

#[test]
fn leaves_somebody_elses_dangling_link_alone() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let elsewhere = directory.path().join("missing");
    symlink_dir(&elsewhere, &target).unwrap();

    assert!(place(&config, &workspace, &target, false).is_none());
    assert_eq!(std::fs::read_link(target).unwrap(), elsewhere);
}

#[test]
fn leaves_another_live_checkouts_view_alone() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let original = checkout(directory.path(), "original");
    let copied = checkout(directory.path(), "copied");
    let managed = place(&config, &original, &original.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), b"outputs").unwrap();
    symlink_dir(&managed, &copied.join("target")).unwrap();

    assert!(place(&config, &copied, &copied.join("target"), false).is_none());

    assert_eq!(std::fs::read_link(copied.join("target")).unwrap(), managed);
    assert!(managed.join("artifact").exists());
    assert_eq!(stats(&config.target.root).unwrap().views, 1);
}

#[test]
fn leaves_the_target_directory_alone_when_disabled() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), false);
    let workspace = checkout(directory.path(), "project");

    assert!(place(&config, &workspace, &workspace.join("target"), false).is_none());
    assert!(!workspace.join("target").exists());
}

#[test]
fn only_an_unrequested_real_default_target_can_be_removed() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();

    assert!(can_remove_existing(&config, &workspace, &target, false));
    assert!(!can_remove_existing(&config, &workspace, &target, true));
    assert!(!can_remove_existing(
        &config,
        &workspace,
        &workspace.join("somewhere-else"),
        false
    ));
    assert!(!can_remove_existing(
        &test_config(directory.path(), false),
        &workspace,
        &target,
        false
    ));
}

#[test]
fn restoring_an_explicit_default_target_keeps_it_in_the_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"restored output").unwrap();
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
    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    let restored = crate::workspace_state::restore(
        &config,
        &store,
        &additions.attachments[crate::workspace_state::ATTACHMENT],
        &workspace,
        &target,
        true,
        &lease,
    )
    .unwrap();

    assert!(restored.is_some());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"restored output"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert!(!view_dir(&config.target.root, &workspace).exists());
    assert!(!view_record_path(&config.target.root, &workspace).exists());
}

#[test]
fn a_workspace_state_restore_records_the_use_of_what_it_materialized() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"restored output").unwrap();
    let store = config.store_dir();
    let cas = mbx_cache_core::LocalCas::new(&store);
    // Already in the store, so the state refers to it rather than inlining it.
    let artifact = mbx_cache_core::CacheDigest::blake3(b"restored output");
    cas.store_bytes(&artifact, b"restored output").unwrap();
    let additions = crate::workspace_state::capture(
        &store,
        &[mbx_cache_store::WorkspaceTarget {
            workspace_root: workspace.clone(),
            target_dir: target.clone(),
        }],
    )
    .unwrap();
    std::fs::remove_dir_all(&target).unwrap();
    let long_ago = std::time::SystemTime::now() - 3 * mbx_cache_core::USE_REFRESH;
    let objects: Vec<_> = additions
        .objects
        .iter()
        .map(|digest| cas.path_for(digest).unwrap())
        .collect();
    assert!(objects.contains(&cas.path_for(&artifact).unwrap()));
    for path in &objects {
        let time = filetime::FileTime::from_system_time(long_ago);
        crate::filetime_compat::set_file_times(path, time, time).unwrap();
    }
    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();
    let before = std::time::SystemTime::now() - std::time::Duration::from_secs(1);

    let restored = crate::workspace_state::restore(
        &config,
        &store,
        &additions.attachments[crate::workspace_state::ATTACHMENT],
        &workspace,
        &target,
        true,
        &lease,
    )
    .unwrap();

    assert!(restored.is_some());
    for path in &objects {
        let metadata = std::fs::metadata(path).unwrap();
        assert!(metadata.accessed().unwrap() >= before, "{}", path.display());
        assert_eq!(metadata.modified().unwrap(), long_ago);
    }
}

#[test]
fn a_failed_migration_restores_existing_outputs() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"old output").unwrap();

    let outcome = migrate_existing_with(&config, &workspace, &target, false, || None).unwrap();

    assert_eq!(outcome, MigrationOutcome::default());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"old output"
    );
}

#[test]
fn restoring_workspace_state_refreshes_the_managed_view_record() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"restored output").unwrap();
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
    let lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();
    let record_path = view_record_path(&config.target.root, &workspace);
    let before_restore = now_secs();

    let restored = crate::workspace_state::restore_with(
        &config,
        &store,
        &additions.attachments[crate::workspace_state::ATTACHMENT],
        &workspace,
        &target,
        false,
        &lease,
        || {
            let mut record = read_view_record(&record_path).unwrap();
            record.updated_secs = 1;
            std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        },
    )
    .unwrap();

    assert!(restored.is_some());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"restored output"
    );
    assert!(read_view_record(&record_path).unwrap().updated_secs >= before_restore);
    drop(lease);
    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(3600)),
        false,
    )
    .unwrap();
    assert_eq!(outcome.removed_views, 0);
    assert!(target.join("artifact").is_file());
}

#[test]
fn a_preparation_failure_restores_existing_outputs_and_record_state() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"old output").unwrap();
    let managed = view_dir(&config.target.root, &workspace);
    std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
    std::fs::write(&managed, b"not a directory").unwrap();

    let outcome = migrate_existing(&config, &workspace, &target, false).unwrap();

    assert_eq!(outcome, MigrationOutcome::default());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"old output"
    );
    assert_eq!(std::fs::read(&managed).unwrap(), b"not a directory");
    assert!(!view_record_path(&config.target.root, &workspace).exists());
}

#[cfg(unix)]
#[test]
fn a_successful_migration_removes_old_outputs_after_placement() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"old output").unwrap();
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("not-cleaned"), vec![0; 1024]).unwrap();
    symlink_dir(&elsewhere, &target.join("external-link")).unwrap();

    let outcome = migrate_existing(&config, &workspace, &target, false).unwrap();
    let managed = outcome.managed.unwrap();

    assert_eq!(std::fs::read_link(&target).unwrap(), managed);
    assert!(!target.join("artifact").exists());
    assert_eq!(outcome.removed_bytes, Some(10));
    assert!(elsewhere.join("not-cleaned").is_file());
    assert_eq!(stats(&config.target.root).unwrap().views, 0);
}

#[test]
fn adopting_an_existing_target_keeps_its_outputs_under_the_managed_root() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact"), b"old output").unwrap();

    assert!(can_move_existing(&config, &workspace, &target));
    let outcome = adopt_existing(&config, &workspace, &target, false).unwrap();
    let managed = outcome.managed.clone().unwrap();

    assert_eq!(outcome.adopted_bytes, 10);
    assert_eq!(std::fs::read_link(&target).unwrap(), managed);
    assert_eq!(
        std::fs::read(managed.join("debug/artifact")).unwrap(),
        b"old output"
    );
    assert_eq!(
        std::fs::read(target.join("debug/artifact")).unwrap(),
        b"old output",
        "the outputs should still be reachable through the link"
    );
    assert!(view_record_path(&config.target.root, &workspace).exists());
    assert_eq!(stats(&config.target.root).unwrap().views, 1);
    let leftovers: Vec<_> = std::fs::read_dir(&workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "target")
        .collect();
    assert!(
        leftovers.is_empty(),
        "no backup should remain: {leftovers:?}"
    );
}

#[test]
fn a_declined_adoption_restores_existing_outputs() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"old output").unwrap();

    let outcome = adopt_existing_with(&config, &workspace, &target, false, || None).unwrap();

    assert_eq!(outcome, AdoptionOutcome::default());
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"old output"
    );
    assert!(!view_record_path(&config.target.root, &workspace).exists());
}

#[test]
fn adoption_refuses_a_directory_cargo_is_using() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact"), b"old output").unwrap();
    let lock_path = target.join("debug/.cargo-lock");
    std::fs::write(&lock_path, b"").unwrap();
    let mut build = fslock::LockFile::open(&lock_path).unwrap();
    build.lock().unwrap();

    let error = adopt_existing(&config, &workspace, &target, false).unwrap_err();

    assert!(
        format!("{error:#}").contains("Cargo is using"),
        "unexpected error: {error:#}"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert_eq!(
        std::fs::read(target.join("debug/artifact")).unwrap(),
        b"old output"
    );
    assert!(!view_record_path(&config.target.root, &workspace).exists());
    assert!(!view_dir(&config.target.root, &workspace).exists());
    // Closed, not merely unlocked: Cargo closes its lock when it finishes,
    // and Windows will not rename a directory holding an open handle.
    drop(build);

    let outcome = adopt_existing(&config, &workspace, &target, false).unwrap();

    assert!(outcome.managed.is_some());
    assert_eq!(
        std::fs::read(target.join("debug/artifact")).unwrap(),
        b"old output"
    );
}

#[test]
fn adoption_waits_for_a_collection_cleaning_the_directory() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact"), b"old output").unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
    // What a collection holds while it cleans a directory mbx does not
    // manage: the directory's lease, exclusively, and then Cargo's locks.
    let lock = crate::target_plain::lock_path(&config.target.root, &target);
    let reservation = try_reserve_lock(&lock, &target).unwrap();
    let locks = cargo_locks(&target).unwrap().unwrap();
    let cleaning = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(locks);
        drop(reservation);
    });

    let outcome = adopt_existing(&config, &workspace, &target, false).unwrap();

    cleaning.join().unwrap();
    assert_eq!(
        std::fs::read_link(&target).unwrap(),
        outcome.managed.unwrap()
    );
    assert_eq!(
        std::fs::read(target.join("debug/artifact")).unwrap(),
        b"old output"
    );
}

#[test]
fn adoption_leaves_a_directory_a_command_is_still_running_in() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact"), b"old output").unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
    // What `mbx test` holds with views off once Cargo has compiled and the
    // tests run: the directory's lease, and none of Cargo's locks.
    let running = crate::target_plain::lease(&config.target.root, &target).unwrap();

    let error = adopt_existing(&config, &workspace, &target, false).unwrap_err();

    assert!(
        format!("{error:#}").contains("another command is using"),
        "{error:#}"
    );
    assert!(!target.is_symlink());
    assert_eq!(
        std::fs::read(target.join("debug/artifact")).unwrap(),
        b"old output"
    );
    assert!(!is_recorded(&config.target.root, &workspace));

    drop(running);
    let outcome = adopt_existing(&config, &workspace, &target, false).unwrap();
    assert_eq!(
        std::fs::read_link(&target).unwrap(),
        outcome.managed.unwrap()
    );
}

#[test]
fn adoption_keeps_a_collection_out_until_the_directory_has_moved() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(target.join("debug/artifact"), b"old output").unwrap();
    let lock = crate::target_plain::lock_path(&config.target.root, &target);
    let mut held_after_the_move = false;

    // Placement runs once the directory has moved, and declines here.
    let outcome = adopt_existing_with(&config, &workspace, &target, false, || {
        held_after_the_move = try_reserve_lock(&lock, &target).is_none();
        None
    })
    .unwrap();

    assert!(held_after_the_move);
    assert_eq!(outcome, AdoptionOutcome::default());
    assert!(
        try_reserve_lock(&lock, &target).is_some(),
        "the lease ends with the adoption"
    );
}

#[test]
fn adoption_sees_a_lock_in_an_editors_cross_compiled_profile() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    // Three levels down: an editor's own target directory, a target triple,
    // and the profile. Cargo's outputs beside a lock are never entered, so a
    // lock hidden inside one of those must not count either way.
    let profile = target.join("rust-analyzer/x86_64-unknown-linux-gnu/debug");
    std::fs::create_dir_all(profile.join("deps")).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    std::fs::write(profile.join("deps/.cargo-lock"), b"").unwrap();
    let mut decoy = fslock::LockFile::open(&profile.join("deps/.cargo-lock")).unwrap();
    decoy.lock().unwrap();
    assert!(
        cargo_locks(&target).unwrap().is_some(),
        "a lock inside an output directory is not Cargo's"
    );
    // The same name directly under the target directory is a custom profile,
    // whose lock counts.
    std::fs::create_dir_all(target.join("deps")).unwrap();
    std::fs::write(target.join("deps/.cargo-lock"), b"").unwrap();
    let mut custom = fslock::LockFile::open(&target.join("deps/.cargo-lock")).unwrap();
    custom.lock().unwrap();
    assert!(
        cargo_locks(&target).unwrap().is_none(),
        "a custom profile named like an output directory still holds Cargo's lock"
    );
    drop(custom);
    let mut build = fslock::LockFile::open(&profile.join(".cargo-lock")).unwrap();
    build.lock().unwrap();

    let error = adopt_existing(&config, &workspace, &target, false).unwrap_err();

    assert!(
        format!("{error:#}").contains("Cargo is using"),
        "unexpected error: {error:#}"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
}

#[test]
fn an_occupied_view_leaves_the_outputs_where_they_are() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"old output").unwrap();
    // A view with no record but with contents is not this adoption's to
    // replace, so it must back out before anything has moved.
    let managed = view_dir(&config.target.root, &workspace);
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::write(managed.join("stranded"), b"unrecorded").unwrap();

    let error = adopt_existing(&config, &workspace, &target, false).unwrap_err();

    assert!(
        error.to_string().contains("could not replace"),
        "unexpected error: {error:#}"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_dir());
    assert_eq!(
        std::fs::read(target.join("artifact")).unwrap(),
        b"old output"
    );
    assert_eq!(
        std::fs::read(managed.join("stranded")).unwrap(),
        b"unrecorded"
    );
    assert!(!view_record_path(&config.target.root, &workspace).exists());
}

#[cfg(unix)]
#[test]
fn adopting_an_existing_target_never_follows_a_replacement_link() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep"), b"not a build output").unwrap();
    symlink_dir(&elsewhere, &target).unwrap();

    assert!(adopt_existing(&config, &workspace, &target, false).is_err());
    assert!(elsewhere.join("keep").is_file());
    assert_eq!(std::fs::read_link(&target).unwrap(), elsewhere);
}

#[cfg(unix)]
#[test]
fn migrating_an_existing_target_never_follows_a_replacement_link() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep"), b"not a build output").unwrap();
    symlink_dir(&elsewhere, &target).unwrap();

    assert!(migrate_existing(&config, &workspace, &target, false).is_err());
    assert!(elsewhere.join("keep").is_file());
}

#[test]
fn leaves_a_requested_target_directory_alone_even_at_the_default_place() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");

    // `--target-dir target` names the default location and still means the
    // caller chose it. Cargo prefers that flag over the CARGO_TARGET_DIR
    // placement would set, so relocating would leave cargo writing one
    // place while the shim mapped another -- measured as a build that
    // looked nothing up and stored almost nothing.
    assert!(place(&config, &workspace, &workspace.join("target"), true).is_none());

    assert!(!workspace.join("target").exists());
    assert_eq!(stats(&config.target.root).unwrap(), ViewStats::default());
}

#[test]
fn leaves_a_target_directory_someone_else_chose_where_it_is() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");

    // A flag, the environment, or a cargo configuration put it here, and
    // that outranks any placement of ours.
    let elsewhere = directory.path().join("chosen");
    assert!(place(&config, &workspace, &elsewhere, false).is_none());
    assert_eq!(stats(&config.target.root).unwrap(), ViewStats::default());
}

#[test]
fn refuses_to_displace_real_build_outputs() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let existing = workspace.join("target");
    std::fs::create_dir_all(existing.join("debug")).unwrap();
    std::fs::write(existing.join("debug/libfixture.rlib"), b"outputs").unwrap();

    assert!(place(&config, &workspace, &existing, false).is_none());

    assert!(
        existing.join("debug/libfixture.rlib").exists(),
        "somebody's build outputs are not ours to move or delete"
    );
    assert_eq!(
        stats(&config.target.root).unwrap(),
        ViewStats::default(),
        "a refusal that leaves a directory and a record behind would report \
             a managed target directory for a checkout nothing manages"
    );
}

#[test]
fn a_refusal_leaves_an_earlier_placement_alone() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), b"outputs").unwrap();

    // Somebody replaced the link with a directory of their own. The
    // placement already on disk still owns a full target directory, and
    // dropping its record would leave that directory untraceable -- which
    // means never collected.
    remove_link(&workspace.join("target")).unwrap();
    std::fs::create_dir_all(workspace.join("target")).unwrap();

    assert!(place(&config, &workspace, &workspace.join("target"), false).is_none());

    assert_eq!(stats(&config.target.root).unwrap().views, 1);
    assert!(managed.join("artifact").exists());
    std::fs::remove_dir_all(&workspace).unwrap();
    assert_eq!(
        prune(&config.target.root).unwrap().removed_views,
        1,
        "the earlier placement must still be collectable"
    );
}

#[test]
fn frees_the_target_directory_of_a_checkout_that_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let gone = checkout(directory.path(), "gone");
    let staying = checkout(directory.path(), "staying");

    let removed = place(&config, &gone, &gone.join("target"), false).unwrap();
    let kept = place(&config, &staying, &staying.join("target"), false).unwrap();
    std::fs::write(removed.join("artifact"), vec![0_u8; 512]).unwrap();
    std::fs::write(kept.join("artifact"), vec![0_u8; 256]).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();

    let outcome = prune(&config.target.root).unwrap();

    assert_eq!(
        outcome,
        PruneOutcome {
            removed_views: 1,
            removed_bytes: 512,
        }
    );
    assert!(!removed.exists());
    assert!(kept.join("artifact").exists());
    assert_eq!(stats(&config.target.root).unwrap().views, 1);
}

#[test]
fn explicitly_removes_one_workspaces_managed_target() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), b"outputs").unwrap();

    let bytes = remove_workspace(&config.target.root, &workspace).unwrap();

    assert_eq!(bytes, RemoveOutcome::Removed(7));
    assert!(!managed.exists());
    assert!(!workspace.join("target").exists());
    assert_eq!(stats(&config.target.root).unwrap(), ViewStats::default());
}

#[test]
fn explicit_removal_drops_a_link_left_dangling_by_collection() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::remove_dir_all(&managed).unwrap();
    std::fs::remove_file(view_record_path(&config.target.root, &workspace)).unwrap();

    let bytes = remove_workspace(&config.target.root, &workspace).unwrap();

    assert_eq!(bytes, RemoveOutcome::Removed(0));
    assert!(std::fs::symlink_metadata(workspace.join("target")).is_err());
}

#[test]
fn drops_a_link_left_dangling_by_collection_without_touching_other_links() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();

    assert!(!remove_dangling_link(&config.target.root, &workspace).unwrap());
    assert!(managed.exists());

    std::fs::remove_dir_all(&managed).unwrap();
    std::fs::remove_file(view_record_path(&config.target.root, &workspace)).unwrap();
    assert!(remove_dangling_link(&config.target.root, &workspace).unwrap());
    assert!(std::fs::symlink_metadata(workspace.join("target")).is_err());

    let other = checkout(directory.path(), "other");
    symlink_dir(&directory.path().join("missing"), &other.join("target")).unwrap();
    assert!(!remove_dangling_link(&config.target.root, &other).unwrap());
    assert!(std::fs::symlink_metadata(other.join("target")).is_ok());
}

#[test]
fn keeps_a_dangling_link_while_a_command_holds_the_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::remove_dir_all(&managed).unwrap();
    let _lease = ViewLease::acquire(&config.target.root, &workspace).unwrap();

    assert!(!remove_dangling_link(&config.target.root, &workspace).unwrap());
    assert!(std::fs::symlink_metadata(workspace.join("target")).is_ok());
}

#[test]
fn keeps_the_target_directory_of_an_idle_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), b"outputs").unwrap();

    let outcome = prune(&config.target.root).unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert!(managed.join("artifact").exists());
}

#[test]
fn target_budget_collects_oldest_live_view_first() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let old_workspace = checkout(directory.path(), "old");
    let new_workspace = checkout(directory.path(), "new");
    let old = place(
        &config,
        &old_workspace,
        &old_workspace.join("target"),
        false,
    )
    .unwrap();
    let new = place(
        &config,
        &new_workspace,
        &new_workspace.join("target"),
        false,
    )
    .unwrap();
    std::fs::write(old.join("artifact"), vec![0_u8; 5]).unwrap();
    std::fs::write(new.join("artifact"), vec![0_u8; 10]).unwrap();
    let old_record = view_record_path(&config.target.root, &old_workspace);
    let mut record: ViewRecord =
        serde_json::from_slice(&std::fs::read(&old_record).unwrap()).unwrap();
    record.updated_secs = 1;
    std::fs::write(&old_record, serde_json::to_vec(&record).unwrap()).unwrap();

    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert_eq!(outcome.removed_bytes, 5);
    assert_eq!(outcome.remaining_bytes, 10);
    assert!(!has_outputs(&old));
    assert!(new.exists());
}

#[test]
fn dry_run_leaves_selected_target_views_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    // The older view has bytes to reclaim; a dry run reports it and keeps it.
    let old_workspace = checkout(directory.path(), "old");
    let new_workspace = checkout(directory.path(), "new");
    let old = place(
        &config,
        &old_workspace,
        &old_workspace.join("target"),
        false,
    )
    .unwrap();
    place(
        &config,
        &new_workspace,
        &new_workspace.join("target"),
        false,
    )
    .unwrap();
    std::fs::write(old.join("artifact"), b"outputs").unwrap();
    age_view(&config.target.root, &old_workspace, 1);

    let outcome = collect(&config.target.root, Some(0), None, true).unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert!(old.join("artifact").exists());
    assert_eq!(
        std::fs::read_link(old_workspace.join("target")).unwrap(),
        old
    );
    assert!(view_record_path(&config.target.root, &old_workspace).exists());
}

/// Backdate a view's record so collection sees it as the older one.
fn age_view(root: &Path, workspace_root: &Path, updated_secs: u64) {
    let path = view_record_path(root, workspace_root);
    let mut record: ViewRecord = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // Backdate Cargo's directory activity too: an old record alone no
    // longer means an unused view.
    date_profile_writes(&view_dir(root, workspace_root), updated_secs);
    record.updated_secs = updated_secs;
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
}

#[test]
fn a_budget_smaller_than_one_target_directory_collects_it() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), vec![0_u8; 4_096]).unwrap();

    age_view(&config.target.root, &workspace, 1);

    // The budget applies even when just one inactive target remains.
    let outcome = collect(&config.target.root, Some(16), None, false).unwrap();

    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.remaining_bytes, 0);
    assert!(!has_outputs(&managed));
}

#[test]
fn an_over_budget_sweep_collects_even_the_most_recently_used_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let old_workspace = checkout(directory.path(), "old");
    let new_workspace = checkout(directory.path(), "new");
    let old = place(
        &config,
        &old_workspace,
        &old_workspace.join("target"),
        false,
    )
    .unwrap();
    let new = place(
        &config,
        &new_workspace,
        &new_workspace.join("target"),
        false,
    )
    .unwrap();
    std::fs::write(old.join("artifact"), vec![0_u8; 100]).unwrap();
    std::fs::write(new.join("artifact"), vec![0_u8; 100]).unwrap();
    age_view(&config.target.root, &old_workspace, 1);
    age_view(&config.target.root, &new_workspace, 2);

    // Neither inactive view fits under this budget, so both go.
    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.removed_live_views, 2);
    assert!(!has_outputs(&old), "the older view is collected");
    assert!(!has_outputs(&new), "the newest inactive view is collected");
}

#[test]
fn gone_targets_are_collected_before_live_targets_are_sized() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let working = checkout(directory.path(), "working");
    let abandoned = checkout(directory.path(), "abandoned");
    let working_view = place(&config, &working, &working.join("target"), false).unwrap();
    let abandoned_view = place(&config, &abandoned, &abandoned.join("target"), false).unwrap();
    std::fs::write(working_view.join("artifact"), vec![0_u8; 100]).unwrap();
    std::fs::write(abandoned_view.join("artifact"), vec![0_u8; 100]).unwrap();
    // Gone state is removed regardless of recency; the remaining live view
    // fits the budget on its own.
    age_view(&config.target.root, &working, 1);
    age_view(&config.target.root, &abandoned, 2);
    std::fs::remove_dir_all(&abandoned).unwrap();

    let outcome = collect(&config.target.root, Some(100), None, false).unwrap();

    assert!(!abandoned_view.exists(), "the abandoned view is collected");
    assert!(
        working_view.join("artifact").exists(),
        "the checkout in use keeps its outputs"
    );
    assert_eq!(outcome.removed_stale_views, 1);
    assert_eq!(outcome.removed_live_views, 0);
}

#[test]
fn an_abandoned_checkout_is_collected_even_as_the_newest_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), vec![0_u8; 100]).unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();

    // Gone state is removed regardless of recency.
    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.removed_stale_views, 1);
    assert!(!has_outputs(&managed));
}

#[test]
fn a_build_writing_through_an_existing_link_keeps_its_view_alive() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), b"outputs").unwrap();
    age_view(&config.target.root, &workspace, 1);

    // Placement is off now, but cargo still writes through the link an earlier
    // build left behind, so the directory is anything but idle.
    config.target.views = false;
    assert!(place(&config, &workspace, &workspace.join("target"), false).is_none());
    touch_managed(&config, &workspace, &workspace.join("target"));

    let outcome = collect(
        &config.target.root,
        None,
        Some(std::time::Duration::from_secs(60)),
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 0, "a view in use is not expired");
    assert!(managed.join("artifact").exists());
}

#[test]
fn a_child_target_directory_refreshes_its_owning_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    place(&config, &workspace, &workspace.join("target"), false).unwrap();
    let child = workspace.join("target/rust-analyzer");
    std::fs::create_dir_all(&child).unwrap();
    age_view(&config.target.root, &workspace, 1);

    touch_managed(&config, &workspace, &child);

    let record = view_record_path(&config.target.root, &workspace);
    let record: ViewRecord = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert!(record.updated_secs > 1, "the owning view was refreshed");
}

#[test]
fn a_target_directory_outside_the_managed_root_is_not_touched() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    place(&config, &workspace, &workspace.join("target"), false).unwrap();
    age_view(&config.target.root, &workspace, 1);
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();

    // A checkout that went back to its own directory leaves the managed view
    // genuinely idle, and it should expire on schedule.
    touch_managed(&config, &workspace, &elsewhere);

    let record = view_record_path(&config.target.root, &workspace);
    let record: ViewRecord = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(record.updated_secs, 1, "the record was not refreshed");
}

#[test]
fn leaves_a_target_directory_it_cannot_trace() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();
    // `cargo clean` cannot reach the record, but a corrupt one still must
    // not turn into a licence to delete a directory full of outputs.
    std::fs::write(view_record_path(&config.target.root, &workspace), b"{").unwrap();

    assert_eq!(prune(&config.target.root).unwrap(), PruneOutcome::default());
    assert!(managed.exists());
}

#[test]
fn missing_selected_directory_counts_as_stale_removal() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();
    std::fs::remove_dir_all(&managed).unwrap();

    let outcome = collect(&config.target.root, None, None, false).unwrap();

    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.removed_stale_views, 1);
    assert_eq!(outcome.removed_live_views, 0);
}

#[test]
fn counts_a_target_directory_it_cannot_trace() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let managed = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(managed.join("artifact"), vec![0_u8; 7]).unwrap();
    std::fs::write(view_record_path(&config.target.root, &workspace), b"{").unwrap();

    let outcome = collect(&config.target.root, Some(0), None, false).unwrap();

    assert_eq!(outcome.remaining_bytes, 7);
    assert!(managed.exists());
}

#[test]
fn counts_nothing_before_anything_is_placed() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        stats(&directory.path().join("targets")).unwrap(),
        ViewStats::default()
    );
    assert_eq!(
        prune(&directory.path().join("targets")).unwrap(),
        PruneOutcome::default()
    );
}

/// Collection runs after the build that scheduled it has returned, so a
/// build can start in a checkout that collection had already picked.
#[test]
fn a_view_a_build_is_compiling_in_is_kept() {
    // Releases a lock and then expects collection to find it free, which the
    // shared test process cannot promise; see `in_own_process`.
    if !super::lease_tests::in_own_process(module_path!(), "a_view_a_build_is_compiling_in_is_kept")
    {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let old_workspace = checkout(directory.path(), "old");
    let new_workspace = checkout(directory.path(), "new");
    let old = place(
        &config,
        &old_workspace,
        &old_workspace.join("target"),
        false,
    )
    .unwrap();
    let new = place(
        &config,
        &new_workspace,
        &new_workspace.join("target"),
        false,
    )
    .unwrap();
    std::fs::write(old.join("artifact"), vec![0_u8; 5]).unwrap();
    std::fs::write(new.join("artifact"), vec![0_u8; 10]).unwrap();
    let old_record = view_record_path(&config.target.root, &old_workspace);
    let mut record: ViewRecord =
        serde_json::from_slice(&std::fs::read(&old_record).unwrap()).unwrap();
    record.updated_secs = 1;
    std::fs::write(&old_record, serde_json::to_vec(&record).unwrap()).unwrap();
    // Cargo's lock for the profile it is building.
    std::fs::create_dir_all(old.join("debug")).unwrap();
    let mut cargo = fslock::LockFile::open(&old.join("debug/.cargo-lock")).unwrap();
    assert!(cargo.try_lock().unwrap());
    date_profile_writes(&old, 1);

    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(old.exists(), "a directory being built in is not removed");
    assert!(new.exists());

    // Once the build is over the next sweep removes it as before. The handle
    // goes with the lock: Windows will not rename a directory while a file
    // inside it is open, which is the same answer as a held lock.
    drop(cargo);
    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&old));
}

#[test]
fn a_view_claimed_since_the_selection_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let old_workspace = checkout(directory.path(), "old");
    let new_workspace = checkout(directory.path(), "new");
    let old = place(
        &config,
        &old_workspace,
        &old_workspace.join("target"),
        false,
    )
    .unwrap();
    place(
        &config,
        &new_workspace,
        &new_workspace.join("target"),
        false,
    )
    .unwrap();
    std::fs::write(old.join("artifact"), vec![0_u8; 5]).unwrap();
    let old_record = view_record_path(&config.target.root, &old_workspace);
    let mut record: ViewRecord =
        serde_json::from_slice(&std::fs::read(&old_record).unwrap()).unwrap();
    // Expired at selection time, and refreshed by a build before removal: the
    // record collection reads back is newer than the one it selected on.
    record.updated_secs = 1;
    std::fs::write(&old_record, serde_json::to_vec(&record).unwrap()).unwrap();
    let refreshed = old_record.clone();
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
        move || {
            let mut record: ViewRecord =
                serde_json::from_slice(&std::fs::read(&refreshed).unwrap()).unwrap();
            record.updated_secs = 2;
            std::fs::write(&refreshed, serde_json::to_vec(&record).unwrap()).unwrap();
        },
        |_| {},
        || {},
    )
    .unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert!(old.exists());
}

#[test]
fn a_view_whose_checkout_came_back_since_the_selection_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(view.join("artifact"), b"x").unwrap();
    // Last built long ago, so no recent claim keeps it.
    let path = view_record_path(&config.target.root, &workspace);
    let mut record: ViewRecord = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record.updated_secs = 1;
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let elsewhere = directory.path().join("elsewhere");
    std::fs::rename(&workspace, &elsewhere).unwrap();

    let outcome = collect_with(
        &config.target.root,
        None,
        None,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || std::fs::rename(&elsewhere, &workspace).unwrap(),
        |_| {},
        || {},
    )
    .unwrap();
    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(view.join("artifact").exists());

    // Gone for good, it is collected.
    std::fs::remove_dir_all(&workspace).unwrap();
    let outcome = collect(&config.target.root, None, None, false).unwrap();
    assert_eq!(outcome.removed_views, 1);
}

#[test]
fn a_view_a_dead_collector_moved_aside_is_finished_off() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "kept");
    let kept = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    let aside = views_root(&config.target.root).join("abc123.removing-4242");
    std::fs::create_dir_all(aside.join("debug")).unwrap();
    std::fs::write(aside.join("debug/artifact"), b"x").unwrap();

    let outcome = collect(&config.target.root, None, None, false).unwrap();

    assert!(!aside.exists(), "the leftover is removed");
    assert!(kept.exists());
    assert_eq!(outcome.removed_views, 0, "and is not counted as a view");
}

/// A checkout deleted after its last build and cloned again at the same path
/// keeps the same view, so the clone's first build lands in the directory an
/// earlier selection marked abandoned.
#[test]
fn a_checkout_recreated_since_the_selection_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "gone");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(view.join("artifact"), vec![0_u8; 5]).unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();

    let rebuilt = view.clone();
    let outcome = collect_with(
        &config.target.root,
        None,
        None,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        move || {
            // The clone's build: Cargo holds its lock in the same view.
            std::fs::create_dir_all(rebuilt.join("debug")).unwrap();
            let mut cargo = fslock::LockFile::open(&rebuilt.join("debug/.cargo-lock")).unwrap();
            assert!(cargo.try_lock().unwrap());
            std::mem::forget(cargo);
        },
        |_| {},
        || {},
    )
    .unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert_eq!(outcome.removed_views, 0);
    assert!(view.exists());
}

/// Records carry whole seconds, so a build that refreshed the record in the
/// same second as the selection cannot be told apart by comparing them; a
/// record refreshed within the last couple of seconds is a build starting.
#[test]
fn a_view_refreshed_within_the_last_seconds_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "fresh");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(view.join("artifact"), b"fresh").unwrap();
    let record_path = view_record_path(&config.target.root, &workspace);
    let mut record: ViewRecord =
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    // One second old: expired against a zero age, and just refreshed. The
    // sweep gets that same second as its clock, so what the ages mean here
    // does not depend on how long the machine takes to reach the check.
    record.updated_secs -= 1;
    let now = record.updated_secs + 1;
    std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();

    let outcome = collect_with(
        &config.target.root,
        None,
        Some(Duration::ZERO),
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now,
        |_| {},
        |_| {},
        || {},
        |_| {},
        || {},
    )
    .unwrap();

    assert_eq!(outcome.kept_active_views, 1);
    assert!(view.exists());
}

/// A build that places the checkout after its old directory was moved aside
/// writes a new record and a new directory. The record it wrote is not the one
/// collection selected on, and stays.
#[test]
fn a_record_rewritten_during_the_removal_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "gone");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(view.join("artifact"), vec![0_u8; 5]).unwrap();
    std::fs::remove_dir_all(&workspace).unwrap();
    let record_path = view_record_path(&config.target.root, &workspace);
    let mut record: ViewRecord =
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    record.updated_secs = 1;
    std::fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();

    let rebuilt = view.clone();
    let rewritten = record_path.clone();
    let root = config.target.root.clone();
    let outcome = collect_with(
        &config.target.root,
        None,
        None,
        None,
        &Precedence::default(),
        RunningPrograms::Spare,
        false,
        now_secs(),
        |_| {},
        |_| {},
        || {},
        |_| {},
        move || {
            // The clone's placement: a fresh record, then a fresh directory.
            record_view(&root, &workspace).unwrap();
            std::fs::create_dir_all(&rebuilt).unwrap();
            assert!(rewritten.exists());
        },
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 1, "the old directory still went");
    assert!(record_path.exists(), "the record the build wrote stays");
    assert!(view.exists(), "and so does the directory it made");
}

#[test]
fn precedence_matches_absolute_directories_and_relative_names() {
    let precedence = Precedence {
        keep: vec![PathBuf::from("/src/app")],
        evict_first: vec![PathBuf::from(".claude/worktrees")],
    };

    assert_eq!(precedence.standing(Path::new("/src/app")), Standing::Keep);
    assert_eq!(
        precedence.standing(Path::new("/src/app/crates/cli")),
        Standing::Keep,
        "an absolute entry covers what is under it"
    );
    assert_eq!(
        precedence.standing(Path::new("/src/application")),
        Standing::Normal,
        "by component, not by prefix of the name"
    );
    assert_eq!(
        precedence.standing(Path::new("/elsewhere/.claude/worktrees/fix")),
        Standing::EvictFirst,
        "a relative entry matches in any repository"
    );
    assert_eq!(
        precedence.standing(Path::new("/src/app/.claude/worktrees/fix")),
        Standing::EvictFirst,
        "the entry naming more of the path wins"
    );
    assert_eq!(
        precedence.standing(Path::new("/src/claude/worktrees/fix")),
        Standing::Normal
    );

    let named = Precedence {
        keep: vec![PathBuf::from("/src/app/.claude/worktrees/bisect")],
        ..precedence.clone()
    };
    assert_eq!(
        named.standing(Path::new("/src/app/.claude/worktrees/bisect")),
        Standing::Keep,
        "keeping one worktree by name outranks evicting its siblings"
    );
    let tie = Precedence {
        keep: vec![PathBuf::from("worktrees")],
        evict_first: vec![PathBuf::from("worktrees")],
    };
    assert_eq!(
        tie.standing(Path::new("/src/worktrees")),
        Standing::Keep,
        "a tie keeps"
    );
    assert_eq!(
        Precedence::default().standing(Path::new("/src/app")),
        Standing::Normal
    );
    let spelled_out = Precedence {
        keep: vec![PathBuf::from("worktrees")],
        evict_first: vec![PathBuf::from("/src/app/.claude/worktrees")],
    };
    assert_eq!(
        spelled_out.standing(Path::new("/src/app/.claude/worktrees")),
        Standing::EvictFirst,
        "ending at the same place, the entry naming more of the path wins"
    );
}

#[test]
fn a_kept_most_recent_target_does_not_spare_an_older_one() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let [oldest, agent, human, newest] = ranked_views(directory.path(), &config);
    let precedence = Precedence {
        keep: vec![newest.0.clone()],
        ..Precedence::default()
    };

    // Only the kept, most recent target fits: sparing `human` as well would
    // leave the budget unmet for nothing.
    let outcome = collect_by(
        &config.target.root,
        Some(1),
        None,
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 3);
    assert_eq!(outcome.remaining_bytes, 1);
    assert!(!has_outputs(&oldest.1) && !has_outputs(&agent.1) && !has_outputs(&human.1));
    assert!(newest.1.exists());
}

/// Three live checkouts, oldest to newest: `kept`, `agent`, `human`, each with
/// a 10-byte target, and the most recent one, `newest`, with 1 byte.
fn ranked_views(root: &Path, config: &Config) -> [(PathBuf, PathBuf); 4] {
    [
        ("kept", 1, 10),
        ("agent", 2, 10),
        ("human", 3, 10),
        ("newest", 4, 1),
    ]
    .map(|(name, updated, size)| {
        let workspace = checkout(root, name);
        let view = place(config, &workspace, &workspace.join("target"), false).unwrap();
        std::fs::write(view.join("artifact"), vec![0_u8; size]).unwrap();
        age_view(&config.target.root, &workspace, updated);
        (workspace, view)
    })
}

#[test]
fn over_budget_takes_evict_first_targets_before_older_ones_and_never_kept_ones() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let [kept, agent, human, newest] = ranked_views(directory.path(), &config);
    let precedence = Precedence {
        keep: vec![kept.0.clone()],
        evict_first: vec![agent.0.clone()],
    };

    // 31 bytes against 21: one 10-byte target has to go.
    let outcome = collect_by(
        &config.target.root,
        Some(21),
        None,
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 1);
    assert!(
        !has_outputs(&agent.1),
        "evict-first goes before an older target"
    );
    assert!(human.1.exists());
    assert!(kept.1.exists());
    assert!(newest.1.exists());

    // Only the explicitly kept target survives a zero-byte budget.
    let outcome = collect_by(
        &config.target.root,
        Some(0),
        None,
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();
    assert_eq!(outcome.removed_views, 2);
    assert!(!has_outputs(&human.1));
    assert!(kept.1.exists(), "a kept target is never collected for size");
    assert!(!has_outputs(&newest.1));
}

#[test]
fn the_most_recent_target_is_collected_when_it_is_evict_first() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let [_, agent, human, newest] = ranked_views(directory.path(), &config);
    let precedence = Precedence {
        evict_first: vec![agent.0.clone(), newest.0.clone()],
        ..Precedence::default()
    };

    let outcome = collect_by(
        &config.target.root,
        Some(0),
        None,
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 4);
    assert!(!has_outputs(&agent.1));
    assert!(!has_outputs(&human.1));
    assert!(!has_outputs(&newest.1));
}

#[test]
fn a_kept_target_outlives_its_age_but_not_its_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let [kept, agent, human, newest] = ranked_views(directory.path(), &config);
    let precedence = Precedence {
        keep: vec![kept.0.clone()],
        ..Precedence::default()
    };
    let unit = kept.1.join("debug/build/dep/0123456789abcdef");
    std::fs::create_dir_all(&unit).unwrap();

    let outcome = collect_by(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 3, "every other target has expired");
    assert!(kept.1.exists());
    assert!(unit.exists(), "nor are a kept target's units pruned");
    assert!(!has_outputs(&agent.1) && !has_outputs(&human.1) && !has_outputs(&newest.1));

    std::fs::remove_dir_all(&kept.0).unwrap();
    let outcome = collect_by(
        &config.target.root,
        None,
        None,
        None,
        &precedence,
        RunningPrograms::Spare,
        false,
    )
    .unwrap();
    assert_eq!(outcome.removed_stale_views, 1);
    assert!(!kept.1.exists(), "a checkout that is gone takes its target");
}

#[test]
fn parallel_tree_sizing_matches_the_single_ledger_measure() {
    let directory = tempfile::tempdir().unwrap();
    let empty = directory.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let mut roots = vec![empty, directory.path().join("missing")];
    for root in 0..3 {
        let base = directory.path().join(format!("root{root}"));
        for branch in 0..4 {
            let nested = base.join(format!("a{branch}")).join("b").join("c");
            std::fs::create_dir_all(&nested).unwrap();
            for file in 0..5 {
                std::fs::write(nested.join(format!("f{file}")), vec![0; 10 * (file + 1)]).unwrap();
            }
            std::fs::write(base.join(format!("top{branch}")), vec![0; 7]).unwrap();
        }
        roots.push(base);
    }
    #[cfg(unix)]
    {
        // A link is neither followed nor counted, as in the serial walk.
        let linked = directory.path().join("root0").join("link");
        std::os::unix::fs::symlink(directory.path().join("root1"), linked).unwrap();
        // A hard link across roots is one file, counted once.
        std::fs::hard_link(
            directory.path().join("root0/top0"),
            directory.path().join("root1/shared"),
        )
        .unwrap();
    }
    let mut ledger = crate::disk_usage::Ledger::default();
    for root in &roots {
        ledger.measure(root, &HashSet::new());
    }
    assert!(ledger.total() > 0);
    #[cfg(unix)]
    assert_eq!(
        roots.iter().map(|root| tree_bytes(root)).sum::<u64>(),
        ledger.total() + 7,
        "the walk per root counts the link twice"
    );
    assert_eq!(trees_bytes(roots), ledger.total());
    assert_eq!(trees_bytes(Vec::new()), 0);
}

/// A managed view holding `files`, each `(name, bytes)`, last used at
/// `updated_secs`.
fn view_with(
    root: &Path,
    config: &Config,
    name: &str,
    updated_secs: u64,
    files: &[(&str, usize)],
) -> PathBuf {
    let workspace = checkout(root, name);
    let view = place(config, &workspace, &workspace.join("target"), false).unwrap();
    for (file, bytes) in files {
        std::fs::write(view.join(file), vec![0_u8; *bytes]).unwrap();
    }
    age_view(&config.target.root, &workspace, updated_secs);
    view
}

#[cfg(unix)]
#[test]
fn views_sharing_a_seeded_link_count_it_once() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let first = view_with(
        directory.path(),
        &config,
        "first",
        1,
        &[("own", 5), ("shared", 100)],
    );
    let second = view_with(directory.path(), &config, "second", 2, &[("own", 10)]);
    std::fs::hard_link(first.join("shared"), second.join("shared")).unwrap();

    assert_eq!(stats(&config.target.root).unwrap().bytes, 115);

    // Removing the first view leaves the shared file in the second, so it
    // frees only what the first held alone, and that meets the budget.
    let outcome = collect(&config.target.root, Some(110), None, false).unwrap();
    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.removed_bytes, 5);
    assert_eq!(outcome.released_bytes, 5);
    assert_eq!(outcome.deleted_files, 2);
    assert_eq!(outcome.remaining_bytes, 110);
    assert!(!has_outputs(&first));

    let outcome = collect(&config.target.root, Some(0), None, false).unwrap();
    assert_eq!(outcome.removed_bytes, 110, "the last link takes the file");
    assert_eq!(outcome.released_bytes, 110);
    assert_eq!(outcome.remaining_bytes, 0);
}

#[cfg(unix)]
#[test]
fn old_views_sharing_a_file_do_not_drag_a_newer_one_into_eviction() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let first = view_with(
        directory.path(),
        &config,
        "first",
        1,
        &[("own", 1), ("shared", 100)],
    );
    let second = view_with(directory.path(), &config, "second", 2, &[("own", 1)]);
    std::fs::hard_link(first.join("shared"), second.join("shared")).unwrap();
    let newest = view_with(directory.path(), &config, "newest", 3, &[("own", 50)]);

    let outcome = collect(&config.target.root, Some(60), None, false).unwrap();

    assert_eq!(outcome.removed_views, 2);
    assert_eq!(outcome.removed_bytes, 102);
    assert_eq!(outcome.remaining_bytes, 50);
    assert!(newest.exists());
}

#[cfg(unix)]
#[test]
fn a_view_linked_to_the_store_is_removed_without_releasing_the_link() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let view = view_with(directory.path(), &config, "project", 1, &[("own", 3)]);
    let object = directory.path().join("store-object");
    std::fs::write(&object, vec![0_u8; 40]).unwrap();
    std::fs::hard_link(&object, view.join("restored")).unwrap();

    let outcome = collect(&config.target.root, Some(0), None, false).unwrap();

    assert_eq!(outcome.removed_bytes, 43);
    assert_eq!(
        outcome.released_bytes, 3,
        "the store still holds the object"
    );
    assert_eq!(outcome.deleted_files, 2);
    assert!(!has_outputs(&view));
    assert!(object.exists());
}

#[test]
fn a_dry_run_weighs_shared_files_like_a_real_one() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let first = view_with(directory.path(), &config, "first", 1, &[("own", 5)]);
    view_with(directory.path(), &config, "second", 2, &[("own", 10)]);

    let outcome = collect(&config.target.root, Some(10), None, true).unwrap();

    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.removed_bytes, 5);
    assert_eq!(outcome.remaining_bytes, 10);
    assert!(first.join("own").exists());
}

#[test]
fn leftovers_a_dead_collector_moved_aside_are_credited() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let aside = views_root(&config.target.root).join(format!("abc{REMOVAL_SUFFIX}1-xyz"));
    std::fs::create_dir_all(aside.join("debug")).unwrap();
    std::fs::write(aside.join("debug/artifact"), vec![0_u8; 9]).unwrap();

    let outcome = collect(&config.target.root, None, None, false).unwrap();

    assert!(!aside.exists());
    assert_eq!(outcome.removed_bytes, 9);
    assert_eq!(outcome.deleted_files, 1);
    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.remaining_bytes, 0);
}

/// Leftovers are measured with the views before they go: a file linked twice
/// inside them is credited once, and one a view still links is not credited.
#[cfg(unix)]
#[test]
fn leftovers_credit_each_file_once_and_only_what_no_view_links() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let view = view_with(
        directory.path(),
        &config,
        "kept",
        now_secs(),
        &[("own", 10)],
    );
    let aside = views_root(&config.target.root).join(format!("abc{REMOVAL_SUFFIX}1-xyz"));
    std::fs::create_dir_all(aside.join("debug")).unwrap();
    std::fs::write(aside.join("debug/twice"), vec![0_u8; 9]).unwrap();
    std::fs::hard_link(aside.join("debug/twice"), aside.join("debug/twice-again")).unwrap();
    std::fs::write(aside.join("debug/shared"), vec![0_u8; 100]).unwrap();
    std::fs::hard_link(aside.join("debug/shared"), view.join("shared")).unwrap();

    let outcome = collect(&config.target.root, None, None, false).unwrap();

    assert!(!aside.exists());
    assert_eq!(outcome.removed_bytes, 9);
    assert_eq!(outcome.released_bytes, 9);
    assert_eq!(outcome.deleted_files, 3);
    assert_eq!(outcome.remaining_bytes, 110);
    assert!(view.join("shared").exists());
}

/// A leftover whose deletion stops partway keeps what survived counted.
#[cfg(unix)]
#[test]
fn a_leftover_that_survives_in_part_stays_counted() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let aside = views_root(&config.target.root).join(format!("abc{REMOVAL_SUFFIX}1-xyz"));
    let stuck = aside.join("stuck");
    std::fs::create_dir_all(&stuck).unwrap();
    std::fs::write(stuck.join("held"), vec![0_u8; 7]).unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(stuck.join("probe"), b"").is_ok() {
        eprintln!("skipped: permissions are not enforced for this user");
        return;
    }

    let outcome = collect(&config.target.root, None, None, false).unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert!(stuck.join("held").exists());
    assert_eq!(outcome.removed_bytes, 0);
    assert_eq!(outcome.remaining_bytes, 7);
}

/// A removed view is credited by what the sweep measured: a file a build
/// wrote after the measure was never counted, so it frees nothing counted
/// and leaves nothing to subtract from what remains.
#[test]
fn a_file_written_after_the_measure_is_not_credited() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let stale = view_with(directory.path(), &config, "stale", 1, &[("artifact", 5)]);
    let kept = view_with(directory.path(), &config, "kept", now_secs(), &[("own", 7)]);
    let late = stale.join("late");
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
        |reserved| {
            if reserved == stale {
                std::fs::write(&late, vec![0_u8; 100]).unwrap();
            }
        },
        || {},
    )
    .unwrap();

    assert!(!has_outputs(&stale));
    assert!(kept.exists());
    assert_eq!(outcome.removed_views, 1);
    assert_eq!(outcome.removed_bytes, 5);
    assert_eq!(outcome.released_bytes, 5);
    assert_eq!(outcome.remaining_bytes, 7);
}

// Keep fixture leases local: later assertions deliberately collect or replace
// these views after the command that placed them has finished. Explicitly
// unlock so a concurrent test re-executing this binary cannot keep a fixture
// lease through an inherited file description between fork and exec.
fn place(config: &Config, workspace: &Path, target: &Path, requested: bool) -> Option<PathBuf> {
    let lease = ViewLease::acquire(&config.target.root, workspace).unwrap();
    let placed = super::place(config, workspace, target, requested, &lease);
    lease._file.unlock().unwrap();
    placed
}

fn adopt_existing(
    config: &Config,
    workspace: &Path,
    target: &Path,
    requested: bool,
) -> Result<AdoptionOutcome> {
    let lease = ViewLease::acquire(&config.target.root, workspace).unwrap();
    let adopted = super::adopt_existing(config, workspace, target, requested, &lease);
    lease._file.unlock().unwrap();
    adopted
}

fn adopt_existing_with(
    config: &Config,
    workspace: &Path,
    target: &Path,
    requested: bool,
    place_target: impl FnOnce() -> Option<PathBuf>,
) -> Result<AdoptionOutcome> {
    let lease = ViewLease::acquire(&config.target.root, workspace).unwrap();
    let adopted =
        super::adopt_existing_with(config, workspace, target, requested, place_target, &lease);
    lease._file.unlock().unwrap();
    adopted
}

fn migrate_existing(
    config: &Config,
    workspace: &Path,
    target: &Path,
    requested: bool,
) -> Result<MigrationOutcome> {
    let lease = ViewLease::acquire(&config.target.root, workspace).unwrap();
    let migrated = super::migrate_existing(config, workspace, target, requested, &lease);
    lease._file.unlock().unwrap();
    migrated
}

/// Put a program Cargo built at the top of `view`'s debug profile, run just
/// now and built long ago, and dep-info beside it that was read just now.
fn ran_program(view: &Path) -> PathBuf {
    let profile = view.join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let program = profile.join(if cfg!(windows) { "app.exe" } else { "app" });
    std::fs::write(&program, b"program").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let built = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
    let times = std::fs::FileTimes::new()
        .set_accessed(SystemTime::now())
        .set_modified(built);
    std::fs::File::options()
        .write(true)
        .open(&program)
        .unwrap()
        .set_times(times)
        .unwrap();
    program
}

#[test]
fn a_program_run_from_a_target_since_its_build_counts_as_use() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let ran_workspace = checkout(directory.path(), "ran");
    let built_workspace = checkout(directory.path(), "built");
    let ran = place(
        &config,
        &ran_workspace,
        &ran_workspace.join("target"),
        false,
    )
    .unwrap();
    let built = place(
        &config,
        &built_workspace,
        &built_workspace.join("target"),
        false,
    )
    .unwrap();
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return;
    }
    let program = ran_program(&ran);
    std::fs::write(built.join("artifact"), vec![0_u8; 10]).unwrap();
    // Built before the other, but its program ran after both builds.
    age_view(&config.target.root, &ran_workspace, 1);
    age_view(&config.target.root, &built_workspace, 2);

    let outcome = collect(&config.target.root, Some(10), None, false).unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert!(program.exists(), "the target whose program ran is kept");
    assert!(!has_outputs(&built), "the one only built goes first");

    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();
    assert_eq!(
        outcome.removed_views, 0,
        "a run inside the age limit keeps it"
    );
    assert!(program.exists());
}

#[test]
fn reading_a_file_that_is_not_a_program_is_not_use() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return;
    }
    let program = ran_program(&view);
    let dep_info = program.with_extension("d");
    std::fs::rename(&program, &dep_info).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dep_info, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    age_view(&config.target.root, &workspace, 1);

    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
}

#[test]
fn collection_removes_a_replaced_dependency_version_after_a_successful_build() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::write(
        workspace.join("Cargo.lock"),
        "[[package]]\nname = \"dep\"\nversion = \"2.0.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(view.join("debug")).unwrap();
    std::fs::write(view.join("debug/.cargo-lock"), b"").unwrap();
    let unit = view.join("debug/build/dep/old");
    std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
    std::fs::create_dir_all(unit.join("out")).unwrap();
    std::fs::write(unit.join("fingerprint/lib-dep"), "0100000000000000").unwrap();
    std::fs::write(
        unit.join("out/dep.d"),
        "out: /cargo/registry/src/index/dep-1.0.0/src/lib.rs\n",
    )
    .unwrap();
    let three_days_ago = filetime::FileTime::from_system_time(
        SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
    );
    for path in [unit.join("fingerprint/lib-dep"), unit.join("fingerprint")] {
        crate::filetime_compat::set_file_times(path, three_days_ago, three_days_ago).unwrap();
    }
    let sweep = || {
        collect_by(
            &config.target.root,
            None,
            None,
            EarlyRemoval {
                max_executable_builds: None,
                outdated_dependencies: true,
            },
            &Precedence::default(),
            RunningPrograms::Spare,
            false,
        )
        .unwrap()
    };

    assert_eq!(sweep().removed_units, 0, "no build has succeeded yet");

    let lockfile = crate::target_outdated::lockfile_digest(&workspace).unwrap();
    finish_managed(
        &config,
        &workspace,
        &workspace.join("target"),
        Some(&lockfile),
    );
    assert_eq!(sweep().removed_units, 0, "the lockfile was only just built");

    crate::filetime_compat::set_file_mtime(view.join(".mbx-built-lockfile"), three_days_ago)
        .unwrap();
    assert_eq!(sweep().removed_units, 1);
    assert!(!unit.exists());
}

#[test]
fn a_target_only_its_program_runs_keep_keeps_its_units() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return;
    }
    ran_program(&view);
    // A library the program loads, in a unit no build has used for months.
    let fingerprint = view.join("debug/build/dep/0123456789abcdef/fingerprint");
    std::fs::create_dir_all(&fingerprint).unwrap();
    let library = fingerprint.parent().unwrap().join("libdep.so");
    std::fs::write(&library, b"library").unwrap();
    std::fs::write(fingerprint.join("lib-dep"), b"hash").unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
    let long_ago_times = || {
        std::fs::FileTimes::new()
            .set_accessed(long_ago)
            .set_modified(long_ago)
    };
    std::fs::File::options()
        .write(true)
        .open(fingerprint.join("lib-dep"))
        .unwrap()
        .set_times(long_ago_times())
        .unwrap();
    // Windows opens a directory only with backup semantics, and setting its
    // times needs attribute access that a plain open does not ask for.
    #[cfg(windows)]
    let fingerprint_directory = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&fingerprint)
            .unwrap()
    };
    #[cfg(not(windows))]
    let fingerprint_directory = std::fs::File::open(&fingerprint).unwrap();
    fingerprint_directory.set_times(long_ago_times()).unwrap();
    age_view(&config.target.root, &workspace, 1);

    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.removed_units, 0);
    assert!(library.exists());
}

#[cfg(unix)]
#[test]
fn a_run_of_a_program_shared_with_other_targets_is_not_use() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return;
    }
    let program = ran_program(&view);
    // Cargo's own two names, and a third where a restore linked the store's
    // object: a run through any of them moves the one access time.
    std::fs::hard_link(&program, view.join("debug/app-0123456789abcdef")).unwrap();
    std::fs::hard_link(&program, directory.path().join("store-object")).unwrap();
    age_view(&config.target.root, &workspace, 1);

    let outcome = collect(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();

    assert_eq!(outcome.removed_live_views, 1);
    assert!(!has_outputs(&view));
}

/// Timestamp/link fixtures contain no running programs. Avoid repeatedly
/// walking the real host process table while exercising their GC policy.
fn collect_inactive(
    root: &Path,
    max_bytes: Option<u64>,
    max_age: Option<Duration>,
    dry_run: bool,
) -> Result<CollectionOutcome> {
    collect_by(
        root,
        max_bytes,
        max_age,
        None,
        &Precedence::default(),
        RunningPrograms::Ignore,
        dry_run,
    )
}

fn date_profile_writes(view: &Path, secs: u64) {
    for profile in [
        "debug",
        "release",
        "x86_64-unknown-linux-gnu/debug",
        "rust-analyzer/host/debug",
        "rust-analyzer",
        "rust-analyzer/debug",
    ] {
        for child in ["", "deps", "build", ".fingerprint", "incremental"] {
            let path = view.join(profile).join(child);
            if !path.is_dir() {
                continue;
            }
            filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(secs as i64, 0))
                .unwrap();
        }
    }
}

#[test]
fn plain_cargo_directory_writes_count_for_age_and_budget() {
    for profile in [
        "debug",
        "x86_64-unknown-linux-gnu/debug",
        "rust-analyzer/host/debug",
        "rust-analyzer/debug",
    ] {
        for child in ["", "deps", "build", ".fingerprint", "incremental"] {
            let directory = tempfile::tempdir().unwrap();
            let config = test_config(directory.path(), true);
            let workspace = checkout(directory.path(), "written");
            let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
            if profile == "rust-analyzer/debug" {
                std::fs::create_dir(view.join("rust-analyzer")).unwrap();
                std::fs::write(view.join("rust-analyzer/.cargo-lock"), b"").unwrap();
            }
            let profile = view.join(profile);
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
            for name in ["deps", "build", ".fingerprint", "incremental"] {
                std::fs::create_dir(profile.join(name)).unwrap();
            }
            // A real build also uses its fingerprints. Keep these current
            // without changing any of the sampled parent-directory times.
            let fingerprint = profile.join(".fingerprint/current/lib-current");
            std::fs::create_dir_all(fingerprint.parent().unwrap()).unwrap();
            std::fs::write(&fingerprint, b"current").unwrap();
            age_view(&config.target.root, &workspace, 1);
            filetime::set_file_atime(&fingerprint, filetime::FileTime::now()).unwrap();
            // Create through the workspace link, as plain Cargo does. Only
            // the immediate parent directory's mtime changes.
            let relative = profile.strip_prefix(&view).unwrap();
            std::fs::write(
                workspace
                    .join("target")
                    .join(relative)
                    .join(child)
                    .join("output"),
                b"written",
            )
            .unwrap();
            let outcome = collect_inactive(
                &config.target.root,
                None,
                Some(Duration::from_secs(60)),
                false,
            )
            .unwrap();
            assert_eq!(outcome.removed_views, 0, "{profile:?}/{child}");
            assert!(profile.join(child).join("output").exists());

            let other_workspace = checkout(directory.path(), "unwritten");
            let other = place(
                &config,
                &other_workspace,
                &other_workspace.join("target"),
                false,
            )
            .unwrap();
            std::fs::write(other.join("artifact"), b"older").unwrap();
            age_view(&config.target.root, &other_workspace, 2);
            let bytes = tree_bytes(&view);
            let outcome = collect_inactive(&config.target.root, Some(bytes), None, false).unwrap();
            assert_eq!(outcome.removed_views, 1);
            assert!(view.exists());
            assert!(std::fs::read_dir(&other).unwrap().next().is_none());

            age_view(&config.target.root, &workspace, 1);
            let outcome = collect_inactive(
                &config.target.root,
                None,
                Some(Duration::from_secs(60)),
                false,
            )
            .unwrap();
            assert_eq!(outcome.removed_views, 1);
            assert!(std::fs::read_dir(&view).unwrap().next().is_none());
            assert!(workspace.join("target").is_dir());
        }
    }
}

#[test]
fn plain_cargo_writes_after_selection_keep_a_recorded_view() {
    for budget in [false, true] {
        for existing_profile in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let config = test_config(directory.path(), true);
            let workspace = checkout(directory.path(), "project");
            let target = workspace.join("target");
            let view = place(&config, &workspace, &target, false).unwrap();
            std::fs::write(view.join("artifact"), b"old").unwrap();
            if existing_profile {
                std::fs::create_dir_all(view.join("debug/deps")).unwrap();
                std::fs::write(view.join("debug/.cargo-lock"), b"").unwrap();
            }
            age_view(&config.target.root, &workspace, 1);
            let future = UNIX_EPOCH + Duration::new(now_secs() + 60, 1);
            if budget && existing_profile {
                filetime::set_file_mtime(
                    view.join("debug/deps"),
                    filetime::FileTime::from_system_time(future),
                )
                .unwrap();
            }
            let record = std::fs::read(view.with_extension("json")).unwrap();
            let outcome = collect_with(
                &config.target.root,
                budget.then_some(0),
                (!budget).then_some(Duration::from_secs(60)),
                None,
                &Precedence::default(),
                RunningPrograms::Ignore,
                false,
                now_secs(),
                |_| {},
                |_| {},
                || {},
                |_| {
                    // A plain Cargo build completes after selection: it has
                    // no view lease and releases its Cargo lock before the
                    // collector checks. Its JSON record stays unchanged.
                    std::fs::create_dir_all(target.join("debug/deps")).unwrap();
                    let mut lock =
                        fslock::LockFile::open(&target.join("debug/.cargo-lock")).unwrap();
                    assert!(lock.try_lock().unwrap());
                    std::fs::write(target.join("debug/deps/new-output"), b"new").unwrap();
                    if budget && existing_profile {
                        filetime::set_file_mtime(
                            target.join("debug/deps"),
                            filetime::FileTime::from_system_time(
                                future + Duration::from_millis(100),
                            ),
                        )
                        .unwrap();
                    }
                    drop(lock);
                },
                || {},
            )
            .unwrap();
            assert_eq!(outcome.removed_views, 0);
            assert_eq!(outcome.kept_active_views, 1);
            assert!(target.join("debug/deps/new-output").exists());
            assert_eq!(std::fs::read(view.with_extension("json")).unwrap(), record);
        }
    }
}

#[test]
fn plain_cargo_writes_while_acquiring_locks_are_not_absorbed_by_pruning() {
    for prune_first in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path(), true);
        let workspace = checkout(directory.path(), "project");
        let target = workspace.join("target");
        let view = place(&config, &workspace, &target, false).unwrap();
        std::fs::create_dir_all(view.join("debug/deps")).unwrap();
        std::fs::write(view.join("debug/.cargo-lock"), b"").unwrap();
        std::fs::write(view.join("artifact"), b"old").unwrap();
        // A recent record permits unit pruning. Otherwise the hook fires
        // only at retirement, testing a build finishing during lock probing.
        age_view(
            &config.target.root,
            &workspace,
            if prune_first { now_secs() - 30 } else { 1 },
        );
        let future = UNIX_EPOCH + Duration::from_secs(now_secs() + 600);
        // This directory hides normal-clock writes from a maximum-only
        // comparison. Size pressure can still select the future-dated view.
        std::fs::create_dir(view.join("debug/incremental")).unwrap();
        filetime::set_file_mtime(
            view.join("debug/incremental"),
            filetime::FileTime::from_system_time(future),
        )
        .unwrap();
        let mut calls = 0;
        let outcome = collect_with(
            &config.target.root,
            Some(0),
            Some(Duration::from_secs(60)),
            None,
            &Precedence::default(),
            RunningPrograms::Ignore,
            false,
            now_secs(),
            |_| {
                calls += 1;
                if calls == 1 {
                    let mut lock =
                        fslock::LockFile::open(&target.join("debug/.cargo-lock")).unwrap();
                    assert!(lock.try_lock().unwrap());
                    std::fs::write(target.join("debug/deps/new-output"), b"new").unwrap();
                    std::fs::create_dir_all(target.join("debug/.fingerprint/fresh")).unwrap();
                    std::fs::write(target.join("debug/.fingerprint/fresh/lib-project"), b"hash")
                        .unwrap();
                    drop(lock);
                }
            },
            |_| {},
            || {},
            |_| {},
            || {},
        )
        .unwrap();
        assert_eq!(outcome.removed_views, 0);
        assert_eq!(outcome.kept_active_views, 1);
        assert!(target.join("debug/deps/new-output").exists());
        if prune_first
            && crate::target_units::access_times_tracked(&views_root(&config.target.root))
        {
            assert_eq!(calls, 2, "build activity survived the pruning snapshot");
        }
    }
}

#[test]
fn a_new_profile_after_the_pruning_snapshot_keeps_the_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    if !crate::target_units::access_times_tracked(&views_root(&config.target.root)) {
        return; // Unit pruning is disabled on this filesystem.
    }
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let view = place(&config, &workspace, &target, false).unwrap();
    std::fs::create_dir(view.join("debug")).unwrap();
    std::fs::write(view.join("debug/.cargo-lock"), b"").unwrap();
    std::fs::write(view.join("artifact"), b"old").unwrap();
    age_view(&config.target.root, &workspace, now_secs() - 30);
    let outcome = collect_with(
        &config.target.root,
        Some(0),
        Some(Duration::from_secs(60)),
        None,
        &Precedence::default(),
        RunningPrograms::Ignore,
        false,
        now_secs(),
        |_| {},
        |_| {
            // Cargo's earlier lock scan covered debug only. A complete plain
            // Cargo build now creates a profile the scan never locked.
            std::fs::create_dir_all(target.join("release/deps")).unwrap();
            std::fs::create_dir_all(target.join("release/.fingerprint/fresh")).unwrap();
            let mut lock = fslock::LockFile::open(&target.join("release/.cargo-lock")).unwrap();
            assert!(lock.try_lock().unwrap());
            std::fs::write(target.join("release/deps/output"), b"new").unwrap();
            std::fs::write(
                target.join("release/.fingerprint/fresh/lib-project"),
                b"hash",
            )
            .unwrap();
            // These units look stale to pruning, but their new profile was
            // not in the acquired lock set and must be left untouched.
            let old = filetime::FileTime::from_system_time(
                SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60),
            );
            filetime::set_file_times(
                target.join("release/.fingerprint/fresh/lib-project"),
                old,
                old,
            )
            .unwrap();
            filetime::set_file_times(target.join("release/.fingerprint/fresh"), old, old).unwrap();
            drop(lock);
        },
        || {},
        |_| {},
        || {},
    )
    .unwrap();
    assert_eq!(outcome.removed_units, 0, "unlocked profiles are not pruned");
    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.kept_active_views, 1);
    assert!(target.join("release/deps/output").exists());
}

#[test]
fn collected_targets_leave_stable_reusable_placeholders() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path(), true);
    let workspace = checkout(directory.path(), "project");
    let target = workspace.join("target");
    let view = place(&config, &workspace, &target, false).unwrap();
    std::fs::write(view.join("old"), b"old").unwrap();
    age_view(&config.target.root, &workspace, 1);
    let collect = || {
        collect_inactive(
            &config.target.root,
            None,
            Some(Duration::from_secs(60)),
            false,
        )
        .unwrap()
    };
    assert_eq!(collect().removed_views, 1);
    assert!(target.is_dir());
    assert!(std::fs::read_dir(&view).unwrap().next().is_none());
    let modified = std::fs::metadata(&view).unwrap().modified().unwrap();
    for _ in 0..2 {
        let outcome = collect();
        assert_eq!(outcome.removed_views, 0);
        assert_eq!(outcome.remaining_views, 0);
        assert_eq!(stats(&config.target.root).unwrap().views, 0);
        assert_eq!(
            std::fs::metadata(&view).unwrap().modified().unwrap(),
            modified
        );
    }
    std::fs::create_dir_all(target.join("debug/deps")).unwrap();
    std::fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
    std::fs::write(target.join("debug/deps/new"), b"new").unwrap();
    std::fs::create_dir_all(target.join("debug/.fingerprint/current")).unwrap();
    std::fs::write(
        target.join("debug/.fingerprint/current/lib-current"),
        b"hash",
    )
    .unwrap();
    assert_eq!(collect().removed_views, 0);
    assert_eq!(stats(&config.target.root).unwrap().views, 1);
    assert_eq!(
        std::fs::read(target.join("debug/deps/new")).unwrap(),
        b"new"
    );
    age_view(&config.target.root, &workspace, 1);
    assert_eq!(collect().removed_views, 1);
    std::fs::remove_dir_all(&workspace).unwrap();
    assert_eq!(collect().removed_views, 1);
    assert!(!view.exists());
}

// Collection may leave an empty placeholder; old outputs must be gone.
fn has_outputs(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

#[test]
fn a_failed_placeholder_still_allows_reclaiming_the_old_view() {
    for kind in [
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::PermissionDenied,
    ] {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("view");
        std::fs::create_dir(&view).unwrap();
        std::fs::write(view.join("artifact"), b"reclaim").unwrap();
        let aside =
            retire_with_placeholder(&view, true, |_| Err(std::io::Error::from(kind))).unwrap();
        assert!(!view.exists());
        assert_eq!(std::fs::read(aside.join("artifact")).unwrap(), b"reclaim");
        std::fs::remove_dir_all(aside).unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
fn a_view_removed_by_clean_is_not_recreated() {
    let root = tempfile::tempdir().unwrap();
    let view = root.path().join("cleaned");
    let error = retire_with_placeholder(&view, true, |_| {
        panic!("a missing view must not allocate a placeholder")
    })
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(!view.exists());
}

#[test]
fn plain_cargo_doc_writes_keep_an_old_view() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path(), true);
    let workspace = checkout(root.path(), "docs");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    std::fs::create_dir(view.join("doc")).unwrap();
    age_view(&config.target.root, &workspace, 1);
    std::fs::write(workspace.join("target/doc/index.html"), b"docs").unwrap();
    let outcome = collect_inactive(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();
    assert_eq!(outcome.removed_views, 0);
    assert_eq!(std::fs::read(view.join("doc/index.html")).unwrap(), b"docs");
}

#[test]
fn placeholder_retry_respects_a_record_removed_by_clean() {
    for cleaned in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let config = test_config(root.path(), true);
        let workspace = checkout(root.path(), "retry");
        let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
        let record = view_record_path(&config.target.root, &workspace);
        let aside = retire_view(&view).unwrap();
        std::fs::remove_dir_all(aside).unwrap();
        if cleaned {
            std::fs::remove_file(&record).unwrap();
        }
        retry_placeholder(&view, &record);
        assert_eq!(view.is_dir(), !cleaned);
    }
}

#[test]
fn plain_cargo_writes_allow_pruning_with_an_expired_record() {
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path(), true);
    let workspace = checkout(root.path(), "pruning");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    if !crate::target_units::access_times_tracked(&view) {
        return;
    }
    let profile = view.join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let stale = profile.join("build/widget/0000000000000001");
    let fresh = profile.join("build/widget/0000000000000002");
    for unit in [&stale, &fresh] {
        std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
        std::fs::write(unit.join("fingerprint/lib-widget"), b"hash").unwrap();
        std::fs::write(unit.join("output"), b"artifact").unwrap();
    }
    let old = filetime::FileTime::from_unix_time(1, 0);
    filetime::set_file_times(stale.join("fingerprint/lib-widget"), old, old).unwrap();
    filetime::set_file_times(stale.join("fingerprint"), old, old).unwrap();
    age_view(&config.target.root, &workspace, 1);
    std::fs::write(profile.join("build/plain-cargo-output"), b"written").unwrap();
    let outcome = collect_inactive(
        &config.target.root,
        None,
        Some(Duration::from_secs(60)),
        false,
    )
    .unwrap();
    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.removed_units, 1);
    assert!(!stale.exists());
    assert!(fresh.join("output").is_file());
    assert_eq!(
        read_view_record(&view_record_path(&config.target.root, &workspace))
            .unwrap()
            .updated_secs,
        1
    );
}

#[cfg(unix)]
#[test]
fn collection_removes_replaced_test_binaries_from_a_target_in_use() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let config = test_config(root.path(), true);
    let workspace = checkout(root.path(), "superseded");
    let view = place(&config, &workspace, &workspace.join("target"), false).unwrap();
    if !crate::target_units::access_times_tracked(&view) {
        return;
    }
    let profile = view.join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let replaced = profile.join("build/widget/0000000000000001");
    let newest = profile.join("build/widget/0000000000000002");
    for unit in [&replaced, &newest] {
        std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
        std::fs::create_dir_all(unit.join("out")).unwrap();
        std::fs::write(unit.join("fingerprint/test-lib-widget"), b"hash").unwrap();
        std::fs::write(unit.join("fingerprint/test-lib-widget.json"), b"{}").unwrap();
        let binary = unit.join("out/widget");
        std::fs::write(&binary, b"binary").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let week_ago = filetime::FileTime::from_unix_time(now_secs() as i64 - 7 * 86_400, 0);
    for path in [
        replaced.join("fingerprint/test-lib-widget"),
        replaced.join("fingerprint/test-lib-widget.json"),
        replaced.join("fingerprint"),
    ] {
        crate::filetime_compat::set_file_times(path, week_ago, week_ago).unwrap();
    }

    let collect = |max_executable_builds| {
        collect_by(
            &config.target.root,
            None,
            None,
            max_executable_builds,
            &Precedence::default(),
            RunningPrograms::Ignore,
            false,
        )
        .unwrap()
    };
    let outcome = collect(None);
    assert_eq!(outcome.removed_units, 0, "no limit keeps every build");
    assert!(replaced.is_dir());

    let outcome = collect(Some(1));
    assert_eq!(outcome.removed_views, 0);
    assert_eq!(outcome.removed_units, 1);
    assert!(!replaced.exists());
    assert!(newest.join("out/widget").is_file());
}
