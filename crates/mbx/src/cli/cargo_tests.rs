use super::*;

/// Verify that placement escapes the target as TOML and preserves both the
/// leading toolchain selector and application arguments after `--`.
#[test]
fn placed_target_config_is_scoped_and_preserves_argument_boundaries() {
    let original = [
        "+nightly",
        "run",
        "--",
        "--target-dir",
        "application argument",
    ]
    .map(String::from);
    let target = Path::new("directory with spaces/quote\"and\\slash");
    let placed = cargo::placed_cargo_arguments(&original, target);
    assert_eq!(placed[0], "+nightly");
    assert_eq!(placed[1], "--config");
    let config: toml::Value = toml::from_str(&placed[2]).unwrap();
    assert_eq!(config["build"]["target-dir"].as_str(), target.to_str());
    assert_eq!(&placed[3..], &original[1..]);
    assert_eq!(super::launch::cargo_subcommand(&placed), Some("run"));
}

#[test]
fn cargo_quiet_only_applies_before_the_argument_separator() {
    assert!(cargo_is_quiet(&["build".into(), "-q".into()]));
    assert!(cargo_is_quiet(&["test".into(), "--quiet".into()]));
    assert!(!cargo_is_quiet(&[
        "run".into(),
        "--".into(),
        "--quiet".into()
    ]));
}

#[test]
fn prefers_the_outermost_lockfile_as_the_workspace_root() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let member = root.join("crates").join("member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(member.join("Cargo.toml"), "[package]\n").unwrap();

    assert_eq!(workspace_root(&member), root);
}

#[test]
fn keeps_workspace_discovery_inside_a_delta_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("project");
    let worktree = repository.join(".delta/worktrees/thread");
    let member = worktree.join("crates/member");
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(repository.join("Cargo.lock"), "outer").unwrap();
    std::fs::write(repository.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(worktree.join("Cargo.lock"), "inner").unwrap();
    std::fs::write(worktree.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(member.join("Cargo.toml"), "[package]\n").unwrap();

    assert_eq!(workspace_root(&member), worktree);
}

#[test]
fn vcs_markers_do_not_override_the_cargo_workspace() {
    for marker in [".git", ".jj", ".hg", ".sl"] {
        let directory = tempfile::tempdir().unwrap();
        let outer = directory.path();
        let member = outer.join("crates/member");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::create_dir(member.join(marker)).unwrap();
        std::fs::write(outer.join("Cargo.lock"), "version = 4\n").unwrap();
        std::fs::write(outer.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\n").unwrap();

        assert_eq!(workspace_root(&member), outer, "marker: {marker}");
    }
}

#[test]
fn falls_back_to_a_manifest_without_a_lockfile() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let nested = root.join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();

    assert_eq!(workspace_root(&nested), root);
}

#[test]
fn falls_back_to_the_starting_directory() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(workspace_root(directory.path()), directory.path());
}

#[test]
fn reads_the_roots_cargo_reports() {
    let metadata = br#"{
            "workspace_root": "/elsewhere/project",
            "target_directory": "/var/cache/shared-target",
            "packages": []
        }"#;

    assert_eq!(
        parse_cargo_roots(metadata).unwrap(),
        Roots {
            workspace_members: None,
            workspace_root: PathBuf::from("/elsewhere/project"),
            target_dir: PathBuf::from("/var/cache/shared-target"),
            build_dir: None,
            target_dir_requested: false,
        }
    );
}

