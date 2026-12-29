use super::*;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn stays(line: &str, environment: &[(&str, &str)]) -> bool {
    let environment = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<Vec<_>>();
    let arguments = words(line);
    kind(&arguments).is_none()
        || needs_this_machine(
            &arguments,
            &environment,
            Path::new("/work/app/a"),
            Path::new("/work/app"),
        )
        .is_some()
}

#[test]
fn only_commands_whose_result_is_output_and_exit_code_go() {
    for line in [
        "test --workspace",
        "+1.91 test -p a -- --nocapture",
        "t",
        "clippy --all-targets -- -D warnings",
        "check --manifest-path a/Cargo.toml",
        "nextest run --workspace",
        // What follows belongs to the tests.
        "test -- --fix",
    ] {
        assert!(!stays(line, &[]), "{line}");
    }
    for line in [
        "build",
        "run",
        "install --path .",
        "doc",
        "bench",
        "fmt",
        "nextest list",
        "nextest archive --archive-file a.tar.zst",
        "nextest run --archive-file a.tar.zst",
        "clippy --fix",
        "test --no-run",
        "check --message-format=json",
        "check --message-format json",
        "check --timings",
        "test --target-dir there",
        "check -Zunstable-options",
        "test --help",
        "check --manifest-path /work/app/Cargo.toml",
        "check --config=/home/oak/config.toml",
    ] {
        assert!(stays(line, &[]), "{line}");
    }
}

#[test]
fn an_environment_that_needs_this_machine_keeps_the_command() {
    assert!(stays("test", &[("UPDATE_EXPECT", "1")]));
    assert!(stays("test", &[("INSTA_UPDATE", "always")]));
    assert!(!stays("test", &[("INSTA_UPDATE", "no")]));
    assert!(stays("check", &[("RUSTC", "/opt/rustc")]));
    assert!(stays("check", &[("CARGO_BUILD_RUSTC", "/opt/rustc")]));
    assert!(stays("check", &[("RUSTC_WRAPPER", "sccache")]));
    assert!(!stays("check", &[("RUSTC", "")]));
    let runner = "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER";
    assert!(stays("test", &[(runner, "/opt/launch")]));
    let outside = needs_this_machine(
        &words("test"),
        &[],
        Path::new("/work"),
        Path::new("/work/app"),
    );
    assert!(outside.is_some());
}

#[test]
fn options_go_along_and_credentials_do_not() {
    for name in [
        "RUSTFLAGS",
        "CARGO_PROFILE_DEV_DEBUG",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        "RUST_TEST_THREADS",
    ] {
        assert!(is_build_option(name), "{name}");
    }
    for name in [
        "CARGO_REGISTRY_TOKEN",
        "CARGO_TARGET_DIR",
        "GITHUB_TOKEN",
        "PATH",
        "MBX_REMOTE_TOKEN",
    ] {
        assert!(!is_build_option(name), "{name}");
    }
}

#[test]
fn a_project_has_one_name_however_it_was_cloned() {
    for url in [
        "https://github.com/acme/App.git",
        "https://someone@github.com/acme/app",
        "ssh://git@github.com/acme/app.git",
        "git@github.com:acme/app.git",
    ] {
        assert_eq!(normalized(url), "github.com/acme/app", "{url}");
    }
    assert!(glob("github.com/acme/app", "github.com/acme/app"));
    assert!(glob("github.com/Acme/*", "github.com/acme/app"));
    assert!(glob("*/app", "github.com/acme/app"));
    assert!(glob("*", "github.com/acme/app"));
    assert!(glob("g*/a*/a*p", "github.com/acme/app"));
    assert!(!glob("github.com/acme/app", "github.com/acme/apple"));
    assert!(!glob("github.com/acme/*", "github.com/acmeology/app"));
    assert!(!glob("ab*ba", "aba"));
}

#[test]
fn a_command_that_failed_early_does_not_count_as_quick() {
    let directory = tempfile::tempdir().unwrap();
    let history = History::new(directory.path(), Path::new("/work/app"), "test");
    history.record(Duration::from_secs(3), false);
    assert_eq!(history.last(), None);
    history.record(Duration::from_secs(90), true);
    history.record(Duration::from_secs(3), false);
    assert_eq!(history.last(), Some(Duration::from_secs(90)));
    history.record(Duration::from_secs(120), false);
    assert_eq!(history.last(), Some(Duration::from_secs(120)));
    history.record(Duration::from_secs(4), true);
    assert_eq!(history.last(), Some(Duration::from_secs(4)));
    let other = History::new(directory.path(), Path::new("/work/app"), "clippy");
    assert_eq!(other.last(), None);
}

#[test]
fn places_are_limited_and_come_back() {
    let directory = tempfile::tempdir().unwrap();
    let first = slot(directory.path(), 2).unwrap();
    let second = slot(directory.path(), 2).unwrap();
    assert!(first.is_some() && second.is_some());
    assert!(slot(directory.path(), 2).unwrap().is_none());
    drop(first);
    assert!(slot(directory.path(), 2).unwrap().is_some());
}
