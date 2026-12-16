use super::*;

fn width(arguments: &[&str], environment: Environment, root: &Path) -> u64 {
    let arguments: Vec<_> = arguments.iter().map(|value| value.to_string()).collect();
    test_threads(&arguments, &environment, root, 32)
}

fn threads(value: &str) -> Environment {
    Environment {
        test_threads: Some(value.into()),
        profile: None,
    }
}

fn profile(value: &str) -> Environment {
    Environment {
        test_threads: None,
        profile: Some(value.into()),
    }
}

fn workspace(config: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".config")).unwrap();
    std::fs::write(root.path().join(REPOSITORY_CONFIG), config).unwrap();
    root
}

#[test]
fn flags_outrank_the_environment() {
    let root = tempfile::tempdir().unwrap();
    let run = |arguments: &[&str], environment| width(arguments, environment, root.path());
    let none = Environment::default;
    assert_eq!(run(&["nextest", "run"], none()), 32);
    assert_eq!(run(&["nextest", "run", "--test-threads", "4"], none()), 4);
    assert_eq!(
        run(&["nextest", "run", "--test-threads=3"], threads("8")),
        3
    );
    assert_eq!(run(&["nextest", "run", "--jobs", "7"], none()), 7);
    assert_eq!(run(&["nextest", "run", "-j", "2"], none()), 2);
    assert_eq!(run(&["nextest", "run", "-j6"], none()), 6);
    assert_eq!(run(&["nextest", "run", "-j=9"], none()), 9);
    assert_eq!(run(&["nextest", "run"], threads("5")), 5);
    assert_eq!(run(&["nextest", "run", "-j", "num-cpus"], threads("5")), 32);
    assert_eq!(run(&["nextest", "run", "--test-threads=-2"], none()), 30);
    assert_eq!(run(&["nextest", "run", "--test-threads=-99"], none()), 1);
    assert_eq!(
        run(&["nextest", "run", "--", "--test-threads", "9"], none()),
        32
    );
}

#[test]
fn grouped_short_flags_outrank_the_config() {
    let root = workspace("[profile.default]\ntest-threads = 1\n[profile.ci]\ntest-threads = 8\n");
    let run = |flags: &[&str]| {
        let arguments = [&["nextest", "run"][..], flags].concat();
        width(&arguments, Environment::default(), root.path())
    };
    assert_eq!(run(&["-vj4"]), 4);
    assert_eq!(run(&["-rvj", "4"]), 4);
    assert_eq!(run(&["-vPci"]), 8);
    assert_eq!(run(&["-vP", "ci"]), 8);
    // Another option's value is not read as flags.
    assert_eq!(run(&["-pjobs"]), 1);
    assert_eq!(run(&["-F", "-j9"]), 1);
}

#[test]
fn a_run_without_capture_is_one_test_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    for flags in [
        &["--no-capture"][..],
        &["--nocapture"],
        &["--debugger", "lldb"],
        &["--tracer=strace"],
    ] {
        let arguments = [&["nextest", "run", "-j8"][..], flags].concat();
        assert_eq!(
            width(&arguments, Environment::default(), root.path()),
            1,
            "{flags:?}"
        );
    }
}

#[test]
fn the_profile_states_the_width_when_the_command_does_not() {
    let root = workspace(
        r#"
[profile.default]
test-threads = 4

[profile.ci]
fail-fast = false

[profile.wide]
test-threads = "num-cpus"

[profile.spare]
test-threads = -2

[profile.child]
inherits = "spare"

[profile.loop]
inherits = "loop"
"#,
    );
    let run = |arguments: &[&str], environment| width(arguments, environment, root.path());
    let none = Environment::default;
    assert_eq!(run(&["nextest", "run"], none()), 4);
    // Inherited from the default profile, which unknown ones also fall to.
    assert_eq!(run(&["nextest", "run", "--profile", "ci"], none()), 4);
    assert_eq!(run(&["nextest", "run", "--profile=wide"], none()), 32);
    assert_eq!(run(&["nextest", "-P", "spare", "run"], none()), 30);
    assert_eq!(run(&["nextest", "run", "-Pchild"], none()), 30);
    assert_eq!(run(&["nextest", "run"], profile("spare")), 30);
    assert_eq!(run(&["nextest", "run", "-Pci"], profile("spare")), 4);
    assert_eq!(run(&["nextest", "run", "-Ploop"], none()), 32);
    assert_eq!(run(&["nextest", "run", "-j2", "-Pwide"], none()), 2);
    assert_eq!(run(&["nextest", "run"], threads("8")), 8);
    // Cargo's profile is not nextest's.
    assert_eq!(
        run(&["nextest", "run", "--cargo-profile", "spare"], none()),
        4
    );
}

#[test]
fn the_repository_config_outranks_tools_and_tools_their_successors() {
    let root = workspace("[profile.ci]\ntest-threads = 6\n");
    let first = root.path().join("first.toml");
    let second = root.path().join("second.toml");
    std::fs::write(&first, "[profile.default]\ntest-threads = 2\n").unwrap();
    std::fs::write(
        &second,
        "[profile.default]\ntest-threads = 3\n[profile.ci]\ntest-threads = 5\n\
         [profile.other]\ntest-threads = 5\n",
    )
    .unwrap();
    let first = format!("a:{}", first.display());
    let second = format!("b:{}", second.display());
    let run = |selected: &str| {
        width(
            &[
                "nextest",
                "run",
                "--tool-config-file",
                &first,
                &format!("--tool-config-file={second}"),
                "-P",
                selected,
            ],
            Environment::default(),
            root.path(),
        )
    };
    assert_eq!(run("default"), 2);
    assert_eq!(run("ci"), 6);
    assert_eq!(run("other"), 5);
}

#[test]
fn another_config_file_or_workspace_replaces_the_repository_config() {
    let root = workspace("[profile.default]\ntest-threads = 4\n");
    let other = workspace("[profile.default]\ntest-threads = 7\n");
    let file = other.path().join(REPOSITORY_CONFIG);
    let run = |arguments: &[&str]| width(arguments, Environment::default(), root.path());
    assert_eq!(
        run(&["nextest", "run", "--config-file", file.to_str().unwrap()]),
        7
    );
    assert_eq!(
        run(&[
            "nextest",
            "run",
            "--workspace-remap",
            other.path().to_str().unwrap()
        ]),
        7
    );
}

#[test]
fn a_config_mbx_cannot_read_leaves_one_test_per_cpu() {
    for config in ["not toml [", "[profile.default]\ntest-threads = true\n"] {
        let root = workspace(config);
        assert_eq!(
            width(&["nextest", "run"], Environment::default(), root.path()),
            32,
            "{config}"
        );
    }
}