#[test]
fn ignores_unusable_cargo_metadata() {
    assert!(parse_cargo_roots(b"not json").is_none());
    assert!(parse_cargo_roots(br#"{"packages": []}"#).is_none());
}

#[test]
fn resolves_a_relative_directory_against_the_working_directory() {
    let cwd = Path::new("/workspace/crates/member");
    assert_eq!(
        absolute(cwd, "out"),
        Path::new("/workspace/crates/member/out")
    );
    assert_eq!(absolute(cwd, "/tmp/out"), Path::new("/tmp/out"));
}

#[test]
fn carries_inherited_wrappers_into_the_session() {
    let cwd = Path::new("/workspace");
    let with = inherited_environment(
        |name| match name {
            "RUSTC_WRAPPER" => Some("/usr/bin/sccache".to_string()),
            "RUSTC_WORKSPACE_WRAPPER" => Some("/usr/bin/workspace-rustc".to_string()),
            _ => None,
        },
        cwd,
    );
    assert_eq!(with.get("RUSTC_WRAPPER").unwrap(), "/usr/bin/sccache");
    assert_eq!(
        with.get("RUSTC_WORKSPACE_WRAPPER").unwrap(),
        "/usr/bin/workspace-rustc"
    );

    // An empty value is how a shell unsets it in practice.
    let empty = inherited_environment(
        |name| matches!(name, "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER").then(String::new),
        cwd,
    );
    assert!(empty.is_empty());
    assert!(inherited_environment(|_| None, cwd).is_empty());
}

#[test]
fn absolutizes_the_bypass_log_before_the_shims_inherit_it() {
    let cwd = Path::new("/workspace");
    let relative = inherited_environment(
        |name| (name == crate::session::BYPASS_LOG_ENV).then(|| "bypass.log".to_string()),
        cwd,
    );
    // Left relative, each shim would resolve this against whichever crate
    // directory cargo happened to give it. Compare as paths: the separator
    // is not the same on every platform.
    assert_eq!(
        Path::new(relative.get(crate::session::BYPASS_LOG_ENV).unwrap()),
        cwd.join("bypass.log")
    );

    // An absolute destination is passed through untouched. Ask the platform
    // for one -- a leading slash is not absolute on Windows.
    let already = std::env::temp_dir().join("bypass.log");
    assert!(
        already.is_absolute(),
        "{} should be absolute",
        already.display()
    );
    let given = already.display().to_string();
    let absolute_path = inherited_environment(
        |name| (name == crate::session::BYPASS_LOG_ENV).then(|| given.clone()),
        cwd,
    );
    assert_eq!(
        Path::new(absolute_path.get(crate::session::BYPASS_LOG_ENV).unwrap()),
        already
    );

    assert!(
        !inherited_environment(
            |name| (name == crate::session::BYPASS_LOG_ENV).then(String::new),
            cwd
        )
        .contains_key(crate::session::BYPASS_LOG_ENV)
    );
}

#[test]
fn forwards_repeated_and_attached_global_flags() {
    let arguments = [
        "build",
        "--config",
        "build.target-dir=\"/one\"",
        "--config=net.offline=true",
        "-Zunstable-options",
        "-C",
        "/tree",
        "--release",
    ]
    .map(String::from);

    assert_eq!(
        forwarded_flags(&arguments, &PROBE_GLOBAL_FLAGS),
        [
            "--config",
            "build.target-dir=\"/one\"",
            "--config",
            "net.offline=true",
            "-Zunstable-options",
            "-C",
            "/tree",
        ]
    );
    // A flag the probe does not understand must not leak into it.
    assert!(
        forwarded_flags(&arguments, &PROBE_GLOBAL_FLAGS)
            .iter()
            .all(|argument| argument != "--release")
    );
}

#[test]
fn cargo_jobs_follow_cargo_cli_and_environment_precedence() {
    let args = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).into())
            .collect::<Vec<_>>()
    };

    assert_eq!(
        cargo_job_limit_with(&args(&["build", "-j-1", "-j3"]), Some("-2"), || {
            panic!("a fixed job limit must not probe CPU availability")
        }),
        Some(3)
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build"]), Some("3"), || 12),
        Some(3)
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build", "-j4"]), Some("3"), || 12),
        Some(4)
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build", "--jobs=-2"]), None, || 12),
        Some(10)
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build", "-j", "2"]), Some("7"), || 12),
        Some(2)
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build", "-j1", "-j", "5"]), None, || 12),
        Some(5),
        "Cargo's last occurrence wins"
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["build", "--jobs", "default"]), Some("2"), || 12),
        None,
        "default resets an environment limit"
    );
    assert_eq!(
        cargo_job_limit_with(&args(&["test", "--", "-j1"]), Some("6"), || 12),
        Some(6),
        "test-harness arguments are not Cargo options"
    );
}

#[test]
fn nextest_test_threads_are_not_cargo_jobs() {
    let args = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).into())
            .collect::<Vec<_>>()
    };

    for threads in [
        &["nextest", "run", "-j", "4"][..],
        &["nextest", "run", "-j4"],
        &["nextest", "run", "--jobs", "4"],
        &["nextest", "run", "--jobs=4"],
        &["nextest", "run", "--test-threads", "4"],
    ] {
        assert_eq!(
            cargo_job_limit_with(&args(threads), Some("3"), || 12),
            Some(3),
            "{threads:?} sets nextest's test threads, not Cargo's jobs"
        );
        assert_eq!(cargo_job_limit_with(&args(threads), None, || 12), None);
    }
    assert_eq!(
        cargo_job_limit_with(
            &args(&["nextest", "run", "--build-jobs", "2"]),
            Some("3"),
            || 12
        ),
        Some(2)
    );
    assert_eq!(
        cargo_job_limit_with(
            &args(&["nextest", "run", "--build-jobs=-2", "-j", "1"]),
            None,
            || 12
        ),
        Some(10)
    );
    assert_eq!(
        cargo_job_limit_with(
            &args(&["nextest", "run", "--", "--build-jobs", "2"]),
            None,
            || 12
        ),
        None,
        "test-harness arguments are not nextest options"
    );
}

#[test]
fn cargo_help_does_not_trigger_target_migration() {
    assert!(cargo_help_requested(&["build".into(), "--help".into()]));
    assert!(cargo_help_requested(&["help".into(), "build".into()]));
    assert!(!cargo_help_requested(&["build".into(), "--release".into()]));
    assert!(!cargo_help_requested(&[
        "run".into(),
        "--".into(),
        "-h".into()
    ]));
    assert!(!cargo_help_requested(&[
        "run".into(),
        "--".into(),
        "--help".into()
    ]));
}

#[test]
fn the_first_run_notice_states_the_resolved_caps() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = managed_target_config(directory.path());
    config.gc.max_bytes = 12 * 1024 * 1024 * 1024;
    let retention = RetentionSettings {
        target_max_bytes: Some(25 * 1024 * 1024 * 1024),
        target_max_age: Some(std::time::Duration::from_secs(30 * 86_400)),
        target_max_executable_builds: None,
        target_prune_outdated_dependencies: true,
        incremental_max_bytes: Some(20 * 1024 * 1024 * 1024),
        incremental_max_age: Some(std::time::Duration::from_secs(30 * 86_400)),
        build_server_max_bytes: None,
        events_max_age: Some(std::time::Duration::from_secs(7 * 86_400)),
        events_max_sessions: Some(256),
        rustc_max_age: None,
        max_total_bytes: None,
        target_precedence: Default::default(),
        min_free: None,
        max_growth_bytes: None,
    };

    let notice = first_run_notice(&config, &retention, false);

    assert!(notice.contains("first build on this machine"));
    assert!(notice.contains(&config.cache_dir.display().to_string()));
    // The budgets scale with the disk, so the notice has to report what was
    // resolved rather than a number written into the sentence.
    assert!(notice.contains("12.0 GiB"), "{notice}");
    assert!(notice.contains("25.0 GiB"), "{notice}");
    assert!(notice.contains("30 days"), "{notice}");
    assert!(notice.contains("its checkout is gone"), "{notice}");
}

