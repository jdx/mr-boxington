//! A busy machine hands a Cargo command to a runner, and nothing that goes
//! wrong there makes a command run twice.
//!
//! The runner is a script that copies the checkout and runs the command there
//! with a clean environment, which is what another machine would be except the
//! network.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

mod support;

/// Says which machine it is on, writes down that it ran, and ends as asked.
const TEST: &str = r#"
#[test]
fn it() {
    use std::io::Write as _;
    let mut runs = std::fs::OpenOptions::new().create(true).append(true)
        .open(std::env::var("RUNS").unwrap()).unwrap();
    writeln!(runs, "{}", std::env::current_dir().unwrap().display()).unwrap();
    println!("flag={} nested={:?} cpus={}", cfg!(from_here), std::env::var("MBX_ELSEWHERE"),
        std::thread::available_parallelism().unwrap());
    if let Ok(code) = std::env::var("END_WITH") {
        std::process::exit(code.parse().unwrap());
    }
}
"#;

const RUNNER: &str = r#"#!/bin/sh
echo "$@" >>"@/started"
rm -rf "@/away" && cp -R "@/app" "@/away" && cd "@/away" || exit 75
exec env -i HOME="@/away-home" CARGO_HOME="$CARGO_HOME" RUSTUP_HOME="$RUSTUP_HOME" \
    MBX_CACHE_DIR="@/away-cache" MBX_GC_AUTO=0 PATH="@/away-bin:$PATH" "$@"
"#;