#[test]
fn the_first_run_notice_omits_limits_that_are_off() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let retention = RetentionSettings {
        target_max_bytes: None,
        target_max_executable_builds: None,
        target_prune_outdated_dependencies: true,
        target_max_age: None,
        incremental_max_bytes: None,
        incremental_max_age: None,
        build_server_max_bytes: None,
        events_max_age: Some(std::time::Duration::from_secs(7 * 86_400)),
        events_max_sessions: Some(256),
        rustc_max_age: None,
        max_total_bytes: None,
        target_precedence: Default::default(),
        min_free: None,
        max_growth_bytes: None,
    };

    let notice = first_run_notice(&config, &retention, false);

    assert!(notice.contains("its checkout is gone"), "{notice}");
    assert!(!notice.contains("unused for"), "{notice}");
    assert!(!notice.contains("GiB total"), "{notice}");
}

#[test]
fn the_first_run_notice_explains_the_shared_budget_without_a_target_cap() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = managed_target_config(directory.path());
    let retention = RetentionSettings {
        target_max_bytes: None,
        target_max_age: None,
        max_total_bytes: Some(50 * 1024 * 1024 * 1024),
        min_free: None,
        ..RetentionSettings::default()
    };
    let notice = first_run_notice(&config, &retention, false);
    assert!(notice.contains("target/ is managed: deleted when its checkout is gone or combined managed data exceeds 50.0 GiB logical"), "{notice}");

    config.gc.auto = false;
    let notice = first_run_notice(&config, &retention, false);
    assert!(
        !notice.contains("combined managed data exceeds"),
        "{notice}"
    );
}

#[test]
fn the_first_run_notice_does_not_promise_collection_that_is_off() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = managed_target_config(directory.path());
    config.gc.auto = false;

    let notice = first_run_notice(&config, &RetentionSettings::default(), false);

    assert!(notice.contains("automatic collection is off"), "{notice}");
    assert!(!notice.contains("pruned to"), "{notice}");
    assert!(!notice.contains("target/ is managed"), "{notice}");
}

#[test]
fn the_first_run_notice_skips_targets_it_does_not_manage() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = managed_target_config(directory.path());
    config.target.views = false;

    let notice = first_run_notice(&config, &RetentionSettings::default(), false);

    assert!(!notice.contains("target/ is managed"), "{notice}");
    assert!(notice.contains("pruned to"), "{notice}");
}

#[test]
fn the_first_run_notice_promises_reflinks_only_when_proven() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());

    let with = first_run_notice(&config, &RetentionSettings::default(), true);
    let without = first_run_notice(&config, &RetentionSettings::default(), false);

    assert!(with.contains("supports reflinks"), "{with}");
    assert!(with.contains("instead of copying"), "{with}");
    // A machine whose filesystem copies must not be told its restores are
    // free; silence beats a promise the disk will break.
    assert!(!without.contains("reflink"), "{without}");
}

#[test]
fn reasons_read_as_prose() {
    assert_eq!(join_clauses(&["one".to_string()]), "one");
    assert_eq!(
        join_clauses(&["one".to_string(), "two".to_string()]),
        "one or two"
    );
    assert_eq!(
        join_clauses(&["one".to_string(), "two".to_string(), "three".to_string()]),
        "one, two, or three"
    );
}

pub(super) fn managed_target_config(root: &Path) -> Config {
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
        compiler_warm: None,
        share_out_dir: false,
        restore_hardlink: true,
        build_servers: Vec::new(),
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
        target: crate::config::TargetSettings {
            views: true,
            lanes: true,
            seed: false,
            root: root.join("targets"),
        },
    }
}

#[test]
fn rust_analyzer_target_is_a_child_of_the_managed_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace.clone(),
        target_dir: workspace.join(RUST_ANALYZER_TARGET_DIR),
        build_dir: None,
        target_dir_requested: true,
    };

    let placement = place_target_view(
        &config,
        &roots,
        Some(
            &crate::target::ViewLease::acquire(&config.target.root, &roots.workspace_root).unwrap(),
        ),
    );

    let managed = std::fs::read_link(workspace.join("target")).unwrap();
    assert_eq!(
        placement.directory.unwrap(),
        workspace.join(RUST_ANALYZER_TARGET_DIR)
    );
    assert!(managed.starts_with(&config.target.root));
    assert_eq!(placement.touch_path, workspace.join("target"));
    assert_eq!(crate::target::stats(&config.target.root).unwrap().views, 0);
}

#[test]
fn an_existing_target_the_managed_root_can_hold_is_adopted_without_asking() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("project");
    let target_dir = workspace.join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("artifact"), b"old output").unwrap();
    let config = managed_target_config(directory.path());
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace,
        target_dir: target_dir.clone(),
        build_dir: None,
        target_dir_requested: false,
    };

    // The temporary directory holds both the checkout and the managed root,
    // so a rename between them is possible and nothing is asked.
    let decided = manage_existing_target_with(&config, &roots, |_| {
        panic!("a move that keeps every output must not ask")
    })
    .unwrap();

    assert_eq!(decided, Some(ExistingTarget::Adopt));
    assert!(target_dir.join("artifact").is_file());
}

#[test]
fn a_failed_adoption_warns_only_when_this_build_moved_or_kept_the_outputs() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("project");
    let target_dir = workspace.join("target");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace,
        target_dir: target_dir.clone(),
        build_dir: None,
        target_dir_requested: false,
    };
    let refused = || eyre::eyre!("refused");

    // Another build has moved the directory and not yet linked it.
    assert_eq!(
        adoption_failure(&refused(), &roots),
        AdoptionFailure::NotMoved
    );

    // This build moved the outputs and could not put them back. The path is
    // just as empty, but the outputs are this build's to report.
    let stranded = refused().wrap_err(crate::target::StrandedAdoption {
        retained: directory.path().join("view"),
    });
    assert_eq!(
        adoption_failure(&stranded, &roots),
        AdoptionFailure::Stranded
    );

    std::fs::create_dir(&target_dir).unwrap();
    assert_eq!(
        adoption_failure(&refused(), &roots),
        AdoptionFailure::LeftInPlace
    );
}

#[test]
fn a_configured_target_directory_is_neither_adopted_nor_asked_about() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("project");
    let target_dir = workspace.join("target");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::write(target_dir.join("artifact"), b"old output").unwrap();
    let config = managed_target_config(directory.path());
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace,
        target_dir: target_dir.clone(),
        build_dir: None,
        target_dir_requested: true,
    };

    let decided = manage_existing_target_with(&config, &roots, |_| {
        panic!("a configured target directory must not be offered for removal")
    })
    .unwrap();

    assert_eq!(decided, None);
    assert!(target_dir.join("artifact").is_file());
}

fn lane_roots(workspace: &Path) -> Roots {
    Roots {
        workspace_members: None,
        workspace_root: workspace.to_path_buf(),
        target_dir: workspace.join("target"),
        build_dir: None,
        target_dir_requested: false,
    }
}

fn placed(workspace: &Path) -> TargetViewPlacement {
    TargetViewPlacement {
        directory: Some(workspace.join("managed")),
        touch_path: workspace.join("target"),
    }
}

fn lane(
    working_dir: &Path,
    config: &Config,
    roots: &Roots,
    placement: &TargetViewPlacement,
    arguments: &[String],
) -> Option<PathBuf> {
    check_lane(config, roots, placement, working_dir, arguments)
}

fn arguments(arguments: &[&str]) -> Vec<String> {
    arguments.iter().map(ToString::to_string).collect()
}

#[test]
fn check_and_clippy_get_a_lane_inside_the_managed_target() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    let roots = lane_roots(&workspace);
    let placement = placed(&workspace);

    for command in [
        &["check"][..],
        &["clippy", "--workspace", "--", "-D", "warnings"],
        &["+stable", "clippy"],
        &["--config", "term.color='never'", "check", "--all-targets"],
    ] {
        assert_eq!(
            lane(
                directory.path(),
                &config,
                &roots,
                &placement,
                &arguments(command)
            ),
            Some(workspace.join(CHECK_LANE_TARGET_DIR)),
            "{command:?}"
        );
    }
}

#[test]
fn commands_that_leave_outputs_behind_keep_the_shared_target() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    let roots = lane_roots(&workspace);
    let placement = placed(&workspace);

    for command in [
        &["build"][..],
        &["test"],
        &["run"],
        &["doc"],
        &["nextest", "run"],
        // Program arguments are not subcommands.
        &["run", "--", "check"],
    ] {
        assert_eq!(
            lane(
                directory.path(),
                &config,
                &roots,
                &placement,
                &arguments(command)
            ),
            None,
            "{command:?}"
        );
    }
}

#[test]
fn a_lane_is_only_used_where_mbx_is_placing_an_undirected_target() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    let placement = placed(&workspace);
    let check = arguments(&["check"]);

    // A flag, the environment, or Cargo's configuration named the directory.
    let requested = Roots {
        workspace_members: None,
        target_dir_requested: true,
        ..lane_roots(&workspace)
    };
    assert_eq!(
        lane(directory.path(), &config, &requested, &placement, &check),
        None
    );

    // Configuration moved the target somewhere other than the default.
    let elsewhere = Roots {
        workspace_members: None,
        target_dir: directory.path().join("elsewhere"),
        ..lane_roots(&workspace)
    };
    assert_eq!(
        lane(directory.path(), &config, &elsewhere, &placement, &check),
        None
    );

    // Cargo keeps its intermediate files, and the lock, out of the target.
    let separate = Roots {
        workspace_members: None,
        build_dir: Some(directory.path().join("build")),
        ..lane_roots(&workspace)
    };
    assert_eq!(
        lane(directory.path(), &config, &separate, &placement, &check),
        None
    );

    // A build directory that is the target itself is not separate.
    let same = Roots {
        workspace_members: None,
        build_dir: Some(workspace.join("target")),
        ..lane_roots(&workspace)
    };
    assert!(lane(directory.path(), &config, &same, &placement, &check).is_some());

    // Placement declined, so there is no managed view to put a lane in.
    let unplaced = TargetViewPlacement {
        directory: None,
        touch_path: workspace.join("target"),
    };
    assert_eq!(
        lane(
            directory.path(),
            &config,
            &lane_roots(&workspace),
            &unplaced,
            &check
        ),
        None
    );

    config.target.lanes = false;
    assert_eq!(
        lane(
            directory.path(),
            &config,
            &lane_roots(&workspace),
            &placement,
            &check
        ),
        None
    );
}