struct World {
    directory: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let world = Self {
            directory: tempfile::tempdir().unwrap(),
        };
        world.write(
            "app/Cargo.toml",
            "[package]\nname='app'\nversion='0.0.0'\nedition='2021'\n[lints.rust]\nunexpected_cfgs='allow'\n",
        );
        world.write("app/src/lib.rs", "");
        world.write("app/tests/it.rs", TEST);
        world.write("app/.gitignore", "target\n");
        for arguments in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "git@example.com:acme/app.git"],
        ] {
            let done = Command::new("git")
                .current_dir(world.path("app"))
                .args(arguments)
                .status();
            assert!(done.unwrap().success());
        }
        std::fs::create_dir_all(world.path("away-bin")).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_mbx"), world.path("away-bin/mbx")).unwrap();
        world.script("runner", RUNNER);
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// `@` in `text` stands for this world's directory.
    fn script(&self, name: &str, text: &str) {
        let text = text.replace("@/", &format!("{}/", self.directory.path().display()));
        self.write(name, &text);
        std::fs::set_permissions(self.path(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An mbx that hands over whatever it may.
    fn mbx(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
        // Whoever runs these tests with mbx has set compilers and wrappers.
        command.env_clear();
        for name in ["PATH", "TMPDIR", "RUSTUP_TOOLCHAIN"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        support::isolate_host(&mut command);
        command
            // Cargo's configuration on this machine may keep a command here.
            .env("CARGO_HOME", self.path("cargo-home"))
            .current_dir(self.path("app"))
            .args(arguments)
            .env("MBX_CACHE_DIR", self.path("cache"))
            .env("MBX_GC_AUTO", "0")
            .env("MBX_ELSEWHERE_COMMAND", self.path("runner"))
            .env("MBX_ELSEWHERE_PROJECTS", "example.com/acme/*")
            .env("MBX_ELSEWHERE_MIN_LOAD", "0")
            .env("MBX_ELSEWHERE_MIN_DURATION", "0s")
            .env("MBX_ELSEWHERE_ENV", "RUNS,END_WITH")
            .env("MBX_ELSEWHERE_LOCAL_CPUS", "1")
            .env("RUNS", self.path("runs"));
        command
    }

    /// Where the test ran, each time that it did.
    fn runs(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.path("runs")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let name = Path::new(line).file_name().unwrap();
                name.to_str().unwrap().to_owned()
            })
            .collect()
    }

    fn runner_started(&self) -> bool {
        self.path("started").exists()
    }
}

fn run(command: &mut Command) -> (Option<i32>, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().unwrap();
    let text = String::from_utf8_lossy(&stdout) + String::from_utf8_lossy(&stderr);
    (status.code(), text.into_owned())
}

const TEST_COMMAND: [&str; 3] = ["test", "--", "--nocapture"];

#[test]
fn a_command_runs_elsewhere_with_its_options_and_only_there() {
    let world = World::new();
    let (code, text) = run(world.mbx(&TEST_COMMAND).env("RUSTFLAGS", "--cfg from_here"));
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(world.runs(), ["away"], "{text}");
    assert!(text.contains(r#"flag=true nested=Ok("0")"#), "{text}");
    assert!(text.contains("mbx[elsewhere]: the load is"), "{text}");
}

#[test]
fn a_test_cannot_pretend_that_it_never_ran() {
    let world = World::new();
    for code in ["75", "125"] {
        let _ = std::fs::remove_file(world.path("runs"));
        let (ended, text) = run(world.mbx(&TEST_COMMAND).env("END_WITH", code));
        assert_eq!(ended, Some(101), "{text}");
        assert_eq!(world.runs(), ["away"], "{text}");
        assert!(!text.contains("has no result"), "{text}");
    }
    let (ended, text) = run(world.mbx(&TEST_COMMAND).env("END_WITH", "3"));
    assert_eq!(ended, Some(3), "{text}");
}

#[test]
fn a_command_that_never_started_runs_here_on_fewer_cpus() {
    let world = World::new();
    world.script("runner", "#!/bin/sh\necho no route to oak >&2\nexit 75\n");
    let (code, text) = run(&mut world.mbx(&TEST_COMMAND));
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(world.runs(), ["app"], "{text}");
    assert!(text.contains("no route to oak"), "{text}");
    let limit = if cfg!(target_os = "linux") {
        "on 1 CPUs"
    } else {
        "with 1 jobs by default"
    };
    assert!(
        text.contains(&format!("did not start it; running it here {limit}")),
        "{text}"
    );
    #[cfg(target_os = "linux")]
    assert!(text.contains("cpus=1\n"), "{text}");

    std::fs::remove_file(world.path("runner")).unwrap();
    let (code, text) = run(&mut world.mbx(&TEST_COMMAND));
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(world.runs(), ["app", "app"], "{text}");
    assert!(text.contains("could not be started"), "{text}");
}

#[test]
fn a_command_that_may_have_started_never_runs_again() {
    let world = World::new();
    // The connection breaks after the test ran.
    world.script("broken", &RUNNER.replace("exec env", "env"));
    let script = std::fs::read_to_string(world.path("broken")).unwrap();
    world.write("broken", &format!("{script}exit 125\n"));
    let (code, text) = run(world
        .mbx(&TEST_COMMAND)
        .env("MBX_ELSEWHERE_COMMAND", world.path("broken")));
    assert_eq!(code, Some(125), "{text}");
    assert_eq!(world.runs(), ["away"], "{text}");
    assert!(text.contains("has no result"), "{text}");
}

#[test]
fn another_compiler_there_keeps_the_command_here() {
    let world = World::new();
    world.script(
        "away-bin/rustc",
        "#!/bin/sh\nprintf 'rustc 1.2.3 (old)\\nhost: oak\\n'\n",
    );
    let (code, text) = run(&mut world.mbx(&TEST_COMMAND));
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(world.runs(), ["app"], "{text}");
    assert!(
        text.contains("this machine has rustc 1.2.3 (old) oak"),
        "{text}"
    );

    // One that is chosen there is not the one on the `PATH`.
    std::fs::remove_file(world.path("away-bin/rustc")).unwrap();
    world.script(
        "runner",
        &RUNNER.replace("env -i", "env -i CARGO_BUILD_RUSTC=/opt/rustc"),
    );
    let (code, text) = run(&mut world.mbx(&TEST_COMMAND));
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("own CARGO_BUILD_RUSTC may change"), "{text}");
    assert_eq!(world.runs(), ["app", "app"], "{text}");
}

#[test]
fn a_chosen_compiler_or_target_directory_keeps_the_command_here() {
    use std::os::unix::ffi::OsStrExt as _;
    let world = World::new();
    let not_text = std::ffi::OsStr::from_bytes(b"\xff");
    let (code, text) = run(world
        .mbx(&["check"])
        .env("CARGO_TARGET_DIR", world.path("wanted")));
    assert_eq!(code, Some(0), "{text}");
    assert!(world.path("wanted").exists(), "{text}");
    // It cannot be sent, and the command must not go without it.
    let (_, text) = run(world.mbx(&["check"]).env("RUST_LOG", not_text));
    assert!(!world.runner_started(), "{text}");
    world.write("app/.cargo/config.toml", "build.rustc = 'rustc'\n");
    let (code, text) = run(&mut world.mbx(&["check"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");
    world.write("app/.cargo/config.toml", "build.rustc-wrapper = 'env'\n");
    let (code, text) = run(&mut world.mbx(&["check"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");
    std::fs::remove_file(world.path("app/.cargo/config.toml")).unwrap();
    let (_, text) = run(world.mbx(&["check"]).env("CARGO_BUILD_RUSTC", not_text));
    assert!(!world.runner_started(), "{text}");
    // One that nobody asked for makes no difference.
    let (code, text) = run(world.mbx(&["check"]).env("OTHER", not_text));
    assert_eq!(code, Some(0), "{text}");
    assert!(world.runner_started(), "{text}");
}

#[test]
fn personal_cargo_configuration_keeps_the_command_here() {
    let world = World::new();
    // Outside of the checkout, and of both copies of it.
    for (config, goes) in [
        ("[target.'cfg(all())']\nrunner = 'env'\n", false),
        ("[build]\nrustflags = ['--cfg=mine']\n", false),
        ("[source.vendor]\ndirectory = '/opt/vendor'\n", false),
        ("[registries.acme]\nindex = 'https://example.com'\n", false),
        ("[build]\njobs = 2\n[term]\nquiet = false\n", true),
    ] {
        let _ = std::fs::remove_file(world.path("started"));
        world.write(".cargo/config.toml", config);
        let (code, text) = run(&mut world.mbx(&["check"]));
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(world.runner_started(), goes, "{config}: {text}");
    }
    // A worktree inside its main checkout: Cargo reads the file of both.
    let config = "[env]\nMINE = 'yes'\n";
    world.write(".cargo/config.toml", config);
    for (own, goes) in [("[env]\nMINE = 'no'\n", false), (config, true)] {
        let _ = std::fs::remove_file(world.path("started"));
        world.write("app/.cargo/config.toml", own);
        let (code, text) = run(&mut world.mbx(&["check"]));
        assert_eq!(code, Some(0), "{text}");
        assert_eq!(world.runner_started(), goes, "{own}: {text}");
    }
    let _ = std::fs::remove_file(world.path("started"));
    world.write("app/.cargo/config.toml", "include = ['../../mine.toml']\n");
    world.write("mine.toml", "[env]\nMINE = 'yes'\n");
    let (code, text) = run(&mut world.mbx(&["check"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");
    std::fs::remove_file(world.path("app/.cargo/config.toml")).unwrap();
    // Only the other machine has it.
    std::fs::remove_file(world.path(".cargo/config.toml")).unwrap();
    world.script(
        "runner",
        &RUNNER.replace("exec env", "mkdir -p \"@/home\"; echo '[env]' >\"@/home/config.toml\"\nCARGO_HOME=\"@/home\"\nexec env"),
    );
    let (code, text) = run(&mut world.mbx(&["check"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("home/config.toml may change"), "{text}");
    assert!(text.contains("running it here"), "{text}");
}

#[test]
fn a_program_that_cargo_launches_plainly_keeps_the_switch() {
    let world = World::new();
    world.write(
        "app/src/main.rs",
        "fn main() { println!(\"switch={:?}\", std::env::var(\"MBX_ELSEWHERE\")); }",
    );
    let (code, text) = run(&mut world.mbx(&["run", "--config", "build.jobs=1"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains(r#"switch=Ok("0")"#), "{text}");
}

#[test]
fn an_alias_for_another_project_is_judged_by_that_project() {
    let world = World::new();
    world.write(
        "app/other/Cargo.toml",
        "[package]\nname='other'\nversion='0.0.0'\nedition='2021'\n[workspace]\n",
    );
    world.write("app/other/src/lib.rs", "");
    world.write("app/other/.mbx.toml", "[elsewhere]\nenabled = false\n");
    world.write(
        "app/.cargo/config.toml",
        "[alias]\nother = 'check --manifest-path other/Cargo.toml'\nmine = 'check'\n",
    );
    let (code, text) = run(&mut world.mbx(&["other"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");
    let (code, text) = run(&mut world.mbx(&["mine"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(world.runner_started(), "{text}");
}

#[test]
fn nothing_leaves_without_a_reason() {
    let world = World::new();
    for (name, value) in [
        ("MBX_ELSEWHERE", "0"),
        ("MBX_ELSEWHERE_COMMAND", ""),
        ("MBX_ELSEWHERE_PROJECTS", ""),
        ("MBX_ELSEWHERE_PROJECTS", "example.com/other/*"),
        ("MBX_ELSEWHERE_MIN_LOAD", "1000000"),
        ("MBX_ELSEWHERE_MAX_JOBS", "0"),
        // The file would not come back.
        ("MBX_BYPASS_LOG", "bypass.log"),
        ("MBX_STATS_REPORT", "stats.json"),
        // The commands before this one took less.
        ("MBX_ELSEWHERE_MIN_DURATION", "1h"),
    ] {
        let (code, text) = run(world.mbx(&TEST_COMMAND).env(name, value));
        assert_eq!(code, Some(0), "{name}={value}: {text}");
        assert!(!world.runner_started(), "{name}={value}: {text}");
    }
    let (code, text) = run(&mut world.mbx(&["build"]));
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");

    // The repository may refuse, but not choose the runner.
    world.write("app/.mbx.toml", "[elsewhere]\nenabled = false\n");
    let mut check = world.mbx(&["check"]);
    let (code, text) = run(&mut check);
    assert_eq!(code, Some(0), "{text}");
    assert!(!world.runner_started(), "{text}");
    world.write("app/.mbx.toml", "[elsewhere]\ncommand = ['evil']\n");
    let (code, text) = run(&mut check);
    assert_ne!(code, Some(0), "{text}");
    assert!(text.contains("only elsewhere.enabled is allowed"), "{text}");

    std::fs::remove_file(world.path("app/.mbx.toml")).unwrap();
    let (code, text) = run(&mut check);
    assert_eq!(code, Some(0), "{text}");
    assert!(world.runner_started(), "{text}");
}

#[test]
fn stopping_mbx_stops_the_runner_and_starts_nothing_here() {
    let world = World::new();
    // Even a runner that says that nothing started.
    world.script(
        "runner",
        "#!/bin/sh\ntrap 'touch \"@/told\"; exit 75' TERM\ntouch \"@/ready\"\nwhile :; do sleep 0.05; done\n",
    );
    let mut child = world.mbx(&TEST_COMMAND).spawn().unwrap();
    let begin = Instant::now();
    while !world.path("ready").exists() {
        assert!(begin.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: the child has not been waited for.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(128 + libc::SIGTERM));
    assert!(world.path("told").exists());
    assert!(world.runs().is_empty());
}

#[test]
fn stopping_a_received_command_stops_cargo_too() {
    let world = World::new();
    world.write(
        "app/tests/it.rs",
        "#[test] fn it() { std::fs::write(std::env::var(\"RUNS\").unwrap(), std::process::id().to_string()).unwrap(); std::thread::sleep(std::time::Duration::from_secs(120)); }",
    );
    let rustc = Command::new("rustc").arg("-vV").output().unwrap();
    let text = String::from_utf8(rustc.stdout).unwrap();
    let host = text.lines().find_map(|line| line.strip_prefix("host: "));
    let rustc = format!("{} {}", text.lines().next().unwrap(), host.unwrap());
    let mut child = world
        .mbx(&["run-received", "--rustc", &rustc, "--", "test"])
        .spawn()
        .unwrap();
    let begin = Instant::now();
    let test = loop {
        let text = std::fs::read_to_string(world.path("runs")).unwrap_or_default();
        if let Ok(id) = text.parse::<i32>() {
            break id;
        }
        assert!(begin.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: the child has not been waited for, and signal 0 only asks.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert!(!child.wait().unwrap().success());
    let begin = Instant::now();
    while unsafe { libc::kill(test, 0) } == 0 {
        assert!(
            begin.elapsed() < Duration::from_secs(20),
            "the test goes on"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