#[test]
fn a_lane_is_named_right_after_the_subcommand() {
    let lane = Path::new("/work/project/target/check");

    assert_eq!(
        lane_cargo_arguments(
            &arguments(&["+stable", "clippy", "--workspace", "--", "-D", "warnings"]),
            lane
        ),
        arguments(&[
            "+stable",
            "clippy",
            "--target-dir",
            "/work/project/target/check",
            "--workspace",
            "--",
            "-D",
            "warnings",
        ])
    );
    assert_eq!(
        lane_cargo_arguments(
            &arguments(&["--config", "term.color='never'", "check"]),
            lane
        ),
        arguments(&[
            "--config",
            "term.color='never'",
            "check",
            "--target-dir",
            "/work/project/target/check",
        ])
    );
}

#[test]
fn a_config_naming_the_build_directory_rules_out_a_lane() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(workspace.join(".cargo")).unwrap();
    // The same path as the target, so the probe reports nothing unusual, yet
    // the lock lives where the caller put it and no lane can move it.
    std::fs::write(
        workspace.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"target\"\n",
    )
    .unwrap();
    let roots = Roots {
        workspace_members: None,
        build_dir: Some(workspace.join("target")),
        ..lane_roots(&workspace)
    };
    let check = arguments(&["check"]);

    assert!(build_dir_configured(&workspace, &check));
    assert_eq!(
        lane(&workspace, &config, &roots, &placed(&workspace), &check),
        None
    );
}

#[test]
fn a_config_flag_that_could_name_the_build_directory_rules_out_a_lane() {
    for named in [
        &["--config", "build.build-dir='target'", "check"][..],
        &["--config=build.build-dir='target'", "check"],
        // A file can set anything, including the build directory.
        &["--config", "extra.toml", "check"],
    ] {
        assert!(build_dir_named_in(&arguments(named)), "{named:?}");
    }
    for unrelated in [
        &["--config", "term.color='never'", "check"][..],
        &["check", "--", "--config", "extra.toml"],
        &["check"],
        &["--config"],
    ] {
        assert!(!build_dir_named_in(&arguments(unrelated)), "{unrelated:?}");
    }
}

#[test]
fn a_plain_command_name_is_not_expanded() {
    let cargo = std::ffi::OsStr::new("cargo");
    for typed in [
        &["check"][..],
        &["+stable", "clippy", "--workspace"],
        &["build", "--release"],
        &["test"],
    ] {
        let typed = arguments(typed);
        assert_eq!(
            super::cargo_invocation::expanded_arguments(cargo, &typed),
            Some(typed.clone()),
        );
    }
}

#[test]
fn a_target_dir_ahead_of_the_program_arguments_rules_out_a_lane() {
    for named in [
        &["check", "--target-dir", "elsewhere"][..],
        &["clippy", "--target-dir=elsewhere", "--workspace"],
        &["--target-dir", "elsewhere", "check"],
    ] {
        assert!(target_dir_named_in(&arguments(named)), "{named:?}");
    }
    for unrelated in [
        &["check", "--workspace"][..],
        &["clippy", "--", "--target-dir", "elsewhere"],
    ] {
        assert!(!target_dir_named_in(&arguments(unrelated)), "{unrelated:?}");
    }

    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    let roots = lane_roots(&workspace);
    let check = arguments(&["check", "--target-dir", "elsewhere"]);
    assert_eq!(
        lane(
            directory.path(),
            &config,
            &roots,
            &placed(&workspace),
            &check
        ),
        None
    );
}

#[test]
fn configuration_is_read_from_the_directory_the_command_moves_to() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir_all(project.join(".cargo")).unwrap();
    std::fs::write(
        project.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"target\"\n",
    )
    .unwrap();
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();

    for moved in [
        &["-C", "../project", "check"][..],
        &["-C../project", "check"],
        &["--directory", "../project", "check"],
        &["--directory=../project", "check"],
        &["-C", "..", "-C", "project", "check"],
        &["-C", project.to_str().unwrap(), "check"],
        // Global options may follow the command, and clap takes `=` after `-C`.
        &["check", "-C", "../project"],
        &["check", "--directory=../project", "--workspace"],
        &["-C=../project", "check"],
        &["check", "-C=../project"],
    ] {
        let moved = arguments(moved);
        assert_eq!(
            invocation_dir(&elsewhere, &moved).canonicalize().unwrap(),
            project.canonicalize().unwrap(),
            "{moved:?}"
        );
        // The setting is in the project, not where the command was typed.
        assert!(build_dir_configured(&elsewhere, &moved), "{moved:?}");
    }

    // Arguments after `--` belong to the program, not to Cargo.
    let unmoved = arguments(&["check", "--", "-C", "../project"]);
    assert_eq!(invocation_dir(&elsewhere, &unmoved), elsewhere);
}

fn config_with_wrappers(
    root: &Path,
    wrapper: Option<&str>,
    workspace_wrapper: Option<&str>,
) -> cargo_config2::Config {
    let mut text = String::from("[build]\n");
    if let Some(wrapper) = wrapper {
        text.push_str(&format!("rustc-wrapper = \"{wrapper}\"\n"));
    }
    if let Some(wrapper) = workspace_wrapper {
        text.push_str(&format!("rustc-workspace-wrapper = \"{wrapper}\"\n"));
    }
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(root.join(".cargo/config.toml"), text).unwrap();
    // An empty environment and a Cargo home of its own: the RUSTC_WRAPPER that
    // mbx sets for this very process would otherwise outrank the file.
    cargo_config2::Config::load_with_options(
        root,
        cargo_config2::ResolveOptions::default()
            .env(Vec::<(String, String)>::new())
            .cargo_home(root.join("cargo-home")),
    )
    .unwrap()
}

#[test]
fn an_empty_rustc_wrapper_is_no_wrapper() {
    let directory = tempfile::tempdir().unwrap();
    // Left alone, the empty string becomes the program that would run rustc.
    let unfixed = config_with_wrappers(directory.path(), Some(""), Some(""));
    assert!(unfixed.rustc().path.as_os_str().is_empty());

    let config = super::launch::without_empty_wrappers(config_with_wrappers(
        directory.path(),
        Some(""),
        Some(""),
    ));

    assert_eq!(config.build.rustc_wrapper, None);
    assert_eq!(config.build.rustc_workspace_wrapper, None);
    assert!(!config.rustc().path.as_os_str().is_empty());
}

#[test]
fn a_real_rustc_wrapper_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::launch::without_empty_wrappers(config_with_wrappers(
        directory.path(),
        Some("sccache"),
        Some("workspace-wrapper"),
    ));

    assert_eq!(
        config.build.rustc_wrapper,
        Some(std::path::PathBuf::from("sccache"))
    );
    assert_eq!(
        config.build.rustc_workspace_wrapper,
        Some(std::path::PathBuf::from("workspace-wrapper"))
    );
}

#[test]
fn target_placement_without_a_lease_leaves_cargos_directory_alone() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace.clone(),
        target_dir: workspace.join("target"),
        build_dir: None,
        target_dir_requested: false,
    };
    let placement = place_target_view(&config, &roots, None);
    assert!(placement.directory.is_none());
    assert_eq!(placement.touch_path, roots.target_dir);
    assert!(std::fs::symlink_metadata(&roots.target_dir).is_err());
    assert!(!config.target.root.exists());
}

#[test]
fn a_command_left_to_cargo_leases_a_named_target_directory_beside_its_view() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut roots = Roots {
        workspace_members: None,
        workspace_root: workspace.clone(),
        target_dir: workspace.join("target"),
        build_dir: None,
        target_dir_requested: false,
    };
    // An earlier build placed the default target directory as a view.
    let placed = place_target_view(
        &config,
        &roots,
        Some(&crate::target::ViewLease::acquire(&config.target.root, &workspace).unwrap()),
    );
    assert!(placed.directory.is_some());
    assert!(crate::target::is_recorded(&config.target.root, &workspace));

    // This command names a directory of its own, which collection cleans
    // once a wrapped build has recorded it.
    roots.target_dir = directory.path().join("shared-target");
    roots.target_dir_requested = true;
    let (view, plain) = passthrough_leases(&config, &roots);

    assert!(view.is_some(), "the view the checkout still has");
    assert!(
        plain.is_some(),
        "and the directory Cargo writes to in this command"
    );
}

#[cfg(unix)]
#[test]
fn a_command_left_to_cargo_that_builds_into_its_view_holds_the_view_lease_only() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace.clone(),
        target_dir: workspace.join("target"),
        build_dir: None,
        target_dir_requested: false,
    };
    let placed = place_target_view(
        &config,
        &roots,
        Some(&crate::target::ViewLease::acquire(&config.target.root, &workspace).unwrap()),
    );
    assert!(placed.directory.is_some());

    let (view, plain) = passthrough_leases(&config, &roots);

    assert!(view.is_some());
    assert!(plain.is_none(), "the link has no lease of its own");
}

#[test]
fn a_command_left_to_cargo_without_a_view_leases_its_target_directory() {
    let directory = tempfile::tempdir().unwrap();
    let config = managed_target_config(directory.path());
    let workspace = directory.path().join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = Roots {
        workspace_members: None,
        workspace_root: workspace,
        target_dir: directory.path().join("shared-target"),
        build_dir: None,
        target_dir_requested: true,
    };

    let (view, plain) = passthrough_leases(&config, &roots);

    assert!(view.is_none(), "a checkout that never had a view gets none");
    assert!(plain.is_some());
}

#[test]
fn resolves_only_a_rustup_toolchain_cargos_sibling_compiler() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("toolchains/custom-toolchain/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    let rustc = bin.join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    assert_eq!(toolchain_rustc(&cargo), None);
    std::fs::write(&rustc, "").unwrap();
    assert_eq!(toolchain_rustc(&cargo), Some(rustc));
    assert_eq!(toolchain_rustc(&bin.join("wrapper")), None);
    assert_eq!(toolchain_rustc(Path::new("cargo")), None);
    assert_eq!(toolchain_rustc(&directory.path().join("bin/cargo")), None);
}

#[test]
fn an_explicit_compiler_or_toolchain_wins_over_cargos_own() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("toolchains/custom-toolchain/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    let rustc = bin.join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&rustc, "").unwrap();
    let set = |names: &'static [&'static str]| {
        move |name: &str| {
            names
                .contains(&name)
                .then(|| std::ffi::OsString::from("set"))
        }
    };
    assert_eq!(compiler_for_cargo(&cargo, set(&[])), Some(rustc));
    assert_eq!(compiler_for_cargo(&cargo, set(&["RUSTC"])), None);
    assert_eq!(compiler_for_cargo(&cargo, set(&["RUSTUP_TOOLCHAIN"])), None);
    assert_eq!(
        compiler_for_cargo(&cargo, set(&["CARGO_BUILD_RUSTC"])),
        None
    );
    assert_eq!(compiler_for_cargo(&bin.join("wrapper"), set(&[])), None);
}

#[test]
fn a_compiler_named_in_cargo_configuration_is_left_to_cargo() {
    const ISOLATED_ENV: &str = "MBX_TEST_ISOLATED_CARGO_CONFIG_ENV";
    if std::env::var_os(ISOLATED_ENV).is_none() {
        // The host's Cargo config can name a compiler too.
        let cargo_home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::cargo_tests::a_compiler_named_in_cargo_configuration_is_left_to_cargo",
            ])
            .env(ISOLATED_ENV, "1")
            .env("CARGO_HOME", cargo_home.path())
            .env_remove("RUSTC")
            .env_remove("CARGO_BUILD_RUSTC")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // An exact filter that matches nothing also exits successfully.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated test process failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let arguments = |values: &[&str]| {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
    };
    assert!(!build_rustc_configured(
        directory.path(),
        &arguments(&["build"])
    ));
    assert!(build_rustc_configured(
        directory.path(),
        &arguments(&["--config", "build.rustc='rustc'", "build"])
    ));
    assert!(!build_rustc_configured(
        directory.path(),
        &arguments(&["--config", "build.rustc-wrapper='sccache'", "build"])
    ));
    std::fs::write(directory.path().join("jobs.toml"), "[build]\njobs = 2\n").unwrap();
    assert!(!build_rustc_configured(
        directory.path(),
        &arguments(&["--config=jobs.toml", "build"])
    ));
    std::fs::write(
        directory.path().join("compiler.toml"),
        "[build]\nrustc = \"rustc\"\n",
    )
    .unwrap();
    assert!(build_rustc_configured(
        directory.path(),
        &arguments(&["--config=compiler.toml", "build"])
    ));
    std::fs::write(
        directory.path().join("includes.toml"),
        "include = [\"compiler.toml\"]\n",
    )
    .unwrap();
    assert!(build_rustc_configured(
        directory.path(),
        &arguments(&["--config=includes.toml", "build"])
    ));
    std::fs::create_dir_all(directory.path().join("project")).unwrap();
    std::fs::rename(
        directory.path().join("compiler.toml"),
        directory.path().join("project/compiler.toml"),
    )
    .unwrap();
    assert!(build_rustc_configured(
        directory.path(),
        &arguments(&["-C", "project", "--config", "compiler.toml", "build"])
    ));
    std::fs::create_dir_all(directory.path().join(".cargo")).unwrap();
    std::fs::write(
        directory.path().join(".cargo/config.toml"),
        "[build]\nrustc = \"rustc\"\n",
    )
    .unwrap();
    assert!(build_rustc_configured(
        directory.path(),
        &arguments(&["build"])
    ));
}

#[test]
fn aliases_cannot_introduce_a_compiler_argument_separator() {
    const CHILD: &str = "MBX_TEST_ALIAS_SEPARATOR_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let cargo = std::ffi::OsStr::new("cargo");
        assert_eq!(
            super::cargo_invocation::expanded_arguments(cargo, &arguments(&["compile"])),
            None,
        );
        assert_eq!(
            super::cargo_invocation::expanded_arguments(
                cargo,
                &arguments(&["compile", "--", "--cfg=caller"]),
            ),
            Some(arguments(&["rustc", "--", "--", "--cfg=caller"])),
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".cargo")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[alias]\ncompile=['rustc','--']\n",
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cli::cargo_tests::aliases_cannot_introduce_a_compiler_argument_separator",
            "--nocapture",
        ])
        .current_dir(root.path())
        .env(CHILD, "1")
        .env_remove("CARGO_ALIAS_COMPILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn cargo_fix_gets_the_shim_as_its_workspace_wrapper_too() {
    let session = |extra: &[(&str, &str)]| {
        let mut environment =
            std::collections::BTreeMap::from([("RUSTC_WRAPPER".to_string(), "/shim".to_string())]);
        environment.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        environment
    };
    let run = |arguments: &[&str], environment: &mut std::collections::BTreeMap<String, String>| {
        let arguments = arguments
            .iter()
            .map(|a| (*a).to_string())
            .collect::<Vec<_>>();
        cargo::route_primary_fix_units_through_the_shim(&arguments, environment);
    };

    let mut environment = session(&[]);
    run(&["+stable", "fix", "--allow-no-vcs"], &mut environment);
    assert_eq!(environment["RUSTC_WORKSPACE_WRAPPER"], "/shim");

    // Other commands keep Cargo's ordinary wrapper chain.
    let mut environment = session(&[]);
    run(&["check"], &mut environment);
    assert!(!environment.contains_key("RUSTC_WORKSPACE_WRAPPER"));

    // A configured workspace wrapper, or one deferred to, keeps its place.
    let mut environment = session(&[("RUSTC_WORKSPACE_WRAPPER", "/clippy-driver")]);
    run(&["fix"], &mut environment);
    assert_eq!(environment["RUSTC_WORKSPACE_WRAPPER"], "/clippy-driver");
    let mut environment = session(&[("MBX_PREVIOUS_RUSTC_WRAPPER", "/sccache")]);
    run(&["fix"], &mut environment);
    assert!(!environment.contains_key("RUSTC_WORKSPACE_WRAPPER"));
}

#[test]
fn configured_build_targets_follow_cargo_install_configuration() {
    // `CARGO_BUILD_TARGET` outranks `build.target`, so check in a child
    // that does not inherit one.
    const CHILD: &str = "MBX_TEST_CONFIGURED_BUILD_TARGET_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::cargo_tests::configured_build_targets_follow_cargo_install_configuration",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("CARGO_BUILD_TARGET")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let checkout = tempfile::tempdir().unwrap();
    let cargo_home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(checkout.path().join(".cargo")).unwrap();
    std::fs::write(
        checkout.path().join(".cargo/config.toml"),
        "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
    )
    .unwrap();
    let environment = std::collections::BTreeMap::from([(
        "CARGO_HOME".to_owned(),
        cargo_home.path().display().to_string(),
    )]);
    let targets = |arguments: &[&str]| {
        let arguments = arguments
            .iter()
            .map(|&argument| argument.to_owned())
            .collect::<Vec<_>>();
        cargo::configured_build_targets_with(checkout.path(), &arguments, &environment)
    };

    assert_eq!(targets(&["build"]), ["wasm32-unknown-unknown"]);
    assert_eq!(
        targets(&["install", "--path", "."]),
        ["wasm32-unknown-unknown"]
    );
    // A registry install reads only `CARGO_HOME`, not the caller's checkout.
    assert!(targets(&["install", "ripgrep"]).is_empty());
}

#[test]
fn an_alias_that_names_another_workspace_or_target_moves_the_build() {
    let arguments = |line: &str| {
        line.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    for expanded in [
        "check --target-dir elsewhere",
        "check --target-dir=elsewhere",
        "build --manifest-path ../other/Cargo.toml",
        "-C ../other build",
        "build --config build.target-dir='elsewhere'",
    ] {
        assert!(
            moves_the_build(&arguments("alias"), &arguments(expanded)),
            "{expanded}"
        );
    }
    assert!(!moves_the_build(
        &arguments("nt"),
        &arguments("nextest run")
    ));
    // Typed options were already part of resolving where the build goes, and
    // a program's own arguments are not Cargo's.
    let typed = arguments("build --manifest-path app/Cargo.toml");
    assert!(!moves_the_build(&typed, &typed));
    assert!(!moves_the_build(
        &arguments("r"),
        &arguments("run -- --config app.toml")
    ));
}

#[test]
fn nextest_compiles_only_when_it_builds_the_tests_it_uses() {
    let compiles = |arguments: &str| {
        super::cargo::compiles(&arguments.split(' ').map(str::to_string).collect::<Vec<_>>())
    };
    for builds in [
        "nextest run",
        "nextest --color always r",
        "nextest list",
        "nextest archive --archive-file tests.tar.zst",
        "nextest run -- --archive-file",
    ] {
        assert!(compiles(builds), "{builds}");
    }
    for reuses_or_builds_nothing in [
        "nextest run --archive-file tests.tar.zst",
        "nextest run --archive-file=tests.tar.zst",
        "nextest list --binaries-metadata binaries.json",
        "nextest show-config test-groups",
        "nextest store list",
        "nextest self update",
    ] {
        assert!(
            !compiles(reuses_or_builds_nothing),
            "{reuses_or_builds_nothing}"
        );
    }
}

#[test]
fn a_configured_target_is_among_the_profiles_a_command_builds() {
    // `CARGO_BUILD_TARGET` outranks `build.target`, so check in a child
    // that does not inherit one.
    const CHILD: &str = "MBX_TEST_CONFIGURED_PROFILE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::cargo_tests::a_configured_target_is_among_the_profiles_a_command_builds",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("CARGO_BUILD_TARGET")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join(".cargo")).unwrap();
    std::fs::write(
        workspace.path().join(".cargo/config.toml"),
        "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
    )
    .unwrap();
    let arguments = ["clippy".to_owned(), "--fix".to_owned()];
    let built = cargo::built_profile_directories(workspace.path(), &arguments);
    assert!(
        built.contains(&PathBuf::from("wasm32-unknown-unknown/debug")),
        "{built:?}"
    );

    let arguments = [
        "clippy".to_owned(),
        "--fix".to_owned(),
        "--config=build.target='riscv64gc-unknown-linux-gnu'".to_owned(),
    ];
    let built = cargo::built_profile_directories(workspace.path(), &arguments);
    assert_eq!(
        built,
        [
            PathBuf::from("debug"),
            PathBuf::from("riscv64gc-unknown-linux-gnu/debug")
        ]
    );

    let arguments = [
        "clippy".to_owned(),
        "--fix".to_owned(),
        "--config=build.target=['riscv64gc-unknown-linux-gnu']".to_owned(),
    ];
    let built = cargo::built_profile_directories(workspace.path(), &arguments);
    for target in ["wasm32-unknown-unknown", "riscv64gc-unknown-linux-gnu"] {
        assert!(
            built.contains(&Path::new(target).join("debug")),
            "{built:?}"
        );
    }
}
