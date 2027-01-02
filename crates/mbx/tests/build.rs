//! End-to-end coverage for cached cargo commands.
//!
//! Each test drives the real binary over a throwaway project with no
//! dependencies, so nothing here needs the network.

// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../src/filetime_compat.rs"]
mod filetime_compat;
#[cfg(unix)]
use std::process::{Child, Output, Stdio};

#[cfg(unix)]
struct BuildChildGuard(Option<Child>, Option<libc::pid_t>);

#[cfg(unix)]
impl BuildChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child), None)
    }

    fn spawn_group(command: &mut Command) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt as _;
        let child = command.process_group(0).spawn()?;
        let group = child.id() as libc::pid_t;
        Ok(Self(Some(child), Some(group)))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0
            .as_mut()
            .expect("build child was already consumed")
            .try_wait()
    }

    fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0
            .take()
            .expect("build child was already consumed")
            .wait_with_output()
    }
}

#[cfg(unix)]
impl Drop for BuildChildGuard {
    fn drop(&mut self) {
        let Some(child) = self.0.as_mut() else {
            return;
        };
        if let Some(group) = self.1 {
            // SAFETY: spawn_group creates a distinct process group whose id is
            // the unreaped child's pid. Kill descendants even if mbx exited.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

#[path = "build/baseline_state.rs"]
mod baseline_state;
#[path = "build/out_dir_state.rs"]
mod out_dir_state;
#[cfg(unix)]
#[path = "build/restored_binaries.rs"]
mod restored_binaries;
#[path = "build/semantic_oracle.rs"]
mod semantic_oracle;
#[path = "build/shared_state.rs"]
mod shared_state;
#[cfg(unix)]
#[path = "build/store_hardlink.rs"]
mod store_hardlink;
#[path = "build/store_reserve.rs"]
mod store_reserve;
mod support;

/// Run `command`, failing with the last lines it printed if it has not finished
/// within `limit` instead of hanging the suite. Output is read line by line
/// over a channel: a killed mbx can leave a Cargo it started holding the pipes
/// open, so the readers may never see end of file.
fn output_within(command: &mut Command, limit: std::time::Duration) -> std::process::Output {
    use std::io::BufRead as _;
    use std::time::{Duration, Instant};
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // `None` marks a reader reaching end of file.
    let (sender, receiver) = std::sync::mpsc::channel::<Option<(bool, String)>>();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    for (is_err, stream) in [
        (false, Box::new(stdout) as Box<dyn std::io::Read + Send>),
        (true, Box::new(stderr)),
    ] {
        let sender = sender.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stream)
                .lines()
                .map_while(Result::ok)
            {
                let _ = sender.send(Some((is_err, line)));
            }
            let _ = sender.send(None);
        });
    }
    drop(sender);
    let (mut out, mut err) = (String::new(), String::new());
    let mut finished = 0;
    let mut take = |message: Option<(bool, String)>| -> bool {
        let Some((is_err, line)) = message else {
            return true;
        };
        let buffer = if is_err { &mut err } else { &mut out };
        buffer.push_str(&line);
        buffer.push('\n');
        false
    };
    let deadline = Instant::now() + limit;
    let status = loop {
        while let Ok(message) = receiver.try_recv() {
            if take(message) {
                finished += 1;
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            while let Ok(message) = receiver.recv_timeout(Duration::from_millis(200)) {
                let _ = take(message);
            }
            let tail: Vec<&str> = err.lines().rev().take(200).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            panic!(
                "command did not finish within {limit:?}; last stderr lines:\n{}",
                tail.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Wait for both readers to reach end of file, with a deadline in case a
    // grandchild still holds the pipes open.
    let drained = Instant::now() + Duration::from_secs(10);
    while finished < 2 {
        match receiver.recv_timeout(drained.saturating_duration_since(Instant::now())) {
            Ok(message) => {
                if take(message) {
                    finished += 1;
                }
            }
            Err(_) => break,
        }
    }
    std::process::Output {
        status,
        stdout: out.into_bytes(),
        stderr: err.into_bytes(),
    }
}

/// A Cargo subcommand can inherit toolchain Cargo without rustup's environment.
/// Cargo must still pass that toolchain's compiler to every wrapper invocation.
#[test]
fn inherited_toolchain_cargo_uses_its_absolute_rustc() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    write_project(&project);
    // The layout this covers is rustup's; without rustup there is nothing to test.
    let Ok(cargo) = Command::new("rustup").args(["which", "cargo"]).output() else {
        return;
    };
    if !cargo.status.success() {
        return;
    }
    let cargo = PathBuf::from(String::from_utf8(cargo.stdout).unwrap().trim());
    let rustc = cargo.with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" });
    assert!(rustc.is_absolute() && rustc.is_file());
    let mut command = mbx_command();
    command
        .current_dir(&project)
        .env("CARGO", &cargo)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        // A suite run under mbx hands its own wrapper to every child. Here it
        // would compile through the outer session's scheduler instead of the
        // one under test, and a plain launch keeps the caller's environment.
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("MBX_CACHE_DIR", directory.path().join("cache"))
        .env("MBX_TARGET_ROOT", directory.path().join("targets"))
        .args(["build", "--offline", "-v"]);
    let output = output_within(&mut command, std::time::Duration::from_secs(180));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.lines().any(|line| {
            line.contains("mbx-rustc")
                && line.contains("--crate-name fixture")
                && line.contains(rustc.to_string_lossy().as_ref())
        }),
        "Cargo did not pass its toolchain's absolute rustc: {stderr}"
    );

    // `mbx run --config ...` launches Cargo plainly, without a session, and
    // must still give it the same compiler.
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    let mut command = mbx_command();
    command
        .current_dir(&project)
        .env("CARGO", &cargo)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        // A suite run under mbx hands its own wrapper to every child. Here it
        // would compile through the outer session's scheduler instead of the
        // one under test, and a plain launch keeps the caller's environment.
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("MBX_CACHE_DIR", directory.path().join("cache"))
        .env("MBX_TARGET_ROOT", directory.path().join("targets"))
        .args(["run", "--offline", "-v", "--config", "build.jobs=1"]);
    let output = output_within(&mut command, std::time::Duration::from_secs(180));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.lines().any(|line| {
            line.contains("--crate-name fixture") && line.contains(rustc.to_string_lossy().as_ref())
        }),
        "a plain launch did not pass Cargo's toolchain rustc: {stderr}"
    );
}

/// `cargo run` gives the program every argument from its first one on, so an
/// option there that Cargo also has is the program's. The build keeps its
/// cache session, which writes the report a plain launch does not, and Cargo
/// is never asked to read the file the program's option names.
#[test]
fn a_run_programs_own_config_option_keeps_the_cache_session() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(
        project.path().join("src/main.rs"),
        "fn main() {\n    let arguments: Vec<_> = std::env::args().skip(1).collect();\n    \
         assert_eq!(arguments, [\"generate\", \"--config\", \"bindings.toml\"]);\n}\n",
    )
    .unwrap();
    cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("report.json"),
        &["run", "--offline", "generate", "--config", "bindings.toml"],
        &[],
    );
}

fn write_project(directory: &Path) {
    write_named_project(directory, "fixture");
}

/// Write the fixture under `name`.
///
/// The name reaches the lockfile, and the lockfile is what the build identity
/// is keyed on, so two differently named fixtures are two different identities
/// -- which is what it takes to tell one checkout's artifacts from another's.
fn write_named_project(directory: &Path, name: &str) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn double(value: u32) -> u32 {\n    value * 2\n}\n",
    )
    .unwrap();
    // Manifest identity follows the lockfile, and cargo would otherwise write
    // it during the first build -- changing the identity between two runs that
    // are supposed to share a manifest.
    generate_lockfile(directory);
}

/// Write a workspace where one member depends on another.
fn write_dependent_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("base/src")).unwrap();
    std::fs::create_dir_all(directory.join("above/src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"base\", \"above\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("README.md"),
        "shared workspace documentation\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("base/Cargo.toml"),
        "[package]\nname = \"base\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("base/src/lib.rs"),
        "#![doc = include_str!(\"../../README.md\")]\npub fn value() -> u32 { 0 }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("above/Cargo.toml"),
        "[package]\nname = \"above\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nbase = { path = \"../base\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("above/src/lib.rs"),
        "pub fn doubled() -> u32 { base::value() * 2 }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Write a workspace whose dependency builds before a member that fails.
fn write_partially_failing_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("good/src")).unwrap();
    std::fs::create_dir_all(directory.join("bad/src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"good\", \"bad\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("good/Cargo.toml"),
        "[package]\nname = \"good\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(directory.join("good/src/lib.rs"), "pub fn good() {}\n").unwrap();
    std::fs::write(
        directory.join("bad/Cargo.toml"),
        "[package]\nname = \"bad\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ngood = { path = \"../good\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("bad/src/lib.rs"),
        "use good as _;\ncompile_error!(\"expected failure\");\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// Start mbx with the developer's own configuration hidden.
fn mbx_command() -> Command {
    isolated_command(env!("CARGO_BIN_EXE_mbx"))
}

/// Start `program`, such as an installed shim, with the developer's own
/// configuration hidden.
fn isolated_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    support::isolate_host(&mut command);
    command
}

/// Generate a fixture lockfile without contending on the developer or CI
/// runner's package cache. The integration tests run concurrently and these
/// registry-free fixtures do not need anything from the shared Cargo home.
fn generate_lockfile(directory: &Path) {
    let cargo_home = tempfile::tempdir().unwrap();
    let status = Command::new(cargo())
        .current_dir(directory)
        .args(["generate-lockfile", "--offline"])
        .env("CARGO_HOME", cargo_home.path())
        .status()
        .expect("cargo should run");
    assert!(status.success(), "the fixture should resolve offline");
}

/// Every file under `root` that `matches` accepts, in a stable order.
///
/// Cargo's build-dir layout decides where a unit's files land: before 1.100
/// they are `deps/<name>-<hash>` and `build/<pkg>-<hash>/`, and from 1.100
/// each unit owns `build/<pkg>/<hash>/`. Searching the whole tree lets a test
/// name the file it needs rather than the layout that holds it.
fn find_files(root: &Path, matches: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("{} should be readable: {error}", directory.display()));
        for entry in entries {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() && matches(&entry.path()) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// Whether a build wrote the fixture's rlib under `profile_dir` (`target/debug`).
///
/// Cargo used to copy a library's rlib up to `<profile>/lib<name>.rlib`; recent
/// nightlies leave it with the unit's other outputs, wherever that layout puts
/// them. Searching for it keeps a test about "the build wrote its output" from
/// depending on which Cargo ran.
fn fixture_rlib_exists(profile_dir: &Path) -> bool {
    !find_files(profile_dir, |path| {
        file_name_is(path, |name| {
            name == "libfixture.rlib"
                || (name.starts_with("libfixture-") && name.ends_with(".rlib"))
        })
    })
    .is_empty()
}

/// Whether `path`'s file name satisfies `matches`.
fn file_name_is(path: &Path, matches: impl FnOnce(&str) -> bool) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(matches)
}

#[cfg(unix)]
#[test]
fn a_fatal_rustc_shim_error_survives_an_unavailable_agent() {
    let directory = tempfile::tempdir().unwrap();
    let shim = mbx::session::install_shim(
        Path::new(env!("CARGO_BIN_EXE_mbx")),
        directory.path(),
        mbx::session::ShimLink::Tracking,
    )
    .unwrap();
    let output = isolated_command(shim)
        .arg(directory.path().join("missing-rustc"))
        .env("MBX_SOCKET", directory.path().join("missing-agent.sock"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a missing compiler must fail");
    assert!(
        stderr.contains("mbx[error]: the rustc shim failed to execute rustc:"),
        "the fatal reason must survive a failed delivery: {stderr}"
    );
    assert!(!stderr.contains("mbx[warning]"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn transparent_rustc_replaces_the_shim_process() {
    let directory = tempfile::tempdir().unwrap();
    let shim = mbx::session::install_shim(
        Path::new(env!("CARGO_BIN_EXE_mbx")),
        directory.path(),
        mbx::session::ShimLink::Tracking,
    )
    .unwrap();
    let pid_file = directory.path().join("compiler.pid");

    // Retried because exec of the binary behind the shim can transiently fail
    // with ETXTBSY: anyone holding it open for write blocks the exec, and a
    // sibling test that forks while cargo is writing it counts, since until
    // that child reaches its own exec the inherited descriptor (cloexec or not)
    // is a writer of this file too.
    let mut child = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let attempt = isolated_command(&shim)
                .arg("/bin/sh")
                .args(["-c", "printf '%s' \"$$\" > \"$1\"", "sh"])
                .arg(&pid_file)
                .spawn();
            match attempt {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => break other.unwrap(),
            }
        }
    };
    let shim_pid = child.id();
    let status = child.wait().unwrap();

    assert!(status.success());
    assert_eq!(
        std::fs::read_to_string(pid_file).unwrap(),
        shim_pid.to_string()
    );
}

/// `cargo fix` compiles its primary units through a proxy that starts the
/// compiler with only the workspace wrapper, so the units being fixed used to
/// reach neither the cache lookup nor publication.
#[cfg(unix)]
#[test]
fn cargo_fix_compiles_its_primary_unit_through_the_cache() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let fix = |report: &str| {
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(report),
            &["fix", "--offline", "--allow-no-vcs"],
            &[],
        )
        .0
    };

    let cold = fix("cold.json");
    assert!(
        cold["stored_bytes"].as_u64().unwrap() > 0,
        "the first fix should publish its primary unit: {cold}"
    );

    // Same bytes, new mtime: cargo recompiles, and the cache answers.
    let source = project.path().join("src/lib.rs");
    let contents = std::fs::read(&source).unwrap();
    std::fs::write(&source, contents).unwrap();
    let warm = fix("warm.json");
    assert!(
        count(&warm, "hits") > 0,
        "the second fix should restore its primary unit: {warm}"
    );
}

/// A restored `cargo fix` result still carries the compiler's suggestions, so
/// Cargo applies the edit from the cache just as it does from a compilation.
#[cfg(unix)]
#[test]
fn cargo_fix_applies_a_suggestion_when_its_unit_is_restored() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let source = project.path().join("src/lib.rs");
    let original = "pub fn value() -> u32 {\n    let mut x = 7;\n    x\n}\n";
    let fix = |report: &str| {
        std::fs::write(&source, original).unwrap();
        let stats = cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(report),
            &["fix", "--offline", "--allow-no-vcs"],
            &[("MBX_INCREMENTAL", "0"), ("MBX_LEARNED_INCREMENTAL", "0")],
        )
        .0;
        (stats, std::fs::read_to_string(&source).unwrap())
    };

    let (cold, fixed) = fix("cold.json");
    assert!(
        !fixed.contains("let mut"),
        "the first fix should edit: {fixed}"
    );
    assert_eq!(count(&cold, "hits"), 0);
    let (warm, fixed) = fix("warm.json");
    assert!(
        count(&warm, "hits") > 0,
        "the second fix should restore: {warm}"
    );
    assert!(
        !fixed.contains("let mut"),
        "a restored unit should still fix: {fixed}"
    );
}

/// A Cargo alias for `fix` reaches the same proxy, so it is routed the same way.
#[cfg(unix)]
#[test]
fn a_cargo_alias_for_fix_compiles_its_primary_unit_through_the_cache() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    let (stats, _) = cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("alias.json"),
        &["repair", "--offline"],
        &[("CARGO_ALIAS_REPAIR", "fix --allow-no-vcs")],
    );
    assert!(
        stats["stored_bytes"].as_u64().unwrap() > 0,
        "an aliased fix should publish its primary unit: {stats}"
    );
}

/// `cargo clippy --fix` runs clippy-driver on the crates it fixes without the
/// shim, so outputs an earlier hit linked read-only have to be writable before
/// Cargo starts.
#[test]
fn clippy_fix_rewrites_outputs_a_cache_hit_restored() {
    if !Command::new(cargo())
        .args(["clippy", "--version"])
        .status()
        .is_ok_and(|status| status.success())
    {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_project(first.path());
    write_project(second.path());
    let clippy = |project: &Path, report: &str, arguments: &[&str]| {
        cargo_with(
            project,
            store.path(),
            &reports.path().join(report),
            arguments,
            &[],
        )
    };

    clippy(first.path(), "cold.json", &["clippy", "--offline"]);
    let (warm, _) = clippy(second.path(), "warm.json", &["clippy", "--offline"]);
    assert!(count(&warm, "hits") > 0, "clippy should restore: {warm}");
    // A reflink restores a writable file, so make every filesystem start from
    // the read-only output a hard link leaves.
    // Clippy builds in a lane of its own below the target.
    let mut pending = vec![second.path().join("target")];
    let mut readonly = 0;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "rmeta")
            {
                let mut permissions = std::fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&path, permissions).unwrap();
                readonly += 1;
            }
        }
    }
    assert!(readonly > 0, "clippy should leave metadata in the target");
    // A build in the profile the lane left must not hold the lane up.
    let profile = second.path().join("target/debug");
    std::fs::create_dir_all(&profile).unwrap();
    let lock = std::fs::File::create(profile.join(".cargo-lock")).unwrap();
    lock.lock().unwrap();
    let (finished, done) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        let waited = done
            .recv_timeout(std::time::Duration::from_secs(120))
            .is_err();
        drop(lock);
        waited
    });
    // Fails the run itself if the restored metadata is still read-only.
    clippy(
        second.path(),
        "fix.json",
        &["clippy", "--offline", "--fix", "--allow-no-vcs"],
    );
    finished.send(()).unwrap();
    assert!(!watchdog.join().unwrap(), "the fix waited for target/debug");
}

#[cfg(unix)]
#[test]
fn rustc_workspace_wrapper_is_preserved_without_becoming_the_compiler() {
    use std::os::unix::fs::PermissionsExt as _;

    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());

    let wrapper = project.path().join("workspace-rustc");
    let log = project.path().join("workspace-rustc.log");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nprintf 'called\\n' >> \"$MBX_TEST_WORKSPACE_WRAPPER_LOG\"\nexec \"$@\"\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let (stats, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("stats.json"),
        &[
            ("RUSTC_WORKSPACE_WRAPPER", wrapper.to_str().unwrap()),
            ("MBX_TEST_WORKSPACE_WRAPPER_LOG", log.to_str().unwrap()),
        ],
    );

    assert!(
        std::fs::read_to_string(log).unwrap().contains("called"),
        "Cargo should still invoke the configured workspace wrapper"
    );
    assert!(
        stderr.contains("RUSTC_WORKSPACE_WRAPPER is already set"),
        "the uncached workspace compilation should be disclosed: {stderr}"
    );
    assert!(
        stats["bypasses"].get("multiple-inputs").is_none(),
        "the workspace wrapper must not be parsed as rustc: {stats}"
    );
}

#[cfg(unix)]
#[test]
fn a_mid_compilation_input_edit_discards_the_result() {
    mid_compilation_input_edit_discards_the_result("");
}

/// Not being cached does not make a result of inputs that changed usable.
#[cfg(unix)]
#[test]
fn a_mid_compilation_input_edit_discards_the_result_of_a_crate_that_is_not_cached() {
    mid_compilation_input_edit_discards_the_result(
        "// Assembles no `.incbin`, but is taken to.\ncore::arch::global_asm!(\"\");\n",
    );
}

/// Check a crate and its dependent, running `replace` in the shell with the
/// dependency's `.rmeta` in `$rmeta` once the dependent's compiler has read it
/// and before mbx looks at it again. Return what the build printed.
#[cfg(unix)]
fn check_while_replacing_a_dependency(replace: &str) -> Output {
    use std::os::unix::fs::PermissionsExt as _;

    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    let wrapper = project.path().join("replacing-rustc");
    let replaced = project.path().join("replaced");
    std::fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
"$TEST_REAL_RUSTC" "$@" || exit
case " $* " in *" --crate-name above "*)
  for argument in "$@"; do
    case "$argument" in base=*.rmeta)
      set -e
      rmeta=${{argument#base=}}
      {replace}
      : > "$TEST_REPLACED";;
    esac
  done;;
esac
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = isolated_cargo_command(
        mbx_command(),
        project.path(),
        store.path(),
        &project.path().join("report.json"),
        &["check", "--offline"],
        &[("MBX_TARGET_VIEWS", "0")],
    )
    .env("RUSTC", &wrapper)
    .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
    .env("TEST_REPLACED", &replaced)
    .output()
    .unwrap();
    assert!(replaced.exists(), "nothing was replaced: {output:?}");
    output
}

/// With `-Z shared-object-storage`, Cargo links an equal stored object over a
/// dependency's `.rmeta` while pipelined dependents compile.
#[cfg(unix)]
#[test]
fn an_identical_stored_copy_of_a_dependency_keeps_the_result() {
    let output = check_while_replacing_a_dependency(
        r#"cp "$rmeta" "$rmeta.stored"
      touch -t 203001010000 "$rmeta.stored"
      ln "$rmeta.stored" "$rmeta.staged"
      mv -f "$rmeta.staged" "$rmeta""#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("was discarded"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_dependency_changed_or_written_again_mid_compilation_discards_the_result() {
    // The same length, and linked like a stored copy: only the bytes tell.
    let changed = r#"LC_ALL=C tr a b < "$rmeta" > "$rmeta.stored"
      ln "$rmeta.stored" "$rmeta.staged"
      mv -f "$rmeta.staged" "$rmeta""#;
    // The same bytes, but a newly written file, which may have held others meanwhile.
    let written_again = r#"cp "$rmeta" "$rmeta.staged"
      touch -t 203001010000 "$rmeta.staged"
      mv -f "$rmeta.staged" "$rmeta""#;
    for replace in [changed, written_again] {
        let output = check_while_replacing_a_dependency(replace);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{replace}: {stderr}");
        assert!(
            stderr.contains("compilation result was discarded: compiler input was modified"),
            "{replace}: {stderr}"
        );
    }
}

/// Edit a crate that ends with `assembly` while rustc compiles it.
#[cfg(unix)]
fn mid_compilation_input_edit_discards_the_result(assembly: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    let base = project.path().join("base/src/lib.rs");
    let source = std::fs::read_to_string(&base).unwrap();
    std::fs::write(&base, format!("{source}{assembly}")).unwrap();

    // Let rustc produce the old metadata, then hold the wrapper open until the
    // test edits both the crate and its dependent. This makes the race exact
    // without depending on how long a real compilation happens to take.
    let wrapper = project.path().join("delayed-rustc");
    let compiled = project.path().join("compiler-finished");
    let release = project.path().join("release-compiler");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n\"$TEST_REAL_RUSTC\" \"$@\"\nstatus=$?\ncase \" $* \" in\n  *\" --crate-name base \"*)\n    if [ \"$status\" -eq 0 ]; then\n      : > \"$TEST_COMPILER_FINISHED\"\n      while [ ! -e \"$TEST_RELEASE_COMPILER\" ]; do sleep 0.02; done\n    fi\n    ;;\nesac\nexit \"$status\"\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let mut child = mbx_command();
    child
        .current_dir(project.path())
        .args(["check", "--offline", "--verbose"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_TARGET_VIEWS", "0")
        .env("MBX_LEARNED_INCREMENTAL", "0")
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC", &wrapper)
        .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
        .env("TEST_COMPILER_FINISHED", &compiled)
        .env("TEST_RELEASE_COMPILER", &release)
        .env_remove("MBX_SOCKET")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = child.spawn().expect("mbx should run");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !compiled.exists() && std::time::Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the build exited before the compiler could be released"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        compiled.exists(),
        "the compiler did not reach the test barrier"
    );

    std::fs::write(
        &base,
        format!("pub fn value() -> u32 {{ 1 }}\npub fn added() -> u32 {{ 2 }}\n{assembly}"),
    )
    .unwrap();
    std::fs::write(
        project.path().join("above/src/lib.rs"),
        "pub fn value() -> u32 { base::added() }\n",
    )
    .unwrap();
    std::fs::write(&release, b"").unwrap();

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the invalid compilation must fail"
    );
    assert!(
        stderr
            .contains("mbx[error]: compilation result was discarded: compiler input was modified"),
        "the mutation should be diagnosed as an error: {stderr}"
    );
    assert!(
        !stderr.contains("mbx[warning]: compilation result was discarded"),
        "a fatal rejection must retain its severity: {stderr}"
    );
    assert!(
        !stderr.contains("Checking above"),
        "Cargo must not compile a dependent against the stale metadata: {stderr}"
    );

    // Cargo keeps a unit's fingerprint in `.fingerprint/<unit>/` before 1.100
    // and in `build/<pkg>/<hash>/fingerprint/` from 1.100.
    let target = project.path().join("target/debug");
    let fingerprint_outputs = find_files(&target, |path| {
        file_name_is(path, |name| name.starts_with("output-"))
            && path.ancestors().nth(1).is_some_and(|unit| {
                unit.file_name() == Some("fingerprint".as_ref())
                    || unit.parent().and_then(Path::file_name) == Some(".fingerprint".as_ref())
            })
    });
    let fingerprint_replays = fingerprint_outputs
        .into_iter()
        .filter(|path| {
            std::fs::read_to_string(path)
                .is_ok_and(|output| output.contains("compilation result was discarded"))
        })
        .collect::<Vec<_>>();
    assert!(
        fingerprint_replays.is_empty(),
        "the rejected-result diagnostic must not enter Cargo fingerprints: {fingerprint_replays:?}"
    );

    let stale_outputs = find_files(&target, |path| {
        file_name_is(path, |name| {
            (name.starts_with("libbase-") && name.ends_with(".rmeta"))
                || (name.starts_with("base-") && name.ends_with(".d"))
        })
    });
    assert!(
        stale_outputs.is_empty(),
        "the stale compiler outputs should be removed: {stale_outputs:?}"
    );

    // A shim diagnostic is delivered by the live session rather than through
    // the compiler stream. Cargo must therefore have no rejected-result
    // message to replay when the same source is compiled successfully.
    let retry = mbx_command()
        .current_dir(project.path())
        .args(["check", "--offline"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_TARGET_VIEWS", "0")
        .env("MBX_LEARNED_INCREMENTAL", "0")
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC", &wrapper)
        .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
        .env("TEST_COMPILER_FINISHED", &compiled)
        .env("TEST_RELEASE_COMPILER", &release)
        .env_remove("MBX_SOCKET")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .unwrap();
    let retry_stderr = String::from_utf8_lossy(&retry.stderr);
    assert!(
        retry.status.success(),
        "the unchanged retry should succeed: {retry_stderr}"
    );
    assert!(
        !retry_stderr.contains("compilation result was discarded"),
        "Cargo must not replay the rejected-result diagnostic: {retry_stderr}"
    );
}

/// State that has to go but cannot be removed fails the build once Cargo knows
/// of the metadata, rather than compiling the crate a second time.
#[cfg(unix)]
#[test]
fn state_that_cannot_be_removed_does_not_compile_an_announced_crate_again() {
    // The second kind is compiled without the cache from the start, and has
    // state only outside CI.
    let local: &[_] = &[("CI", "0"), ("GITHUB_ACTIONS", "0")];
    for (manifest, environment) in [
        ("", &[][..]),
        ("\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n", local),
    ] {
        let Some((compiled, succeeded, stderr)) =
            build_with_state_that_cannot_be_removed(manifest, environment)
        else {
            return;
        };
        assert_eq!(compiled, "compiled\n", "{manifest}: {stderr}");
        assert!(!succeeded, "{manifest}: {stderr}");
    }
}

/// Build a crate that turns out to assemble a file, with state that cannot be
/// removed. Returns a line for each time it was compiled, whether the build
/// succeeded, and what it printed, or `None` where permissions stop nothing.
#[cfg(unix)]
fn build_with_state_that_cannot_be_removed(
    manifest: &str,
    environment: &[(&str, &str)],
) -> Option<(String, bool, String)> {
    use std::os::unix::fs::PermissionsExt as _;

    // Permissions do not stop root.
    if unsafe { libc::geteuid() } == 0 {
        return None;
    }
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    let base = project.path().join("base/Cargo.toml");
    let given = std::fs::read_to_string(&base).unwrap();
    std::fs::write(&base, format!("{given}{manifest}")).unwrap();
    // Only the dep-info tells that this file is part of the crate.
    std::fs::write(
        project.path().join("base/src/assembly.txt"),
        "// `.incbin`\n\"\"",
    )
    .unwrap();
    std::fs::write(
        project.path().join("base/src/lib.rs"),
        "core::arch::global_asm!(include!(\"assembly.txt\"));\npub fn value() -> u32 { 0 }\n",
    )
    .unwrap();
    let wrapper = project.path().join("locking-rustc");
    let compiled = project.path().join("compiled");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n\"$TEST_REAL_RUSTC\" \"$@\"\nstatus=$?\ncase \" $* \" in\n  *\" --crate-name base \"*)\n    echo compiled >> \"$TEST_COMPILED\"\n    find \"$MBX_CACHE_DIR/incremental\" -type d -name 'base-*' -exec chmod 555 {} +\n    ;;\nesac\nexit \"$status\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = mbx_command()
        .current_dir(project.path())
        .args(["build", "--offline"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_TARGET_VIEWS", "0")
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC", &wrapper)
        .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
        .env("TEST_COMPILED", &compiled)
        .envs(environment.iter().copied())
        .env_remove("MBX_SOCKET")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .unwrap();
    // Let the store be removed.
    let restored = Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(store.path())
        .status()
        .unwrap();
    assert!(restored.success());

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("incremental state that may hide a changed file was kept"),
        "{stderr}"
    );
    let compiled = std::fs::read_to_string(&compiled).unwrap();
    Some((compiled, output.status.success(), stderr))
}

#[cfg(unix)]
#[test]
fn a_mid_compilation_build_script_edit_discards_the_execution_only_result() {
    use std::os::unix::fs::PermissionsExt as _;

    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_execution_cached_project(project.path(), true);

    let wrapper = project.path().join("delayed-rustc");
    let compiled = project.path().join("compiler-finished");
    let release = project.path().join("release-compiler");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n\"$TEST_REAL_RUSTC\" \"$@\"\nstatus=$?\ncase \" $* \" in\n  *\" --crate-name build_script_build \"*)\n    if [ \"$status\" -eq 0 ]; then\n      : > \"$TEST_COMPILER_FINISHED\"\n      while [ ! -e \"$TEST_RELEASE_COMPILER\" ]; do sleep 0.02; done\n    fi\n    ;;\nesac\nexit \"$status\"\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let mut child = mbx_command();
    child
        .current_dir(project.path())
        .args(["build", "--offline", "--verbose"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_CACHE_LINKS", "0")
        .env("MBX_BUILD_SCRIPT_EXECUTION", "1")
        .env("MBX_TARGET_VIEWS", "0")
        .env("RUSTC", &wrapper)
        .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
        .env("TEST_COMPILER_FINISHED", &compiled)
        .env("TEST_RELEASE_COMPILER", &release)
        .env_remove("MBX_SOCKET")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = child.spawn().expect("mbx should run");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !compiled.exists() && std::time::Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the build exited before the build-script compiler could be released"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        compiled.exists(),
        "the build-script compiler did not reach the test barrier"
    );

    let build_script = project.path().join("build.rs");
    let mut source = std::fs::read_to_string(&build_script).unwrap();
    source.push_str("\n// edited while rustc was running\n");
    std::fs::write(build_script, source).unwrap();
    std::fs::write(&release, b"").unwrap();

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the invalid build-script compilation must fail"
    );
    assert!(
        stderr.contains("compilation result was discarded: compiler input was modified"),
        "the build-script mutation should be diagnosed: {stderr}"
    );
}

/// Build `project` against `store`, returning the run's statistics.
fn build(project: &Path, store: &Path, report: &Path) -> serde_json::Value {
    build_with(project, store, report, &[]).0
}

fn document(project: &Path, store: &Path, report: &Path) -> serde_json::Value {
    document_with(project, store, report, &["doc", "--offline", "--no-deps"])
}

fn document_with(project: &Path, store: &Path, report: &Path, args: &[&str]) -> serde_json::Value {
    let output = mbx_command()
        .current_dir(project)
        .args(args)
        .env("MBX_CACHE_DIR", store)
        .env("MBX_STATS_REPORT", report)
        .env("MBX_GC_AUTO", "0")
        .env_remove("MBX_SOCKET")
        // This suite may itself be run through mbx. The fixture needs a fresh
        // session rather than chaining the outer test build's compiler shim.
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "documentation failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap()
}

/// Build as `build` does, with `settings` added to the environment.
///
/// Returns what the build said on stderr alongside its statistics, because some
/// of what mbx reports -- a sweep, for one -- is only ever said there.
fn build_with(
    project: &Path,
    store: &Path,
    report: &Path,
    settings: &[(&str, &str)],
) -> (serde_json::Value, String) {
    cargo_with(project, store, report, &["build", "--offline"], settings)
}

fn cargo_with(
    project: &Path,
    store: &Path,
    report: &Path,
    arguments: &[&str],
    settings: &[(&str, &str)],
) -> (serde_json::Value, String) {
    cargo_with_command(mbx_command(), project, store, report, arguments, settings)
}

/// Prepare `command` to run `arguments` in `project` against `store`, with the
/// settings a test does not name taken out of the machine's hands and
/// `settings` applied on top.
///
/// Separate from running it so a test can start the command and act while it
/// is still running.
fn isolated_cargo_command(
    mut command: Command,
    project: &Path,
    store: &Path,
    report: &Path,
    arguments: &[&str],
    settings: &[(&str, &str)],
) -> Command {
    command
        .current_dir(project)
        .args(arguments)
        .env("MBX_CACHE_DIR", store)
        .env("MBX_STATS_REPORT", report)
        // The automatic sweep runs in a process the build leaves behind, and a
        // fresh store is always due one. It would race whatever the test does
        // next to the store, so only the tests about it turn it on.
        .env("MBX_GC_AUTO", "0")
        // Cargo's own environment for this test would otherwise redirect the
        // fixture's output into this crate's target directory.
        .env_remove("CARGO_TARGET_DIR")
        // A fixture's build script may run `git`, which must find the
        // fixture's repository rather than one the test process was given.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        // All three decide whether cargo compiles incrementally, so a test that
        // says nothing about it must not inherit an answer from the machine it
        // runs on. CARGO_INCREMENTAL is the one that bites: an enabled build
        // defers to it, and `Swatinem/rust-cache` sets it to 0 for the whole
        // job, so leaving it would make this suite pass locally and fail in CI.
        .env_remove("MBX_INCREMENTAL")
        .env_remove("MBX_SEED_INCREMENTAL")
        .env_remove("MBX_SESSION_SEED_INCREMENTAL")
        .env_remove("RUSTC_BOOTSTRAP")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        // These fixtures exercise standalone CI output. An inherited mise
        // progress pipe routes cache diagnostics to a host instead.
        .env_remove("CLX_PROGRESS_FD")
        .env_remove("MBX_RELEASE")
        // Same reason: a test asserting the default cross-checkout behaviour
        // must not read an answer out of the developer's environment.
        .env_remove("MBX_SHARE_OUT_DIR")
        .env_remove("MBX_SHARE_WORKSPACE_ROOT")
        .env_remove("MBX_BUILD_SCRIPT_EXECUTION")
        .env_remove("MBX_LEARNED_INCREMENTAL")
        .env_remove("MBX_BASELINE_PRIMARY_ONLY")
        .env_remove("MBX_VERIFY")
        .env_remove("MBX_VERIFY_SAMPLE_RATE")
        // Native links are cached by default and several counts here include
        // one, so an inherited answer would decide them.
        .env_remove("MBX_CACHE_LINKS")
        // An action may group every build in the surrounding job. Individual
        // tests opt into that explicitly rather than leaking into its group.
        .env_remove(mbx::session::CACHE_EXPORT_GROUP_ENV)
        // The C shims are on by default; a test that says nothing about them
        // must not inherit a different answer from the developer's shell. The
        // compiler variables matter just as much: this suite is itself run
        // through mbx, so without this a fixture would inherit the outer
        // session's shims and every build here would stand aside.
        .env_remove("MBX_CC")
        .env_remove("CC")
        .env_remove("CXX")
        .env_remove("HOST_CC")
        .env_remove("HOST_CXX")
        .env_remove("TARGET_CC")
        .env_remove("TARGET_CXX")
        .env_remove("MBX_REAL_CC")
        .env_remove("MBX_REAL_CXX")
        .env_remove("MBX_SOCKET")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CLIPPY_CONF_DIR");
    for (name, value) in settings {
        command.env(name, value);
    }
    command
}

fn cargo_with_command(
    command: Command,
    project: &Path,
    store: &Path,
    report: &Path,
    arguments: &[&str],
    settings: &[(&str, &str)],
) -> (serde_json::Value, String) {
    let mut command = isolated_cargo_command(command, project, store, report, arguments, settings);
    // Tests that copy mbx to a new path and run the copy can hit ETXTBSY: a
    // sibling test that forks while the copy is open for write hands its child
    // that descriptor until the child reaches its own exec.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let output = loop {
        match command.output() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            other => break other.expect("mbx should run"),
        }
    };
    assert!(
        output.status.success(),
        "build failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stats = std::fs::read(report).expect("a statistics report should be written");
    (
        serde_json::from_slice(&stats).expect("the report should be JSON"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Run `mbx` against `store` and return its stdout.
fn mbx(store: &Path, arguments: &[&str]) -> String {
    let output = mbx_command()
        .args(arguments)
        .env("MBX_CACHE_DIR", store)
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "{arguments:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The bytes `mbx gc` weighs against its budget.
fn store_bytes(store: &Path) -> u64 {
    tree_bytes(&store.join("actions/cas")) + tree_bytes(&store.join("actions/action-results"))
}

/// Total size of every file under `directory`.
fn tree_bytes(directory: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in listing.flatten() {
            let metadata = entry.metadata().expect("the entry should be readable");
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                total += metadata.len();
            }
        }
    }
    total
}

fn count(stats: &serde_json::Value, field: &str) -> u64 {
    stats[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field} should be a number"))
}

#[test]
fn clippy_workspace_compilations_restore_and_track_clippy_toml() {
    if !Command::new(cargo())
        .args(["clippy", "--version"])
        .status()
        .is_ok_and(|status| status.success())
    {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let appearance_store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let changed = tempfile::tempdir().unwrap();
    let changed_flags = tempfile::tempdir().unwrap();
    let without_config = tempfile::tempdir().unwrap();
    let added_config = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    for project in [
        &first,
        &second,
        &changed,
        &changed_flags,
        &without_config,
        &added_config,
    ] {
        write_project(project.path());
    }
    for project in [&first, &second, &changed_flags] {
        std::fs::write(
            project.path().join("clippy.toml"),
            "too-many-arguments-threshold = 7\n",
        )
        .unwrap();
    }
    std::fs::write(
        changed.path().join("clippy.toml"),
        "too-many-arguments-threshold = 8\n",
    )
    .unwrap();
    std::fs::write(
        added_config.path().join("clippy.toml"),
        "too-many-arguments-threshold = 7\n",
    )
    .unwrap();

    let (cold, cold_stderr) = cargo_with(
        first.path(),
        store.path(),
        &reports.path().join("clippy-cold.json"),
        &["clippy", "--offline"],
        &[],
    );
    assert_eq!(count(&cold, "hits"), 0, "a cold clippy run cannot hit");
    assert!(
        cold["bypasses"].get("multiple-inputs").is_none(),
        "the real rustc path must not be parsed as a source: {cold}"
    );
    assert!(
        count(&cold, "stored_bytes") > 0,
        "the workspace compilation should be stored: {cold}\n{cold_stderr}"
    );

    let warm = cargo_with(
        second.path(),
        store.path(),
        &reports.path().join("clippy-warm.json"),
        &["clippy", "--offline"],
        &[],
    )
    .0;
    assert!(count(&warm, "hits") > 0, "clippy should restore: {warm}");

    let changed = cargo_with(
        changed.path(),
        store.path(),
        &reports.path().join("clippy-changed.json"),
        &["clippy", "--offline"],
        &[],
    )
    .0;
    assert!(
        count(&changed, "misses") > 0,
        "changed clippy.toml must miss: {changed}"
    );

    let changed_flags = cargo_with(
        changed_flags.path(),
        store.path(),
        &reports.path().join("clippy-changed-flags.json"),
        &["clippy", "--offline", "--", "-D", "warnings"],
        &[],
    )
    .0;
    assert!(
        count(&changed_flags, "misses") > 0,
        "changed CLIPPY_ARGS must miss: {changed_flags}"
    );

    let without_config = cargo_with(
        without_config.path(),
        appearance_store.path(),
        &reports.path().join("clippy-without-config.json"),
        &["clippy", "--offline"],
        &[],
    )
    .0;
    assert!(
        count(&without_config, "stored_bytes") > 0,
        "the no-config action should be stored: {without_config}"
    );
    let added_config = cargo_with(
        added_config.path(),
        appearance_store.path(),
        &reports.path().join("clippy-added-config.json"),
        &["clippy", "--offline"],
        &[],
    )
    .0;
    assert!(
        count(&added_config, "misses") > 0,
        "adding clippy.toml must miss: {added_config}"
    );
}

#[test]
fn rustdoc_pages_restore_and_rebuild_the_shared_index() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let changed = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(first.path());
    write_dependent_project(second.path());
    write_dependent_project(changed.path());

    let cold = document(
        first.path(),
        store.path(),
        &reports.path().join("cold-doc.json"),
    );
    assert!(
        count(&cold, "misses") >= 2,
        "both crates should render: {cold}"
    );
    let warm = document(
        second.path(),
        store.path(),
        &reports.path().join("warm-doc.json"),
    );

    assert!(count(&warm, "hits") >= 2, "rustdoc should restore: {warm}");
    assert!(second.path().join("target/doc/base/index.html").is_file());
    assert!(second.path().join("target/doc/above/index.html").is_file());
    let index = std::fs::read_to_string(second.path().join("target/doc/crates.js")).unwrap();
    assert!(
        index.contains("base") && index.contains("above"),
        "the finalized index should name both crates"
    );

    std::fs::write(
        changed.path().join("README.md"),
        "changed workspace documentation\n",
    )
    .unwrap();
    let changed_stats = document(
        changed.path(),
        store.path(),
        &reports.path().join("changed-doc.json"),
    );
    assert!(
        count(&changed_stats, "misses") >= 2,
        "a workspace-level doc input should invalidate the cached pages: {changed_stats}"
    );
    let changed_page =
        std::fs::read_to_string(changed.path().join("target/doc/base/index.html")).unwrap();
    assert!(changed_page.contains("changed workspace documentation"));
}

/// Rustdoc takes items from a sysroot's libraries into its pages, and does not
/// say that it read them.
#[cfg(unix)]
#[test]
fn documentation_is_rendered_again_after_a_library_in_its_sysroot_changes() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let query = |arguments: &[&str]| {
        let output = Command::new("rustc").args(arguments).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let own = PathBuf::from(query(&["--print", "sysroot"]).trim());
    let version = query(&["-vV"]);
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let libraries = Path::new("lib/rustlib").join(host).join("lib");
    let sysroot = directory.path().join("sysroot");
    std::fs::create_dir_all(sysroot.join(&libraries)).unwrap();
    for entry in std::fs::read_dir(own.join(&libraries)).unwrap() {
        let entry = entry.unwrap();
        std::os::unix::fs::symlink(
            entry.path(),
            sysroot.join(&libraries).join(entry.file_name()),
        )
        .unwrap();
    }
    let write_library = |text: &str| {
        let source = directory.path().join("extra.rs");
        std::fs::write(&source, format!("/// {text}\npub struct Thing;\n")).unwrap();
        let status = Command::new("rustc")
            .args(["--crate-type", "rlib", "--crate-name", "extra"])
            .arg("--out-dir")
            .arg(sysroot.join(&libraries))
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success());
    };
    // A fresh checkout each time, whose page can only come from the cache or
    // from rustdoc.
    let page = |name: &str| {
        let project = directory.path().join(name);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(project.join(".cargo")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"shown\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".cargo/config.toml"),
            format!("[build]\nrustdocflags = [\"--sysroot\", {sysroot:?}]\n"),
        )
        .unwrap();
        std::fs::write(
            project.join("src/lib.rs"),
            "extern crate extra;\n#[doc(inline)]\npub use extra::Thing;\n",
        )
        .unwrap();
        let stats = document(&project, store.path(), &reports.path().join(name));
        let page =
            std::fs::read_to_string(project.join("target/doc/shown/struct.Thing.html")).unwrap();
        (count(&stats, "hits"), page)
    };

    write_library("The old text.");
    assert!(page("first").1.contains("The old text."));
    let (hits, restored) = page("second");
    assert!(restored.contains("The old text."));
    assert_eq!(hits, 1, "the same sysroot still restores the page");
    write_library("The new text.");
    assert!(page("third").1.contains("The new text."));
}

#[test]
fn proc_macro_documentation_is_cached_and_listed_in_the_shared_index() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    for project in [first.path(), second.path()] {
        write_dependent_project(project);
        std::fs::write(
            project.join("base/Cargo.toml"),
            "[package]\nname = \"base\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
        )
        .unwrap();
        std::fs::write(project.join("base/src/lib.rs"), "//! A macro crate.\n").unwrap();
        // Unrelated crates, so nothing is compiled and every count below is a
        // documentation run.
        std::fs::write(
            project.join("above/Cargo.toml"),
            "[package]\nname = \"above\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(project.join("above/src/lib.rs"), "pub fn value() {}\n").unwrap();
        generate_lockfile(project);
    }

    let cold = document(
        first.path(),
        store.path(),
        &reports.path().join("cold-doc.json"),
    );
    assert_eq!(count(&cold, "misses"), 2, "{cold}");
    let warm = document(
        second.path(),
        store.path(),
        &reports.path().join("warm-doc.json"),
    );

    assert_eq!(
        count(&warm, "hits"),
        2,
        "both crates should restore: {warm}"
    );
    assert_eq!(count(&warm, "misses"), 0, "{warm}");
    assert!(
        warm["bypasses"].get("rustdoc").is_none(),
        "a proc-macro crate should be cached: {warm}"
    );
    let index = std::fs::read_to_string(second.path().join("target/doc/crates.js")).unwrap();
    assert!(
        index.contains("base") && index.contains("above"),
        "the finalized index should name both crates"
    );
}

#[test]
fn documentation_arguments_in_a_response_file_are_cached_by_their_contents() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    // Outside the project, so only the arguments can carry it into the key.
    let flags = tempfile::tempdir().unwrap();
    let response_file = flags.path().join("flags");
    for name in ["first", "second"] {
        std::fs::write(&response_file, format!("--cfg\n{name}\n")).unwrap();
        // A project of its own, so Cargo has nothing it considers fresh.
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("src/lib.rs"),
            "#[cfg(first)]\npub fn first() {}\n#[cfg(second)]\npub fn second() {}\n",
        )
        .unwrap();
        let report = reports.path().join(format!("{name}.json"));
        let output = mbx_command()
            .current_dir(project.path())
            .args(["doc", "--offline", "--no-deps"])
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_STATS_REPORT", &report)
            .env("MBX_GC_AUTO", "0")
            // Encoded, so a space in the path cannot split the argument.
            .env(
                "CARGO_ENCODED_RUSTDOCFLAGS",
                format!("@{}", response_file.display()),
            )
            .env_remove("RUSTDOCFLAGS")
            .env_remove("MBX_SOCKET")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .expect("mbx should run");
        assert!(
            output.status.success(),
            "documentation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stats: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
        assert!(stats["bypasses"].get("rustdoc").is_none(), "{stats}");
        let pages = std::fs::read_dir(project.path().join("target/doc"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.join(format!("fn.{name}.html")).is_file());
        assert!(pages.is_some(), "the {name} function should be documented");
    }
}

#[test]
fn a_literal_at_value_in_a_response_file_survives_finalize() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let flags = tempfile::tempdir().unwrap();
    let response_file = flags.path().join("flags");
    write_project(project.path());
    // A file whose name begins with `@`, which only a response file can name.
    std::fs::write(project.path().join("@header.html"), "<meta name=\"at\">").unwrap();
    std::fs::write(&response_file, "--html-in-header\n@header.html\n").unwrap();
    let report = reports.path().join("doc.json");
    let output = mbx_command()
        .current_dir(project.path())
        .args(["doc", "--offline", "--no-deps"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_STATS_REPORT", &report)
        .env("MBX_GC_AUTO", "0")
        .env(
            "CARGO_ENCODED_RUSTDOCFLAGS",
            format!("@{}", response_file.display()),
        )
        .env_remove("RUSTDOCFLAGS")
        .env_remove("MBX_SOCKET")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx should run");

    assert!(
        output.status.success(),
        "documentation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stats: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert!(stats["bypasses"].get("rustdoc").is_none(), "{stats}");
    assert_eq!(count(&stats, "misses"), 1, "{stats}");
}

#[cfg(unix)]
#[test]
fn documentation_the_cache_cannot_serve_is_still_finalized_from_parts() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    std::fs::write(
        project.path().join("above/src/lib.rs"),
        "//! See [base::value].\npub fn doubled() -> u32 { base::value() * 2 }\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("README.md", project.path().join("LINKED.md")).unwrap();

    // With dependencies, so Cargo documents `base` before `above` looks for its
    // pages. `--no-deps` leaves the two unordered.
    let stats = document_with(
        project.path(),
        store.path(),
        &reports.path().join("doc.json"),
        &["doc", "--offline"],
    );

    assert_eq!(stats["bypasses"]["rustdoc"], 2, "{stats}");
    let page = std::fs::read_to_string(project.path().join("target/doc/above/index.html")).unwrap();
    assert!(
        page.contains("base/fn.value.html"),
        "the dependency's pages should be linked to"
    );
    for name in ["base", "above"] {
        let part = format!("target/.mbx-rustdoc-parts/{name}/{name}.json");
        assert!(
            project.path().join(&part).is_file(),
            "{part} should be there for the next finalize"
        );
    }
    let index = std::fs::read_to_string(project.path().join("target/doc/crates.js")).unwrap();
    assert!(
        index.contains("base") && index.contains("above"),
        "the finalized index should name both crates"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_mergeable_render_is_not_run_again_transparently() {
    use std::os::unix::fs::PermissionsExt as _;

    let project = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    write_project(project.path());
    let wrapper = project.path().join("count-rustdoc");
    let count = project.path().join("rustdoc-count");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nif [ \"$1\" = \"-Vv\" ]; then exec \"$TEST_REAL_RUSTDOC\" \"$@\"; fi\nprintf x >> \"$TEST_RUSTDOC_COUNT\"\nprintf 'one rustdoc failure\\n' >&2\nexit 7\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    let rustdoc = which::which("rustdoc").unwrap();

    let output = mbx_command()
        .current_dir(project.path())
        .args(["doc", "--offline", "--no-deps"])
        .env("MBX_CACHE_DIR", store.path())
        .env("RUSTDOC", &wrapper)
        .env("TEST_REAL_RUSTDOC", rustdoc)
        .env("TEST_RUSTDOC_COUNT", &count)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(std::fs::read(&count).unwrap(), b"x");
}

/// A profile that inherits `dev` unchanged compiles every unit as `dev` does,
/// so its build restores what the `dev` build stored instead of compiling again.
#[test]
fn a_profile_inheriting_dev_restores_the_dev_compilations() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let manifest = project.path().join("Cargo.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[profile.alt]\ninherits = \"dev\"\n");
    std::fs::write(&manifest, text).unwrap();

    let dev = build(
        project.path(),
        store.path(),
        &reports.path().join("dev.json"),
    );
    assert!(
        count(&dev, "stored_bytes") > 0,
        "the dev build stores: {dev}"
    );

    let (alt, _) = cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("alt.json"),
        &["build", "--offline", "--profile", "alt"],
        &[],
    );
    assert!(
        count(&alt, "hits") > 0,
        "alt should restore from dev: {alt}"
    );
    assert_eq!(count(&alt, "misses"), 0, "alt compiled again: {alt}");
    assert_eq!(count(&alt, "unconsulted"), 0, "alt compiled again: {alt}");
    assert!(fixture_rlib_exists(&project.path().join("target/alt")));
}

/// Remove the outputs behind a target link so the next build must restore.
fn wipe_target(project: &Path) {
    let target = project.join("target");
    let outputs = std::fs::read_link(&target).unwrap_or(target);
    std::fs::remove_dir_all(outputs).unwrap();
}

fn corrupt_action_results(store: &Path) -> usize {
    let mut corrupted = 0;
    let mut pending = vec![store.join("actions/action-results")];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            } else if std::fs::write(entry.path(), b"not json").is_ok() {
                corrupted += 1;
            }
        }
    }
    corrupted
}

#[test]
fn a_ci_export_group_collects_every_build_in_the_job() {
    let source_store = tempfile::tempdir().unwrap();
    let destination_store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_named_project(first.path(), "first-fixture");
    write_named_project(second.path(), "second-fixture");
    let group = "github-run-42/test-linux";
    build_with(
        first.path(),
        source_store.path(),
        &reports.path().join("first.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    build_with(
        second.path(),
        source_store.path(),
        &reports.path().join("second.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    wipe_target(first.path());
    wipe_target(second.path());
    let warm_group = "github-run-43/test-linux";
    let first_warm = build_with(
        first.path(),
        source_store.path(),
        &reports.path().join("first-warm.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, warm_group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    )
    .0;
    edit_project(first.path(), 1);
    let first_changed = build_with(
        first.path(),
        source_store.path(),
        &reports.path().join("first-changed.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, warm_group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    )
    .0;
    let second_warm = build_with(
        second.path(),
        source_store.path(),
        &reports.path().join("second-warm.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, warm_group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    )
    .0;
    assert!(count(&first_warm, "hits") > 0);
    assert!(count(&first_changed, "misses") > 0);
    assert!(count(&second_warm, "hits") > 0);
    let archive = reports.path().join("job.tar");

    let export = mbx_command()
        .current_dir(first.path())
        .args(["cache", "export", "--group", warm_group])
        .arg(&archive)
        .env("MBX_CACHE_DIR", source_store.path())
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "group export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let import = mbx_command()
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", destination_store.path())
        .output()
        .unwrap();
    assert!(
        import.status.success(),
        "group import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    let stats: serde_json::Value = serde_json::from_str(&mbx(
        destination_store.path(),
        &["cache", "stats", "--json"],
    ))
    .unwrap();
    assert!(
        stats["action_results"].as_u64().unwrap() >= 3,
        "every grouped build should seed the destination store: {stats}; export: {}; import: {}",
        String::from_utf8_lossy(&export.stdout),
        String::from_utf8_lossy(&import.stdout),
    );
}

#[test]
fn a_cache_bundle_restores_cargo_workspace_state() {
    let source_store = tempfile::tempdir().unwrap();
    let destination_store = tempfile::tempdir().unwrap();
    let destination_targets = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let group = "github-run-42/workspace-state";
    build_with(
        project.path(),
        source_store.path(),
        &reports.path().join("source.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    std::fs::write(project.path().join("target/scheduler-marker"), b"warm").unwrap();
    let archive = reports.path().join("workspace-state.tar");
    let export = mbx_command()
        .current_dir(project.path())
        .args(["cache", "export", "--group", group])
        .arg(&archive)
        .env("MBX_CACHE_DIR", source_store.path())
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "workspace-state export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    wipe_target(project.path());

    let previous_link = std::fs::read_link(project.path().join("target")).ok();
    let lease = hold_target_lease(destination_targets.path(), project.path());
    let busy = mbx_command()
        .current_dir(project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", destination_store.path())
        .env("MBX_TARGET_ROOT", destination_targets.path())
        .output()
        .unwrap();
    assert!(!busy.status.success(), "a busy restore must fail");
    let error = String::from_utf8_lossy(&busy.stderr);
    assert!(
        error.contains("another command is using the target directory"),
        "{error}"
    );
    assert!(error.contains(project.path().to_str().unwrap()), "{error}");
    assert!(error.contains("retry when it finishes"), "{error}");
    assert_eq!(
        std::fs::read_link(project.path().join("target")).ok(),
        previous_link
    );
    drop(lease);

    let import = mbx_command()
        .current_dir(project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", destination_store.path())
        .env("MBX_TARGET_ROOT", destination_targets.path())
        .output()
        .unwrap();

    assert!(
        import.status.success(),
        "workspace-state import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    assert!(
        String::from_utf8_lossy(&import.stdout).contains("restored Cargo workspace state"),
        "import did not report a workspace restore: {}",
        String::from_utf8_lossy(&import.stdout)
    );
    assert_eq!(
        std::fs::read(project.path().join("target/scheduler-marker")).unwrap(),
        b"warm"
    );
    std::fs::write(project.path().join("target/scheduler-marker"), b"local").unwrap();
    let repeated_import = mbx_command()
        .current_dir(project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", destination_store.path())
        .env("MBX_TARGET_ROOT", destination_targets.path())
        .output()
        .unwrap();
    assert!(repeated_import.status.success());
    assert_eq!(
        std::fs::read(project.path().join("target/scheduler-marker")).unwrap(),
        b"local",
        "import must not replace an existing non-empty target"
    );
    let (_, cargo_stderr) = cargo_with(
        project.path(),
        destination_store.path(),
        &reports.path().join("restored.json"),
        &["build", "--offline", "--verbose"],
        &[
            (
                "MBX_TARGET_ROOT",
                destination_targets.path().to_str().unwrap(),
            ),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    assert!(
        !cargo_stderr.contains("Compiling fixture"),
        "Cargo should accept the restored target as fresh: {}",
        cargo_stderr
    );

    let equivalent_project = tempfile::tempdir().unwrap();
    let equivalent_targets = tempfile::tempdir().unwrap();
    write_project(equivalent_project.path());
    let equivalent_import = mbx_command()
        .current_dir(equivalent_project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", destination_store.path())
        .env("MBX_TARGET_ROOT", equivalent_targets.path())
        .output()
        .unwrap();
    assert!(equivalent_import.status.success());
    assert_eq!(
        std::fs::read(equivalent_project.path().join("target/scheduler-marker")).unwrap(),
        b"warm",
        "a matching workspace signature should restore into another checkout"
    );
}

#[test]
fn a_group_export_after_a_workspace_state_restore_keeps_cargo_fresh_actions() {
    let source_store = tempfile::tempdir().unwrap();
    let restored_store = tempfile::tempdir().unwrap();
    let next_store = tempfile::tempdir().unwrap();
    let restored_targets = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let group = "github-run-42/baseline";
    build_with(
        project.path(),
        source_store.path(),
        &reports.path().join("source.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    let archive = reports.path().join("baseline.tar");
    let export = mbx_command()
        .current_dir(project.path())
        .args(["cache", "export", "--group", group])
        .arg(&archive)
        .env("MBX_CACHE_DIR", source_store.path())
        .output()
        .unwrap();
    assert!(export.status.success());
    wipe_target(project.path());

    let import = mbx_command()
        .current_dir(project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", restored_store.path())
        .env("MBX_TARGET_ROOT", restored_targets.path())
        .output()
        .unwrap();
    assert!(import.status.success());
    assert!(
        String::from_utf8_lossy(&import.stdout).contains("restored Cargo workspace state"),
        "import did not report a workspace restore: {}",
        String::from_utf8_lossy(&import.stdout)
    );

    // Cargo finds every unit fresh, so no compiler wrapper runs; the target is
    // then removed the way the action's clean-before-export step does.
    let restored_group = "github-run-43/restored";
    let (_, cargo_stderr) = cargo_with(
        project.path(),
        restored_store.path(),
        &reports.path().join("restored.json"),
        &["build", "--offline", "--verbose"],
        &[
            ("MBX_TARGET_ROOT", restored_targets.path().to_str().unwrap()),
            (mbx::session::CACHE_EXPORT_GROUP_ENV, restored_group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    assert!(
        !cargo_stderr.contains("Compiling fixture"),
        "Cargo should accept the restored target as fresh: {cargo_stderr}"
    );
    wipe_target(project.path());
    let archive = reports.path().join("restored.tar");
    let export = mbx_command()
        .current_dir(project.path())
        .args(["cache", "export", "--group", restored_group])
        .arg(&archive)
        .env("MBX_CACHE_DIR", restored_store.path())
        .env("MBX_TARGET_ROOT", restored_targets.path())
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&export.stdout).contains("exported 0 actions"),
        "the export dropped the actions Cargo found fresh: {}",
        String::from_utf8_lossy(&export.stdout)
    );

    let import = mbx_command()
        .current_dir(project.path())
        .args(["cache", "import"])
        .arg(&archive)
        .env("MBX_CACHE_DIR", next_store.path())
        .output()
        .unwrap();
    assert!(import.status.success());
    let (next, _) = build_with(
        project.path(),
        next_store.path(),
        &reports.path().join("next.json"),
        &[("MBX_LEARNED_INCREMENTAL", "0")],
    );
    assert!(count(&next, "hits") > 0, "{next}");
    assert_eq!(count(&next, "misses"), 0, "{next}");
}

#[test]
fn an_import_that_restores_nothing_forgets_a_restore_whose_target_is_gone() {
    let source_store = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let group = "github-run-42/baseline";
    build_with(
        project.path(),
        source_store.path(),
        &reports.path().join("source.json"),
        &[
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ],
    );
    let with_state = reports.path().join("with-state.tar");
    let plain = reports.path().join("plain.tar");
    let export = |args: &[&str], archive: &Path| {
        let output = mbx_command()
            .current_dir(project.path())
            .args(["cache", "export"])
            .args(args)
            .arg(archive)
            .env("MBX_CACHE_DIR", source_store.path())
            .output()
            .unwrap();
        assert!(output.status.success());
    };
    export(&["--group", group], &with_state);
    wipe_target(project.path());
    export(&[], &plain);
    let import = |archive: &Path| {
        let output = mbx_command()
            .current_dir(project.path())
            .args(["cache", "import"])
            .arg(archive)
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_TARGET_ROOT", targets.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let pending = || {
        std::fs::read_dir(store.path().join("actions/build-receipts/v1/restored"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    assert!(import(&with_state).contains("restored Cargo workspace state"));
    assert_eq!(pending(), 1);

    // The restored target is still there, so it may still be what is fresh.
    assert!(!import(&plain).contains("restored Cargo workspace state"));
    assert_eq!(pending(), 1);

    wipe_target(project.path());
    // Something else holds the target, perhaps a restore still writing its record.
    let lease = hold_target_lease(targets.path(), project.path());
    assert!(!import(&plain).contains("restored Cargo workspace state"));
    assert_eq!(pending(), 1, "a busy target keeps the record");
    drop(lease);
    assert!(!import(&plain).contains("restored Cargo workspace state"));
    assert_eq!(pending(), 0, "the restore's target is gone");
}

#[test]
fn incremental_is_opt_in_and_reaches_cargo() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("default.json"),
    );
    assert_eq!(
        incremental_sessions(project.path()),
        0,
        "the default build should still force CARGO_INCREMENTAL=0"
    );

    let (stats, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("incremental.json"),
        &[("MBX_INCREMENTAL", "1")],
    );
    assert!(
        incremental_sessions(project.path()) > 0,
        "cargo should have compiled the member incrementally: {stats}"
    );
}

#[test]
fn workspace_policy_reaches_cargo() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(project.path().join(".mbx.toml"), "incremental = true\n").unwrap();

    let stats = build(
        project.path(),
        store.path(),
        &reports.path().join("workspace-policy.json"),
    );

    assert!(
        incremental_sessions(project.path()) > 0,
        "the checked-in workspace policy should reach cargo: {stats}"
    );
}

/// How many incremental sessions rustc left behind. Cargo creates the directory
/// either way, so its contents are the only evidence that anything used it.
fn incremental_sessions(project: &Path) -> usize {
    match std::fs::read_dir(project.join("target/debug/incremental")) {
        Ok(entries) => entries.count(),
        Err(_) => 0,
    }
}

/// Edit the fixture so it compiles to something new.
fn edit_project(project: &Path, revision: u32) {
    std::fs::write(
        project.join("src/lib.rs"),
        format!(
            "pub fn double(value: u32) -> u32 {{\n    value * 2 + {revision} - {revision}\n}}\n"
        ),
    )
    .unwrap();
}

/// Incremental state mbx is keeping for churning units, as opposed to the
/// `incremental/` directory cargo drives itself.
///
/// Directories only: the churn records that decide when to create one live
/// beside them as files, and every compilation writes one of those whether or
/// not it ever goes hot.
fn learned_sessions(cache: &Path) -> usize {
    std::fs::read_dir(cache.join("incremental"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|checkout| checkout.file_name() != ".locks")
        .flat_map(|checkout| std::fs::read_dir(checkout.path()).into_iter().flatten())
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .count()
}

fn compiled_incrementally(stats: &serde_json::Value) -> u64 {
    // Its own field since report version 5: `compiler` groups compilations by
    // what their lookup did, and keeping private incremental state is not one
    // of those.
    stats["incremental_compilations"].as_u64().unwrap_or(0)
}

#[test]
fn eager_incremental_seeds_private_state_and_survives_a_fresh_target() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    let settings = [("MBX_EAGER_INCREMENTAL", "1"), ("CARGO_INCREMENTAL", "0")];
    let seed = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &settings,
    )
    .0;
    assert_eq!(compiled_incrementally(&seed), 2, "{seed}");
    assert_eq!(
        seed["stored_bytes"].as_u64(),
        Some(0),
        "private artifacts must not be published: {seed}"
    );
    let state = find_files(&store.path().join("incremental"), |path| {
        file_name_is(path, |name| name == "query-cache.bin")
    });
    assert_eq!(
        state.len(),
        2,
        "both workspace crates should seed rustc state: {state:?}"
    );
    wipe_target(project.path());
    assert!(
        state.iter().all(|path| path.is_file()),
        "Cargo target removal must preserve state"
    );
    std::fs::write(
        project.path().join("base/src/lib.rs"),
        "pub fn value() -> u32 { 21 }\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("above/src/main.rs"),
        "fn main() { assert_eq!(above::doubled(), 42); }\n",
    )
    .unwrap();
    let next = cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("next.json"),
        &["run", "--offline", "-p", "above"],
        &settings,
    )
    .0;
    assert!(compiled_incrementally(&next) >= 2, "{next}");
    assert_eq!(next["stored_bytes"].as_u64(), Some(0), "{next}");
    wipe_target(project.path());
    let disabled = build_with(
        project.path(),
        store.path(),
        &reports.path().join("disabled.json"),
        &[("MBX_EAGER_INCREMENTAL", "0")],
    )
    .0;
    assert_eq!(compiled_incrementally(&disabled), 0, "{disabled}");
    assert!(
        disabled["stored_bytes"].as_u64().unwrap() > 0,
        "disabling must restore shared publication: {disabled}"
    );
}

#[test]
fn eager_incremental_keeps_non_workspace_dependencies_shared() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let dependency = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let package = dependency
        .path()
        .join("registry/src/fixture/external-0.1.0");
    write_named_project(&package, "external");
    write_project(project.path());
    let manifest = project.path().join("Cargo.toml");
    let mut contents = std::fs::read_to_string(&manifest).unwrap();
    contents.push_str(&format!(
        "\n[dependencies]\nexternal = {{ path = {:?} }}\n",
        package.to_str().unwrap()
    ));
    std::fs::write(manifest, contents).unwrap();
    generate_lockfile(project.path());
    // Eager reuse in CI, without carrying state in the cache, which CI
    // would otherwise turn on.
    let settings = [
        ("GITHUB_ACTIONS", "true"),
        ("MBX_EAGER_INCREMENTAL", "true"),
        ("MBX_SHARED_INCREMENTAL", "0"),
        ("MBX_INCREMENTAL", "1"),
        ("CARGO_HOME", dependency.path().to_str().unwrap()),
    ];
    let seed = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &settings,
    )
    .0;
    assert_eq!(compiled_incrementally(&seed), 1, "{seed}");
    assert!(seed["stored_bytes"].as_u64().unwrap() > 0, "{seed}");
    wipe_target(project.path());
    edit_project(project.path(), 1);
    let next = build_with(
        project.path(),
        store.path(),
        &reports.path().join("next.json"),
        &settings,
    )
    .0;
    assert_eq!(compiled_incrementally(&next), 1, "{next}");
    assert!(
        next["hits"].as_u64().unwrap_or(0) >= 1,
        "dependency should restore: {next}"
    );
}

/// One checkout's incremental state directory.
fn incremental_checkout(cache: &Path, workspace: &Path) -> PathBuf {
    let workspace = workspace.canonicalize().unwrap();
    incremental_checkouts(cache)
        .into_iter()
        .find(|(root, _)| root.canonicalize().is_ok_and(|root| root == workspace))
        .map(|(_, state)| state)
        .unwrap_or_else(|| panic!("{} keeps no incremental state", workspace.display()))
}

/// The checkouts' incremental state directories, keyed by workspace root.
fn incremental_checkouts(cache: &Path) -> Vec<(PathBuf, PathBuf)> {
    std::fs::read_dir(cache.join("incremental"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|checkout| {
            let record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(checkout.path().join("checkout.json")).ok()?)
                    .ok()?;
            let root = PathBuf::from(record["workspace_root"].as_str()?);
            Some((root, checkout.path()))
        })
        .collect()
}

/// Whether the compiler Cargo would pick for the fixtures is 1.100 stable or
/// beta, or newer: the first to build each incremental session from scratch.
fn host_rustc_builds_sessions_from_scratch() -> bool {
    // Cargo's order: `RUSTC`, then `CARGO_BUILD_RUSTC`, then `rustc`.
    // A toolchain's Cargo comes with its own rustc, which mbx then selects,
    // unless `RUSTUP_TOOLCHAIN` names one: the `rustc` proxy follows that.
    let beside_cargo = std::env::var_os("CARGO")
        .filter(|_| std::env::var_os("RUSTUP_TOOLCHAIN").is_none())
        .map(PathBuf::from)
        .and_then(|cargo| {
            let rustc = cargo.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
            rustc.is_file().then(|| rustc.into_os_string())
        });
    let compiler = std::env::var_os("RUSTC")
        .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC"))
        .or(beside_cargo)
        .unwrap_or_else(|| "rustc".into());
    let output = Command::new(compiler).arg("-vV").output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let release = text
        .lines()
        .find_map(|line| line.strip_prefix("release: "))
        .unwrap();
    let (numbers, channel) = release.split_once('-').unwrap_or((release, ""));
    let mut parts = numbers.split('.').map(|part| part.parse::<u64>().unwrap());
    let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
    match (major, minor) {
        (1, 100) => channel.is_empty() || channel.starts_with("beta"),
        (1, minor) => minor > 100,
        (major, _) => major > 1,
    }
}

#[test]
fn local_thin_lto_links_without_mbx_incremental() {
    // Before rustc 1.100, local ThinLTO rewrote a finished session's files in
    // place, so an interrupted build could leave state whose rlibs do not link.
    // mbx must not add incremental state to such profiles there. Every
    // compiler must still link them.
    let fresh_sessions = host_rustc_builds_sessions_from_scratch();
    for mode in ["MBX_LEARNED_INCREMENTAL", "MBX_EAGER_INCREMENTAL"] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_dependent_project(project.path());
        let manifest = project.path().join("Cargo.toml");
        let mut contents = std::fs::read_to_string(&manifest).unwrap();
        contents.push_str("\n[profile.dev]\nopt-level = 1\n");
        std::fs::write(manifest, contents).unwrap();
        std::fs::remove_file(project.path().join("above/src/lib.rs")).unwrap();
        std::fs::write(
            project.path().join("above/src/main.rs"),
            "fn main() { println!(\"{}\", base::value()); }\n",
        )
        .unwrap();
        for revision in 0..3 {
            std::fs::write(
                project.path().join("base/src/lib.rs"),
                format!("pub fn value() -> u32 {{ {revision} }}\n"),
            )
            .unwrap();
            let (stats, stderr) = build_with(
                project.path(),
                store.path(),
                &reports.path().join(format!("{revision}.json")),
                &[(mode, "1")],
            );
            if !fresh_sessions {
                assert_eq!(compiled_incrementally(&stats), 0, "{stats}\n{stderr}");
            }
            let output = Command::new(
                project
                    .path()
                    .join("target/debug")
                    .join(format!("above{}", std::env::consts::EXE_SUFFIX)),
            )
            .output()
            .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                revision.to_string()
            );
        }
    }
}

#[test]
fn an_edit_in_a_new_module_survives_a_target_wipe_and_revert() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = project.path();
    write_project(root);
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() { println!(\"{}\", fixture::double(3)); }\n",
    )
    .unwrap();
    let check = |stage: &str, expected: &str| {
        let stats = build(root, store.path(), &reports.path().join(stage));
        let binary = root.join(format!(
            "target/debug/fixture{}",
            std::env::consts::EXE_SUFFIX
        ));
        let output = Command::new(binary).output().unwrap();
        assert!(output.status.success(), "{stage}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{stage}");
        stats
    };
    check("cold.json", "6\n");
    let module = root.join("src/factor.rs");
    std::fs::write(&module, "pub const VALUE: u32 = 4;\n").unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "mod factor; pub fn double(x: u32) -> u32 { x * factor::VALUE }\n",
    )
    .unwrap();
    let edited = check("added.json", "12\n");
    assert!(compiled_incrementally(&edited) > 0, "{edited}");
    wipe_target(root);
    std::fs::write(&module, "pub const VALUE: u32 = 5;\n").unwrap();
    check("changed.json", "15\n");
    std::fs::write(&module, "pub const VALUE: u32 = 4;\n").unwrap();
    check("reverted.json", "12\n");
}

#[test]
fn learned_private_dependents_reuse_state_after_the_target_is_removed() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=2 {
        if revision == 2 {
            wipe_target(project.path());
        }
        std::fs::write(
            project.path().join("base/src/lib.rs"),
            format!("pub fn value() -> u32 {{ {revision} }}\n"),
        )
        .unwrap();
        let stats = build(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
        );
        assert_eq!(
            compiled_incrementally(&stats),
            2,
            "revision {revision}: {stats}"
        );
        assert_eq!(stats["stored_bytes"].as_u64(), Some(0), "{stats}");
    }
}

#[test]
fn private_marker_failure_stops_the_build_before_compiling_unmarked_outputs() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &[("MBX_EAGER_INCREMENTAL", "1")],
    );
    wipe_target(project.path());
    let markers = std::fs::read_dir(store.path().join("incremental"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("private"))
        .find(|path| path.is_dir())
        .unwrap();
    std::fs::remove_dir_all(&markers).unwrap();
    std::fs::write(&markers, "block marker directory creation").unwrap();
    let output = mbx_command()
        .current_dir(project.path())
        .args(["build", "--offline"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env("MBX_EAGER_INCREMENTAL", "1")
        // Private outputs, whatever CI the tests run under: carrying state
        // in the cache stores them instead of marking them.
        .env("MBX_SHARED_INCREMENTAL", "0")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "unmarked private compilation must fail: {output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("private artifacts could not be marked"),
        "{output:?}"
    );
    assert!(
        find_files(&project.path().join("target"), |path| path
            .extension()
            .is_some_and(|ext| ext == "rlib" || ext == "rmeta"))
        .is_empty()
    );
}

#[test]
fn verification_keeps_consumers_of_private_artifacts_out_of_the_shared_cache() {
    for verification in ["MBX_VERIFY", "MBX_VERIFY_SAMPLE_RATE"] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_dependent_project(project.path());
        let manifest = project.path().join("Cargo.toml");
        let contents = std::fs::read_to_string(&manifest).unwrap().replace(
            "members = [\"base\", \"above\"]",
            "members = [\"base\", \"above\", \"top\"]",
        );
        std::fs::write(manifest, contents).unwrap();
        std::fs::create_dir_all(project.path().join("top/src")).unwrap();
        std::fs::write(project.path().join("top/Cargo.toml"),
            "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nabove = { path = \"../above\" }\n").unwrap();
        std::fs::write(
            project.path().join("top/src/lib.rs"),
            "pub fn value() -> u32 { above::doubled() }\n",
        )
        .unwrap();
        generate_lockfile(project.path());
        let seed = cargo_with(
            project.path(),
            store.path(),
            &reports.path().join("seed.json"),
            &["build", "--offline", "-p", "base"],
            &[("MBX_EAGER_INCREMENTAL", "1")],
        )
        .0;
        assert_eq!(compiled_incrementally(&seed), 1, "{seed}");
        assert_eq!(seed["stored_bytes"].as_u64(), Some(0), "{seed}");
        // Cargo retains the private base artifact. The selected consumers must
        // compile without incremental state, but must also remain private,
        // including the transitive consumer of the non-incremental middle unit.
        let checked = build_with(
            project.path(),
            store.path(),
            &reports.path().join("checked.json"),
            &[
                ("MBX_EAGER_INCREMENTAL", "1"),
                (
                    verification,
                    if verification == "MBX_VERIFY" {
                        "1"
                    } else {
                        "100"
                    },
                ),
            ],
        )
        .0;
        assert_eq!(compiled_incrementally(&checked), 0, "{checked}");
        assert_eq!(
            checked["stored_bytes"].as_u64(),
            Some(0),
            "{verification}: {checked}"
        );
        assert_eq!(checked["hits"].as_u64(), Some(0), "{checked}");
    }
}

#[test]
fn nested_workspaces_keep_their_eager_policy_and_explicit_user_override() {
    for (outer_eager, user_override) in [
        (false, None),
        (true, None),
        (false, Some("0")),
        (true, Some("1")),
    ] {
        let store = tempfile::tempdir().unwrap();
        let outer = tempfile::tempdir().unwrap();
        let inner = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_named_project(outer.path(), "outer");
        write_named_project(inner.path(), "inner");
        std::fs::write(
            outer.path().join(".mbx.toml"),
            format!("eager_incremental = {outer_eager}\n"),
        )
        .unwrap();
        std::fs::write(
            inner.path().join(".mbx.toml"),
            format!("eager_incremental = {}\n", !outer_eager),
        )
        .unwrap();
        std::fs::write(outer.path().join("build.rs"), r#"
fn main() {
    let expected = std::env::var("TEST_EXPECTED_OVERRIDE").unwrap();
    assert_eq!(std::env::var("MBX_EAGER_INCREMENTAL").ok(), if expected.is_empty() { None } else { Some(expected) });
    let output = std::process::Command::new(std::env::var_os("TEST_MBX").unwrap())
        .current_dir(std::env::var_os("TEST_INNER").unwrap())
        .args(["build", "--offline"])
        .env("MBX_STATS_REPORT", std::env::var_os("TEST_INNER_REPORT").unwrap())
        .output().unwrap();
    assert!(output.status.success(), "{output:?}");
}
"#).unwrap();
        let inner_report = reports.path().join("inner.json");
        let mut settings = vec![
            ("TEST_MBX", env!("CARGO_BIN_EXE_mbx")),
            ("TEST_INNER", inner.path().to_str().unwrap()),
            ("TEST_INNER_REPORT", inner_report.to_str().unwrap()),
            ("TEST_EXPECTED_OVERRIDE", user_override.unwrap_or("")),
        ];
        if let Some(value) = user_override {
            settings.push(("MBX_EAGER_INCREMENTAL", value));
        }
        build_with(
            outer.path(),
            store.path(),
            &reports.path().join("outer.json"),
            &settings,
        );
        let stats: serde_json::Value =
            serde_json::from_slice(&std::fs::read(inner_report).unwrap()).unwrap();
        let expected = user_override.map_or(!outer_eager, |value| value == "1");
        assert_eq!(
            compiled_incrementally(&stats),
            u64::from(expected),
            "outer={outer_eager}, override={user_override:?}: {stats}"
        );
    }
}

#[test]
fn eager_incremental_is_opt_in_and_yields_to_verification() {
    for settings in [
        vec![("CI", "1")],
        vec![],
        vec![("MBX_EAGER_INCREMENTAL", "1"), ("MBX_VERIFY", "1")],
        vec![
            ("MBX_EAGER_INCREMENTAL", "1"),
            ("MBX_VERIFY_SAMPLE_RATE", "100"),
        ],
        vec![
            ("CI", "1"),
            ("MBX_EAGER_INCREMENTAL", "1"),
            ("MBX_VERIFY", "1"),
        ],
        vec![
            ("GITHUB_ACTIONS", "true"),
            ("MBX_EAGER_INCREMENTAL", "1"),
            ("MBX_VERIFY_SAMPLE_RATE", "100"),
        ],
    ] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        let stats = build_with(
            project.path(),
            store.path(),
            &reports.path().join("build.json"),
            &settings,
        )
        .0;
        assert_eq!(compiled_incrementally(&stats), 0, "{settings:?}: {stats}");
    }
}

/// A binary crate that prints `FINGERPRINT`, which its build script sets with
/// `cargo:rustc-env` from `fingerprint.txt`. `extra` is one more statement for
/// the build script.
fn write_fingerprinted_project(directory: &Path, extra: &str) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fingerprinted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        format!(
            "fn main() {{\n    println!(\"cargo:rerun-if-changed=fingerprint.txt\");\n    \
             {extra}\n    \
             let value = std::fs::read_to_string(\"fingerprint.txt\").unwrap();\n    \
             println!(\"cargo:rustc-env=FINGERPRINT={{}}\", value.trim());\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        directory.join("src/main.rs"),
        "fn main() {\n    println!(\"{}\", env!(\"FINGERPRINT\"));\n}\n",
    )
    .unwrap();
    std::fs::write(directory.join("fingerprint.txt"), "0\n").unwrap();
    generate_lockfile(directory);
}

/// The lookup a changed environment value gets first can have nothing to look
/// up: no prediction survives to key the compilation. The change still counts
/// as an edit, and the active crate keeps private state.
#[test]
fn a_changed_environment_value_keeps_private_state_without_a_prediction() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_fingerprinted_project(project.path(), "");
    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=2 {
        std::fs::write(
            project.path().join("fingerprint.txt"),
            format!("{revision}\n"),
        )
        .unwrap();
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
        );
    }

    // The churn records stay; the predictions go, including any that finished
    // dependency flights left behind.
    std::fs::remove_dir_all(store.path().join("actions/task-manifests/v1")).unwrap();
    let flights = find_files(store.path(), |path| {
        path.extension()
            .is_some_and(|extension| extension == "prediction")
    });
    for flight in flights {
        std::fs::remove_file(flight).unwrap();
    }
    std::fs::write(project.path().join("fingerprint.txt"), "3\n").unwrap();
    let (stats, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("3.json"),
        &[],
    );
    assert!(
        compiled_incrementally(&stats) > 0,
        "the change should have kept private state: {stats}\n{stderr}"
    );
    let binary = project.path().join(format!(
        "target/debug/fingerprinted{}",
        std::env::consts::EXE_SUFFIX
    ));
    let run = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "3\n");
}

/// A build script that hands its crate a value through `cargo:rustc-env`
/// changes what the crate compiles whenever the value changes, as an edit to
/// its sources would. The crate keeps its private incremental state across
/// such a change instead of compiling from scratch, and a value the cache
/// already holds restores.
#[test]
fn a_changed_build_script_environment_value_counts_as_an_edit() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_fingerprinted_project(project.path(), "");

    let cold = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert_eq!(compiled_incrementally(&cold), 0, "{cold}");

    let binary = project.path().join(format!(
        "target/debug/fingerprinted{}",
        std::env::consts::EXE_SUFFIX
    ));
    for revision in 1..=2 {
        std::fs::write(
            project.path().join("fingerprint.txt"),
            format!("{revision}\n"),
        )
        .unwrap();
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
            &[],
        );
        assert!(
            compiled_incrementally(&stats) > 0,
            "revision {revision} should have kept private state: {stats}\n{stderr}"
        );
        assert!(
            !stderr.contains("incremental state was not reused"),
            "revision {revision}: {stderr}"
        );
        let run = Command::new(&binary).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            format!("{revision}\n")
        );
    }

    // Back to the value the cold build published: the crate is active, but a
    // changed value is still looked up, and this one restores.
    std::fs::write(project.path().join("fingerprint.txt"), "0\n").unwrap();
    let (returned, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("returned.json"),
        &[],
    );
    assert_eq!(compiled_incrementally(&returned), 0, "{returned}\n{stderr}");
    assert!(
        returned["compiler"]
            .as_object()
            .is_none_or(|compiled| compiled.is_empty()),
        "{returned}\n{stderr}"
    );
    let run = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "0\n");
}

#[test]
fn learned_incremental_skips_local_thin_lto_and_keeps_safe_profiles() {
    // rustc 1.100 builds each session from scratch, which lifts the refusal at
    // opt-level 1 only.
    let fresh_sessions = host_rustc_builds_sessions_from_scratch();
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();

    for (label, level, extra, expected) in [
        ("dev0", "0", "", true),
        ("dev1", "1", "", fresh_sessions),
        ("dev1off", "1", "lto = \"off\"\n", true),
        ("dev1cgu", "1", "codegen-units = 1\n", true),
    ] {
        let project = tempfile::tempdir().unwrap();
        write_named_project(project.path(), label);
        std::fs::write(
            project.path().join("Cargo.toml"),
            format!(
                "[package]\nname = \"{label}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\nopt-level = {level}\n{extra}"
            ),
        )
        .unwrap();
        generate_lockfile(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{label}-cold.json")),
            &[("MBX_LEARNED_INCREMENTAL", "1")],
        );
        std::fs::write(
            project.path().join("src/lib.rs"),
            "pub fn double(value: u32) -> u32 { value * 2 + 1 }\n",
        )
        .unwrap();
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{label}-edit.json")),
            &[("MBX_LEARNED_INCREMENTAL", "1")],
        );
        assert_eq!(
            compiled_incrementally(&stats) > 0,
            expected,
            "{stats}\n{stderr}"
        );
    }

    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    // The churn identity includes rustc's profile arguments. Seed and edit
    // under the same release-derived profile so this tests the hot-unit gate.
    let manifest = project.path().join("Cargo.toml");
    let mut manifest_contents = std::fs::read_to_string(&manifest).unwrap();
    manifest_contents
        .push_str("\n[profile.measure]\ninherits = \"release\"\nopt-level = 3\nlto = false\n");
    std::fs::write(&manifest, manifest_contents).unwrap();
    generate_lockfile(project.path());
    cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("release-cold.json"),
        &["build", "--profile", "measure", "--offline"],
        &[("MBX_LEARNED_INCREMENTAL", "1")],
    );
    std::fs::write(
        project.path().join("src/lib.rs"),
        "pub fn double(value: u32) -> u32 { value * 2 + 1 }\n",
    )
    .unwrap();
    let (stats, stderr) = cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("release-edit.json"),
        &["build", "--profile", "measure", "--offline"],
        &[("MBX_LEARNED_INCREMENTAL", "1")],
    );
    assert_eq!(compiled_incrementally(&stats), 0, "{stats}\n{stderr}");
}

#[test]
fn eager_incremental_skips_optimized_compiles() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[profile.dev]\nopt-level = 3\n",
    )
    .unwrap();
    generate_lockfile(project.path());
    let (stats, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("eager-optimized.json"),
        &[("MBX_EAGER_INCREMENTAL", "1")],
    );
    assert_eq!(compiled_incrementally(&stats), 0, "{stats}\n{stderr}");
}

#[test]
fn response_file_profiles_follow_incremental_safety_gates() {
    let fresh_sessions = host_rustc_builds_sessions_from_scratch();
    for (mode, level, expected) in [
        ("MBX_LEARNED_INCREMENTAL", "0", true),
        ("MBX_LEARNED_INCREMENTAL", "1", fresh_sessions),
        ("MBX_LEARNED_INCREMENTAL", "3", false),
        ("MBX_EAGER_INCREMENTAL", "0", true),
        ("MBX_EAGER_INCREMENTAL", "1", fresh_sessions),
        ("MBX_EAGER_INCREMENTAL", "3", false),
    ] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        generate_lockfile(project.path());
        let response = project.path().join("profile.rsp");
        std::fs::write(&response, format!("-Copt-level={level}\n")).unwrap();
        let flags = format!("@{}", response.display());
        let environment = [(mode, "1"), ("RUSTFLAGS", flags.as_str())];
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &environment,
        );
        std::fs::write(
            project.path().join("src/lib.rs"),
            "pub fn double(value: u32) -> u32 { value * 2 + 1 }\n",
        )
        .unwrap();
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join("edit.json"),
            &environment,
        );
        assert_eq!(
            compiled_incrementally(&stats) > 0,
            expected,
            "{mode} opt{level}: {stats}\n{stderr}"
        );
    }
}

/// Deleting a source file is an edit. The last compilation's dep-info still
/// names the file, and the crate keeps its private incremental state rather
/// than failing to read it.
#[test]
fn a_deleted_source_file_counts_as_an_edit() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let directory = project.path();
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"pruned\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/main.rs"),
        "mod color;\nmod other;\n\nfn main() {\n    println!(\"{} {}\", color::value(), other::value());\n}\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/color.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    generate_lockfile(directory);

    for revision in 0..=2 {
        std::fs::write(
            directory.join("src/other.rs"),
            format!("pub fn value() -> u32 {{ {revision} }}\n"),
        )
        .unwrap();
        build(
            directory,
            store.path(),
            &reports.path().join(format!("{revision}.json")),
        );
    }

    std::fs::remove_file(directory.join("src/color.rs")).unwrap();
    std::fs::write(
        directory.join("src/main.rs"),
        "mod other;\n\nfn main() {\n    println!(\"{}\", other::value());\n}\n",
    )
    .unwrap();
    let (stats, stderr) = build_with(
        directory,
        store.path(),
        &reports.path().join("deleted.json"),
        &[],
    );
    assert!(
        compiled_incrementally(&stats) > 0,
        "the deletion should have kept private state: {stats}\n{stderr}"
    );
    assert!(!stderr.contains("mbx[warning]"), "{stderr}");
    let binary = directory.join(format!(
        "target/debug/pruned{}",
        std::env::consts::EXE_SUFFIX
    ));
    let run = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "2\n");

    // A module added in one build and moved in the next: the record of the
    // first describes the crate without the module, and the move must not
    // read as a return to it.
    std::fs::write(
        directory.join("src/main.rs"),
        "mod added;\nmod other;\n\nfn main() {\n    println!(\"{} {}\", added::value(), other::value());\n}\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/added.rs"),
        "pub fn value() -> u32 { 3 }\n",
    )
    .unwrap();
    build(directory, store.path(), &reports.path().join("added.json"));
    std::fs::create_dir_all(directory.join("src/added")).unwrap();
    std::fs::rename(
        directory.join("src/added.rs"),
        directory.join("src/added/mod.rs"),
    )
    .unwrap();
    let (stats, stderr) = build_with(
        directory,
        store.path(),
        &reports.path().join("moved.json"),
        &[],
    );
    assert!(
        compiled_incrementally(&stats) > 0,
        "the move should have kept private state: {stats}\n{stderr}"
    );
    assert!(!stderr.contains("mbx[warning]"), "{stderr}");
    let run = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "3 2\n");
}

/// A workspace crate somebody is editing misses on every build no matter what
/// the cache does. On its first edit, it gets its own incremental
/// state -- which never reaches the store, because it describes one checkout's
/// edit history rather than its source.
#[test]
fn a_workspace_crate_is_incremental_on_its_first_edit_and_mbx_clean_resets_it() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let cold = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert_eq!(
        compiled_incrementally(&cold),
        0,
        "a cold build should populate the shared cache: {cold}"
    );

    edit_project(project.path(), 1);
    let stats = build(
        project.path(),
        store.path(),
        &reports.path().join("edit-1.json"),
    );

    assert!(
        compiled_incrementally(&stats) > 0,
        "the edited crate should have compiled incrementally by now: {stats}"
    );
    assert!(
        learned_sessions(store.path()) > 0,
        "it should have left incremental state behind: {stats}"
    );
    assert_eq!(
        stats["stored_bytes"].as_u64(),
        Some(0),
        "an incremental artifact must never be published: {stats}"
    );

    let cleaned = mbx_command()
        .current_dir(project.path())
        .arg("clean")
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx clean should run");
    assert!(
        cleaned.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&cleaned.stderr)
    );

    edit_project(project.path(), 2);
    let after_clean = build(
        project.path(),
        store.path(),
        &reports.path().join("edit-after-clean.json"),
    );
    assert_eq!(
        compiled_incrementally(&after_clean),
        0,
        "mbx clean should remove learned incremental state: {after_clean}"
    );
}

/// The finished rustc sessions of one checkout's learned units:
/// `<state>/blake3/<unit>/<crate>/s-...`, without those still being written.
fn finished_learned_sessions(state: &Path) -> Vec<PathBuf> {
    let listing = |directory: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect()
    };
    listing(&state.join("blake3"))
        .iter()
        .flat_map(|unit| listing(unit))
        .flat_map(|krate| listing(&krate))
        .filter(|session| {
            file_name_is(session, |name| {
                name.starts_with("s-") && !name.ends_with("-working")
            })
        })
        .collect()
}

/// A checkout a build is using keeps its learned units, but under budget
/// pressure its cold rustc sessions go, and its next edit still builds.
#[test]
fn gc_evicts_cold_sessions_from_a_live_checkout_and_the_next_edit_builds() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=2 {
        edit_project(project.path(), revision);
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
        );
    }
    let state = incremental_checkout(store.path(), project.path());
    assert!(
        !finished_learned_sessions(&state).is_empty(),
        "the edits should have left sessions behind"
    );
    // Age the sessions past the collector's start grace and the hot floor.
    let mut pending = vec![store.path().join("incremental")];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
            filetime_compat::set_file_mtime(entry.path(), filetime::FileTime::from_unix_time(1, 0))
                .unwrap();
        }
    }
    // Hold the checkout's lease, as a running build does.
    let locks = store
        .path()
        .join("incremental/.locks")
        .join(state.file_name().unwrap());
    std::fs::create_dir_all(&locks).unwrap();
    let lease = std::fs::File::create(locks.join("test.lease")).unwrap();
    lease.try_lock().unwrap();

    let collected = mbx_command()
        .args(["gc", "--max-size", "20GiB"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_INCREMENTAL_MAX_SIZE", "0B")
        .env("MBX_GC_MIN_FREE_SIZE", "0B")
        .output()
        .unwrap();
    assert!(collected.status.success(), "{collected:?}");
    let stdout = String::from_utf8_lossy(&collected.stdout);
    assert!(
        stdout.contains("learned incremental units in live checkouts"),
        "{stdout}"
    );
    assert!(finished_learned_sessions(&state).is_empty(), "{stdout}");
    assert!(
        std::fs::read_dir(state.join("blake3"))
            .unwrap()
            .flatten()
            .any(|unit| unit.file_type().is_ok_and(|kind| kind.is_dir())),
        "a live checkout keeps its unit directories"
    );
    drop(lease);

    edit_project(project.path(), 3);
    build(
        project.path(),
        store.path(),
        &reports.path().join("after-gc.json"),
    );
}

/// A native search directory the cache cannot describe, such as a system library
/// directory whose symlinks lead into other trees, makes a compilation
/// uncacheable. It says nothing about whether the crate's sources are being
/// edited, so the edit still has to switch the crate to private incremental state.
#[cfg(unix)]
fn assert_incremental_on_first_edit_despite_native_dir(prepare: impl FnOnce(&Path, &Path)) {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    write_project(project.path());
    prepare(native.path(), elsewhere.path());
    std::fs::write(
        project.path().join("build.rs"),
        format!(
            "fn main() {{\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    println!(\"cargo:rustc-link-search=native={}\");\n}}\n",
            native.path().display()
        ),
    )
    .unwrap();

    let cold = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert_eq!(
        compiled_incrementally(&cold),
        0,
        "a first build has nothing to be incremental on: {cold}"
    );

    edit_project(project.path(), 1);
    let stats = build(
        project.path(),
        store.path(),
        &reports.path().join("edit-1.json"),
    );

    assert!(
        compiled_incrementally(&stats) > 0,
        "the edited crate should have compiled incrementally despite its search path: {stats}"
    );
    assert!(
        learned_sessions(store.path()) > 0,
        "it should have left incremental state behind: {stats}"
    );
    assert_eq!(
        stats["stored_bytes"].as_u64(),
        Some(0),
        "an incremental artifact must never be published: {stats}"
    );
}

#[cfg(unix)]
#[test]
fn native_directory_ignores_subdirectories_and_rehashes_versioned_symlinks() {
    use std::os::unix::fs::symlink;
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let env_root = tempfile::tempdir().unwrap();
    let native = env_root.path().join("lib");
    let share = env_root.path().join("share/terminfo");
    let target = project.path().join("target");
    write_project(project.path());
    std::fs::create_dir_all(&native).unwrap();
    std::fs::create_dir_all(&share).unwrap();
    std::fs::create_dir_all(native.join("clang/19/include")).unwrap();
    std::fs::write(share.join("xterm"), "terminfo").unwrap();
    std::fs::write(env_root.path().join("omp.h"), "// omp").unwrap();
    // Directory symlinks pointing outside `lib/` and subdirectories with
    // external symlinks (as in pixi/conda environments) are ignored.
    symlink("../share/terminfo", native.join("terminfo")).unwrap();
    symlink("../../../omp.h", native.join("clang/19/include/omp.h")).unwrap();
    std::fs::write(native.join("libwidget.so.1"), "first").unwrap();
    std::fs::write(native.join("libwidget.so.2"), "second").unwrap();
    let alias = native.join("libwidget.so");
    symlink("libwidget.so.1", &alias).unwrap();
    std::fs::write(
        project.path().join("build.rs"),
        format!(
            "fn main() {{ println!(\"cargo:rerun-if-changed=build.rs\"); println!(\"cargo:rustc-link-search=native={}\"); }}\n",
            native.display()
        ),
    )
    .unwrap();
    let check = |label: &str| {
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{label}.json")),
            &["check", "--offline", "--locked"],
            &[
                ("CARGO_TARGET_DIR", target.to_str().unwrap()),
                ("CI", "true"),
            ],
        )
        .0
    };
    check("cold");
    for change in ["warm", "subdir", "library", "retarget", "remove", "return"] {
        std::fs::remove_dir_all(&target).unwrap();
        match change {
            "subdir" => std::fs::write(share.join("xterm"), "updated-terminfo").unwrap(),
            "library" => std::fs::write(native.join("libwidget.so.1"), "other").unwrap(),
            "retarget" => {
                std::fs::remove_file(&alias).unwrap();
                symlink("libwidget.so.2", &alias).unwrap();
            }
            "remove" => std::fs::remove_file(&alias).unwrap(),
            "return" => symlink("libwidget.so.2", &alias).unwrap(),
            _ => {}
        }
        let stats = check(change);
        assert_eq!(stats["unconsulted"].as_u64(), Some(0), "{change}: {stats}");
        if matches!(change, "warm" | "subdir" | "return") {
            assert!(stats["hits"].as_u64().unwrap() > 0, "{change}: {stats}");
            assert_eq!(stats["misses"].as_u64(), Some(0), "{change}: {stats}");
        } else {
            assert!(stats["misses"].as_u64().unwrap() > 0, "{change}: {stats}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_crate_with_an_unshareable_native_search_path_is_incremental_on_its_first_edit() {
    assert_incremental_on_first_edit_despite_native_dir(|native, elsewhere| {
        std::fs::write(elsewhere.join("libextra.so.1"), b"not a library").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("libextra.so.1"), native.join("libextra.so"))
            .unwrap();
    });
}

/// rustc never reads a link it is not asked to resolve, so a dangling one in the
/// search directory does not fail the build. It only keeps the directory from
/// being scanned.
#[cfg(unix)]
#[test]
fn a_dangling_link_in_a_native_search_path_does_not_stop_the_first_edit_going_incremental() {
    assert_incremental_on_first_edit_despite_native_dir(|native, elsewhere| {
        std::os::unix::fs::symlink(elsewhere.join("missing"), native.join("libgone.so")).unwrap();
    });
}

/// An uncacheable crate whose build script hands it a changed value through
/// `cargo:rustc-env` counts as edited too, and keeps private state.
#[cfg(unix)]
#[test]
fn a_crate_with_an_unshareable_native_search_path_keeps_state_across_environment_changes() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let native = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("libextra.so.1"), b"not a library").unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path().join("libextra.so.1"),
        native.path().join("libextra.so"),
    )
    .unwrap();
    write_fingerprinted_project(
        project.path(),
        &format!(
            "println!(\"cargo:rustc-link-search=native={}\");",
            native.path().display()
        ),
    );

    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=2 {
        std::fs::write(
            project.path().join("fingerprint.txt"),
            format!("{revision}\n"),
        )
        .unwrap();
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
            &[],
        );
        assert!(
            compiled_incrementally(&stats) > 0,
            "revision {revision} should have kept private state: {stats}\n{stderr}"
        );
    }
}

/// The same evidence that turns it on turns it off: once the content stops
/// moving, the unit compiles normally again and rejoins the shared cache.
#[test]
fn a_settled_crate_publishes_again() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=4 {
        edit_project(project.path(), revision);
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
        );
    }

    // Same content as the last build, so the key it recorded is the key this
    // compilation has: the churn is over.
    wipe_target(project.path());
    let settled = build(
        project.path(),
        store.path(),
        &reports.path().join("settled.json"),
    );
    assert_eq!(
        compiled_incrementally(&settled),
        0,
        "unchanged content should compile normally: {settled}"
    );
    assert!(
        settled["stored_bytes"].as_u64().unwrap_or(0) > 0,
        "and it should be published: {settled}"
    );

    wipe_target(project.path());
    let warm = build(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
    );
    assert!(
        warm["hits"].as_u64().unwrap_or(0) > 0,
        "so a later build can restore it: {warm}"
    );
}

#[test]
fn returning_to_cached_content_restores_instead_of_compiling_incrementally() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let run = |revision: u32| {
        edit_project(project.path(), revision);
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
        )
    };

    run(0);
    for revision in [1, 2] {
        run(revision);
    }
    let edited = run(3);
    assert!(
        compiled_incrementally(&edited) > 0,
        "new content still compiles incrementally: {edited}"
    );

    // Revision 0 is in the shared cache; a revert or branch switch back to it
    // should restore it rather than recompile with private state.
    let reverted = run(0);
    assert_eq!(
        compiled_incrementally(&reverted),
        0,
        "cached content should not compile incrementally: {reverted}"
    );
    assert!(
        reverted["hits"].as_u64().unwrap_or(0) > 0,
        "and should come from the cache: {reverted}"
    );
}

#[test]
fn returning_to_cached_content_restores_dependents_too() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    let run = |revision: u32| {
        std::fs::write(
            project.path().join("base/src/lib.rs"),
            format!("pub fn value() -> u32 {{ {revision} }}\n"),
        )
        .unwrap();
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
        )
    };

    run(0);
    for revision in 1..=3 {
        run(revision);
    }
    let reverted = run(0);
    assert_eq!(
        compiled_incrementally(&reverted),
        0,
        "neither the edited crate nor the crate linking it should compile incrementally: {reverted}"
    );
    assert!(
        reverted["hits"].as_u64().unwrap_or(0) >= 2,
        "both crates should come from the cache: {reverted}"
    );
}

/// The incremental state of the last build still holds the metadata of the
/// content being returned to, and rustc links that file into place with its old
/// time. Cargo then took `above`, restored from the cache in between, for newer
/// than the `base` it has to be rebuilt against.
#[test]
fn a_dependent_restored_before_a_package_build_is_rebuilt_after_it() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());
    std::fs::write(
        project.path().join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled()); }\n",
    )
    .unwrap();
    let edit = |value: u32| {
        std::fs::write(
            project.path().join("base/src/lib.rs"),
            format!("pub fn value() -> u32 {{ {value} }}\n"),
        )
        .unwrap();
    };
    let run = |name: &str, arguments: &[&str]| {
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{name}.json")),
            arguments,
            &[],
        )
        .0
    };

    edit(1);
    run("first", &["build", "--offline"]);
    edit(7);
    run("edited", &["build", "--offline"]);
    edit(1);
    let restored = run("restored", &["build", "--offline"]);
    assert!(
        restored["hits"].as_u64().unwrap_or(0) >= 2,
        "both libraries should come from the cache: {restored}"
    );
    edit(7);
    let package = run("package", &["build", "--offline", "-p", "base"]);
    assert!(
        compiled_incrementally(&package) > 0,
        "base should compile from its earlier state: {package}"
    );
    run("last", &["build", "--offline"]);

    let program = project
        .path()
        .join("target/debug")
        .join(format!("above{}", std::env::consts::EXE_SUFFIX));
    let output = Command::new(program).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "14");
}

/// A compilation that failed left nothing behind to compare against, so the
/// retry that follows -- with nothing edited in between -- must not read as a
/// crate that had settled and drop it back to compiling from scratch.
#[test]
fn a_failed_build_does_not_cost_the_streak() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=3 {
        edit_project(project.path(), revision);
        build(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
        );
    }

    // Break it, then retry the same broken source twice over.
    std::fs::write(project.path().join("src/lib.rs"), "fn broken( {\n").unwrap();
    for attempt in 0..2 {
        let failed = mbx_command()
            .current_dir(project.path())
            .args(["build", "--offline"])
            .env("MBX_CACHE_DIR", store.path())
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("MBX_INCREMENTAL")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .output()
            .expect("mbx should run");
        assert!(!failed.status.success(), "attempt {attempt} should fail");
    }

    // One more real edit is all it should take to go hot.
    edit_project(project.path(), 4);
    let stats = build(
        project.path(),
        store.path(),
        &reports.path().join("recovered.json"),
    );

    assert!(
        compiled_incrementally(&stats) > 0,
        "the failures should not have reset what the edits established: {stats}"
    );
}

/// A fresh runner has no incremental state to reuse, so the trade is all cost.
#[test]
fn churn_earns_nothing_in_ci() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let mut stats = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=4 {
        edit_project(project.path(), revision);
        stats = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
            &[("CI", "true")],
        )
        .0;
    }

    assert_eq!(
        compiled_incrementally(&stats),
        0,
        "CI should have compiled every edit normally: {stats}"
    );
}

/// A crate's action key hashes the artifacts it links against. Once the crate
/// below it has taken private incremental state, no other checkout can hold
/// that artifact, so publishing the crate above would pay for a full
/// compilation and store a result nothing can restore. It takes private state
/// too, and the whole cone publishes again once the edited crate settles.
#[test]
fn editing_one_crate_takes_its_dependents_private_too() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());

    let mut stats = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=5 {
        std::fs::write(
            project.path().join("base/src/lib.rs"),
            format!("pub fn value() -> u32 {{ {revision} }}\n"),
        )
        .unwrap();
        stats = build(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
        );
    }

    assert_eq!(
        compiled_incrementally(&stats),
        2,
        "the edited crate and the crate linking it should both compile incrementally: {stats}"
    );
    assert_eq!(
        stats["stored_bytes"].as_u64(),
        Some(0),
        "a result keyed on a private artifact cannot be restored anywhere, so nothing should publish: {stats}"
    );
    assert_eq!(
        stats["lookups"].as_u64(),
        Some(1),
        "the edited crate looks up once, in case the cache holds its content, and the crate linking its private artifact cannot hit a shared action, so it looks up nothing: {stats}"
    );

    // Unchanged sources after a wiped target are not churn, above or below:
    // the edited crate republishes, and the crate above it, now linking a
    // published artifact, publishes again too.
    let cleaned = mbx_command()
        .current_dir(project.path())
        .arg("clean")
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx clean should run");
    assert!(
        cleaned.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    let settled = build(
        project.path(),
        store.path(),
        &reports.path().join("settled.json"),
    );
    assert_eq!(
        compiled_incrementally(&settled),
        0,
        "settled sources should compile normally again: {settled}"
    );
    assert!(
        settled["stored_bytes"].as_u64().unwrap_or(0) > 0,
        "a settled cone should publish again: {settled}"
    );
}

#[test]
fn a_staticlib_above_the_incremental_backstop_leaves_existing_sessions_alone() {
    fn sessions(root: &Path) -> Vec<PathBuf> {
        let mut pending = vec![root.to_path_buf()];
        let mut sessions = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    if entry.file_name().to_string_lossy().starts_with("s-") {
                        sessions.push(entry.path());
                    } else {
                        pending.push(entry.path());
                    }
                }
            }
        }
        sessions.sort();
        sessions
    }
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let manifest = project.path().join("Cargo.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[lib]\ncrate-type = [\"staticlib\", \"rlib\"]\n");
    std::fs::write(&manifest, text).unwrap();
    generate_lockfile(project.path());
    let environment = [("MBX_GC_INCREMENTAL_MAX_SIZE", "0B"), ("MBX_GC_AUTO", "0")];
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &environment,
    );
    let before = sessions(&store.path().join("incremental"));
    assert_eq!(before.len(), 1);
    edit_project(project.path(), 1);
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("edit.json"),
        &environment,
    );
    assert_eq!(
        sessions(&store.path().join("incremental")),
        before,
        "an oversized staticlib must compile without creating another incremental session"
    );
}

/// The incremental state source of every bypassed compilation that kept
/// private state, across the store's session streams in the order recorded.
fn bypassed_incremental_states(store: &Path) -> Vec<(String, Option<String>)> {
    incremental_states(store, |outcome| outcome == "bypass")
}

/// The same for every compilation whose outcome `counts`.
fn incremental_states(
    store: &Path,
    counts: impl Fn(&str) -> bool,
) -> Vec<(String, Option<String>)> {
    let mut streams: Vec<_> = std::fs::read_dir(store.join("actions/sessions/v1"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    streams.sort();
    let mut states = Vec::new();
    for stream in streams {
        for line in std::fs::read_to_string(stream).unwrap().lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event["type"] == "action"
                && event["outcome"]["kind"].as_str().is_some_and(&counts)
                && (event["incremental"] == true || event["incremental_state"].is_object())
            {
                let state = &event["incremental_state"];
                states.push((
                    state["source"].as_str().unwrap_or("missing").to_string(),
                    state["reason"].as_str().map(str::to_string),
                ));
            }
        }
    }
    states
}

/// A compiler that leaves damaged incremental state behind while `damage`
/// names a file pattern, and logs each compilation of the fixture.
///
/// It also crashes on a query cache it cut short, as rustc 1.100 does. Older
/// ones, 1.94 among them, warn and go on, which leaves nothing to test.
///
/// While `edit` exists, it finishes the fixture, adds that text to the source
/// that `edited` names and crashes, once.
#[cfg(unix)]
struct DamagingRustc {
    directory: tempfile::TempDir,
}

#[cfg(unix)]
impl DamagingRustc {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let wrapper = directory.path().join("rustc");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
here=$(dirname "$0")
case " $* " in *" --crate-name fixture "*) echo compiled >> "$here/log";; esac
for argument in "$@"; do
  case "$argument" in *incremental=*)
    find "${argument#*incremental=}" -type f -name query-cache.bin 2>/dev/null | while read -r file; do
      if [ -e "$here/half" ] && cmp -s "$file" "$here/half"; then
        echo "thread 'rustc' panicked: failed to load disk-cache" >&2
        exit 101
      fi
    done || exit 101;;
  esac
done
"$TEST_REAL_RUSTC" "$@"
status=$?
case " $* " in *" --crate-name fixture "*)
  if [ -e "$here/edit" ]; then
    cat "$here/edit" >> "$(cat "$here/edited")"
    rm "$here/edit"
    echo "thread 'rustc' panicked: late" >&2
    exit 101
  fi;;
esac
if [ -e "$here/damage" ] && [ "$status" -eq 0 ]; then
  for argument in "$@"; do
    case "$argument" in *incremental=*)
      find "${argument#*incremental=}" -type f -name "$(cat "$here/damage")" | while read -r file; do
        size=$(wc -c < "$file")
        head -c $((size / 2)) "$file" > "$here/half"
        rm -f "$file"
        cp "$here/half" "$file"
        echo damaged >> "$here/log"
      done;;
    esac
  done
fi
exit "$status"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { directory }
    }

    /// Build as a new machine that has only what the cache carries, and return
    /// what the build printed and what the compiler did.
    fn build_on_a_new_machine(
        &self,
        project: &Path,
        store: &Path,
        damage: Option<&str>,
    ) -> (Output, Vec<String>) {
        let here = self.directory.path();
        let _ = std::fs::remove_dir_all(project.join("target"));
        for private in ["incremental", "targets"] {
            let _ = std::fs::remove_dir_all(store.join(private));
        }
        let _ = std::fs::remove_file(here.join("log"));
        let _ = std::fs::remove_file(here.join("damage"));
        if let Some(damage) = damage {
            std::fs::write(here.join("damage"), damage).unwrap();
        }
        let output = isolated_cargo_command(
            mbx_command(),
            project,
            store,
            &here.join("report.json"),
            &["build", "--offline"],
            &[("MBX_SHARED_INCREMENTAL", "1"), ("MBX_TARGET_VIEWS", "0")],
        )
        .env("RUSTC", here.join("rustc"))
        .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
        .output()
        .unwrap();
        let log = std::fs::read_to_string(here.join("log")).unwrap_or_default();
        (output, log.lines().map(str::to_string).collect())
    }
}

#[cfg(unix)]
const DISCARDED_FAILING_STATE: &str = "rustc failed with the incremental state of some units";

/// One damaged state in a shared cache would otherwise fail the first build
/// after an edit on every new machine, and each retry there.
#[cfg(unix)]
#[test]
fn damaged_shared_state_is_replaced_instead_of_failing_each_build() {
    for (damage, main) in [("query-cache.bin", false), ("*.o", false), ("*.o", true)] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let rustc = DamagingRustc::new();
        let root = project.path();
        write_project(root);
        std::fs::remove_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let mut entry = String::new();
        let mut calls = String::new();
        for name in ["one", "two", "three"] {
            std::fs::write(
                root.join(format!("src/{name}.rs")),
                "pub fn upper(text: &str) -> String { text.to_uppercase() }\n",
            )
            .unwrap();
            entry.push_str(&format!("pub mod {name};\n"));
            calls.push_str(&format!("print!(\"{{}}\", {name}::upper(\"x\"));"));
        }
        let source = if main {
            entry.push_str(&format!("fn main() {{ {calls} }}\n"));
            "src/main.rs"
        } else {
            "src/lib.rs"
        };
        std::fs::write(root.join(source), entry).unwrap();
        let edit = |number: u32| {
            let path = root.join("src/one.rs");
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&format!("pub fn added{number}() -> u32 {{ {number} }}\n"));
            std::fs::write(path, text).unwrap();
        };
        let printed = |output: &Output| String::from_utf8_lossy(&output.stderr).into_owned();

        let (output, log) = rustc.build_on_a_new_machine(root, store.path(), Some(damage));
        assert!(output.status.success(), "{}", printed(&output));
        assert!(
            log.iter().any(|line| line == "damaged"),
            "{damage}: {log:?}"
        );

        edit(1);
        let (output, log) = rustc.build_on_a_new_machine(root, store.path(), None);
        let stderr = printed(&output);
        assert!(output.status.success(), "{damage} main={main}: {stderr}");
        assert_eq!(log, ["compiled", "compiled"], "{damage} main={main}");
        assert_eq!(
            stderr.matches(DISCARDED_FAILING_STATE).count(),
            1,
            "{damage} main={main}: {stderr}"
        );
        assert!(!stderr.contains("panicked"), "{stderr}");
        if main {
            let run = Command::new(root.join("target/debug/fixture"))
                .output()
                .unwrap();
            assert_eq!(run.stdout, b"XXX");
        }

        // The state published with that build is good, so nothing is retried.
        edit(2);
        let (output, log) = rustc.build_on_a_new_machine(root, store.path(), None);
        let stderr = printed(&output);
        assert!(output.status.success(), "{damage} main={main}: {stderr}");
        assert_eq!(log, ["compiled"], "{damage} main={main}");
        assert!(!stderr.contains(DISCARDED_FAILING_STATE), "{stderr}");
        let states = incremental_states(store.path(), |_| true);
        for state in [
            ("cold".to_string(), Some("rustc-failed".to_string())),
            ("fetched".to_string(), None),
        ] {
            assert!(states.contains(&state), "{state:?}: {states:?}");
        }
    }
}

/// Cargo starts dependents as soon as it hears of a crate's metadata. A crash
/// after that must not end in a result compiled from a later edit.
#[cfg(unix)]
#[test]
fn an_edit_during_a_late_crash_discards_the_retried_result() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let rustc = DamagingRustc::new();
    let root = project.path();
    write_project(root);
    std::fs::write(root.join("src/child.rs"), "pub fn child() {}\n").unwrap();
    let append = |text: &str| {
        let path = root.join("src/lib.rs");
        let source = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, source + text).unwrap();
    };
    append("pub mod child;\n");
    let (output, _) = rustc.build_on_a_new_machine(root, store.path(), None);
    assert!(output.status.success());

    // Without an edit, the second attempt stands.
    append("pub fn first() {}\n");
    let edit = |edited: &str, text: &str| {
        std::fs::write(rustc.directory.path().join("edited"), edited).unwrap();
        std::fs::write(rustc.directory.path().join("edit"), text).unwrap();
    };
    edit("src/lib.rs", "");
    let (output, log) = rustc.build_on_a_new_machine(root, store.path(), None);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(log, ["compiled", "compiled"], "{stderr}");
    let states = incremental_states(store.path(), |_| true);
    let failed = ("cold".to_string(), Some("rustc-failed".to_string()));
    assert!(states.contains(&failed), "{states:?}");
    let report = std::fs::read(rustc.directory.path().join("report.json")).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&report).unwrap();
    assert_eq!(count(&report, "shared_state_restored_compilations"), 0);

    // Only the crate root is known before the first attempt, not its modules.
    for edited in ["src/lib.rs", "src/child.rs"] {
        let name = edited.trim_start_matches("src/").trim_end_matches(".rs");
        append(&format!("pub fn before_{name}() {{}}\n"));
        edit(edited, "pub fn during() {}\n");
        let (output, log) = rustc.build_on_a_new_machine(root, store.path(), None);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{edited}: {stderr}");
        assert_eq!(log, ["compiled", "compiled"], "{edited}: {stderr}");
        assert!(
            stderr.contains("compilation result was discarded"),
            "{edited}: {stderr}"
        );
        let (output, _) = rustc.build_on_a_new_machine(root, store.path(), None);
        assert!(output.status.success(), "{edited}");
    }
}

/// An error in the crate is reported at once and once, with the state kept.
#[cfg(unix)]
#[test]
fn a_compile_error_with_shared_state_is_not_compiled_twice() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let rustc = DamagingRustc::new();
    write_project(project.path());
    let (output, _) = rustc.build_on_a_new_machine(project.path(), store.path(), None);
    assert!(output.status.success());
    std::fs::write(
        project.path().join("src/lib.rs"),
        "pub fn double(value: u32) -> u32 { let _: u32 = \"text\"; value }\n",
    )
    .unwrap();
    let (output, log) = rustc.build_on_a_new_machine(project.path(), store.path(), None);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert_eq!(log, ["compiled"], "{stderr}");
    assert_eq!(stderr.matches("mismatched types").count(), 1, "{stderr}");
    assert!(!stderr.contains(DISCARDED_FAILING_STATE), "{stderr}");
}

#[test]
fn a_staticlib_the_cache_bypasses_still_compiles_incrementally() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    // Tauri's template lists `staticlib` beside `rlib`; the `staticlib` alone
    // makes mbx bypass the crate before any learned plan exists.
    let manifest = project.path().join("Cargo.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[lib]\ncrate-type = [\"staticlib\", \"rlib\"]\n");
    std::fs::write(&manifest, text).unwrap();
    generate_lockfile(project.path());

    let cold = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert_eq!(
        count(&cold, "hits") + count(&cold, "misses"),
        0,
        "the library is still bypassed, not cached: {cold}"
    );
    assert_eq!(
        learned_sessions(store.path()),
        1,
        "the bypassed library should keep incremental state from its first build"
    );

    edit_project(project.path(), 1);
    build(
        project.path(),
        store.path(),
        &reports.path().join("edit.json"),
    );
    assert_eq!(
        learned_sessions(store.path()),
        1,
        "an edit should reuse the library's state rather than start another"
    );
    // Each build's row says where that state came from. This path never
    // seeds, so the first build starts it empty and the edit reuses it.
    assert_eq!(
        bypassed_incremental_states(store.path()),
        [
            ("cold".to_string(), Some("no-earlier-state".to_string())),
            ("existing".to_string(), None),
        ]
    );

    // The opt-out is checked against a store of its own, where any state at
    // all would have to come from this build.
    let off = tempfile::tempdir().unwrap();
    build_with(
        project.path(),
        off.path(),
        &reports.path().join("off.json"),
        &[("MBX_LEARNED_INCREMENTAL", "0")],
    );
    assert_eq!(
        learned_sessions(off.path()),
        0,
        "learned_incremental = false should leave the bypassed library alone"
    );
}

/// Collect all of an idle checkout's incremental state for the size budget.
fn collect_idle_incremental_state(project: &Path, store: &Path) {
    // Past the collector's start grace but not expired, with no build using
    // the checkout.
    let aged = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60),
    );
    let mut pending = vec![store.join("incremental")];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
            filetime_compat::set_file_mtime(entry.path(), aged).unwrap();
        }
    }
    let collected = mbx_command()
        .args(["gc", "--max-size", "20GiB"])
        .env("MBX_CACHE_DIR", store)
        .env("MBX_GC_INCREMENTAL_MAX_SIZE", "0B")
        .env("MBX_GC_MIN_FREE_SIZE", "0B")
        .output()
        .unwrap();
    assert!(collected.status.success(), "{collected:?}");
    let state = incremental_checkout(store, project);
    assert!(
        finished_learned_sessions(&state).is_empty(),
        "{collected:?}"
    );
}

/// Build with sources that rustc rejects, at two stages.
fn fail_builds(project: &Path, store: &Path, report: &Path) {
    // rustc leaves nothing in the unit's directory when it stops at a syntax
    // error, and a crate's directory when it gets further.
    for broken in ["pub fn broken( {\n", "pub fn broken() -> u32 { \"\" }\n"] {
        std::fs::write(project.join("src/lib.rs"), broken).unwrap();
        let failed = isolated_cargo_command(
            mbx_command(),
            project,
            store,
            report,
            &["build", "--offline"],
            &[],
        )
        .output()
        .unwrap();
        assert!(!failed.status.success(), "{failed:?}");
    }
}

/// The session record tells state that was collected from state a failed
/// compile never left.
#[test]
fn an_empty_start_records_whether_state_was_collected_or_the_compile_failed() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    // A bypassed library keeps private state from its first build.
    let manifest = project.path().join("Cargo.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[lib]\ncrate-type = [\"staticlib\", \"rlib\"]\n");
    std::fs::write(&manifest, text).unwrap();
    generate_lockfile(project.path());
    let report = reports.path().join("report.json");
    build(project.path(), store.path(), &report);

    collect_idle_incremental_state(project.path(), store.path());
    fail_builds(project.path(), store.path(), &report);
    for revision in 1..=2 {
        edit_project(project.path(), revision);
        build(project.path(), store.path(), &report);
    }

    let cold = |reason: &str| ("cold".to_string(), Some(reason.to_string()));
    assert_eq!(
        bypassed_incremental_states(store.path()),
        [
            cold("no-earlier-state"),
            cold("collected-size"),
            cold("no-finished-session"),
            cold("no-finished-session"),
            ("existing".to_string(), None),
        ]
    );
}

/// The same for a crate the cache handles, whose first build is stored too.
#[test]
fn a_cached_crate_records_why_it_started_empty() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let report = reports.path().join("report.json");
    build(project.path(), store.path(), &report);
    collect_idle_incremental_state(project.path(), store.path());
    fail_builds(project.path(), store.path(), &report);
    for revision in 1..=2 {
        edit_project(project.path(), revision);
        build(project.path(), store.path(), &report);
    }

    let cold = |reason: &str| ("cold".to_string(), Some(reason.to_string()));
    assert_eq!(
        incremental_states(store.path(), |outcome| outcome != "bypass"),
        [
            cold("no-earlier-state"),
            cold("collected-size"),
            cold("no-finished-session"),
            cold("no-finished-session"),
            ("existing".to_string(), None),
        ]
    );
}

#[test]
fn a_bypassed_staticlib_keeps_its_state_under_eager_and_shared_reuse() {
    let reports = tempfile::tempdir().unwrap();
    // A project for each store: `target` points into the store that built it.
    let project = || {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        let manifest = project.path().join("Cargo.toml");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text.push_str("\n[lib]\ncrate-type = [\"staticlib\", \"rlib\"]\n");
        std::fs::write(&manifest, text).unwrap();
        generate_lockfile(project.path());
        project
    };

    for setting in ["MBX_EAGER_INCREMENTAL", "MBX_SHARED_INCREMENTAL"] {
        let project = project();
        let store = tempfile::tempdir().unwrap();
        for revision in 1..=2 {
            edit_project(project.path(), revision);
            build_with(
                project.path(),
                store.path(),
                &reports.path().join(format!("{setting}-{revision}.json")),
                &[(setting, "1")],
            );
        }
        assert_eq!(
            bypassed_incremental_states(store.path()),
            [
                ("cold".to_string(), Some("no-earlier-state".to_string())),
                ("existing".to_string(), None),
            ],
            "{setting}"
        );
    }

    // A CI runner sharing state starts without it, so keeping it buys nothing.
    let project = project();
    let ci = tempfile::tempdir().unwrap();
    build_with(
        project.path(),
        ci.path(),
        &reports.path().join("ci.json"),
        &[("CI", "true")],
    );
    assert_eq!(learned_sessions(ci.path()), 0);
}

#[test]
fn a_binary_whose_link_bypasses_still_compiles_incrementally() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let main = project.path().join("src/main.rs");
    std::fs::write(
        &main,
        "fn main() {\n    println!(\"{}\", fixture::double(1));\n}\n",
    )
    .unwrap();
    // `-C rpath` embeds this checkout's target directory in every native link,
    // on every platform, so the binary bypasses only because of its link.
    let settings = [("RUSTFLAGS", "-Crpath")];

    build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &settings,
    );
    std::fs::write(
        &main,
        "fn main() {\n    println!(\"{}\", fixture::double(2));\n}\n",
    )
    .unwrap();
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("edit.json"),
        &settings,
    );
    // The library is cached as usual; only the binary bypasses, and it keeps
    // the state its first build started.
    assert_eq!(
        bypassed_incremental_states(store.path()),
        [
            ("cold".to_string(), Some("no-earlier-state".to_string())),
            ("existing".to_string(), None),
        ]
    );
}

#[test]
fn learned_incremental_can_be_turned_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let mut stats = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    for revision in 1..=4 {
        edit_project(project.path(), revision);
        stats = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("edit-{revision}.json")),
            &[("MBX_LEARNED_INCREMENTAL", "0")],
        )
        .0;
    }

    assert_eq!(
        compiled_incrementally(&stats),
        0,
        "the setting should have kept every edit normal: {stats}"
    );
}

#[test]
fn restores_a_wiped_target_directory_from_the_store() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let cold = build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert!(
        cold["compiler"]["unconsulted"]["duration_ns"]
            .as_u64()
            .is_some_and(|duration| duration > 0),
        "the cold build should report time spent compiling: {cold}"
    );
    assert!(
        cold["slow_compilations"]
            .as_array()
            .is_some_and(|crates| !crates.is_empty()),
        "the cold build should identify its slowest uncached crates: {cold}"
    );
    assert_eq!(count(&cold, "hits"), 0, "a cold build cannot hit");
    assert!(
        count(&cold, "stored_bytes") > 0,
        "a cold build should publish its outputs: {cold}"
    );
    // A cold target directory leaves nothing to derive an action key from, so
    // these compilations run without the cache ever being consulted. Reported
    // apart from misses: counting them as zero of both says the cache was asked
    // and found nothing, which is not what happened.
    assert_eq!(
        count(&cold, "misses"),
        0,
        "a cold build looks nothing up, so it cannot miss: {cold}"
    );
    assert!(
        count(&cold, "unconsulted") > 0,
        "a cold build should report the compilations it had no key for: {cold}"
    );

    // Load-bearing, not cleanup: the wipe is what forces the warm build to
    // restore from the store. Left in place, cargo would find the cold build's
    // outputs and the test would pass without exercising the cache at all.
    wipe_target(project.path());

    let warm = build(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
    );
    assert!(
        count(&warm, "hits") > 0,
        "the rebuilt target directory should be restored: {warm}"
    );
    // A hit that never lands on disk is still a broken restore, so check the
    // artifact itself rather than trusting the counter.
    assert!(
        fixture_rlib_exists(&project.path().join("target/debug")),
        "the restored artifact should be materialized: {warm}"
    );
    assert_eq!(
        count(&warm, "compiler_invocations_avoided"),
        count(&warm, "hits")
    );
    assert!(
        count(&warm, "estimated_compiler_duration_avoided_ns") > 0,
        "a warm build should report the compiler time recorded by its cold build: {warm}"
    );
}

#[test]
fn restores_predictions_across_equivalent_cargo_commands() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    wipe_target(project.path());

    let warm = cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &["build", "--offline", "--workspace"],
        &[],
    )
    .0;

    assert!(
        count(&warm, "hits") > 0,
        "adding a Cargo selector should not discard learned predictions: {warm}"
    );
    assert_eq!(
        count(&warm, "unconsulted"),
        0,
        "equivalent compilations should all have predictions: {warm}"
    );
}

#[test]
fn failed_prediction_lookups_are_timed_as_misses() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );
    assert!(corrupt_action_results(store.path()) > 0);
    wipe_target(project.path());

    let rebuilt = build(
        project.path(),
        store.path(),
        &reports.path().join("rebuilt.json"),
    );

    assert!(count(&rebuilt, "lookups") > 0, "{rebuilt}");
    assert!(
        rebuilt["compiler"]["miss"]["invocations"]
            .as_u64()
            .is_some_and(|invocations| invocations > 0),
        "{rebuilt}"
    );
    assert_eq!(count(&rebuilt, "unconsulted"), 0, "{rebuilt}");
}

#[test]
fn a_second_checkout_starts_warm() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(first.path());
    write_project(second.path());

    build(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    let warm = build(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
    );

    assert!(
        count(&warm, "hits") > 0,
        "a checkout at another path should reuse the first build: {warm}"
    );

    edit_project(second.path(), 1);
    let edited = build(
        second.path(),
        store.path(),
        &reports.path().join("second-edit.json"),
    );
    assert!(
        compiled_incrementally(&edited) > 0,
        "a warm checkout should recognize its first edit immediately: {edited}"
    );
}

#[test]
fn a_release_marker_does_not_disable_the_cache() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(first.path());
    write_project(second.path());

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &[("MBX_RELEASE", "1")],
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &[("MBX_RELEASE", "1")],
    );

    assert!(
        count(&warm, "hits") > 0,
        "a release-marked build should still reuse cached output: {warm}"
    );
}

/// How a fixture's library uses its build script's output.
#[derive(Clone, Copy)]
enum Generated {
    /// A cfg only, so the compilation never reads `OUT_DIR`.
    Cfg,
    /// Includes the generated file. `OUT_DIR` becomes an input, but only rustc
    /// records the path, so `--remap-path-prefix` can take it back out.
    Include,
    /// Keeps `OUT_DIR` in a string constant. That lands in the artifact itself,
    /// where no remapping reaches it.
    Text,
    /// Includes generated code into which the build script wrote the
    /// checkout's own path. The generated sources differ per checkout, so
    /// nothing about them can be shared.
    Divergent,
    /// A crate that includes generated code, and a second crate depending on
    /// it. The first is keyed to its checkout; the second is what the remapping
    /// is for.
    Dependent,
}

/// Write a build-script fixture that leaves an observable execution count and
/// a nested output tree. The count is deliberately outside `OUT_DIR`, so a
/// restore cannot counterfeit an execution.
fn write_execution_cached_project(directory: &Path, declares_inputs: bool) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"execution-cache-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(directory.join("input.txt"), "first\n").unwrap();
    let declaration = if declares_inputs {
        "println!(\"cargo:rerun-if-changed=input.txt\");\n    println!(\"cargo:rerun-if-env-changed=EXECUTION_CACHE_MODE\");"
    } else {
        "println!(\"cargo:rustc-cfg=generated\");"
    };
    std::fs::write(
        directory.join("build.rs"),
        format!(
            "use std::{{env, fs, path::PathBuf}};\n\
             fn main() {{\n\
                 let count = PathBuf::from(\"target/runs\");\n\
                 let runs = fs::read_to_string(&count).ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0) + 1;\n\
                 fs::write(count, runs.to_string()).unwrap();\n\
                 let input = fs::read_to_string(\"input.txt\").unwrap();\n\
                 let out = PathBuf::from(env::var_os(\"OUT_DIR\").unwrap());\n\
                 fs::create_dir_all(out.join(\"nested\")).unwrap();\n\
                 fs::write(out.join(\"generated.rs\"), format!(\"pub const VALUE: &str = {{:?}};\\n\", input)).unwrap();\n\
                 fs::write(out.join(\"nested/header.h\"), input).unwrap();\n\
                 println!(\"cargo:rustc-env=MANIFEST_COPY={{}}\", env::var(\"CARGO_MANIFEST_DIR\").unwrap());\n\
                 {declaration}\n\
             }}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
         pub const MANIFEST_COPY: &str = env!(\"MANIFEST_COPY\");\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Write a portable binary with a build script whose execution is observable.
/// Unlike `write_execution_cached_project`, this fixture does not report an
/// absolute checkout path, so all three actions can restore in a fresh CI job.
fn write_exported_build_script_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"exported-build-script-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(directory.join("input.txt"), "first\n").unwrap();
    std::fs::write(
        directory.join("build.rs"),
        "use std::fs;\n\
         fn main() {\n\
             let runs = fs::read_to_string(\"target/runs\").ok().and_then(|runs| runs.parse::<u32>().ok()).unwrap_or(0) + 1;\n\
             fs::write(\"target/runs\", runs.to_string()).unwrap();\n\
             println!(\"cargo:rerun-if-changed=input.txt\");\n\
             println!(\"cargo:rustc-cfg=from_build_script\");\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/main.rs"),
        "fn main() { println!(\"{}\", cfg!(from_build_script)); }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Write a build script with a Rust build-dependency. Cargo compares the
/// build-script executable's mtime with that dependency when checking whether
/// the compilation is fresh.
fn write_build_dependent_script_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::create_dir_all(directory.join("helper/src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"build-dependent-script\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[build-dependencies]\nhelper = { path = \"helper\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("helper/src/lib.rs"),
        "pub fn emit() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        "fn main() { helper::emit(); }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

#[test]
fn build_script_shim_does_not_redirty_its_compilation() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_build_dependent_script_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    let helper = find_files(&project.path().join("target/debug"), |path| {
        file_name_is(path, |name| {
            name.starts_with("libhelper-") && name.ends_with(".rlib")
        })
    })
    .into_iter()
    .next()
    .expect("the build dependency should have an rlib");
    // rustc links `build_script_build-<hash>` before Cargo 1.100 and an
    // unhashed `build_script_build` from 1.100.
    let build_script = find_files(&project.path().join("target/debug/build"), |path| {
        file_name_is(path, |name| {
            (name == format!("build_script_build{}", std::env::consts::EXE_SUFFIX)
                || name.starts_with("build_script_build-"))
                && !name.ends_with(".d")
                && !name.ends_with(".pdb")
                && !name.contains(".mbx-real")
        })
    })
    .into_iter()
    .next()
    .expect("the compiled build script should exist");

    #[cfg(unix)]
    {
        assert!(
            build_script.metadata().unwrap().len() < 1024,
            "a build-script path should contain the compact launcher"
        );
        let pinned = project.path().join("target/debug/.mbx-build-script-shims");
        let identities = pinned
            .read_dir()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            identities.len(),
            1,
            "one mbx identity should serve the profile"
        );
        let binaries = identities[0]
            .path()
            .read_dir()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(binaries.len(), 1, "the identity should pin one mbx binary");
        assert_ne!(
            binaries[0].metadata().unwrap().permissions().mode() & 0o100,
            0,
            "the pinned mbx binary should be executable"
        );
    }

    let build_script_mtime = build_script.metadata().unwrap().modified().unwrap();
    let newer = filetime::FileTime::from_system_time(
        build_script_mtime + std::time::Duration::from_secs(4),
    );
    filetime_compat::set_file_mtime(&helper, newer).unwrap();
    // Cargo 1.102 stopped reading a dependency's age from its rlib and reads
    // the unit's fingerprint timestamp instead. Bump that too so the
    // dependency is newer under either rule.
    // Match only components below the target directory, so a `helper`
    // directory in the temporary path cannot select unrelated units.
    let target = project.path().join("target/debug");
    for stamp in find_files(&target, |path| {
        file_name_is(path, |name| name.ends_with(".timestamp"))
            && path.strip_prefix(&target).is_ok_and(|relative| {
                relative.components().any(|part| {
                    let part = part.as_os_str().to_string_lossy();
                    part == "helper" || part.starts_with("helper-")
                })
            })
    }) {
        filetime_compat::set_file_mtime(&stamp, newer).unwrap();
    }
    assert!(
        helper.metadata().unwrap().modified().unwrap() > build_script_mtime,
        "the fixture dependency must be newer than the compiled build script"
    );
    let helper_mtime = helper.metadata().unwrap().modified().unwrap();
    while std::time::SystemTime::now() <= helper_mtime {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let repaired = build(
        project.path(),
        store.path(),
        &reports.path().join("repaired.json"),
    );
    assert!(
        count(&repaired, "hits") > 0,
        "the newer dependency should make Cargo invoke cached work: {repaired}"
    );

    let noop = build(
        project.path(),
        store.path(),
        &reports.path().join("noop.json"),
    );
    assert_eq!(
        count(&noop, "hits"),
        0,
        "Cargo should not invoke the compiler or build script again: {noop}"
    );
    assert_eq!(
        count(&noop, "misses"),
        0,
        "Cargo should consider every target fresh: {noop}"
    );
}

/// A CI job's cache step restores `target/` wherever that job checked the
/// repository out, which is not always where the job that saved it did: a
/// fork, a renamed repository and a second checkout of the same job all mount
/// the directory at a new path. A build-script launcher names its pinned mbx
/// by absolute path, so every launcher in the restored directory names a file
/// that is not there, and running one fails with "No such file or directory"
/// although the launcher itself exists.
///
/// Cargo runs such a launcher whenever it reruns a build script it did not
/// recompile. In a real job that is a `cc`-using dependency whose `HOST_CC`
/// changed, because mbx points it at a shim directory named for mbx's own
/// path. The fixture names its trigger outright.
#[cfg(unix)]
#[test]
fn a_ci_target_restored_at_another_path_still_runs_its_build_scripts() {
    // A short root with no whitespace, since a long or spaced `TMPDIR` gets
    // the relative shell launcher, which survives a move.
    let root = tempfile::Builder::new()
        .prefix("m")
        .tempdir_in("/tmp")
        .unwrap();
    let reports = tempfile::tempdir().unwrap();
    let saved = root.path().join("saved");
    let restored = root.path().join("restored");
    // The dependency stays put, as a registry crate does, so Cargo gives its
    // build script the same unit at both checkouts and does not recompile it.
    let dependency = root.path().join("dependency");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname = \"scripted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        dependency.join("build.rs"),
        "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    println!(\"cargo:rerun-if-env-changed=FIXTURE_TRIGGER\");\n}\n",
    )
    .unwrap();
    std::fs::write(
        dependency.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )
    .unwrap();
    std::fs::create_dir_all(saved.join("src")).unwrap();
    std::fs::write(
        saved.join("Cargo.toml"),
        format!(
            "[package]\nname = \"moved-target-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nscripted = {{ path = {:?} }}\n",
            dependency.to_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        saved.join("src/lib.rs"),
        "pub fn value() -> u32 { scripted::value() }\n",
    )
    .unwrap();
    generate_lockfile(&saved);
    // The cache step leaves a real directory, and in CI mbx builds into the
    // one it finds rather than replacing it with a managed view.
    std::fs::create_dir(saved.join("target")).unwrap();

    let first_store = tempfile::tempdir().unwrap();
    build_with(
        &saved,
        first_store.path(),
        &reports.path().join("saved.json"),
        &[("CI", "true"), ("FIXTURE_TRIGGER", "1")],
    );
    let launchers = find_files(&saved.join("target/debug/build"), |path| {
        std::fs::read(path).is_ok_and(|contents| contents.starts_with(b"#!/"))
    });
    assert!(
        !launchers.is_empty(),
        "the first build should leave an absolute launcher for the build script"
    );

    // The next job: the same `target/` at another path, on a runner whose
    // store is empty.
    std::fs::rename(&saved, &restored).unwrap();
    let second_store = tempfile::tempdir().unwrap();
    let (_, stderr) = build_with(
        &restored,
        second_store.path(),
        &reports.path().join("restored.json"),
        &[("CI", "true"), ("FIXTURE_TRIGGER", "2")],
    );
    assert!(
        !stderr.contains("never executed"),
        "the build script should have run from the restored directory: {stderr}"
    );
    for launcher in find_files(&restored.join("target/debug/build"), |path| {
        std::fs::read(path).is_ok_and(|contents| contents.starts_with(b"#!/"))
    }) {
        let contents = std::fs::read_to_string(&launcher).unwrap();
        assert!(
            !contents.contains("/saved/"),
            "{} should name the mbx pinned where it is now: {contents:?}",
            launcher.display()
        );
    }
}

/// Write a fixture that relies on Cargo's implicit package-wide build-script
/// input. Its execution log lives outside the package so observing a run does
/// not itself invalidate that input.
fn write_default_input_project(directory: &Path, execution_log: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"default-input-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(directory.join("input.txt"), "first\n").unwrap();
    let build_script =
        "use std::{env, fs, path::PathBuf};\n\
         fn main() {\n\
             let log = PathBuf::from($EXECUTION_LOG);\n\
             let mut runs = fs::read_to_string(&log).unwrap_or_default();\n\
             runs.push_str(\"run\\n\");\n\
             fs::write(log, runs).unwrap();\n\
             let input = fs::read_to_string(\"input.txt\").unwrap();\n\
             let out = PathBuf::from(env::var_os(\"OUT_DIR\").unwrap());\n\
             fs::write(out.join(\"generated.rs\"), format!(\"pub const VALUE: &str = {:?};\\n\", input)).unwrap();\n\
         }\n"
            .replace(
                "$EXECUTION_LOG",
                &format!("{:?}", execution_log.to_str().unwrap()),
            );
    std::fs::write(directory.join("build.rs"), build_script).unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

#[test]
fn build_script_execution_and_out_dir_restore_across_checkouts() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_execution_cached_project(first.path(), true);
    write_execution_cached_project(second.path(), true);

    let no_link_cache = [("MBX_CACHE_LINKS", "0")];
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &no_link_cache,
    );
    let (warm, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &no_link_cache,
    );

    assert_eq!(
        std::fs::read_to_string(first.path().join("target/runs")).unwrap(),
        "1"
    );
    assert!(
        !second.path().join("target/runs").exists(),
        "the second checkout ran its build script instead of restoring it: {warm}\n{stderr}"
    );
    let build = second.path().join("target/debug/build");
    let header = find_files(&build, |path| path.ends_with("out/nested/header.h"))
        .into_iter()
        .next()
        .expect("nested OUT_DIR output should be restored");
    assert_eq!(std::fs::read_to_string(header).unwrap(), "first\n");
    // Cargo records a run's stdout as `build/<pkg>-<hash>/output` before 1.100
    // and as `build/<pkg>/<hash>/run/stdout` from 1.100.
    let replayed = find_files(&build, |path| {
        path.ends_with("run/stdout")
            || (file_name_is(path, |name| name == "output")
                && path.ancestors().nth(2) == Some(build.as_path()))
    })
    .into_iter()
    .next()
    .map(|path| std::fs::read_to_string(path).unwrap())
    .expect("Cargo should retain the replayed build-script directives");
    assert!(
        replayed.contains(second.path().to_string_lossy().as_ref()),
        "replayed directives should name the restoring checkout: {replayed}"
    );
    assert!(
        !replayed.contains(first.path().to_string_lossy().as_ref()),
        "replayed directives retained the publishing checkout: {replayed}"
    );
    assert!(count(&warm, "hits") >= 1, "build script should hit: {warm}");
}

/// Files a script generates beside its sources are not in the cache. A checkout
/// without them, or with ones from other inputs, runs the script again.
#[test]
fn a_build_script_runs_where_the_files_it_wrote_into_its_package_are_missing_or_stale() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    let project = |directory: &Path| {
        std::fs::create_dir_all(directory.join("src")).unwrap();
        std::fs::create_dir(directory.join("templates")).unwrap();
        std::fs::write(
            directory.join("Cargo.toml"),
            "[package]\nname = \"package-files\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        // Like many generators, it leaves a file alone that is up to date.
        std::fs::write(
            directory.join("build.rs"),
            r#"use std::{fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=templates");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PACKAGE_FILES_MODE");
    let page = fs::read("templates/a.html").unwrap();
    let dist = Path::new("dist/templates");
    fs::create_dir_all(dist).unwrap();
    if fs::read(dist.join("a.html")).ok().as_ref() != Some(&page) {
        fs::write(dist.join("a.html"), page).unwrap();
    }
    let _ = fs::remove_file(dist.join("obsolete.html"));
}
"#,
        )
        .unwrap();
        std::fs::write(directory.join("templates/a.html"), "one").unwrap();
        std::fs::write(
            directory.join("src/main.rs"),
            "fn main() { print!(\"{}\", include_str!(\"../dist/templates/a.html\")); }\n",
        )
        .unwrap();
        generate_lockfile(directory);
    };
    project(&first);
    project(&second);

    // The summary, and what the built program embeds.
    let build = |directory: &Path, name: &str, mode: &str| {
        let (summary, _) = build_with(
            directory,
            store.path(),
            &reports.path().join(name),
            &[("MBX_CACHE_LINKS", "0"), ("PACKAGE_FILES_MODE", mode)],
        );
        let binary = format!("target/debug/package-files{}", std::env::consts::EXE_SUFFIX);
        let output = Command::new(directory.join(binary)).output().unwrap();
        (summary, String::from_utf8(output.stdout).unwrap())
    };
    let clean = |directory: &Path| std::fs::remove_dir_all(directory.join("target")).unwrap();

    assert_eq!(build(&first, "first.json", "a").1, "one");
    assert_eq!(build(&second, "missing.json", "a").1, "one");

    // Present and up to date, so the run is replayed.
    clean(&second);
    let written = std::fs::metadata(second.join("dist/templates/a.html"))
        .unwrap()
        .modified()
        .unwrap();
    let (summary, page) = build(&second, "present.json", "a");
    assert_eq!(page, "one");
    assert_eq!(count(&summary, "misses"), 0, "{summary}");

    // This run finds its file up to date and writes nothing, which must not
    // make the run fit for a checkout without the file.
    assert_eq!(build(&second, "untouched.json", "b").1, "one");
    assert_eq!(
        std::fs::metadata(second.join("dist/templates/a.html"))
            .unwrap()
            .modified()
            .unwrap(),
        written
    );
    clean(&first);
    std::fs::remove_dir_all(first.join("dist")).unwrap();
    assert_eq!(build(&first, "after-untouched.json", "b").1, "one");

    // The first checkout stores a run for the new template. The second still
    // has the page made from the old one.
    std::fs::write(first.join("templates/a.html"), "two").unwrap();
    assert_eq!(build(&first, "edited.json", "b").1, "two");
    std::fs::write(second.join("templates/a.html"), "two").unwrap();
    clean(&second);
    assert_eq!(build(&second, "stale.json", "b").1, "two");

    // Once the script has removed a file, a checkout that still has it runs
    // the script too.
    let obsolete = "dist/templates/obsolete.html";
    for (checkout, name) in [(&first, "removed.json"), (&second, "leftover.json")] {
        std::fs::write(checkout.join(obsolete), "").unwrap();
        clean(checkout);
        assert_eq!(build(checkout, name, "c").1, "two");
        assert!(!checkout.join(obsolete).exists(), "{name}");
    }
}

/// A workspace in a subfolder of its repository can have a build script that
/// names a file elsewhere in the repository. That path belongs to the checkout
/// that ran the script, whether it is written to `OUT_DIR` or printed. A script
/// that only watches such a file by a relative path is still shared.
#[test]
fn a_build_script_naming_a_file_outside_the_workspace_keeps_each_checkouts_file() {
    for names in ["file", "directive", "nothing"] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let package = first.join("ws/demo");
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::create_dir(first.join("shared")).unwrap();
        std::fs::write(first.join("shared/data.txt"), "one").unwrap();
        std::fs::write(first.join(".gitignore"), "target\nran\n").unwrap();
        std::fs::write(
            first.join("ws/Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            package.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let report = match names {
            "file" => {
                r#"let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("data.rs"), format!("include_str!({data:?})")).unwrap();"#
            }
            "directive" => r#"println!("cargo::rustc-env=DATA={}", data.display());"#,
            _ => r#"println!("cargo::rustc-env=DATA={}", data.is_file());"#,
        };
        std::fs::write(
            package.join("build.rs"),
            format!(
                r#"fn main() {{
    std::fs::write("../target/ran", "").unwrap();
    let data = std::fs::canonicalize("../../shared/data.txt").unwrap();
    println!("cargo::rerun-if-changed=../../shared/data.txt");
    {report}
}}
"#
            ),
        )
        .unwrap();
        let data = match names {
            "file" => r#"include!(concat!(env!("OUT_DIR"), "/data.rs"))"#,
            "directive" => r#"include_str!(env!("DATA"))"#,
            _ => r#"concat!("one", env!("DATA"))"#,
        };
        std::fs::write(
            package.join("src/main.rs"),
            format!("fn main() {{ print!(\"{{}}\", {data}); }}\n"),
        )
        .unwrap();
        generate_lockfile(&first.join("ws"));
        fixture_git(&first, &["init", "-q", "-b", "main"]);
        fixture_git(&first, &["add", "-A"]);
        fixture_git(&first, &["commit", "-q", "-m", "initial"]);
        fixture_git(&first, &["worktree", "add", "-q", second.to_str().unwrap()]);

        let settings = [
            ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
            ("MBX_CACHE_LINKS", "0"),
        ];
        let run = |checkout: &Path, name: &str| {
            let workspace = checkout.join("ws");
            let (_, stderr) = build_with(
                &workspace,
                store.path(),
                &reports.path().join(name),
                &settings,
            );
            let binary = format!("target/debug/demo{}", std::env::consts::EXE_SUFFIX);
            let output = Command::new(workspace.join(binary)).output().unwrap();
            (String::from_utf8(output.stdout).unwrap(), stderr)
        };
        run(&first, "first.json");
        assert!(package.join("../target/ran").exists());
        run(&second, "second.json");
        assert_eq!(
            second.join("ws/target/ran").exists(),
            names != "nothing",
            "only a result that names the path belongs to one checkout: {names}"
        );

        std::fs::write(first.join("shared/data.txt"), "two").unwrap();
        let main = second.join("ws/demo/src/main.rs");
        let source = std::fs::read_to_string(&main).unwrap();
        std::fs::write(&main, format!("{source}// edited\n")).unwrap();
        let (printed, stderr) = run(&second, "edited.json");
        let expected = if names == "nothing" { "onetrue" } else { "one" };
        assert_eq!(printed, expected, "{names}\n{stderr}");
    }
}

/// A script can climb out of one repository and print a path mbx cannot
/// recognise. The same package deeper in another repository, where the same
/// climb stays inside, runs its own script.
#[test]
fn a_build_script_result_does_not_move_to_another_place_in_a_repository() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    // The repository is the workspace in the first, and holds it in the second.
    let first = root.path().join("first");
    let second = root.path().join("second");
    let settings = [
        ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
        ("MBX_CACHE_LINKS", "0"),
    ];
    for (holder, repository) in [(&first, first.join("ws")), (&second, second.clone())] {
        let workspace = holder.join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir(holder.join("shared")).unwrap();
        std::fs::write(holder.join("shared/data.txt"), "same").unwrap();
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = \"moved-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join("build.rs"),
            r#"fn main() {
    println!("cargo::rerun-if-changed=../shared/data.txt");
    let data = std::fs::canonicalize("../shared/data.txt").unwrap();
    println!("cargo::rustc-env=DATA={}", data.display());
}
"#,
        )
        .unwrap();
        std::fs::write(
            workspace.join("src/main.rs"),
            "fn main() { print!(\"{}\", env!(\"DATA\")); }\n",
        )
        .unwrap();
        generate_lockfile(&workspace);
        fixture_git(&repository, &["init", "-q", "-b", "main"]);

        let name = holder.file_name().unwrap().to_str().unwrap();
        build_with(
            &workspace,
            store.path(),
            &reports.path().join(format!("{name}.json")),
            &settings,
        );
        let binary = format!("target/debug/moved-fixture{}", std::env::consts::EXE_SUFFIX);
        let output = Command::new(workspace.join(binary)).output().unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            std::fs::canonicalize(holder.join("shared/data.txt"))
                .unwrap()
                .to_str()
                .unwrap(),
            "{name} names another repository's file"
        );
    }
}

/// An OUT_DIR that is wide and deep, with repeated and empty files, restores
/// exactly, including a directory with more files than one blob lookup asks
/// about.
#[test]
fn build_script_restores_a_wide_nested_out_dir() {
    const DIRECTORIES: [&str; 5] = ["", "a", "a/b", "a/b/c", "z"];
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    for project in [first.path(), second.path()] {
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"wide-out-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            project.join("build.rs"),
            format!(
                r#"fn main() {{
    println!("cargo:rerun-if-changed=build.rs");
    std::fs::write("target/ran", "executed").unwrap();
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for directory in {DIRECTORIES:?} {{
        let directory = out.join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("empty"), "").unwrap();
        for index in 0..12 {{
            let contents = if index % 4 == 0 {{ "shared\n".to_owned() }} else {{ format!("{{}}{{index}}\n", directory.display()) }};
            std::fs::write(directory.join(format!("f{{index}}")), contents.replace(&out.display().to_string(), "")).unwrap();
        }}
    }}
    let many = out.join("many");
    std::fs::create_dir_all(&many).unwrap();
    for index in 0..5000 {{
        std::fs::write(many.join(index.to_string()), index.to_string()).unwrap();
    }}
}}
"#
            ),
        )
        .unwrap();
        std::fs::write(project.join("src/lib.rs"), "").unwrap();
        generate_lockfile(project);
    }
    let settings = [
        ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
        ("MBX_CACHE_LINKS", "0"),
    ];
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let (warm, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );
    assert!(first.path().join("target/ran").exists());
    assert!(
        !second.path().join("target/ran").exists(),
        "build script executed instead of hitting: {warm}\n{stderr}"
    );

    let restored = |project: &Path| {
        let build = project.join("target/debug/build");
        let marker = find_files(&build, |path| path.ends_with("out/a/b/c/empty"))
            .into_iter()
            .next()
            .expect("the nested OUT_DIR should exist");
        let out = marker.ancestors().nth(4).unwrap().to_path_buf();
        find_files(&out, |_| true)
            .into_iter()
            .map(|path| {
                let contents = std::fs::read(&path).unwrap();
                (path.strip_prefix(&out).unwrap().to_path_buf(), contents)
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let published = restored(first.path());
    assert_eq!(published.len(), DIRECTORIES.len() * 13 + 5000);
    assert_eq!(restored(second.path()), published);
}

/// A build script that bakes in the commit watches its checkout's git
/// metadata. A linked worktree keeps its `HEAD` where every other checkout can
/// read it, so a result shared across checkouts would hand one worktree
/// another's commit, and in a worktree, where `.git` is a file, the main
/// checkout's `.git/HEAD` cannot be read at all. Each checkout gets its own
/// result, and the main checkout's result does not stop a worktree from
/// caching.
#[test]
fn a_build_script_watching_git_metadata_keeps_each_checkout_s_commit() {
    build_checkouts_of_a_commit_baking_script(GitLayout::Worktrees);
}

/// The same, for checkouts sharing one target directory, where `OUT_DIR` does
/// not tell them apart.
#[test]
fn a_build_script_watching_git_metadata_keeps_each_commit_in_a_shared_target() {
    build_checkouts_of_a_commit_baking_script(GitLayout::SharedTarget);
}

/// The same, for worktrees of a bare repository, whose git directory has no
/// `.git` in its path.
#[test]
fn a_build_script_watching_a_bare_repository_keeps_each_checkout_s_commit() {
    build_checkouts_of_a_commit_baking_script(GitLayout::Bare);
}

/// The same, for a script that watches the directory holding a bare
/// repository rather than files inside it.
#[test]
fn a_build_script_watching_a_directory_of_repositories_keeps_each_checkout_s_commit() {
    build_checkouts_of_a_commit_baking_script(GitLayout::BareWatchingItsDirectory);
}

/// Run `git` in a fixture repository, whatever repository the test process
/// itself was pointed at, and return what it printed.
fn fixture_git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.name=mbx",
            "-c",
            "user.email=mbx@example.invalid",
            // Git for Windows can be set to check files out with other line
            // endings, which makes them other inputs in a second worktree.
            "-c",
            "core.autocrlf=false",
        ])
        .args(arguments)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A script that watches `.git/HEAD` beside its package declares a path
/// through a file in a linked worktree, where `.git` is one. Cargo reruns such
/// a script on every build, and what it reads is the worktree's real `HEAD`,
/// so neither its result nor the package's compilations are stored: a new
/// commit reaches the binary. The execution is left quietly; the compilation
/// says which input kept it uncached.
#[test]
fn a_build_script_watching_git_head_through_a_worktree_file_follows_its_commits() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    std::fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"head-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        main.join("build.rs"),
        r#"fn main() {
    println!("cargo::rerun-if-changed=.git/HEAD");
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let commit = String::from_utf8(output.stdout).unwrap();
    println!("cargo::rustc-env=COMMIT={}", commit.trim());
}
"#,
    )
    .unwrap();
    std::fs::write(
        main.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"COMMIT\")); }\n",
    )
    .unwrap();
    std::fs::write(main.join(".gitignore"), "target\n").unwrap();
    generate_lockfile(&main);
    fixture_git(&main, &["init", "-q", "-b", "main"]);
    fixture_git(&main, &["add", "-A"]);
    fixture_git(&main, &["commit", "-q", "-m", "initial"]);
    let worktree = root.path().join("worktree");
    fixture_git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "worktree",
            worktree.to_str().unwrap(),
        ],
    );
    let settings = [("MBX_BUILD_SCRIPT_EXECUTION", "1")];
    let binary = worktree.join(format!(
        "target/debug/head-fixture{}",
        std::env::consts::EXE_SUFFIX
    ));
    for revision in ["initial", "moved"] {
        if revision == "moved" {
            fixture_git(&worktree, &["commit", "-q", "--allow-empty", "-m", "moved"]);
        }
        let (_, stderr) = build_with(
            &worktree,
            store.path(),
            &reports.path().join(format!("{revision}.json")),
            &settings,
        );
        assert!(
            !stderr.contains("mbx[warning]: build-script"),
            "{revision}: {stderr}"
        );
        assert!(
            stderr.contains(
                "rustc cache bypassed: build-script input runs through a file: .git/HEAD"
            ),
            "{revision}: {stderr}"
        );
        let run = Command::new(&binary).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            fixture_git(&worktree, &["rev-parse", "HEAD"]),
            "{revision}: the binary carries a stale commit"
        );
    }
}

/// Where [`build_checkouts_of_a_commit_baking_script`] keeps its checkouts'
/// git metadata and output, and what the script watches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GitLayout {
    /// Worktrees of an ordinary checkout, each with its own target.
    Worktrees,
    /// The same, building into one `CARGO_TARGET_DIR`.
    SharedTarget,
    /// Worktrees of a bare clone, whose git directory has no `.git` in its path.
    Bare,
    /// The same, with the script watching the directory holding the clone.
    BareWatchingItsDirectory,
}

/// Builds two linked worktrees on different commits, and the checkout they
/// were made from unless they are worktrees of a bare clone, with a build
/// script that bakes in the commit and watches git metadata for it.
fn build_checkouts_of_a_commit_baking_script(layout: GitLayout) {
    let bare = matches!(
        layout,
        GitLayout::Bare | GitLayout::BareWatchingItsDirectory
    );
    let shared_target = layout == GitLayout::SharedTarget;
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    std::fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"commit-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        main.join("build.rs"),
        r#"use std::process::Command;

fn git(arguments: &[&str]) -> String {
    let output = Command::new("git").args(arguments).output().unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn main() {
    // Some checkouts build into a shared target directory elsewhere.
    std::fs::create_dir_all("target").unwrap();
    let runs = std::fs::read_to_string("target/runs").unwrap_or_default();
    std::fs::write("target/runs", format!("{runs}ran\n")).unwrap();
    println!("cargo::rustc-env=COMMIT={}", git(&["rev-parse", "HEAD"]));
    let own = git(&["rev-parse", "--absolute-git-dir"]);
    let common = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if std::env::var_os("WATCH_DIRECTORY").is_some() {
        let holder = std::path::Path::new(&common).parent().unwrap();
        println!("cargo::rerun-if-changed={}", holder.display());
        return;
    }
    println!("cargo::rerun-if-changed={own}/HEAD");
    // These cases exercise cacheable Git watches. Missing watches deliberately
    // force execution and have separate regression coverage.
    for path in [format!("{common}/packed-refs"), format!("{common}/{}", git(&["symbolic-ref", "-q", "HEAD"]))] {
        if std::path::Path::new(&path).exists() {
            println!("cargo::rerun-if-changed={path}");
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        main.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"COMMIT\")); }\n",
    )
    .unwrap();
    std::fs::write(main.join(".gitignore"), "target\nruns\n").unwrap();
    generate_lockfile(&main);
    let git = fixture_git;
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "initial"]);
    let repository = if bare {
        // Alone in its directory, so watching that directory reads nothing
        // a build writes.
        std::fs::create_dir(root.path().join("storage")).unwrap();
        git(
            root.path(),
            &["clone", "-q", "--bare", "main", "storage/repository"],
        );
        root.path().join("storage/repository")
    } else {
        main.clone()
    };
    let first = root.path().join("first");
    let second = root.path().join("second");
    for (worktree, branch) in [(&first, "first"), (&second, "second")] {
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                worktree.to_str().unwrap(),
            ],
        );
        git(worktree, &["commit", "-q", "--allow-empty", "-m", branch]);
    }
    let shared = root.path().join("shared-target");
    let mut settings = vec![("MBX_BUILD_SCRIPT_EXECUTION", "1")];
    if shared_target {
        settings.push(("CARGO_TARGET_DIR", shared.to_str().unwrap()));
    }
    if layout == GitLayout::BareWatchingItsDirectory {
        settings.push(("WATCH_DIRECTORY", "1"));
    }
    let binary = |checkout: &Path| {
        let target = if shared_target {
            shared.clone()
        } else {
            checkout.join("target")
        };
        target.join(format!(
            "debug/commit-fixture{}",
            std::env::consts::EXE_SUFFIX
        ))
    };
    let remove_recorded_runs = |target: &Path| {
        let build = target.join("debug/build");
        if !build.is_dir() {
            return false;
        }
        let records = find_files(&build, |path| {
            path.ends_with("output") || path.ends_with("run/stdout")
        });
        let found = !records.is_empty();
        for record in records {
            let unit = if record.ends_with("run/stdout") {
                record.parent().unwrap().parent().unwrap()
            } else {
                record.parent().unwrap()
            };
            if unit.exists() {
                std::fs::remove_dir_all(unit).unwrap();
            }
        }
        found
    };
    let checkouts = [("main", &main), ("first", &first), ("second", &second)];
    for (name, checkout) in &checkouts[usize::from(bare)..] {
        if shared_target {
            // Ask Cargo to invoke the script for each checkout. A shared
            // target can otherwise retain the previous checkout's recorded
            // watches and consider that run fresh; this test checks mbx's
            // replay isolation once execution is requested.
            remove_recorded_runs(&shared);
        }
        let (_, stderr) = build_with(
            checkout,
            store.path(),
            &reports.path().join(format!("{name}.json")),
            &settings,
        );
        assert!(
            !stderr.contains("build-script cache bypassed"),
            "{name}: {stderr}"
        );
        let run = Command::new(binary(checkout)).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            git(checkout, &["rev-parse", "HEAD"]),
            "{name} embedded another checkout's commit"
        );
    }

    // Kept per checkout, the result is still cached: with the script's
    // recorded run gone, a checkout restores its own commit without running
    // it. The compiled script stays, so this asks only about the execution,
    // not about sharing the script's compilation between checkouts.
    let target = if shared_target {
        shared.clone()
    } else {
        second.join("target")
    };
    assert!(
        remove_recorded_runs(&target),
        "no recorded build-script run"
    );
    let runs = std::fs::read_to_string(second.join("target/runs")).unwrap();
    let (warm, stderr) = build_with(
        &second,
        store.path(),
        &reports.path().join("warm.json"),
        &settings,
    );
    assert_eq!(
        std::fs::read_to_string(second.join("target/runs")).unwrap(),
        runs,
        "the build script ran again instead of being restored: {warm}\n{stderr}"
    );
    let run = Command::new(binary(&second)).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        git(&second, &["rev-parse", "HEAD"])
    );

    // A new commit in one worktree reaches its binary, not its sibling's.
    git(&first, &["commit", "-q", "--allow-empty", "-m", "moved"]);
    if shared_target {
        remove_recorded_runs(&shared);
    }
    build_with(
        &first,
        store.path(),
        &reports.path().join("moved.json"),
        &settings,
    );
    let run = Command::new(binary(&first)).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        git(&first, &["rev-parse", "HEAD"])
    );
}

/// How [`build_fresh_checkouts_of_two_commits`]'s script hands the commit to
/// the program, if at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CommitEmbedding {
    /// The full commit id in a `cargo:rustc-env` directive.
    Directive,
    /// The abbreviated commit id in a source file written to `OUT_DIR`.
    OutDirFile,
    /// The abbreviated commit id only in the name of a file written to
    /// `OUT_DIR`, whose contents never change.
    OutDirName,
    /// No commit: the script reads git but prints something that does not
    /// depend on it.
    Nothing,
    /// The full commit id in a `cargo:rustc-env` directive, read from git's
    /// files as a library would, where `git` refuses the repository.
    DirectiveWhereGitRefuses,
    /// The same, where `GIT_DIR` names a directory that is not a repository.
    DirectiveWhereGitDirIsMissing,
}

/// Many build scripts run `git rev-parse HEAD` without declaring any git
/// metadata as an input. In a fresh checkout Cargo runs such a script anyway,
/// so a new commit reaches the binary. mbx must not replay the result from
/// the previous commit's checkout at the same path.
#[test]
fn a_build_script_embedding_the_commit_follows_a_fresh_checkout_of_a_new_commit() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::Directive);
}

/// The same, for an abbreviated commit the script writes into `OUT_DIR`.
#[test]
fn a_build_script_writing_the_short_commit_to_out_dir_follows_a_new_commit() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::OutDirFile);
}

/// The same, for an abbreviated commit that names a file in `OUT_DIR`.
#[test]
fn a_build_script_naming_an_out_dir_file_after_the_commit_follows_a_new_commit() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::OutDirName);
}

/// A script whose result does not carry the commit is still replayed across
/// commits: reading git is not reason enough to run it again.
#[test]
fn a_build_script_that_does_not_embed_the_commit_is_replayed_across_commits() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::Nothing);
}

/// A script that reads the commit through a library still finds it where
/// `git` refuses to open the repository, as it does for a checkout another
/// user made. mbx cannot learn the commit from `git` there, and must not take
/// the refusal for a checkout with no commit and replay the previous one.
#[test]
fn a_build_script_reading_the_commit_where_git_refuses_follows_a_new_commit() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::DirectiveWhereGitRefuses);
}

/// `GIT_DIR` naming a directory that is not a repository stops `git`, but not
/// a script that reads the checkout it runs in. mbx must not take what `git`
/// says of that directory for the checkout having no commit.
#[test]
fn a_build_script_reading_the_commit_past_a_missing_git_dir_follows_a_new_commit() {
    build_fresh_checkouts_of_two_commits(CommitEmbedding::DirectiveWhereGitDirIsMissing);
}

/// Build commit A, then a fresh clone of its child B at the same path against
/// the same store, as a CI job does, and check what the binary reports and
/// how often the script ran.
fn build_fresh_checkouts_of_two_commits(embedding: CommitEmbedding) {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let origin = root.path().join("origin");
    std::fs::create_dir_all(origin.join("src")).unwrap();
    std::fs::write(
        origin.join("Cargo.toml"),
        "[package]\nname = \"commit-hash-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let (emit, program) = match embedding {
        CommitEmbedding::Directive => (
            r#"println!("cargo:rustc-env=GIT_HASH={}", git(&["rev-parse", "HEAD"]));"#,
            r#"fn main() { println!("{}", env!("GIT_HASH")); }"#,
        ),
        CommitEmbedding::OutDirFile => (
            r#"let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let short = git(&["rev-parse", "--short=9", "HEAD"]);
    std::fs::write(out.join("commit.rs"), format!("const COMMIT: &str = {short:?};\n")).unwrap();"#,
            r#"include!(concat!(env!("OUT_DIR"), "/commit.rs"));
fn main() { println!("{COMMIT}"); }"#,
        ),
        CommitEmbedding::OutDirName => (
            r#"let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    // Cargo keeps `OUT_DIR` between runs, so drop an earlier commit's stamp.
    for entry in std::fs::read_dir(&out).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "stamp") {
            std::fs::remove_file(path).unwrap();
        }
    }
    let short = git(&["rev-parse", "--short=9", "HEAD"]);
    std::fs::write(out.join(format!("{short}.stamp")), "constant\n").unwrap();"#,
            r#"fn main() {
    for entry in std::fs::read_dir(env!("OUT_DIR")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "stamp") {
            println!("{}", path.file_stem().unwrap().to_str().unwrap());
        }
    }
}"#,
        ),
        CommitEmbedding::Nothing => (
            r#"let found = !git(&["rev-parse", "HEAD"]).is_empty();
    println!("cargo:rustc-env=GIT_FOUND={found}");"#,
            r#"fn main() { println!("{}", env!("GIT_FOUND")); }"#,
        ),
        CommitEmbedding::DirectiveWhereGitRefuses
        | CommitEmbedding::DirectiveWhereGitDirIsMissing => (
            // The checkout is detached, so `HEAD` holds the commit itself.
            r#"assert!(git(&["rev-parse", "HEAD"]).is_empty(), "git read the repository");
    let head = std::fs::read_to_string(".git/HEAD").unwrap();
    println!("cargo:rustc-env=GIT_HASH={}", head.trim());"#,
            r#"fn main() { println!("{}", env!("GIT_HASH")); }"#,
        ),
    };
    std::fs::write(
        origin.join("build.rs"),
        format!(
            r#"fn git(arguments: &[&str]) -> String {{
    let output = std::process::Command::new("git").args(arguments).output().unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}}

fn main() {{
    // Undeclared, so it is in no key: it only counts runs.
    let log = std::env::var_os("RUN_LOG").unwrap();
    let runs = std::fs::read_to_string(&log).unwrap_or_default();
    std::fs::write(&log, format!("{{runs}}ran\n")).unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    {emit}
}}
"#
        ),
    )
    .unwrap();
    std::fs::write(origin.join("src/main.rs"), format!("{program}\n")).unwrap();
    std::fs::write(origin.join(".gitignore"), "target\n").unwrap();
    std::fs::write(origin.join("README"), "first\n").unwrap();
    generate_lockfile(&origin);
    fixture_git(&origin, &["init", "-q", "-b", "main"]);
    fixture_git(&origin, &["add", "-A"]);
    fixture_git(&origin, &["commit", "-q", "-m", "first"]);
    let first = fixture_git(&origin, &["rev-parse", "HEAD"]);
    // A change the script does not declare, so only the commit differs.
    std::fs::write(origin.join("README"), "second\n").unwrap();
    fixture_git(&origin, &["commit", "-q", "-am", "second"]);
    let second = fixture_git(&origin, &["rev-parse", "HEAD"]);

    let checkout = root.path().join("checkout");
    let log = root.path().join("runs");
    let mut settings = vec![("RUN_LOG", log.to_str().unwrap())];
    let configuration = root.path().join("gitconfig");
    if embedding == CommitEmbedding::DirectiveWhereGitRefuses {
        // Naming where the search for a repository stops leaves the commit
        // to `git`, and the second variable makes git 2.35.3 and later treat
        // the checkout as another user's.
        settings.push(("GIT_CEILING_DIRECTORIES", root.path().to_str().unwrap()));
        settings.push(("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"));
        // A `safe.directory` entry lifts the refusal, and CI runners carry
        // one for every path, so the machine's configuration is left out,
        // along with any the test process inherited from a `git -c`.
        std::fs::write(&configuration, "").unwrap();
        settings.push(("GIT_CONFIG_GLOBAL", configuration.to_str().unwrap()));
        settings.push(("GIT_CONFIG_NOSYSTEM", "1"));
        settings.push(("GIT_CONFIG_COUNT", "0"));
        settings.push(("GIT_CONFIG_PARAMETERS", ""));
    }
    let missing = root.path().join("missing");
    if embedding == CommitEmbedding::DirectiveWhereGitDirIsMissing {
        settings.push(("GIT_DIR", missing.to_str().unwrap()));
    }
    for (name, commit) in [("first", &first), ("second", &second)] {
        if checkout.exists() {
            std::fs::remove_dir_all(&checkout).unwrap();
        }
        fixture_git(
            root.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                origin.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        fixture_git(&checkout, &["checkout", "-q", "--detach", commit]);
        let (_, stderr) = build_with(
            &checkout,
            store.path(),
            &reports.path().join(format!("{name}.json")),
            &settings,
        );
        let run = Command::new(checkout.join(format!(
            "target/debug/commit-hash-fixture{}",
            std::env::consts::EXE_SUFFIX
        )))
        .output()
        .unwrap();
        assert!(run.status.success(), "{name}: {stderr}");
        let expected = match embedding {
            CommitEmbedding::Directive
            | CommitEmbedding::DirectiveWhereGitRefuses
            | CommitEmbedding::DirectiveWhereGitDirIsMissing => commit.clone(),
            CommitEmbedding::OutDirFile | CommitEmbedding::OutDirName => commit[..9].to_owned(),
            CommitEmbedding::Nothing => "true".to_owned(),
        };
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            expected,
            "{embedding:?} at the {name} commit: {stderr}"
        );
    }
    let runs = std::fs::read_to_string(&log).unwrap().lines().count();
    let expected_runs = if embedding == CommitEmbedding::Nothing {
        1
    } else {
        2
    };
    assert_eq!(runs, expected_runs, "{embedding:?}: build-script runs");
}

/// An output that embeds only roots both checkouts share, here `CARGO_HOME`,
/// is keyed on those roots rather than on the output directory, so a second
/// checkout reuses it, unless that checkout's Cargo home differs. One that
/// embeds its own package directory is not reused.
#[cfg(unix)]
#[test]
fn build_script_output_embedding_a_shared_root_crosses_checkouts() {
    let reports = tempfile::tempdir().unwrap();
    let homes = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let [cargo_home, other_home] = [0, 1].map(|index| homes[index].path().to_str().unwrap());
    let settings = |home| {
        [
            ("MBX_TARGET_VIEWS", "1"),
            ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
            ("MBX_CACHE_LINKS", "0"),
            ("MBX_INCREMENTAL", "0"),
            ("MBX_SEED_INCREMENTAL", "0"),
            ("CARGO_HOME", home),
        ]
    };
    // The script does not declare CARGO_HOME as an input, so only the
    // embedded root keeps a different Cargo home from restoring this one's.
    for (case, (variable, second_home, shared)) in [
        ("CARGO_HOME", cargo_home, true),
        ("CARGO_HOME", other_home, false),
        ("CARGO_MANIFEST_DIR", cargo_home, false),
    ]
    .into_iter()
    .enumerate()
    {
        // Each case starts from its own store: they share one script, so a
        // later case would otherwise restore an earlier case's result.
        let store = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for project in [first.path(), second.path()] {
            std::fs::create_dir_all(project.join("src")).unwrap();
            std::fs::write(
                project.join("Cargo.toml"),
                "[package]\nname = \"embedded-root-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            std::fs::write(
                project.join("build.rs"),
                format!(
                    r#"fn main() {{
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("root.txt"), std::env::var("{variable}").unwrap()).unwrap();
    std::fs::write("target/ran", "executed").unwrap();
}}
"#
                ),
            )
            .unwrap();
            std::fs::write(
                project.join("src/main.rs"),
                "fn main() { println!(\"{}\", include_str!(concat!(env!(\"OUT_DIR\"), \"/root.txt\"))); }\n",
            )
            .unwrap();
            generate_lockfile(project);
        }
        build_with(
            first.path(),
            store.path(),
            &reports.path().join(format!("{case}-first.json")),
            &settings(cargo_home),
        );
        let (warm, stderr) = build_with(
            second.path(),
            store.path(),
            &reports.path().join(format!("{case}-second.json")),
            &settings(second_home),
        );
        assert!(first.path().join("target/ran").exists());
        assert_eq!(
            !second.path().join("target/ran").exists(),
            shared,
            "embedding {variable} with CARGO_HOME={second_home}: {warm}\n{stderr}"
        );
        let output = Command::new(second.path().join("target/debug/embedded-root-fixture"))
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected = if variable == "CARGO_HOME" {
            second_home.to_owned()
        } else {
            std::fs::canonicalize(second.path())
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

/// Canonical OUT_DIR strings in directives must follow the receiving checkout,
/// even though Cargo's target path names a symlink to a different managed view.
#[cfg(unix)]
#[test]
fn build_script_canonical_out_dir_restores_to_the_receiving_checkout() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    for project in [first.path(), second.path()] {
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"canonical-out-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            project.join("build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::fs::canonicalize(std::env::var_os("OUT_DIR").unwrap()).unwrap();
    std::fs::write(out.join("dep.txt"), "portable\n").unwrap();
    std::fs::write("target/ran", "executed").unwrap();
    println!("cargo:rustc-env=DEP={}", out.join("dep.txt").display());
    eprintln!("generated {}", out.join("dep.txt").display());
}
"#,
        )
        .unwrap();
        std::fs::write(
            project.join("src/main.rs"),
            "fn main() { println!(\"{}\", env!(\"DEP\")); assert_eq!(std::fs::read_to_string(env!(\"DEP\")).unwrap(), \"portable\\n\"); }\n",
        )
        .unwrap();
        generate_lockfile(project);
    }
    let settings = [
        ("MBX_TARGET_VIEWS", "1"),
        ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
        ("MBX_CACHE_LINKS", "0"),
        ("MBX_INCREMENTAL", "0"),
        ("MBX_SEED_INCREMENTAL", "0"),
    ];
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let (warm, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );
    assert!(first.path().join("target/ran").exists());
    assert!(
        !second.path().join("target/ran").exists(),
        "build script executed instead of hitting: {warm}\n{stderr}"
    );
    assert!(
        count(&warm, "hits") >= 1,
        "expected a build-script execution hit: {warm}"
    );
    assert!(
        std::fs::symlink_metadata(second.path().join("target"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // Cargo starts in the resolved checkout directory, even when the temporary
    // directory has a symlinked parent (such as /var on macOS). Keep target
    // unresolved so this still checks that restoration uses the checkout.
    let receiving_checkout = second.path().canonicalize().unwrap();
    let expected = find_files(&receiving_checkout.join("target/debug/build"), |path| {
        path.ends_with("out/dep.txt")
    })
    .into_iter()
    .next()
    .expect("the receiving checkout should restore dep.txt");
    let published = find_files(&first.path().join("target/debug/build"), |path| {
        path.ends_with("out/dep.txt")
    })
    .into_iter()
    .next()
    .unwrap();
    // The publisher's file must not be needed after the receiver restored it.
    std::fs::remove_file(published).unwrap();
    let output = Command::new(second.path().join("target/debug/canonical-out-fixture"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        expected.to_str().unwrap(),
        "the directive retained the publishing view; hits: {warm}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replayed_stderr = find_files(&second.path().join("target/debug/build"), |path| {
        file_name_is(path, |name| name == "stderr")
    })
    .into_iter()
    .map(|path| std::fs::read_to_string(path).unwrap())
    .collect::<Vec<_>>()
    .join("\n");
    assert!(
        replayed_stderr.contains(&format!("generated {}", expected.display())),
        "stderr should use the receiving checkout's literal spelling: {replayed_stderr}"
    );
    eprintln!(
        "restored DEP={}; publisher file removed; execution cache hits={}",
        expected.display(),
        count(&warm, "hits")
    );
}

/// A script that writes into an input it declared saw a different tree than the
/// one its result is keyed to: the key is taken from the tree the run left. A
/// restore of that result would hand back output the script no longer produces
/// from that tree, so the run is not recorded and the next build runs again.
#[test]
fn a_build_script_that_writes_into_its_declared_inputs_is_not_recorded() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"input-writer-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.path().join("src/lib.rs"), "").unwrap();
    std::fs::write(
        project.path().join("build.rs"),
        "use std::{env, fs, path::{Path, PathBuf}};\n\
         fn main() {\n\
             let seen = if Path::new(\"data\").exists() { \"present\" } else { \"absent\" };\n\
             fs::create_dir_all(\"data\").unwrap();\n\
             let out = PathBuf::from(env::var_os(\"OUT_DIR\").unwrap());\n\
             fs::write(out.join(\"seen\"), seen).unwrap();\n\
             println!(\"cargo:rerun-if-changed=data\");\n\
         }\n",
    )
    .unwrap();
    generate_lockfile(project.path());

    let seen = |project: &Path| {
        let found = find_files(&project.join("target/debug/build"), |path| {
            path.ends_with("out/seen")
        });
        std::fs::read_to_string(found.into_iter().next().expect("the script's output")).unwrap()
    };
    let no_link_cache = [("MBX_CACHE_LINKS", "0")];
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
        &no_link_cache,
    );
    assert_eq!(seen(project.path()), "absent");

    // The same tree, now holding what the first run created, built from an
    // empty target directory. Only a run can say what the script does here.
    std::fs::remove_dir_all(project.path().join("target")).unwrap();
    let (stats, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
        &no_link_cache,
    );
    assert_eq!(
        seen(project.path()),
        "present",
        "a result recorded from the run that created `data` was restored: {stats}\n{stderr}"
    );
}

/// Deleting a declared input is writing into it: the script ran while the file
/// existed, but the result would be keyed to the tree where it is gone.
#[test]
fn a_build_script_that_deletes_a_declared_input_is_not_recorded() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"input-deleter-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.path().join("src/lib.rs"), "").unwrap();
    std::fs::write(project.path().join("flag"), "").unwrap();
    std::fs::write(
        project.path().join("build.rs"),
        "use std::{env, fs, path::{Path, PathBuf}};\n\
         fn main() {\n\
             let seen = if Path::new(\"flag\").exists() { \"present\" } else { \"absent\" };\n\
             let _ = fs::remove_file(\"flag\");\n\
             let out = PathBuf::from(env::var_os(\"OUT_DIR\").unwrap());\n\
             fs::write(out.join(\"seen\"), seen).unwrap();\n\
             println!(\"cargo:rerun-if-changed=flag\");\n\
         }\n",
    )
    .unwrap();
    generate_lockfile(project.path());

    let seen = |project: &Path| {
        let found = find_files(&project.join("target/debug/build"), |path| {
            path.ends_with("out/seen")
        });
        std::fs::read_to_string(found.into_iter().next().expect("the script's output")).unwrap()
    };
    let no_link_cache = [("MBX_CACHE_LINKS", "0")];
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
        &no_link_cache,
    );
    assert_eq!(seen(project.path()), "present");

    // `flag` is gone now. Only a run can say what the script does without it.
    std::fs::remove_dir_all(project.path().join("target")).unwrap();
    let (stats, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
        &no_link_cache,
    );
    assert_eq!(
        seen(project.path()),
        "absent",
        "a result recorded from the run that deleted `flag` was restored: {stats}\n{stderr}"
    );
}

/// A CI cache export must include a build script that this run restored. The
/// next job starts with an empty store and target directory, so it can only
/// restore the script when the previous job re-recorded its prediction.
#[test]
fn a_restored_build_script_stays_in_every_ci_cache_export() {
    let reports = tempfile::tempdir().unwrap();
    let mut previous_archive = None;

    for round in 1..=4 {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_exported_build_script_project(project.path());

        if let Some(archive) = previous_archive.as_ref() {
            let import = mbx_command()
                // Import outside the checkout, as a CI cache restore does:
                // the following build must have an empty target directory.
                .current_dir(reports.path())
                .args(["cache", "import"])
                .arg(archive)
                .env("MBX_CACHE_DIR", store.path())
                .output()
                .unwrap();
            assert!(
                import.status.success(),
                "round {round} import failed: {}",
                String::from_utf8_lossy(&import.stderr)
            );
        }

        let group = format!("github-run-{round}/build");
        let settings = [
            (mbx::session::CACHE_EXPORT_GROUP_ENV, group.as_str()),
            ("MBX_LEARNED_INCREMENTAL", "0"),
        ];
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("round-{round}.json")),
            &settings,
        );
        if round == 1 {
            assert_eq!(
                std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
                "1"
            );
        } else {
            assert!(
                !project.path().join("target/runs").exists(),
                "round {round} ran the build script instead of restoring it: {stats}\n{stderr}"
            );
            assert_eq!(
                count(&stats, "misses"),
                0,
                "round {round} should restore every cached action: {stats}"
            );
            assert_eq!(
                count(&stats, "hits"),
                3,
                "round {round} should restore the build script and both Rust actions: {stats}"
            );
        }

        let archive = reports.path().join(format!("round-{round}.tar"));
        let export = mbx_command()
            .current_dir(project.path())
            .args(["cache", "export", "--group", &group])
            .arg(&archive)
            .env("MBX_CACHE_DIR", store.path())
            .output()
            .unwrap();
        assert!(
            export.status.success(),
            "round {round} export failed: {}",
            String::from_utf8_lossy(&export.stderr)
        );
        assert!(
            String::from_utf8_lossy(&export.stdout).contains("exported 3 actions"),
            "round {round} export omitted a restored action: {}",
            String::from_utf8_lossy(&export.stdout)
        );
        previous_archive = Some(archive);
    }
}

/// Move the fixture's build script to `builder/main.rs`, as aws-lc-sys does.
/// Cargo then compiles it as `build_script_main` and runs `build-script-main`.
fn rename_build_script(directory: &Path) {
    std::fs::create_dir_all(directory.join("builder")).unwrap();
    std::fs::rename(
        directory.join("build.rs"),
        directory.join("builder/main.rs"),
    )
    .unwrap();
    let manifest = directory.join("Cargo.toml");
    let contents = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        contents.replace(
            "edition = \"2021\"\n",
            "edition = \"2021\"\nbuild = \"builder/main.rs\"\n",
        ),
    )
    .unwrap();
}

#[test]
fn a_build_script_with_a_custom_path_restores_across_checkouts() {
    for (label, environment) in [
        ("linked", &[][..]),
        ("execution-only", &[("MBX_CACHE_LINKS", "0")][..]),
    ] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for checkout in [first.path(), second.path()] {
            write_execution_cached_project(checkout, true);
            rename_build_script(checkout);
        }

        build_with(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
            environment,
        );
        let (warm, stderr) = build_with(
            second.path(),
            store.path(),
            &reports.path().join("second.json"),
            environment,
        );

        assert_eq!(
            std::fs::read_to_string(first.path().join("target/runs")).unwrap(),
            "1",
            "{label}"
        );
        assert!(
            !second.path().join("target/runs").exists(),
            "{label}: the second checkout ran builder/main.rs instead of restoring it: {warm}\n{stderr}"
        );
    }
}

#[test]
fn a_binary_target_named_like_a_build_script_still_runs() {
    // Cargo compiles a `[[bin]]` named `build-script-build` as crate
    // `build_script_build`, the name it gives `build.rs`. Only a real build
    // script may be replaced by the execution-cache launcher.
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"named-bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"build-script-build\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("src/main.rs"),
        "fn main() { println!(\"ordinary binary\"); }\n",
    )
    .unwrap();
    generate_lockfile(project.path());
    build(
        project.path(),
        store.path(),
        &reports.path().join("build.json"),
    );

    let output = Command::new(project.path().join(format!(
        "target/debug/build-script-build{}",
        std::env::consts::EXE_SUFFIX
    )))
    .env_remove("MBX_SOCKET")
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ordinary binary\n");
}

#[test]
fn a_library_sharing_the_build_script_prefix_keeps_its_compilation_cache() {
    // Without native-link caching a build script takes an execution-only
    // path that never restores or publishes the compilation. A library whose
    // crate name merely starts with `build_script_` must not be sent there,
    // including one named exactly like Cargo's default build script.
    for package in ["build-script-helper", "build-script-build"] {
        a_library_named_like_a_build_script_restores(package);
    }
}

fn a_library_named_like_a_build_script_restores(package: &str) {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    for checkout in [first.path(), second.path()] {
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        std::fs::write(
            checkout.join("Cargo.toml"),
            format!("[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(checkout.join("src/lib.rs"), "pub fn helper() {}\n").unwrap();
        generate_lockfile(checkout);
    }

    let no_link_cache = [("MBX_CACHE_LINKS", "0")];
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &no_link_cache,
    );
    let (warm, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &no_link_cache,
    );

    assert_eq!(
        count(&warm, "hits"),
        1,
        "{package} should restore like any library: {warm}\n{stderr}"
    );
}

/// A proc macro can enumerate files without recording any of them in rustc's
/// dep-info. Cargo relies on the package's build script to invalidate that
/// compilation, even when its directives and generated output stay unchanged.
fn write_untracked_macro_project(directory: &Path) {
    for subdirectory in ["app/src", "embedder/src"] {
        std::fs::create_dir_all(directory.join(subdirectory)).unwrap();
    }
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"embedder\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(directory.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nembedder = { path = \"../embedder\" }\n").unwrap();
    std::fs::write(directory.join("embedder/Cargo.toml"),
        "[package]\nname = \"embedder\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n").unwrap();
    std::fs::write(
        directory.join("app/build.rs"),
        r#"
fn main() {
    println!("cargo::rerun-if-changed=../dist");
    println!("cargo:rerun-if-env-changed=MBX_TEST_EMBEDDED_MODE");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("generated.rs"), "pub const GENERATED: u32 = 0;").unwrap();
}
"#,
    )
    .unwrap();
    std::fs::write(directory.join("embedder/src/lib.rs"), r#"
#[proc_macro]
pub fn embed(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let folder = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../dist");
    let value = match std::fs::read_dir(folder) {
        Err(_) => "missing".to_string(),
        Ok(entries) => {
            let mut files = entries.map(|entry| {
                let entry = entry.unwrap();
                format!("{}:{}", entry.file_name().to_string_lossy(), std::fs::read_to_string(entry.path()).unwrap())
            }).collect::<Vec<_>>();
            files.sort();
            files.join(",")
        }
    };
    let value = format!("{}{value}", std::env::var("MBX_TEST_EMBEDDED_MODE").unwrap_or_default());
    format!("pub const VALUE: &str = {value:?};").parse().unwrap()
}
"#).unwrap();
    std::fs::write(
        directory.join("app/src/lib.rs"),
        "embedder::embed!();\ninclude!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", app::VALUE); }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Watching the package root must retain successful rustc outputs even when
/// compilation writes into a default or custom target directory inside it.
#[test]
fn build_script_watching_compiler_outputs_keeps_successful_results() {
    for custom_target in [false, true] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("build.rs"),
            "fn main() { println!(\"cargo::rerun-if-changed=.\"); }\n",
        )
        .unwrap();
        let target = project
            .path()
            .join(if custom_target { "artifacts" } else { "target" });
        let target_name = target.to_str().unwrap();
        for run in ["first", "second"] {
            if run == "second" {
                std::fs::write(project.path().join("src/lib.rs"), "pub fn changed() {}\n").unwrap();
            }
            let (stats, stderr) = cargo_with(
                project.path(),
                store.path(),
                &reports.path().join(format!("{run}.json")),
                &["build", "--offline"],
                &[("MBX_INCREMENTAL", "0"), ("CARGO_TARGET_DIR", target_name)],
            );
            assert!(fixture_rlib_exists(&target.join("debug")));
            assert!(
                stats["bypasses"]["build-script-input-overlaps-outputs"]
                    .as_u64()
                    .unwrap_or(0)
                    > 0,
                "overlap should have a specific bypass reason: {stats}\n{stderr}"
            );
            assert!(
                stats["bypasses"].get("other").is_none(),
                "{stats}\n{stderr}"
            );
            assert!(
                !stderr.contains("mbx[warning]: rustc cache bypassed"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn build_script_declared_directory_invalidates_macro_compilations() {
    for (release, execution) in [(false, "1"), (true, "1"), (false, "0")] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_untracked_macro_project(project.path());
        let arguments = if release {
            vec!["build", "--offline", "--release", "-p", "app"]
        } else {
            vec!["build", "--offline", "-p", "app"]
        };
        let profile = if release { "release" } else { "debug" };
        let check = |expected: &str, mode: &str| {
            cargo_with(
                project.path(),
                store.path(),
                &reports.path().join("build.json"),
                &arguments,
                &[
                    ("MBX_INCREMENTAL", "0"),
                    ("MBX_BUILD_SCRIPT_EXECUTION", execution),
                    ("MBX_TEST_EMBEDDED_MODE", mode),
                ],
            );
            let output = Command::new(project.path().join(format!(
                "target/{profile}/app{}",
                std::env::consts::EXE_SUFFIX
            )))
            .output()
            .unwrap();
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                expected,
                "the {profile} compile should observe the declared directory"
            );
        };
        check("missing", "");
        let dist = project.path().join("dist");
        std::fs::create_dir(&dist).unwrap();
        check("", "");
        std::fs::write(dist.join("index.html"), "hi").unwrap();
        check("index.html:hi", "");
        std::fs::write(dist.join("index.html"), "updated").unwrap();
        check("index.html:updated", "");
        std::fs::write(dist.join("other.html"), "other").unwrap();
        check("index.html:updated,other.html:other", "");
        std::fs::remove_file(dist.join("index.html")).unwrap();
        check("other.html:other", "");
        check("modeother.html:other", "mode");
        // With identical inputs, the package still restores in a new checkout
        // through prediction, without a local dep-info file to consult.
        let checkout = tempfile::tempdir().unwrap();
        write_untracked_macro_project(checkout.path());
        std::fs::create_dir(checkout.path().join("dist")).unwrap();
        std::fs::write(checkout.path().join("dist/other.html"), "other").unwrap();
        let (warm, stderr) = cargo_with(
            checkout.path(),
            store.path(),
            &reports.path().join("warm.json"),
            &arguments,
            &[
                ("MBX_INCREMENTAL", "0"),
                ("MBX_BUILD_SCRIPT_EXECUTION", execution),
                ("MBX_TEST_EMBEDDED_MODE", ""),
            ],
        );
        assert!(
            count(&warm, "hits") >= 4,
            "unchanged compilations should restore in a new checkout: {warm}\n{stderr}"
        );
        let output = Command::new(checkout.path().join(format!(
            "target/{profile}/app{}",
            std::env::consts::EXE_SUFFIX
        )))
        .output()
        .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "other.html:other"
        );
    }
}

#[test]
fn changed_declared_input_executes_build_script_again() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_execution_cached_project(project.path(), true);
    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    std::fs::write(project.path().join("input.txt"), "second\n").unwrap();
    build(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
        "2"
    );
}

/// Cargo runs a script on every build while an explicit watch is absent. The
/// script may rely on that to read state it cannot otherwise declare, so both
/// emitted environment and generated files must come from this execution.
#[test]
fn a_missing_build_script_watch_reruns_instead_of_replaying_outputs() {
    for initially_present in [false, true] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join("src")).unwrap();
        // Keep the missing watch's parent unchanged. Writing beside the
        // missing path would independently prevent execution-cache publication.
        std::fs::create_dir(project.path().join("watched")).unwrap();
        let watch = project.path().join("watched/absent");
        if initially_present {
            std::fs::write(&watch, "present").unwrap();
        }
        std::fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"missing-watch-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            project.path().join("build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=watched/absent");
    let value = std::fs::read_to_string("value").unwrap();
    let runs = std::fs::read_to_string("target/runs").unwrap_or_default();
    std::fs::write("target/runs", format!("{runs}run\n")).unwrap();
    println!("cargo:rustc-env=WATCH_VALUE={value}");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("generated.rs"), format!("const GENERATED: &str = {value:?};\n")).unwrap();
}
"#,
        )
        .unwrap();
        std::fs::write(
            project.path().join("src/main.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\nfn main() { println!(\"{}|{}\", env!(\"WATCH_VALUE\"), GENERATED); }\n",
        )
        .unwrap();
        generate_lockfile(project.path());

        for (index, value) in ["first", "second", "third"].into_iter().enumerate() {
            if index == 1 && initially_present {
                // Reuse the prediction recorded while the watched path existed.
                std::fs::remove_file(&watch).unwrap();
            }
            std::fs::write(project.path().join("value"), value).unwrap();
            let (_, stderr) = build_with(
                project.path(),
                store.path(),
                &reports.path().join(format!("{index}.json")),
                &[],
            );
            let output = Command::new(project.path().join(format!(
                "target/debug/missing-watch-fixture{}",
                std::env::consts::EXE_SUFFIX
            )))
            .output()
            .unwrap();
            assert!(output.status.success(), "{stderr}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap().trim(),
                format!("{value}|{value}"),
                "a missing watch must refresh both env and generated output: {stderr}"
            );
            assert_eq!(
                std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
                "run\n".repeat(index + 1),
                "the script body must execute despite an existing prediction"
            );
        }
    }
}

/// Cargo runs a script again when the script of a dependency with `links` ran,
/// so what a script reads through a `DEP_*` path needs no declaration.
#[test]
fn changed_file_behind_a_dependency_path_executes_build_script_again() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    // As Cargo names it, where the temporary directory is behind a link.
    let root = root.path().canonicalize().unwrap();
    let project = root.join("app");
    let value = root.join("dep/include/value.txt");
    for directory in ["dep/src", "dep/include", "app/src"] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    for (path, contents) in [
        (
            "dep/Cargo.toml",
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlinks = \"native\"\n",
        ),
        ("dep/src/lib.rs", ""),
        (
            "dep/build.rs",
            r#"fn main() {
    let package = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=include/value.txt");
    println!("cargo:include={package}/include");
}
"#,
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
        ),
        (
            "app/build.rs",
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let include = std::env::var("DEP_NATIVE_INCLUDE").unwrap();
    let value = std::fs::read_to_string(format!("{include}/value.txt")).unwrap();
    println!("cargo:rustc-env=VALUE={}", value.trim());
    let runs = std::path::Path::new(&include).join("../../runs");
    let earlier = std::fs::read_to_string(&runs).unwrap_or_default();
    std::fs::write(runs, earlier + "x").unwrap();
}
"#,
        ),
        (
            "app/src/main.rs",
            "fn main() { println!(\"{}\", env!(\"VALUE\")); }\n",
        ),
    ] {
        std::fs::write(root.join(path), contents).unwrap();
    }
    let build = |name: &str| {
        build_with(
            &project,
            store.path(),
            &reports.path().join(name),
            &[("MBX_TARGET_VIEWS", "false")],
        );
        let program = project
            .join("target/debug/app")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let output = Command::new(program).output().unwrap();
        let printed = String::from_utf8(output.stdout).unwrap();
        let runs = std::fs::read_to_string(root.join("runs")).unwrap().len();
        (printed.trim().to_string(), runs)
    };
    let write = |contents: &str| {
        std::fs::write(&value, contents).unwrap();
        // Cargo compares times, and some file systems keep whole seconds.
        filetime_compat::set_file_mtime(
            &value,
            filetime::FileTime::from_unix_time(
                filetime::FileTime::now().unix_seconds() - 60
                    + contents.trim().parse::<i64>().unwrap(),
                0,
            ),
        )
        .unwrap();
    };
    write("1");
    assert_eq!(build("cold"), ("1".into(), 1));
    std::fs::remove_dir_all(project.join("target")).unwrap();
    assert_eq!(build("unchanged"), ("1".into(), 1), "restored");
    write("2");
    std::fs::remove_dir_all(project.join("target")).unwrap();
    assert_eq!(build("changed"), ("2".into(), 2));
    write("1");
    std::fs::remove_dir_all(project.join("target")).unwrap();
    assert_eq!(build("changed-back"), ("1".into(), 2), "restored");
    // An ordinary rebuild, where Cargo has to see a file newer than its last.
    write("3");
    let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    filetime_compat::set_file_mtime(&value, filetime::FileTime::from_system_time(newer)).unwrap();
    assert_eq!(build("kept-target"), ("3".into(), 3));
}

#[test]
fn changed_declared_environment_executes_build_script_again() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_execution_cached_project(project.path(), true);
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
        &[("EXECUTION_CACHE_MODE", "first")],
    );
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
        &[("EXECUTION_CACHE_MODE", "second")],
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
        "2"
    );
}

/// A script may watch a token or a database URL, and the action descriptor is
/// a blob that a shared cache receives, so it must name values by digest only.
#[test]
fn build_script_environment_values_are_not_stored_in_the_cache() {
    const DECLARED: [&str; 2] = ["declared-canary-7f3a9", "declared-canary-02c4e"];
    const PACKAGE: &str = "package-canary-5d1e8";
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let checkouts = [(); 3].map(|()| tempfile::tempdir().unwrap());
    // Which value each checkout builds with, the last repeating the first.
    let values = [DECLARED[0], DECLARED[1], DECLARED[0]];
    for (index, (checkout, value)) in checkouts.iter().zip(values).enumerate() {
        write_execution_cached_project(checkout.path(), true);
        let manifest = checkout.path().join("Cargo.toml");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text.push_str(&format!("description = \"{PACKAGE}\"\n"));
        std::fs::write(manifest, text).unwrap();
        build_with(
            checkout.path(),
            store.path(),
            &reports.path().join(format!("{index}.json")),
            &[("EXECUTION_CACHE_MODE", value)],
        );
    }
    let ran = checkouts
        .each_ref()
        .map(|checkout| checkout.path().join("target/runs").exists());
    assert_eq!(
        ran,
        [true, true, false],
        "a changed value should run the script, and a repeated one should not"
    );

    let mut descriptors = Vec::new();
    for path in find_files(&store.path().join("actions"), |_| true) {
        let bytes = std::fs::read(&path).unwrap();
        for canary in DECLARED.into_iter().chain([PACKAGE]) {
            assert!(
                !bytes
                    .windows(canary.len())
                    .any(|window| window == canary.as_bytes()),
                "{canary} was stored in {}",
                path.display()
            );
        }
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && value["kind"] == "build-script"
            && value.get("cargo_environment").is_some()
        {
            descriptors.push(value);
        }
    }
    assert_eq!(descriptors.len(), 2, "one descriptor for each value");
    for descriptor in &descriptors {
        for value in [
            &descriptor["environment"]["EXECUTION_CACHE_MODE"],
            &descriptor["cargo_environment"]["CARGO_PKG_DESCRIPTION"],
        ] {
            assert_eq!(value.as_str().map(str::len), Some(64), "{descriptor}");
        }
    }

    let output = mbx_command()
        .current_dir(checkouts[2].path())
        .env("MBX_CACHE_DIR", store.path())
        .args(["explain", "--last"])
        .output()
        .unwrap();
    let explained = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{explained}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn build_script_without_declared_inputs_uses_the_package_tree() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    write_default_input_project(first.path(), log.path());
    write_default_input_project(second.path(), log.path());
    build(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &[],
    );
    assert_eq!(std::fs::read_to_string(log.path()).unwrap(), "run\n");
    assert!(count(&warm, "hits") >= 1, "build script should hit: {warm}");
}

#[test]
fn a_changed_implicit_package_input_executes_the_build_script_again() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    write_default_input_project(project.path(), log.path());
    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    std::fs::write(project.path().join("input.txt"), "second\n").unwrap();
    build(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
    );
    assert_eq!(std::fs::read_to_string(log.path()).unwrap(), "run\nrun\n");
}

/// A build script that looks up its cached run and misses runs again, and
/// that run is the lookup's miss. Before, it was recorded as neither, so the
/// summary's hits and misses fell short of its lookups.
#[test]
fn a_build_script_that_misses_counts_its_run_as_the_miss() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_execution_cached_project(project.path(), true);
    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    // A declared input changes, so the prediction still names this run but
    // its action no longer matches the one that was stored.
    std::fs::write(project.path().join("input.txt"), "second\n").unwrap();
    let rebuilt = build(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
    );

    assert_eq!(
        std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
        "2",
        "the changed input should run the build script again"
    );
    assert!(
        count(&rebuilt, "misses") >= 1,
        "the run should be a miss: {rebuilt}"
    );
    assert_eq!(
        count(&rebuilt, "lookups"),
        count(&rebuilt, "hits") + count(&rebuilt, "misses"),
        "every lookup should end as a hit or a miss: {rebuilt}"
    );
}

#[test]
fn build_script_execution_cache_can_be_turned_off() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_execution_cached_project(first.path(), true);
    write_execution_cached_project(second.path(), true);
    build(
        first.path(),
        store.path(),
        &reports.path().join("enabled.json"),
    );
    let disabled = [("MBX_BUILD_SCRIPT_EXECUTION", "0")];
    build_with(
        second.path(),
        store.path(),
        &reports.path().join("disabled.json"),
        &disabled,
    );
    assert_eq!(
        std::fs::read_to_string(second.path().join("target/runs")).unwrap(),
        "1",
        "the opt-out should execute the build script instead of restoring it"
    );
}

#[test]
fn installed_build_script_wrapper_is_transparent_outside_an_mbx_session() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_execution_cached_project(project.path(), true);
    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    std::fs::write(project.path().join("input.txt"), "second\n").unwrap();

    let status = Command::new(cargo())
        .current_dir(project.path())
        .args(["build", "--offline"])
        .env_remove("MBX_SOCKET")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        std::fs::read_to_string(project.path().join("target/runs")).unwrap(),
        "2"
    );
}

/// Write a fixture whose build script generates code, used as `generated` says.
#[test]
fn a_second_build_of_an_out_dir_reader_compiles_nothing() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_generated_project(project.path(), Generated::Include);

    build(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
    );
    let (again, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("again.json"),
        &[],
    );

    // Cargo announces every unit it runs rustc for, including one mbx never
    // looks up, so its own output is the complete answer.
    assert!(
        !stderr.contains("Compiling "),
        "Cargo should find the OUT_DIR reader fresh: {stderr}"
    );
    assert_eq!(
        count(&again, "hits") + count(&again, "misses") + count(&again, "unconsulted"),
        0,
        "{again}"
    );
}

/// `env!` may read a token. The action descriptor and the dep-info are stored
/// beside the result, and a shared cache receives both, so neither may hold the
/// value. A restored dep-info has to hold it again, or Cargo would rebuild.
#[test]
fn environment_values_are_kept_out_of_descriptors_and_dep_info() {
    const SECRET: [&str; 2] = ["environment-canary-7f3a9", "environment-canary-02c4e"];
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let checkouts = [(); 2].map(|()| tempfile::tempdir().unwrap());
    for checkout in &checkouts {
        write_project(checkout.path());
        std::fs::write(
            checkout.path().join("src/lib.rs"),
            "pub fn length() -> usize { env!(\"MBX_TEST_SECRET\").len() }\n",
        )
        .unwrap();
    }
    let build = |checkout: &Path, value: &str, report: &str| {
        cargo_with(
            checkout,
            store.path(),
            &reports.path().join(report),
            &["build", "--release", "--offline"],
            &[("MBX_TEST_SECRET", value), ("MBX_SHARED_INCREMENTAL", "0")],
        )
        .0
    };
    let dep_info_has = |checkout: &Path, value: &str| {
        let record = format!("# env-dep:MBX_TEST_SECRET={value}\n");
        let dep_info = find_files(&checkout.join("target"), |path| {
            path.extension().is_some_and(|extension| extension == "d")
        });
        dep_info
            .iter()
            .any(|path| std::fs::read_to_string(path).unwrap().contains(&record))
    };

    build(checkouts[0].path(), SECRET[0], "first.json");
    let restored = build(checkouts[1].path(), SECRET[0], "restored.json");
    assert_eq!(restored["hits"].as_u64(), Some(1), "{restored}");
    assert!(dep_info_has(checkouts[1].path(), SECRET[0]));
    let fresh = build(checkouts[1].path(), SECRET[0], "fresh.json");
    assert_eq!(
        (fresh["hits"].as_u64(), fresh["misses"].as_u64()),
        (Some(0), Some(0)),
        "Cargo should read the restored dep-info as up to date: {fresh}"
    );

    let changed = build(checkouts[0].path(), SECRET[1], "changed.json");
    assert_eq!(changed["hits"].as_u64(), Some(0), "{changed}");
    let output = mbx_command()
        .current_dir(checkouts[0].path())
        .env("MBX_CACHE_DIR", store.path())
        .args(["explain", "--last"])
        .output()
        .unwrap();
    let explained = String::from_utf8_lossy(&output.stderr);
    assert!(
        explained.contains("environment MBX_TEST_SECRET"),
        "{explained}"
    );
    assert!(!explained.contains("canary"), "{explained}");

    // The compiled library holds the value, so only text is held to this.
    let mut descriptors = 0;
    let mut dep_info = 0;
    for path in find_files(&store.path().join("actions"), |_| true) {
        let Ok(text) = String::from_utf8(std::fs::read(&path).unwrap()) else {
            continue;
        };
        assert!(
            !text.contains("canary"),
            "a value was stored in {}: {text}",
            path.display()
        );
        descriptors += usize::from(text.contains("\"MBX_TEST_SECRET\":\""));
        dep_info += usize::from(text.contains("# env-dep:MBX_TEST_SECRET="));
    }
    // With the value removed, the two dep-info files are one blob.
    assert_eq!((descriptors, dep_info), (2, 1));
}

fn write_generated_project(directory: &Path, generated: Generated) {
    if matches!(generated, Generated::Dependent) {
        write_dependent_generated_project(directory);
        return;
    }
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n         [lints.rust]\nunexpected_cfgs = { level = \"allow\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        "use std::{env, fs, path::PathBuf};\n         fn main() {\n         \u{20}   let out = PathBuf::from(env::var(\"OUT_DIR\").unwrap());\n         \u{20}   fs::write(out.join(\"generated.rs\"), \"pub const VALUE: u32 = 7;\\n\").unwrap();\n         \u{20}   println!(\"cargo:rustc-cfg=generated\");\n         }\n",
    )
    .unwrap();
    let lib = match generated {
        // Handled above: this shape is a workspace, not one package.
        Generated::Dependent => unreachable!("the dependent fixture writes its own tree"),
        Generated::Cfg => "#[cfg(generated)]\npub fn value() -> u32 { 7 }\n".to_string(),
        Generated::Include => {
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\npub fn value() -> u32 { VALUE }\n"
                .to_string()
        }
        Generated::Text => {
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
             pub const WHERE: &str = env!(\"OUT_DIR\");\n\
             pub fn value() -> u32 { VALUE }\n"
                .to_string()
        }
        Generated::Divergent => {
            std::fs::write(
                directory.join("build.rs"),
                "use std::{env, fs, path::PathBuf};\n         fn main() {\n         \u{20}   let out = PathBuf::from(env::var(\"OUT_DIR\").unwrap());\n         \u{20}   fs::write(out.join(\"generated.rs\"), format!(\"pub const VALUE: u32 = 7;\\npub const HERE: &str = {:?};\\n\", env::var(\"CARGO_MANIFEST_DIR\").unwrap())).unwrap();\n         \u{20}   println!(\"cargo:rustc-cfg=generated\");\n         }\n",
            )
            .unwrap();
            "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\npub fn value() -> u32 { VALUE }\n"
                .to_string()
        }
    };
    std::fs::write(directory.join("src/lib.rs"), lib).unwrap();
    generate_lockfile(directory);
}

/// Two crates: one reading `OUT_DIR`, and one that only depends on it.
///
/// The build script is the same one the single-crate fixtures use, so the inner
/// crate is keyed to its checkout. The outer crate reads nothing remapped, and
/// shares only if the artifact it consumes is identical in both checkouts.
fn write_dependent_generated_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("inner/src")).unwrap();
    std::fs::create_dir_all(directory.join("outer/src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"inner\", \"outer\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("inner/Cargo.toml"),
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lints.rust]\nunexpected_cfgs = { level = \"allow\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("inner/build.rs"),
        "use std::{env, fs, path::PathBuf};\n         fn main() {\n         \u{20}   let out = PathBuf::from(env::var(\"OUT_DIR\").unwrap());\n         \u{20}   fs::write(out.join(\"generated.rs\"), \"pub const VALUE: u32 = 7;\\n\").unwrap();\n         }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("inner/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\npub fn value() -> u32 { VALUE }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("outer/Cargo.toml"),
        "[package]\nname = \"outer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ninner = { path = \"../inner\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("outer/src/lib.rs"),
        "pub fn value() -> u32 { inner::value() }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Turning sharing off changes nothing for a compilation that only uses a
/// build-script cfg, and leaves one that consumes `OUT_DIR` with the value
/// Cargo gave it: keyed to its checkout.
#[test]
fn out_dir_remapping_can_be_turned_off() {
    let disabled = [("MBX_SHARE_OUT_DIR", "0")];
    for (generated, expect_hits) in [(Generated::Cfg, true), (Generated::Include, false)] {
        assert_eq!(
            two_checkouts_share(generated, &disabled),
            expect_hits,
            "the opt-out changed the wrong shape"
        );
    }
}

/// A compilation that reads `OUT_DIR` shares between checkouts whose generated
/// sources are the same bytes, whether or not it keeps the path.
///
/// Both checkouts hand rustc the same stable path, so a crate that keeps the
/// value, or derives anything from it, embeds the same thing in both; no claim
/// that the artifact ignores the path is needed, or made.
#[test]
fn a_compilation_that_reads_out_dir_shares_between_checkouts_with_the_same_generated_sources() {
    for generated in [Generated::Include, Generated::Text] {
        assert!(
            two_checkouts_share(generated, &[]),
            "a compilation reading identical generated sources was not shared"
        );
    }
}

/// Proc macros run inside rustc, rather than in the build script. In
/// particular Tauri writes assets after Cargo's build script has finished.
#[cfg(unix)]
#[test]
fn a_proc_macro_can_write_to_out_dir_with_sharing_enabled() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    // Metadata-only compilation is cacheable even with mixed crate types.
    // The linked mixed invocation normally bypasses the cache, and should
    // continue to get a writable OUT_DIR without having to retry.
    for (case, (action, mode, expected_diagnostic, writes_output)) in [
        ("check", "io", None, true),
        // The consuming crate must run again in a second checkout, not
        // restore an artifact that would skip its write into Cargo's tree.
        ("check", "io", None, true),
        ("check", "tauri", None, true),
        ("check", "panic", None, true),
        ("check", "panic_follow_on", None, true),
        ("check", "derive", None, true),
        ("check", "attribute", None, true),
        ("check", "io_follow_on", None, true),
        (
            "check",
            "unrelated_panic",
            Some("Permission denied would not explain this unrelated panic"),
            false,
        ),
        ("build", "io", None, true),
        ("test", "tauri", None, true),
        ("clippy", "tauri", None, true),
        (
            "check",
            "unrelated",
            Some("primary unrelated failure"),
            false,
        ),
        (
            "check",
            "retry_fails",
            Some("primary shared OUT_DIR failure"),
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if action == "clippy"
            && !Command::new(cargo())
                .args(["clippy", "--version"])
                .status()
                .is_ok_and(|status| status.success())
        {
            continue;
        }
        let project = tempfile::tempdir().unwrap();
        let path = project.path();
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::create_dir_all(path.join("writer/src")).unwrap();
        std::fs::create_dir_all(path.join("ui/src")).unwrap();
        std::fs::write(
            path.join("Cargo.toml"),
            r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["staticlib", "cdylib", "rlib"]

[dependencies]
ui = { path = "ui" }
"#,
        )
        .unwrap();
        // The application sees only an ordinary rlib extern, as with Tauri.
        std::fs::write(
            path.join("ui/Cargo.toml"),
            r#"[package]
name = "ui"
version = "0.1.0"
edition = "2021"

[dependencies]
writer = { path = "../writer" }
"#,
        )
        .unwrap();
        std::fs::write(
            path.join("ui/src/lib.rs"),
            "pub use writer::{WriteToOutDir, write_to_out_dir, write_to_out_dir_attr};\n",
        )
        .unwrap();
        std::fs::write(
            path.join("writer/Cargo.toml"),
            r#"[package]
name = "writer"
version = "0.1.0"
edition = "2021"

[lib]
proc-macro = true
"#,
        )
        .unwrap();
        std::fs::write(
            path.join("writer/src/lib.rs"),
            r#"use proc_macro::TokenStream;

fn write_output() -> std::io::Result<()> {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("macro-output"), b"written by rustc")
}

#[proc_macro_derive(WriteToOutDir)]
pub fn write_derive(_: TokenStream) -> TokenStream {
    write_output().unwrap();
    "pub struct Generated;".parse().unwrap()
}

#[proc_macro_attribute]
pub fn write_to_out_dir_attr(_: TokenStream, item: TokenStream) -> TokenStream {
    write_output().unwrap();
    item
}

#[proc_macro]
pub fn write_to_out_dir(input: TokenStream) -> TokenStream {
    let mode = input.to_string();
    let result = write_output();
    let error = match (mode.as_str(), result) {
        ("panic", Err(error)) => panic!("OUT_DIR write failed: {error}"),
        ("panic_follow_on", write) => {
            write.unwrap();
            return "pub struct Generated;".parse().unwrap();
        }
        ("io_follow_on", Ok(())) => return "pub struct Generated;".parse().unwrap(),
        ("unrelated_panic", _) => panic!("Permission denied would not explain this unrelated panic"),
        ("unrelated", _) => "primary unrelated failure".to_owned(),
        ("tauri", Err(_)) => "OUT_DIR env var is not set, do you have a build script?".to_owned(),
        ("retry_fails", Err(error)) => format!("primary shared OUT_DIR failure: {error}"),
        ("retry_fails", Ok(())) => "secondary retry failure".to_owned(),
        (_, Err(error)) => error.to_string(),
        (_, Ok(())) => return TokenStream::new(),
    };
    format!("compile_error!({error:?});").parse().unwrap()
}
"#,
        )
        .unwrap();
        std::fs::write(path.join("build.rs"), "fn main() {}\n").unwrap();
        let macro_use = match mode {
            "derive" => "#[derive(ui::WriteToOutDir)] pub struct DeriveInput;\npub fn uses_generated(_: Generated) {}\n".to_owned(),
            "attribute" => "#[ui::write_to_out_dir_attr] pub struct Generated;\npub fn uses_generated(_: Generated) {}\n".to_owned(),
            "panic_follow_on" => format!("ui::write_to_out_dir!({mode});\npub fn uses_generated(_: Generated) {{}}\n"),
            "io_follow_on" => format!("ui::write_to_out_dir!({mode});\npub use Generated as Wrapped;\n"),
            _ => format!("ui::write_to_out_dir!({mode});\n"),
        };
        std::fs::write(
            path.join("src/lib.rs"),
            format!("pub const OUT: &str = env!(\"OUT_DIR\");\n{macro_use}"),
        )
        .unwrap();
        generate_lockfile(path);
        let result = isolated_cargo_command(
            mbx_command(),
            path,
            store.path(),
            &reports.path().join(format!("{case}-{action}-{mode}.json")),
            &[action, "--offline"],
            &[("MBX_SHARE_OUT_DIR", "1")],
        )
        .output()
        .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        if let Some(diagnostic) = expected_diagnostic {
            assert!(!result.status.success(), "{action}/{mode}: {stderr}");
            assert!(stderr.contains(diagnostic), "{action}/{mode}: {stderr}");
            assert!(!stderr.contains("secondary retry failure"), "{stderr}");
        } else {
            assert!(result.status.success(), "{action}/{mode}: {stderr}");
            assert!(!stderr.contains("Permission denied"), "{stderr}");
            assert!(!stderr.contains("OUT_DIR env var is not set"), "{stderr}");
        }
        let outputs = find_files(&path.join("target"), |path| {
            file_name_is(path, |name| name == "macro-output")
        });
        assert_eq!(
            outputs.len(),
            usize::from(writes_output),
            "{action}/{mode}: {outputs:?}"
        );
        if let Some(output) = outputs.first() {
            assert_eq!(std::fs::read(output).unwrap(), b"written by rustc");
        }
        let shared = store.path().join("out-dirs");
        // The macro must never write into a shared tree. A sibling unit of
        // the package may copy Cargo's OUT_DIR after the retry wrote to it,
        // which publishes a read-only, content-addressed copy; a file the
        // macro wrote itself would be writable.
        if shared.is_dir() {
            for copy in find_files(&shared, |path| {
                file_name_is(path, |name| name == "macro-output")
            }) {
                assert!(
                    std::fs::metadata(&copy).unwrap().permissions().readonly(),
                    "{action}/{mode}: {} was written, not copied",
                    copy.display()
                );
            }
        }
    }
}

/// A build script may declare a dependence on `OUT_DIR` itself, as the
/// `build-rs` crate does. The shim swaps `OUT_DIR` for a stable copy while
/// rustc runs, and the declaration must neither read as a changed input nor
/// key the compilation to its checkout.
#[test]
fn a_build_script_depending_on_out_dir_shares_between_checkouts() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let settings = [
        ("MBX_CACHE_LINKS", "0"),
        ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
    ];
    let mut hits = 0;
    for name in ["first", "second"] {
        let project = tempfile::tempdir().unwrap();
        write_generated_project(project.path(), Generated::Include);
        let script = project.path().join("build.rs");
        let source = std::fs::read_to_string(&script).unwrap().replace(
            "fn main() {",
            "fn main() {\n    println!(\"cargo::rerun-if-env-changed=OUT_DIR\");",
        );
        std::fs::write(&script, source).unwrap();
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{name}.json")),
            &settings,
        );
        assert!(
            !stderr.contains("compilation result was discarded"),
            "{stderr}"
        );
        hits = count(&stats, "hits");
    }
    assert!(hits > 0, "the second checkout reused nothing");
    // The generated build script's own compilation hits either way, so the
    // OUT_DIR reader is checked by crate.
    let outcomes = second_build_outcomes(store.path());
    assert_eq!(
        outcomes.get("fixture").map(String::as_str),
        Some("hit"),
        "the OUT_DIR reader recompiled: {outcomes:?}"
    );
}

/// Generated sources that differ between checkouts are different inputs, and
/// the compilation that reads them is keyed to its own.
#[test]
fn a_compilation_reading_divergent_generated_sources_is_not_shared() {
    assert!(
        !two_checkouts_share(Generated::Divergent, &[]),
        "generated sources carrying the checkout path were shared"
    );
}

/// A workspace member that reads `OUT_DIR` is restored rather than rebuilt,
/// so the crate above it consumes the same artifact in both checkouts and
/// shares too. The pair is checked by crate: the fixture also compiles a build
/// script, which shares either way and would hide a dependent still rebuilding
/// behind the session total.
#[test]
fn a_workspace_member_reading_out_dir_shares_with_its_dependents() {
    let (store, _) = two_checkouts(Generated::Dependent, &[]);
    let outcomes = second_build_outcomes(store.path());
    assert_eq!(
        outcomes.get("inner").map(String::as_str),
        Some("hit"),
        "the crate that read OUT_DIR recompiled: {outcomes:?}"
    );
    assert_eq!(
        outcomes.get("outer").map(String::as_str),
        Some("hit"),
        "its dependent recompiled: {outcomes:?}"
    );
}

/// Cargo's freshness check sees the stable tree as ordinary input files, so a
/// checkout that restored a compilation reading it is fresh on the next build:
/// nothing reaches the shim at all.
#[test]
fn a_restored_out_dir_reader_stays_fresh_for_cargo() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_generated_project(first.path(), Generated::Text);
    write_generated_project(second.path(), Generated::Text);
    let settings = [
        ("MBX_CACHE_LINKS", "0"),
        ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
    ];
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );
    assert!(
        count(&warm, "hits") > 0,
        "the second checkout should restore: {warm}"
    );

    let (again, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("again.json"),
        &settings,
    );

    assert_eq!(
        count(&again, "lookups"),
        0,
        "cargo should have found everything fresh: {again}\n{stderr}"
    );
    assert!(
        !stderr.contains("Compiling"),
        "cargo should have compiled nothing: {stderr}"
    );
}

/// Mapping the workspace root still stops a checkout path recorded by rustc
/// itself from reaching the artifact, which is what makes the rebuilt member
/// match; with the generated sources stable as well, both crates share.
#[test]
fn mapping_the_workspace_root_keeps_the_dependents_of_an_out_dir_reader_sharing() {
    let mapped = [("MBX_SHARE_WORKSPACE_ROOT", "1")];
    let (store, _) = two_checkouts(Generated::Dependent, &mapped);
    let outcomes = second_build_outcomes(store.path());
    assert_eq!(
        outcomes.get("outer").map(String::as_str),
        Some("hit"),
        "the dependent recompiled: {outcomes:?}"
    );
    assert_eq!(
        outcomes.get("inner").map(String::as_str),
        Some("hit"),
        "the crate that read OUT_DIR recompiled: {outcomes:?}"
    );
}

/// What the second checkout's build recorded for each crate it compiled.
///
/// A stream is named for the millisecond its build started, so sorting the
/// names orders the two builds the way `events::session_ids` does. Modification
/// times would not: a filesystem that records them coarsely can give both
/// streams the same one, and the later build would be chosen by directory
/// order.
fn second_build_outcomes(store: &Path) -> std::collections::BTreeMap<String, String> {
    let directory = store.join("actions/sessions/v1");
    let mut streams: Vec<std::path::PathBuf> = std::fs::read_dir(&directory)
        .expect("a session directory should exist")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    streams.sort();
    assert_eq!(
        streams.len(),
        2,
        "two builds should record one stream each, found {streams:?}"
    );
    std::fs::read_to_string(streams.pop().unwrap())
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["type"] == "action")
        .filter_map(|event| {
            Some((
                event["crate_name"].as_str()?.to_string(),
                event["outcome"]["kind"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// Build the same fixture in two checkouts, reporting whether the second one
/// reused anything from the first.
/// Whether the *crate* shares, which is what every caller here is asking.
///
/// Native links are left out rather than counted: a build script's own binary
/// reads no `OUT_DIR` -- the value is handed to it when it runs, long after it
/// compiles -- so it shares between these checkouts whatever the crate does,
/// and counting it would answer a question nobody asked.
fn two_checkouts_share(generated: Generated, settings: &[(&str, &str)]) -> bool {
    let (_store, stats) = two_checkouts(generated, settings);
    count(&stats, "hits") > 0
}

/// Build the same fixture in two checkouts of it, handing back the store so a
/// caller can read what the second build recorded rather than only its totals.
fn two_checkouts(
    generated: Generated,
    settings: &[(&str, &str)],
) -> (tempfile::TempDir, serde_json::Value) {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_generated_project(first.path(), generated);
    write_generated_project(second.path(), generated);

    let settings: Vec<(&str, &str)> = [
        ("MBX_CACHE_LINKS", "0"),
        ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
    ]
    .into_iter()
    .chain(settings.iter().copied())
    .collect();
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let (stats, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );
    (store, stats)
}

/// Coverage instrumentation writes the checkout's source paths into the
/// artifact, and `llvm-cov` reads them back, so an rlib restored into another
/// checkout would report the first checkout's files.
#[test]
fn coverage_builds_do_not_restore_another_checkouts_artifacts() {
    let hits_in_second_checkout = |settings: &[(&str, &str)]| {
        let store = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(first.path());
        write_project(second.path());
        build_with(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
            settings,
        );
        let (stats, _) = build_with(
            second.path(),
            store.path(),
            &reports.path().join("second.json"),
            settings,
        );
        count(&stats, "hits")
    };

    assert_eq!(
        hits_in_second_checkout(&[("RUSTFLAGS", "-C instrument-coverage")]),
        0,
        "a coverage build should compile in the checkout it runs in"
    );
    // Sharing the workspace root remaps the recorded paths, which is what
    // makes a shared artifact correct.
    assert!(
        hits_in_second_checkout(&[
            ("RUSTFLAGS", "-C instrument-coverage"),
            ("MBX_SHARE_WORKSPACE_ROOT", "1"),
        ]) > 0,
        "remapped coverage builds should share between checkouts"
    );
}

#[test]
fn an_empty_store_reports_nothing() {
    let store = tempfile::tempdir().unwrap();
    let output = mbx_command()
        .args(["cache", "stats"])
        .env("MBX_CACHE_DIR", store.path())
        .output()
        .expect("mbx should run");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("objects: 0"), "unexpected output: {stdout}");
}

#[test]
fn forwards_non_build_cargo_subcommands() {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();

    let output = mbx_command()
        .current_dir(root.path())
        .args(["new", "--vcs", "none", "new-project"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx new should run");
    assert!(
        output.status.success(),
        "mbx new failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.path().join("new-project/Cargo.toml").is_file());

    let initialized = root.path().join("initialized-project");
    std::fs::create_dir(&initialized).unwrap();
    let output = mbx_command()
        .current_dir(&initialized)
        .args(["init", "--vcs", "none"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx init should run");
    assert!(
        output.status.success(),
        "mbx init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(initialized.join("Cargo.toml").is_file());
}

#[test]
fn a_build_records_the_checkout_it_ran_in() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    build(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
    );

    // The record is what later tells the collector this checkout exists, so a
    // build that leaves none has silently opted out of being protected.
    let records = store.path().join("actions/checkouts/v1");
    assert!(
        tree_bytes(&records) > 0,
        "the build should record its checkout under {}",
        records.display()
    );
}

#[test]
fn a_failed_build_records_the_compilations_it_completed() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_partially_failing_project(project.path());

    let output = mbx_command()
        .current_dir(project.path())
        .args(["build", "--workspace", "--offline"])
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_GC_AUTO", "0")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_INCREMENTAL")
        // A test run that is itself under mbx would otherwise hand its
        // wrapper down, and the build under test would defer to it and
        // record nothing.
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("mbx should run");

    assert!(!output.status.success(), "the bad member should fail");
    assert!(
        tree_bytes(&store.path().join("actions/task-manifests/v1")) > 0,
        "the successful dependency should still be recorded as reachable"
    );
}

#[test]
fn a_build_sweeps_the_store_to_its_budget() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let (_, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        // A one-byte budget swept every build: nothing this build stored can
        // stay, so the sweep is unambiguous.
        &[
            ("MBX_GC_AUTO", "1"),
            ("MBX_GC_MAX_SIZE", "1"),
            ("MBX_GC_INTERVAL", "0"),
        ],
    );

    // The sweep runs after the build has exited, in a process of its own, so
    // the build that scheduled it has nothing to say about it yet.
    assert!(
        !stderr.contains("mbx[gc]:"),
        "the build should not wait for the sweep: {stderr}"
    );
    wait_for_sweep_report(store.path());
    let stats = mbx(store.path(), &["cache", "stats"]);
    assert!(
        stats.contains("objects: 0"),
        "the store should be swept empty: {stats}"
    );

    // Collection is off for the build that reports, so what it says can only
    // be the sweep that already happened.
    let (_, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &[("MBX_GC_AUTO", "0")],
    );

    assert!(
        stderr.contains("mbx[gc]: an earlier background collection (finished ")
            && stderr.contains("): evicted"),
        "the next build should say what the sweep evicted: {stderr}"
    );
    assert!(
        !store
            .path()
            .join("actions/gc/v1/last-sweep-report")
            .exists(),
        "the report should be said once"
    );
}

#[test]
fn a_cargo_hardlink_build_runs_the_automatic_collector() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let install = tempfile::tempdir().unwrap();
    write_project(project.path());

    // Copy first so the real hardlink works even when the test binary and
    // temporary storage live on different filesystems. A symlink does not
    // reproduce this: current_exe() can resolve it back to the mbx basename.
    let executable = install
        .path()
        .join(format!("mbx{}", std::env::consts::EXE_SUFFIX));
    let shim = install
        .path()
        .join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_mbx"), &executable).unwrap();
    std::fs::hard_link(&executable, &shim).unwrap();
    let (stats, stderr) = cargo_with_command(
        isolated_command(&shim),
        project.path(),
        store.path(),
        &install.path().join("build.json"),
        &["build", "--offline"],
        &[
            ("MBX_GC_AUTO", "1"),
            ("MBX_GC_MAX_SIZE", "1"),
            ("MBX_GC_INTERVAL", "0"),
            ("MBX_LOG", "mbx::cli::gc=debug"),
        ],
    );
    assert!(
        count(&stats, "stored_bytes") > 0,
        "the shim must cache the build: {stats}"
    );
    assert!(
        !stderr.contains("the automatic sweep runs in the foreground"),
        "the build must launch the detached collector: {stderr}"
    );
    wait_for_sweep_report(store.path());
    let stats = mbx(store.path(), &["cache", "stats"]);
    assert!(
        stats.contains("objects: 0"),
        "the collector must evict the stored objects: {stats}"
    );
    let log = std::fs::read_to_string(store.path().join("actions/gc/v1/sweep.log")).unwrap();
    // Foreground fallback can also evict objects and leave a report, but its
    // diagnostics go to the build's stderr, not the detached collector's log.
    assert!(
        log.contains("the automatic sweep freed"),
        "the detached collector must complete a sweep: {log}"
    );
    assert!(
        !log.contains("no such command"),
        "the collector must not run Cargo: {log}"
    );
}

#[cfg(unix)]
#[test]
fn a_low_disk_floor_starts_collection_before_the_build_ends() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_dependent_project(project.path());

    // Hold the first real compilation until the test has observed that Cargo
    // is alive, then keep the dependent compiler alive until the detached
    // collector claims its stamp.
    let wrapper = project.path().join("delayed-rustc");
    let compiled = project.path().join("compiler-finished");
    let release = project.path().join("release-compiler");
    let stamp = store.path().join("actions/gc/v1/last-sweep");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\n\"$TEST_REAL_RUSTC\" \"$@\"\nstatus=$?\ncase \" $* \" in\n  *\" --crate-name base \"*)\n    if [ \"$status\" -eq 0 ]; then\n      : > \"$TEST_COMPILER_FINISHED\"\n      while [ ! -e \"$TEST_RELEASE_COMPILER\" ]; do sleep 0.02; done\n    fi\n    ;;\n  *\" --crate-name above \"*)\n    if [ \"$status\" -eq 0 ]; then\n      attempts=0\n      while [ ! -e \"$TEST_SWEEP_STAMP\" ] && [ \"$attempts\" -lt 1500 ]; do\n        sleep 0.02\n        attempts=$((attempts + 1))\n      done\n    fi\n    ;;\nesac\nexit \"$status\"\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();

    let report = reports.path().join("build.json");
    let real_rustc = which::which("rustc").unwrap();
    let mut command = isolated_cargo_command(
        mbx_command(),
        project.path(),
        store.path(),
        &report,
        &["check", "--offline"],
        &[
            ("MBX_GC_AUTO", "1"),
            ("MBX_GC_MIN_FREE_SIZE", "1PiB"),
            ("MBX_GC_MAX_SIZE", "1"),
            ("MBX_GC_INTERVAL", "1h"),
            ("RUSTC", wrapper.to_str().unwrap()),
            ("TEST_REAL_RUSTC", real_rustc.to_str().unwrap()),
            ("TEST_COMPILER_FINISHED", compiled.to_str().unwrap()),
            ("TEST_RELEASE_COMPILER", release.to_str().unwrap()),
            ("TEST_SWEEP_STAMP", stamp.to_str().unwrap()),
        ],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = BuildChildGuard::new(command.spawn().expect("mbx should run"));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !compiled.exists() && std::time::Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the build exited before the compiler could be released"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        compiled.exists(),
        "the compiler did not reach the test barrier"
    );

    std::fs::write(&release, b"").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !stamp.exists() && std::time::Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the build ended before the low-disk sweep was claimed"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        stamp.exists(),
        "the low-disk collector was not claimed while the build was running"
    );

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A dozen builds at once can outgrow every budget inside one `gc.interval`.
/// Once the disk has lost more than `gc.max_growth_size` since the last
/// collection, the next build sweeps without waiting the hour out.
#[test]
fn a_disk_that_lost_more_than_the_growth_limit_is_swept_before_the_interval() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let environment = [
        ("MBX_GC_AUTO", "1"),
        // Something to evict, so the first sweep leaves a report to wait for.
        ("MBX_GC_MAX_SIZE", "1"),
        ("MBX_GC_INTERVAL", "1h"),
        ("MBX_GC_MIN_FREE_SIZE", "none"),
        ("MBX_GC_MAX_GROWTH_SIZE", "1GiB"),
    ];
    let stamp = store.path().join("actions/gc/v1/last-sweep");
    let record = store.path().join("actions/gc/v1/last-sweep-free");
    let recorded_free = || {
        std::fs::read_to_string(&record)
            .ok()
            .and_then(|record| record.split_whitespace().next()?.parse::<u64>().ok())
    };

    // Nothing has swept this store, so its first build is due a sweep.
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &environment,
    );
    wait_for_sweep_report(store.path());
    assert!(
        recorded_free().is_some(),
        "the sweep should record what the disk had free when it finished"
    );

    // As if that sweep finished ten minutes ago, inside the hour and past the
    // five-minute floor, on a disk that had far more free than any disk has.
    let swept = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stamp)
        .unwrap()
        .set_modified(swept)
        .unwrap();
    std::fs::write(
        &record,
        format!("{:>20} {:>20} {:>64}\n", u64::MAX, "-", "-"),
    )
    .unwrap();

    build_with(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &environment,
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let stamped = || std::fs::metadata(&stamp).unwrap().modified().unwrap();
    while stamped() <= swept + std::time::Duration::from_secs(300)
        || recorded_free() == Some(u64::MAX)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "growth past the limit should start a sweep inside the interval; its log says: {}",
            std::fs::read_to_string(store.path().join("actions/gc/v1/sweep.log"))
                .unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Wait for the collector a build started to leave its report.
///
/// The collector is detached from the build, so a test that wants to observe
/// what it did has to wait for it. Only a sweep that removed something leaves
/// a report; tests that call this made sure theirs does.
fn wait_for_sweep_report(store: &Path) {
    let report = store.join("actions/gc/v1/last-sweep-report");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !report.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the background sweep should finish; its log says: {}",
            std::fs::read_to_string(store.join("actions/gc/v1/sweep.log")).unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn automatic_sweeps_can_be_turned_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());

    let (_, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &[
            ("MBX_GC_MAX_SIZE", "1"),
            ("MBX_GC_INTERVAL", "0"),
            ("MBX_GC_AUTO", "0"),
        ],
    );

    assert!(
        !stderr.contains("mbx[gc]:"),
        "no sweep should run: {stderr}"
    );
    assert!(
        !store.path().join("actions/gc/v1/sweep.log").exists(),
        "no collector should have been started"
    );
    let stats = mbx(store.path(), &["cache", "stats"]);
    assert!(
        !stats.contains("objects: 0"),
        "the store should be left alone: {stats}"
    );
}

/// Two checkouts, one deleted, a budget that fits only one of them.
///
/// Plain recency would keep the deleted checkout's newer artifacts and evict
/// the surviving one's, so the survivor coming back warm is the whole claim.
#[test]
fn deleting_a_checkout_releases_what_only_it_used() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let surviving = tempfile::tempdir().unwrap();
    let deleted = tempfile::tempdir().unwrap();
    write_named_project(surviving.path(), "surviving");
    write_named_project(deleted.path(), "deleted");

    build(
        surviving.path(),
        store.path(),
        &reports.path().join("surviving.json"),
    );
    // Budget the store as it stood with one checkout in it, plus slack. The
    // slack matters: an action result is only dropped once its objects are
    // gone, which happens after eviction has already decided how deep to go, so
    // a budget set to the exact byte forces eviction one object further than
    // the arithmetic suggests. At a real budget that rounding is noise; at this
    // scale it is the whole margin.
    let budget = store_bytes(store.path()) + 4096;
    build(
        deleted.path(),
        store.path(),
        &reports.path().join("deleted.json"),
    );
    std::fs::remove_dir_all(deleted.path()).unwrap();

    mbx(store.path(), &["gc", "--max-size", &budget.to_string()]);

    // Load-bearing, not cleanup: the wipe is what forces the next build to go
    // to the store, which is the only way to see what survived the sweep.
    wipe_target(surviving.path());
    let warm = build(
        surviving.path(),
        store.path(),
        &reports.path().join("warm.json"),
    );

    assert!(
        count(&warm, "hits") > 0,
        "the surviving checkout should still be warm: {warm}"
    );
}

/// The per-compilation stream `mbx tui` reads.
mod session_events {
    use super::*;
    use std::path::PathBuf;

    /// Where session streams live, beside the rest of the store's bookkeeping.
    fn sessions_dir(store: &Path) -> PathBuf {
        store.join("actions/sessions/v1")
    }

    /// The events of the one session `store` recorded, in order.
    fn stream(store: &Path) -> Vec<serde_json::Value> {
        let directory = sessions_dir(store);
        let mut streams: Vec<PathBuf> = std::fs::read_dir(&directory)
            .expect("a session directory should exist")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .collect();
        assert_eq!(
            streams.len(),
            1,
            "one build should record exactly one stream, found {streams:?}"
        );
        let contents = std::fs::read_to_string(streams.pop().unwrap()).unwrap();
        contents
            .lines()
            .map(|line| serde_json::from_str(line).expect("every line should be JSON"))
            .collect()
    }

    fn outcomes(events: &[serde_json::Value], kind: &str) -> usize {
        events
            .iter()
            .filter(|event| event["type"] == "action" && event["outcome"]["kind"] == kind)
            .count()
    }

    #[test]
    fn a_build_records_its_compilations_between_a_start_and_its_totals() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        let cold = build(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
        );

        let events = stream(store.path());
        assert_eq!(events.first().unwrap()["type"], "session_started");
        assert_eq!(
            events.first().unwrap()["command"],
            serde_json::json!(["build", "--offline"])
        );
        let last = events.last().unwrap();
        assert_eq!(last["type"], "session_finished");
        // The stream's own totals are the summary's totals, so a reader of a
        // finished session never has to re-derive them from the rows.
        assert_eq!(last["stats"]["unconsulted"], cold["unconsulted"]);
        assert_eq!(last["stats"]["hits"], cold["hits"]);
        // A cold build compiles without a key to look up, and every one of
        // those compilations should appear as a row.
        assert_eq!(
            outcomes(&events, "unconsulted") as u64,
            count(&cold, "unconsulted"),
            "every unconsulted compilation should have a row: {events:?}"
        );
    }

    #[test]
    fn a_warm_build_records_a_row_per_hit_naming_its_crate() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        build(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
        );
        // Load-bearing, not cleanup: without the wipe cargo finds the cold
        // build's outputs and the warm build has nothing to restore.
        wipe_target(project.path());
        let warm = build(
            project.path(),
            store.path(),
            &reports.path().join("warm.json"),
        );

        // Two builds, two streams; this reads the newest.
        let directory = sessions_dir(store.path());
        let mut streams: Vec<PathBuf> = std::fs::read_dir(&directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "jsonl")
            })
            .collect();
        streams.sort();
        let contents = std::fs::read_to_string(streams.last().unwrap()).unwrap();
        let events: Vec<serde_json::Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        let hits = count(&warm, "hits");
        assert!(hits > 0, "the warm build should hit: {warm}");
        assert_eq!(
            outcomes(&events, "hit") as u64,
            hits,
            "every hit should have a row: {events:?}"
        );
        // The crate name is what the protocol bump was for: a row that cannot
        // say which crate it restored is not worth showing.
        assert!(
            events.iter().any(|event| {
                event["outcome"]["kind"] == "hit" && event["crate_name"] == "fixture"
            }),
            "a hit row should name the crate it restored: {events:?}"
        );
    }

    #[test]
    fn recording_can_be_turned_off() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_EVENTS", "0")],
        );

        assert!(
            !sessions_dir(store.path()).exists(),
            "a build that records nothing should leave no session directory"
        );
    }
}

/// Managed target directories rest on a symlink standing in for `target`, and
/// Windows only lets a privileged or developer-mode process create one, so mbx
/// leaves the target directory where cargo put it there. These cover the
/// platforms where the feature is available.
#[cfg(unix)]
mod target_views {
    use super::*;

    fn managed(project: &Path) -> std::path::PathBuf {
        std::fs::read_link(project.join("target")).expect("target should be a link")
    }

    #[test]
    fn a_managed_target_directory_keeps_the_workspace_clean() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        build(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
        );

        let directory = managed(project.path());
        assert!(
            directory.starts_with(store.path().join("targets")),
            "outputs should land under the managed root, not the workspace: {}",
            directory.display()
        );
        // The link is the point: a relocation that breaks the paths people type
        // would not be worth the disk it reclaims.
        assert!(
            fixture_rlib_exists(&project.path().join("target/debug")),
            "the workspace should still reach its own build outputs"
        );
    }

    #[test]
    fn cargo_reports_workspace_paths_for_managed_artifacts() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());

        let output = mbx_command()
            .current_dir(project.path())
            .args(["build", "--offline", "--message-format=json"])
            .env("MBX_CACHE_DIR", store.path())
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .expect("mbx should run");
        assert!(
            output.status.success(),
            "build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let artifact = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|message| message["reason"] == "compiler-artifact")
            .expect("Cargo should report the built artifact");
        // Cargo canonicalizes `/var` to `/private/var` on macOS. Anchor the
        // expected public path to that same workspace spelling without
        // canonicalizing `target` itself through the managed symlink.
        let target = std::fs::canonicalize(project.path())
            .unwrap()
            .join("target");
        for filename in artifact["filenames"].as_array().unwrap() {
            let filename = Path::new(filename.as_str().unwrap());
            assert!(
                filename.starts_with(&target),
                "debugger-facing artifact path escaped the workspace: {}",
                filename.display()
            );
        }
    }

    #[test]
    fn check_and_clippy_get_their_own_directory_inside_the_managed_target() {
        // Clippy is an external subcommand, so it takes a different route to
        // the lane than the built-in `check` does.
        for command in ["check", "clippy"] {
            if command == "clippy" && !clippy_available() {
                continue;
            }
            let store = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let reports = tempfile::tempdir().unwrap();
            write_project(project.path());
            let settings = [("MBX_TARGET_VIEWS", "1")];

            cargo_with(
                project.path(),
                store.path(),
                &reports.path().join("check.json"),
                &[command, "--offline"],
                &settings,
            );

            let directory = managed(project.path());
            assert!(
                directory.join("check/debug/.cargo-lock").is_file(),
                "`{command}` should write to the lane inside the managed target"
            );
            assert!(
                !directory.join("debug").exists(),
                "`{command}` should leave the build's profile directory alone"
            );

            build_with(
                project.path(),
                store.path(),
                &reports.path().join("build.json"),
                &settings,
            );
            assert!(
                fixture_rlib_exists(&project.path().join("target/debug")),
                "a build should still write where builds have always written"
            );
        }
    }

    fn clippy_available() -> bool {
        Command::new(cargo())
            .args(["clippy", "--version"])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn lane_check(
        project: &Path,
        store: &Path,
        report: &Path,
        settings: &[(&str, &str)],
        stderr: Stdio,
    ) -> std::process::Child {
        isolated_cargo_command(
            mbx_command(),
            project,
            store,
            report,
            &["check", "--offline"],
            settings,
        )
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("mbx should run")
    }

    /// Wait for `predicate` to hold of `path`'s contents, up to `wait`.
    fn file_eventually(
        path: &Path,
        wait: std::time::Duration,
        predicate: impl Fn(&str) -> bool,
    ) -> bool {
        let deadline = std::time::Instant::now() + wait;
        while std::time::Instant::now() < deadline {
            if std::fs::read_to_string(path).is_ok_and(|text| predicate(&text)) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    /// Whether `child` finished within `wait`, killing it if it did not.
    fn finishes_within(child: &mut std::process::Child, wait: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + wait;
        while std::time::Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        false
    }

    #[test]
    fn a_check_does_not_wait_for_a_build_holding_the_target_lock() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("build.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        // What a build in progress holds for as long as it compiles.
        let lock = std::fs::File::open(project.path().join("target/debug/.cargo-lock"))
            .expect("a build should leave Cargo's lock file behind");
        lock.lock().unwrap();

        // The control: with lanes off, Cargo reports that it is waiting on the
        // build's lock. Observing that, rather than a slow start, is what makes
        // the run below a test of the lane.
        let log = reports.path().join("queued.log");
        let mut queued = lane_check(
            project.path(),
            store.path(),
            &reports.path().join("queued.json"),
            &[("MBX_TARGET_VIEWS", "1"), ("MBX_TARGET_LANES", "0")],
            Stdio::from(std::fs::File::create(&log).unwrap()),
        );
        let blocked = file_eventually(&log, std::time::Duration::from_secs(60), |text| {
            text.lines().any(|line| {
                line.contains("waiting for file lock on") && !line.contains("package cache")
            })
        });
        queued.kill().unwrap();
        queued.wait().unwrap();
        assert!(
            blocked,
            "without a lane the check should wait for the build's lock: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );

        let mut check = lane_check(
            project.path(),
            store.path(),
            &reports.path().join("check.json"),
            &[("MBX_TARGET_VIEWS", "1")],
            Stdio::null(),
        );
        assert!(
            finishes_within(&mut check, std::time::Duration::from_secs(60)),
            "a check in its own lane should not wait for the build"
        );
        assert!(check.wait().unwrap().success());
    }

    #[test]
    fn an_alias_for_check_gets_the_lane_too() {
        // `c` is Cargo's own shorthand; `chk` is one this project defines.
        for alias in ["c", "chk"] {
            let store = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let reports = tempfile::tempdir().unwrap();
            write_project(project.path());
            std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
            std::fs::write(
                project.path().join(".cargo/config.toml"),
                "[alias]\nchk = \"check\"\n",
            )
            .unwrap();

            cargo_with(
                project.path(),
                store.path(),
                &reports.path().join("alias.json"),
                &[alias, "--offline"],
                &[("MBX_TARGET_VIEWS", "1")],
            );

            let directory = managed(project.path());
            assert!(
                directory.join("check/debug/.cargo-lock").is_file(),
                "`{alias}` should write to the lane"
            );
            assert!(!directory.join("debug").exists(), "`{alias}`");
        }
    }

    #[test]
    fn only_the_lockfile_a_build_compiled_with_is_recorded() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
        std::fs::write(
            project.path().join(".cargo/config.toml"),
            "[alias]\ncompile = \"build\"\n",
        )
        .unwrap();
        // Switches the lockfile while it runs, as changing branches would.
        std::fs::write(
            project.path().join("src/main.rs"),
            "fn main() { let mut lock = std::fs::read_to_string(\"Cargo.lock\").unwrap(); \
             lock.push_str(\"\\n# switched\\n\"); std::fs::write(\"Cargo.lock\", lock).unwrap(); }\n",
        )
        .unwrap();
        let run = |arguments: &[&str]| {
            cargo_with(
                project.path(),
                store.path(),
                &reports.path().join("report.json"),
                arguments,
                &[("MBX_TARGET_VIEWS", "1")],
            );
        };

        // The first build writes the lockfile; the second builds with it.
        run(&["compile", "--offline"]);
        run(&["compile", "--offline"]);
        let stamp = managed(project.path()).join(".mbx-built-lockfile");
        let built = std::fs::read_to_string(&stamp).expect("an alias for build should be recorded");

        run(&["run", "--offline"]);
        assert!(
            std::fs::read_to_string(project.path().join("Cargo.lock"))
                .unwrap()
                .ends_with("# switched\n"),
            "the program should have changed the lockfile"
        );
        assert_eq!(std::fs::read_to_string(&stamp).unwrap(), built);
    }

    #[test]
    fn an_alias_that_builds_elsewhere_records_nothing_for_the_managed_target() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
        std::fs::write(
            project.path().join(".cargo/config.toml"),
            "[alias]\nchk-elsewhere = \"check --target-dir elsewhere\"\n",
        )
        .unwrap();
        let run = |arguments: &[&str]| {
            cargo_with(
                project.path(),
                store.path(),
                &reports.path().join("report.json"),
                arguments,
                &[("MBX_TARGET_VIEWS", "1")],
            );
        };

        // Writes the lockfile, so the next command leaves it unchanged.
        run(&["build", "--offline"]);
        let stamp = project.path().join("target/.mbx-built-lockfile");
        let _ = std::fs::remove_file(&stamp);

        run(&["chk-elsewhere", "--offline"]);

        assert!(project.path().join("elsewhere/debug").is_dir());
        assert!(!stamp.exists());
    }

    #[test]
    fn an_alias_that_names_a_target_directory_keeps_it() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
        std::fs::write(
            project.path().join(".cargo/config.toml"),
            "[alias]\nchk-elsewhere = \"check --target-dir elsewhere\"\n",
        )
        .unwrap();

        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join("alias.json"),
            &["chk-elsewhere", "--offline"],
            &[("MBX_TARGET_VIEWS", "1")],
        );

        // Where the alias sent it, not a lane laid over the top of it.
        assert!(project.path().join("elsewhere/debug").is_dir());
        if let Ok(managed) = std::fs::read_link(project.path().join("target")) {
            assert!(!managed.join("check").exists());
        }
    }

    #[test]
    fn a_build_directory_in_the_environment_keeps_a_check_in_the_shared_target() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        // The target's own path, so nothing about the probe looks unusual.
        let output = isolated_cargo_command(
            mbx_command(),
            project.path(),
            store.path(),
            &reports.path().join("check.json"),
            &["check", "--offline"],
            &[("MBX_TARGET_VIEWS", "1")],
        )
        .env("CARGO_BUILD_BUILD_DIR", "target")
        .output()
        .expect("mbx should run");

        assert!(
            output.status.success(),
            "check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let directory = managed(project.path());
        assert!(!directory.join("check").exists());
        assert!(directory.join("debug").is_dir());
    }

    #[test]
    fn a_configured_build_directory_keeps_a_check_in_the_shared_target() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
        // The same path as the target: a lane would move the target but leave
        // the lock, and the check would still queue behind a build.
        std::fs::write(
            project.path().join(".cargo/config.toml"),
            "[build]\nbuild-dir = \"target\"\n",
        )
        .unwrap();

        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join("check.json"),
            &["check", "--offline"],
            &[("MBX_TARGET_VIEWS", "1")],
        );

        let directory = managed(project.path());
        assert!(!directory.join("check").exists());
        assert!(directory.join("debug").is_dir());
    }

    #[test]
    fn mbx_clean_removes_the_managed_view_and_link() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
        );
        let managed = managed(project.path());

        let output = mbx_command()
            .current_dir(project.path().join("src"))
            .arg("clean")
            .env("MBX_CACHE_DIR", store.path())
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .expect("mbx clean should run");

        assert!(
            output.status.success(),
            "clean failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!managed.exists());
        assert!(std::fs::symlink_metadata(project.path().join("target")).is_err());
    }

    #[test]
    fn a_managed_target_directory_still_hits_the_cache() {
        let store = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(first.path());
        write_project(second.path());

        build(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
        );
        let (warm, _) = build_with(
            second.path(),
            store.path(),
            &reports.path().join("second.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );

        // The shim maps the target directory out of its keys before anything
        // else, so moving it must not cost a single hit.
        assert!(
            count(&warm, "hits") > 0,
            "a relocated target directory should still reuse the first build: {warm}"
        );
    }

    #[test]
    fn deleting_a_checkout_frees_its_managed_target_directory() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());

        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let directory = managed(project.path());
        assert!(tree_bytes(&directory) > 0);

        // Outputs used to live inside the checkout and die with it. Now that
        // they outlive it, collecting them is mbx's job.
        std::fs::remove_dir_all(project.path()).unwrap();
        let output = mbx(store.path(), &["gc", "--max-size", "20GiB"]);

        assert!(
            !directory.exists(),
            "the target directory of a checkout that is gone should be freed"
        );
        assert!(
            output.contains("removed 1 target directories"),
            "gc should say what it freed: {output}"
        );
    }

    #[test]
    fn gc_counts_plain_cargo_writes_into_a_placeholder() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("check.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let view = managed(project.path());
        let record = view.with_extension("json");
        let mut fields: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        fields["updated_secs"] = 1.into();
        std::fs::write(&record, serde_json::to_vec(&fields).unwrap()).unwrap();
        age_tree(&view);
        let output = mbx_command()
            .arg("gc")
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_TARGET_MAX_AGE", "60s")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(std::fs::read_dir(&view).unwrap().next().is_none());
        assert!(project.path().join("target").is_dir());
        // Plain Cargo rebuilds through the unchanged link into the placeholder.
        let output = isolated_cargo_command(
            isolated_command(cargo()),
            project.path(),
            store.path(),
            &reports.path().join("plain.json"),
            &["check", "--offline"],
            &[],
        )
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "plain cargo: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(after["updated_secs"], 1);
        let output = mbx_command()
            .arg("gc")
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_TARGET_MAX_AGE", "60s")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "gc: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(view.is_dir());
        assert_eq!(managed(project.path()), view);
        assert!(view.join("debug/.cargo-lock").is_file());
        assert!(tree_bytes(&view.join("debug")) > 0);
    }

    /// What a fixture program prints once it is running, and then waits for
    /// its standard input to close before it exits.
    ///
    /// The line is the test's sign that Cargo has finished and the program is
    /// what is running; closing standard input is how the test lets it go. No
    /// clock is involved, so the window in which `mbx gc` runs is exactly the
    /// time the program is running, however slow the machine.
    const WAIT_FOR_STDIN: &str = r#"{
    use std::io::{Read, Write};
    let mut out = std::io::stdout();
    out.write_all(b"ready\n").unwrap();
    out.flush().unwrap();
    let mut rest = String::new();
    std::io::stdin().read_to_string(&mut rest).unwrap();
}"#;

    /// Run `mbx gc` with a maximum age every managed target directory in
    /// `store` has passed, once its record has been aged.
    fn gc_expired_targets(store: &Path) -> (String, String) {
        let output = mbx_command()
            .arg("gc")
            .env("MBX_CACHE_DIR", store)
            .env("MBX_TARGET_MAX_AGE", "1d")
            .output()
            .expect("mbx gc should run");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "gc failed ({}):\nstdout: {stdout}\nstderr: {stderr}",
            output.status
        );
        (stdout, stderr)
    }

    /// Start `arguments` under mbx in `project`, whose program prints
    /// `ready` and then waits on standard input, and check that `mbx gc`
    /// keeps the managed target directory while the program runs and
    /// refreshes its record once the command has exited.
    ///
    /// Once Cargo has finished compiling, the target directory is still in
    /// use: `cargo run` executes the program from it, and `cargo test`
    /// executes the test binaries from it. Removing it underneath them takes
    /// away files they may still open, such as a test's fixtures or a
    /// program's own dynamic libraries.
    fn assert_gc_waits_for(project: &Path, arguments: &[&str]) {
        let store = tempfile::tempdir().unwrap();
        assert_gc_waits_for_in(project, store.path(), arguments);
    }

    /// Set the access time of every file at the top of `view`'s profiles to
    /// long ago, so collection sees no program run from it.
    fn backdate_runs(view: &Path) {
        let mut pending = vec![(view.to_path_buf(), 0)];
        while let Some((directory, depth)) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1, 0))
                        .unwrap();
                    if depth < 3 {
                        pending.push((path, depth + 1));
                    }
                } else if directory.join(".cargo-lock").is_file() {
                    // Read-only, since a running program cannot be opened for
                    // writing; setting times only needs ownership.
                    std::fs::File::open(&path)
                        .unwrap()
                        .set_times(std::fs::FileTimes::new().set_accessed(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
                        ))
                        .unwrap();
                }
            }
        }
    }

    /// [`assert_gc_waits_for`] with a store an earlier build may have placed
    /// the target directory in.
    fn assert_gc_waits_for_in(project: &Path, store: &Path, arguments: &[&str]) {
        let reports = tempfile::tempdir().unwrap();
        // A file rather than a pipe, so that nothing has to drain it while the
        // test waits on standard output, and so a failure can quote it.
        let stderr_path = reports.path().join("stderr");
        let mut child = isolated_cargo_command(
            mbx_command(),
            project,
            store,
            &reports.path().join("run.json"),
            arguments,
            &[("MBX_TARGET_VIEWS", "1")],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .expect("mbx should start");
        let child_stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();

        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut seen = String::new();
        loop {
            let mut line = String::new();
            let read = std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
            assert!(
                read > 0,
                "the program should say it is running before stdout closes ({:?}):\nstdout: {seen}\nstderr: {}",
                child.wait(),
                child_stderr()
            );
            seen.push_str(&line);
            // libtest prints its own lines around a test, and when it runs
            // tests one at a time it opens the test's line before the test
            // runs, so only the end of the line is the program's.
            if line.trim_end().ends_with("ready") {
                break;
            }
        }

        let view = managed(project);
        assert!(
            view.starts_with(store.join("targets/v1")),
            "the target directory should be managed: {}",
            view.display()
        );
        // Make the view old enough to expire, so the only thing standing
        // between it and collection is the command still using it.
        let record = view.with_extension("json");
        let mut fields: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).expect("the view should have a record"))
                .unwrap();
        fields["updated_secs"] = 1.into();
        std::fs::write(&record, serde_json::to_vec(&fields).unwrap()).unwrap();
        // Running the program counts as using the target too.
        backdate_runs(&view);

        let (gc_stdout, gc_stderr) = gc_expired_targets(store);
        assert!(
            view.is_dir() && record.is_file(),
            "gc should keep a target directory a running command uses:\ngc stdout: {gc_stdout}\ngc stderr: {gc_stderr}\nmbx stderr: {}",
            child_stderr()
        );
        assert!(
            gc_stdout
                .lines()
                .any(|line| line == "kept 1 target directories in use by running commands"),
            "gc should say why it kept the target directory:\ngc stdout: {gc_stdout}\ngc stderr: {gc_stderr}"
        );

        drop(child.stdin.take());
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "the command should succeed ({status}):\nstdout: {seen}{rest}\nstderr: {}",
            child_stderr()
        );

        let refreshed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert!(
            refreshed["updated_secs"].as_u64().unwrap() > 1,
            "the command must refresh the record when it ends: {refreshed}"
        );
        let (gc_stdout, gc_stderr) = gc_expired_targets(store);
        assert!(
            view.is_dir(),
            "gc should keep the target directory the command just finished using:\ngc stdout: {gc_stdout}\ngc stderr: {gc_stderr}"
        );

        // Once that final use expires, the lease must no longer prevent collection.
        std::fs::write(&record, serde_json::to_vec(&fields).unwrap()).unwrap();
        backdate_runs(&view);
        let (gc_stdout, gc_stderr) = gc_expired_targets(store);
        assert!(
            std::fs::read_dir(&view).unwrap().next().is_none(),
            "gc should leave an empty placeholder once the command has exited:\ngc stdout: {gc_stdout}\ngc stderr: {gc_stderr}"
        );
        assert!(
            gc_stdout.contains("removed 1 target directories"),
            "gc should say what it removed:\ngc stdout: {gc_stdout}\ngc stderr: {gc_stderr}"
        );
    }

    #[test]
    fn gc_leaves_a_target_directory_alone_while_cargo_run_is_running() {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("src/main.rs"),
            format!("fn main() {WAIT_FOR_STDIN}\n"),
        )
        .unwrap();

        // mbx runs the program itself once Cargo has exited, so Cargo's own
        // lock on the target directory is gone by the time the program runs.
        assert_gc_waits_for(project.path(), &["run", "--offline"]);
    }

    #[test]
    fn gc_leaves_a_target_directory_alone_while_cargo_test_is_running() {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        // Written through the raw handle, which libtest does not capture, so
        // the line reaches the test even though the test passes.
        std::fs::write(
            project.path().join("src/lib.rs"),
            format!(
                "pub fn double(value: u32) -> u32 {{\n    value * 2\n}}\n\n#[test]\nfn waits_for_its_caller() {WAIT_FOR_STDIN}\n"
            ),
        )
        .unwrap();

        assert_gc_waits_for(project.path(), &["test", "--offline"]);
    }

    #[test]
    fn gc_leaves_a_target_directory_alone_while_a_delegated_cargo_test_is_running() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("src/lib.rs"),
            format!(
                "pub fn double(value: u32) -> u32 {{\n    value * 2\n}}\n\n#[test]\nfn waits_for_its_caller() {WAIT_FOR_STDIN}\n"
            ),
        )
        .unwrap();
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("place.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );

        // mbx leaves a wrapper named on the command line to Cargo, which
        // still writes through the link into the view; `env` runs the
        // compiler it is handed.
        assert_gc_waits_for_in(
            project.path(),
            store.path(),
            &["test", "--offline", "--config", "build.rustc-wrapper='env'"],
        );
    }

    #[test]
    fn gc_refreshes_a_child_target_after_a_delegated_cargo_test() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("src/lib.rs"),
            format!("#[test]\nfn waits_for_its_caller() {WAIT_FOR_STDIN}\n"),
        )
        .unwrap();
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("place.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );

        // Cargo owns the wrapper and the child output directory, while the
        // view containing that directory must be refreshed when it exits.
        assert_gc_waits_for_in(
            project.path(),
            store.path(),
            &[
                "test",
                "--offline",
                "--target-dir",
                "target/rust-analyzer",
                "--config",
                "build.rustc-wrapper='env'",
            ],
        );
    }

    #[test]
    fn gc_removes_units_no_build_has_used_from_a_live_target_directory() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let directory = managed(project.path());
        // Collection only judges units where reads move access times, and
        // skips them everywhere else, which a CI volume may be.
        if !access_times_tracked(directory.parent().unwrap()) {
            return;
        }

        // As if the last build to use these units ran two months ago, which
        // is what the fingerprint access times say once a lockfile or
        // toolchain change moves every build on to other units.
        age_tree(&directory.join("debug"));
        let output = mbx(store.path(), &["gc", "--max-size", "20GiB"]);

        assert!(
            output.contains("unused build units from live target directories"),
            "gc should remove and report the unused units: {output}"
        );
        assert!(
            find_files(&directory.join("debug"), |path| {
                file_name_is(path, |name| {
                    name.starts_with("libfixture-") && name.ends_with(".rlib")
                })
            })
            .is_empty(),
            "the unit's outputs should be gone"
        );
        assert!(directory.is_dir(), "the live target directory stays");

        let (rebuilt, _) = build_with(
            project.path(),
            store.path(),
            &reports.path().join("rebuilt.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        assert!(
            count(&rebuilt, "hits") > 0,
            "the next build should restore the removed unit: {rebuilt}"
        );
    }

    #[test]
    fn gc_keeps_units_a_fresh_build_still_uses() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let directory = managed(project.path());
        age_tree(&directory.join("debug"));

        // Nothing to compile, so nothing is written; Cargo still reads every
        // unit's fingerprint, and that read is what marks the unit as used.
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("fresh.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let output = mbx(store.path(), &["gc", "--max-size", "20GiB"]);

        assert!(
            !output.contains("unused build units"),
            "a unit the last build used should stay: {output}"
        );
        assert!(
            !find_files(&directory.join("debug"), |path| {
                file_name_is(path, |name| {
                    name.starts_with("libfixture-") && name.ends_with(".rlib")
                })
            })
            .is_empty(),
            "the unit's outputs should remain"
        );
    }

    /// Whether reading a file in `directory` moves its access time, checked
    /// the way unit collection checks before it removes anything.
    fn access_times_tracked(directory: &Path) -> bool {
        let probe = directory.join(".access-time-probe");
        std::fs::write(&probe, b"access time probe").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60);
        let time = filetime::FileTime::from_system_time(past);
        filetime_compat::set_file_times(&probe, time, time).unwrap();
        std::fs::read(&probe).unwrap();
        let accessed = std::fs::metadata(&probe).unwrap().accessed().unwrap();
        std::fs::remove_file(&probe).unwrap();
        accessed > past + std::time::Duration::from_secs(24 * 60 * 60)
    }

    /// Date everything below `directory` two months back, as if no build had
    /// read or written it since.
    fn age_tree(directory: &Path) {
        let past = filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 24 * 60 * 60),
        );
        let mut pending = vec![directory.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
                filetime_compat::set_file_times(entry.path(), past, past).unwrap();
            }
        }
    }

    /// A checkout depending on `seeded-dep` from a local Git repository,
    /// which Cargo treats like any other non-path package.
    #[cfg(unix)]
    fn write_git_dependent_project(directory: &Path, repository: &Path) {
        std::fs::create_dir_all(directory.join("src")).unwrap();
        std::fs::write(
            directory.join("Cargo.toml"),
            format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nseeded-dep = {{ git = \"file://{}\" }}\n",
                repository.display()
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("src/lib.rs"),
            "pub fn flavor() -> &'static str {\n    seeded_dep::FLAVOR\n}\n",
        )
        .unwrap();
    }

    /// A Git repository holding a library whose build script writes the
    /// source the library includes.
    #[cfg(unix)]
    fn write_seeded_dependency(repository: &Path) {
        std::fs::create_dir_all(repository.join("src")).unwrap();
        std::fs::write(
            repository.join("Cargo.toml"),
            "[package]\nname = \"seeded-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            repository.join("build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SEEDED_FLAVOR");
    let flavor = std::env::var("SEEDED_FLAVOR").unwrap_or_else(|_| "plain".into());
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("flavor.rs"), format!("pub const FLAVOR: &str = {flavor:?};\n")).unwrap();
}
"#,
        )
        .unwrap();
        std::fs::write(
            repository.join("src/lib.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/flavor.rs\"));\n",
        )
        .unwrap();
        for arguments in [
            &["init", "-q"][..],
            &["add", "."],
            &[
                "-c",
                "user.name=mbx",
                "-c",
                "user.email=mbx@example.com",
                "commit",
                "-q",
                "-m",
                "seeded",
            ],
        ] {
            let status = Command::new("git")
                .current_dir(repository)
                .args(arguments)
                .status()
                .expect("git should run");
            assert!(status.success(), "git {arguments:?} failed");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_checkout_starts_with_another_checkouts_registry_units() {
        let store = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let third = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_seeded_dependency(repository.path());
        for checkout in [first.path(), second.path(), third.path()] {
            write_git_dependent_project(checkout, repository.path());
        }
        let home = cargo_home.path().to_str().unwrap();
        // Fetch once into a private Cargo home, so the offline builds below
        // resolve the same Git checkout.
        let status = Command::new(cargo())
            .current_dir(first.path())
            .args(["generate-lockfile"])
            .env("CARGO_HOME", home)
            .status()
            .expect("cargo should run");
        assert!(status.success(), "the fixture should resolve");
        for checkout in [second.path(), third.path()] {
            std::fs::copy(first.path().join("Cargo.lock"), checkout.join("Cargo.lock")).unwrap();
        }
        let settings = [("MBX_TARGET_VIEWS", "1"), ("CARGO_HOME", home)];

        build_with(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
            &settings,
        );
        let cargo_1_100 = managed(first.path())
            .join("debug/build/seeded-dep")
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .any(|unit| unit.path().join("fingerprint").is_dir());
        let (seeded, stderr) = build_with(
            second.path(),
            store.path(),
            &reports.path().join("second.json"),
            &settings,
        );
        let (unseeded, _) = build_with(
            third.path(),
            store.path(),
            &reports.path().join("third.json"),
            &[
                ("MBX_TARGET_VIEWS", "1"),
                ("CARGO_HOME", home),
                ("MBX_TARGET_SEED", "0"),
            ],
        );
        let compilations =
            |stats: &serde_json::Value| count(stats, "hits") + count(stats, "misses");
        if !cargo_1_100 {
            assert!(
                !stderr.contains("registry build units"),
                "units are only copied from Cargo 1.100's layout: {stderr}"
            );
            return;
        }
        assert!(
            stderr.contains("copied 3 registry build units from"),
            "the new checkout should say what it copied: {stderr}"
        );
        assert!(
            compilations(&seeded) < compilations(&unseeded),
            "Cargo should skip the copied units: {seeded} against {unseeded}"
        );

        // A copied build script that has to run again execs the pinned mbx,
        // and rewrites only this checkout's fingerprints and output.
        let fingerprints = |checkout: &Path| {
            find_files(&managed(checkout).join("debug/build/seeded-dep"), |path| {
                path.parent().and_then(Path::file_name) == Some("fingerprint".as_ref())
            })
            .into_iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect::<Vec<_>>()
        };
        let donor_fingerprints = fingerprints(first.path());
        build_with(
            second.path(),
            store.path(),
            &reports.path().join("rerun.json"),
            &[
                ("MBX_TARGET_VIEWS", "1"),
                ("CARGO_HOME", home),
                ("SEEDED_FLAVOR", "spicy"),
            ],
        );
        let flavors = |checkout: &Path| {
            find_files(&managed(checkout).join("debug/build/seeded-dep"), |path| {
                file_name_is(path, |name| name == "flavor.rs")
            })
            .into_iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect::<Vec<_>>()
        };
        assert!(
            flavors(second.path())
                .iter()
                .any(|flavor| flavor.contains("spicy")),
            "the rerun build script should have written this checkout's output"
        );
        assert!(
            flavors(first.path())
                .iter()
                .all(|flavor| flavor.contains("plain")),
            "the other checkout's build-script output should be untouched"
        );
        assert_eq!(
            fingerprints(first.path()),
            donor_fingerprints,
            "the other checkout's fingerprints should be untouched"
        );
    }

    /// A profile can keep its pinned mbx binaries and lose its `build/`
    /// directory, which is all a checkout needs to be given another's units
    /// again. The copied build scripts are launchers for a binary pinned in
    /// the other checkout, so that binary has to arrive with them.
    #[cfg(unix)]
    #[test]
    fn copied_build_scripts_run_in_a_profile_that_already_pins_another_mbx() {
        let store = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_seeded_dependency(repository.path());
        for checkout in [first.path(), second.path()] {
            write_git_dependent_project(checkout, repository.path());
        }
        let home = cargo_home.path().to_str().unwrap();
        let status = Command::new(cargo())
            .current_dir(first.path())
            .args(["generate-lockfile"])
            .env("CARGO_HOME", home)
            .status()
            .expect("cargo should run");
        assert!(status.success(), "the fixture should resolve");
        std::fs::copy(
            first.path().join("Cargo.lock"),
            second.path().join("Cargo.lock"),
        )
        .unwrap();
        let settings = [("MBX_TARGET_VIEWS", "1"), ("CARGO_HOME", home)];

        build_with(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
            &settings,
        );
        let cargo_1_100 = managed(first.path())
            .join("debug/build/seeded-dep")
            .read_dir()
            .into_iter()
            .flatten()
            .flatten()
            .any(|unit| unit.path().join("fingerprint").is_dir());
        if !cargo_1_100 {
            eprintln!("skipped: Cargo before 1.100 keeps no unit directories to copy");
            return;
        }
        build_with(
            second.path(),
            store.path(),
            &reports.path().join("alone.json"),
            &[
                ("MBX_TARGET_VIEWS", "1"),
                ("CARGO_HOME", home),
                ("MBX_TARGET_SEED", "0"),
            ],
        );
        let profile = managed(second.path()).join("debug");
        std::fs::remove_dir_all(profile.join("build")).unwrap();
        // Both checkouts were built by this one mbx, so they pin it under one
        // name. Renaming it here stands for a profile built by another mbx.
        let shims = profile.join(".mbx-build-script-shims");
        let pinned = std::fs::read_dir(&shims)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert_eq!(pinned.len(), 1, "one mbx built the profile: {pinned:?}");
        std::fs::rename(&pinned[0], shims.join("0000000000000000")).unwrap();

        // The changed variable makes Cargo run the copied build script again
        // without compiling it, through the launcher that came with it.
        let (_, stderr) = build_with(
            second.path(),
            store.path(),
            &reports.path().join("seeded.json"),
            &[
                ("MBX_TARGET_VIEWS", "1"),
                ("CARGO_HOME", home),
                ("SEEDED_FLAVOR", "spicy"),
            ],
        );
        assert!(
            stderr.contains("registry build units from"),
            "the profile should be given the other checkout's units: {stderr}"
        );
        let flavors = find_files(&profile.join("build/seeded-dep"), |path| {
            file_name_is(path, |name| name == "flavor.rs")
        })
        .into_iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>();
        assert!(
            flavors.iter().any(|flavor| flavor.contains("spicy")),
            "the copied build script should have run here: {flavors:?}"
        );
    }

    /// `Swatinem/rust-cache` saves a profile's `build`, `.fingerprint` and
    /// `deps` and nothing beside them, so the target directory the next job
    /// restores has the build-script launchers without the mbx they exec.
    /// Cargo runs a build script whose inputs changed without compiling it
    /// again, through its launcher.
    #[cfg(unix)]
    #[test]
    fn build_scripts_rerun_in_a_target_restored_without_its_pinned_mbx() {
        let store = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        // A short path, so the launchers name the pinned mbx in a shebang as
        // they do in a CI checkout, where nothing can stand in for it.
        let project = tempfile::Builder::new()
            .prefix("m")
            .tempdir_in("/tmp")
            .unwrap();
        write_seeded_dependency(repository.path());
        write_git_dependent_project(project.path(), repository.path());
        let home = cargo_home.path().to_str().unwrap();
        let status = Command::new(cargo())
            .current_dir(project.path())
            .args(["generate-lockfile"])
            .env("CARGO_HOME", home)
            .status()
            .expect("cargo should run");
        assert!(status.success(), "the fixture should resolve");
        // The cache step saves the checkout's own `target/`.
        let settings = [("MBX_TARGET_VIEWS", "0"), ("CARGO_HOME", home)];

        build_with(
            project.path(),
            store.path(),
            &reports.path().join("saved.json"),
            &settings,
        );
        let profile = project.path().join("target/debug");
        assert!(
            profile.join(".mbx-build-script-shims").is_dir(),
            "the build should pin the mbx its build-script launchers exec"
        );
        for entry in std::fs::read_dir(&profile).unwrap().flatten() {
            let kept = ["build", ".fingerprint", "deps"]
                .iter()
                .any(|kept| entry.file_name() == *kept);
            if kept {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                std::fs::remove_dir_all(entry.path()).unwrap();
            } else {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }

        build_with(
            project.path(),
            store.path(),
            &reports.path().join("restored.json"),
            &[
                ("MBX_TARGET_VIEWS", "0"),
                ("CARGO_HOME", home),
                ("SEEDED_FLAVOR", "spicy"),
            ],
        );

        let flavors = find_files(&profile.join("build"), |path| {
            file_name_is(path, |name| name == "flavor.rs")
        })
        .into_iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>();
        assert!(
            flavors.iter().any(|flavor| flavor.contains("spicy")),
            "the build script should have run again: {flavors:?}"
        );
    }

    /// Build scripts live in Cargo's build directory, which a setting can
    /// put somewhere other than the top of the target directory mbx manages:
    /// beside the target, or further down inside it. A cache step can save
    /// and restore it there like any other directory.
    #[cfg(unix)]
    #[test]
    fn build_scripts_rerun_in_a_build_directory_restored_without_its_pinned_mbx() {
        // mbx caches nothing built into a directory outside the workspace, so
        // it puts no launchers there and such a directory is not tried.
        for build_dir in ["intermediates", "target/cache/intermediates"] {
            let store = tempfile::tempdir().unwrap();
            let cargo_home = tempfile::tempdir().unwrap();
            let repository = tempfile::tempdir().unwrap();
            let reports = tempfile::tempdir().unwrap();
            let project = tempfile::Builder::new()
                .prefix("m")
                .tempdir_in("/tmp")
                .unwrap();
            write_seeded_dependency(repository.path());
            write_git_dependent_project(project.path(), repository.path());
            std::fs::create_dir_all(project.path().join(".cargo")).unwrap();
            std::fs::write(
                project.path().join(".cargo/config.toml"),
                format!("[build]\nbuild-dir = \"{build_dir}\"\n"),
            )
            .unwrap();
            let home = cargo_home.path().to_str().unwrap();
            let status = Command::new(cargo())
                .current_dir(project.path())
                .args(["generate-lockfile"])
                .env("CARGO_HOME", home)
                .status()
                .expect("cargo should run");
            assert!(status.success(), "the fixture should resolve");
            let settings = [("MBX_TARGET_VIEWS", "1"), ("CARGO_HOME", home)];

            build_with(
                project.path(),
                store.path(),
                &reports.path().join("saved.json"),
                &settings,
            );
            let profile = project.path().join(build_dir).join("debug");
            if !profile.join("build").is_dir() {
                eprintln!("skipped: this Cargo keeps no separate build directory");
                return;
            }
            assert!(
                project.path().join("target").is_symlink(),
                "the target directory should be managed for this to test anything"
            );
            std::fs::remove_dir_all(profile.join(".mbx-build-script-shims")).unwrap_or_else(
                |error| panic!("{build_dir}: the build should pin mbx for its launchers: {error}"),
            );
            let _ = std::fs::remove_file(profile.join(".mbx-launcher-root"));

            build_with(
                project.path(),
                store.path(),
                &reports.path().join("restored.json"),
                &[
                    ("MBX_TARGET_VIEWS", "1"),
                    ("CARGO_HOME", home),
                    ("SEEDED_FLAVOR", "spicy"),
                ],
            );

            let flavors = find_files(&profile.join("build"), |path| {
                file_name_is(path, |name| name == "flavor.rs")
            })
            .into_iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect::<Vec<_>>();
            assert!(
                flavors.iter().any(|flavor| flavor.contains("spicy")),
                "{build_dir}: the build script should have run again: {flavors:?}"
            );
        }
    }

    /// mbx hands some commands to Cargo as they are, `cargo run` with a
    /// `--config` among them. They build without the cache, into a target
    /// directory an earlier build through the cache left launchers in.
    #[cfg(unix)]
    #[test]
    fn a_command_handed_to_cargo_runs_build_scripts_restored_without_their_pinned_mbx() {
        let store = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let project = tempfile::Builder::new()
            .prefix("m")
            .tempdir_in("/tmp")
            .unwrap();
        write_seeded_dependency(repository.path());
        write_git_dependent_project(project.path(), repository.path());
        std::fs::write(
            project.path().join("src/main.rs"),
            "fn main() {\n    println!(\"flavor: {}\", app::flavor());\n}\n",
        )
        .unwrap();
        let home = cargo_home.path().to_str().unwrap();
        let status = Command::new(cargo())
            .current_dir(project.path())
            .args(["generate-lockfile"])
            .env("CARGO_HOME", home)
            .status()
            .expect("cargo should run");
        assert!(status.success(), "the fixture should resolve");
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("saved.json"),
            &[("MBX_TARGET_VIEWS", "0"), ("CARGO_HOME", home)],
        );
        let profile = project.path().join("target/debug");
        std::fs::remove_dir_all(profile.join(".mbx-build-script-shims"))
            .expect("the build should pin the mbx its build-script launchers exec");
        let _ = std::fs::remove_file(profile.join(".mbx-launcher-root"));

        let output = isolated_cargo_command(
            mbx_command(),
            project.path(),
            store.path(),
            &reports.path().join("run.json"),
            &["run", "--offline", "--config", "term.quiet=true"],
            &[
                ("MBX_TARGET_VIEWS", "0"),
                ("CARGO_HOME", home),
                ("SEEDED_FLAVOR", "spicy"),
            ],
        )
        .output()
        .expect("mbx should run");

        assert!(
            output.status.success(),
            "the run failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "flavor: spicy",
            "the build script should have run again"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_checkouts_first_check_starts_with_another_checkouts_check_units() {
        let store = tempfile::tempdir().unwrap();
        let cargo_home = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_seeded_dependency(repository.path());
        for checkout in [first.path(), second.path()] {
            write_git_dependent_project(checkout, repository.path());
        }
        let home = cargo_home.path().to_str().unwrap();
        let status = Command::new(cargo())
            .current_dir(first.path())
            .args(["generate-lockfile"])
            .env("CARGO_HOME", home)
            .status()
            .expect("cargo should run");
        assert!(status.success(), "the fixture should resolve");
        std::fs::copy(
            first.path().join("Cargo.lock"),
            second.path().join("Cargo.lock"),
        )
        .unwrap();
        let settings = [("MBX_TARGET_VIEWS", "1"), ("CARGO_HOME", home)];
        let check = ["check", "--offline"];

        cargo_with(
            first.path(),
            store.path(),
            &reports.path().join("first.json"),
            &check,
            &settings,
        );
        let units = |checkout: &Path| {
            managed(checkout)
                .join("check/debug/build/seeded-dep")
                .read_dir()
                .into_iter()
                .flatten()
                .flatten()
                .filter(|unit| unit.path().join("fingerprint").is_dir())
                .count()
        };
        if units(first.path()) == 0 {
            eprintln!("skipped: Cargo before 1.100 keeps no unit directories to copy");
            return;
        }
        let (seeded, stderr) = cargo_with(
            second.path(),
            store.path(),
            &reports.path().join("second.json"),
            &check,
            &settings,
        );
        assert!(
            stderr.contains("registry build units from"),
            "the new checkout's check should say what it copied: {stderr}"
        );
        assert_eq!(units(second.path()), units(first.path()));
        assert!(
            !managed(second.path()).join("debug").exists(),
            "a check should seed only its own lane"
        );
        assert_eq!(
            count(&seeded, "hits") + count(&seeded, "misses"),
            1,
            "only the workspace crate should be checked: {seeded}"
        );

        // The editor's checks keep a directory of their own the same way.
        let editor = ["check", "--offline", "--target-dir", "target/rust-analyzer"];
        cargo_with(
            first.path(),
            store.path(),
            &reports.path().join("first-editor.json"),
            &editor,
            &settings,
        );
        let (seeded, stderr) = cargo_with(
            second.path(),
            store.path(),
            &reports.path().join("second-editor.json"),
            &editor,
            &settings,
        );
        assert!(
            stderr.contains("registry build units from"),
            "the new checkout's editor check should say what it copied: {stderr}"
        );
        assert_eq!(
            count(&seeded, "hits") + count(&seeded, "misses"),
            1,
            "only the workspace crate should be checked: {seeded}"
        );
        assert!(
            !managed(second.path())
                .join("rust-analyzer/rust-analyzer")
                .exists(),
            "the editor's units belong in its own directory, not one below it"
        );
    }

    #[test]
    fn a_store_sweep_failure_still_frees_managed_target_directories() {
        let store = tempfile::tempdir().unwrap();
        let gone = tempfile::tempdir().unwrap();
        let current = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_named_project(gone.path(), "gone");
        write_named_project(current.path(), "current");

        build_with(
            gone.path(),
            store.path(),
            &reports.path().join("gone.json"),
            &[("MBX_TARGET_VIEWS", "1")],
        );
        let directory = managed(gone.path());
        assert!(
            std::fs::read_dir(store.path().join("incremental"))
                .unwrap()
                .next()
                .is_some(),
            "the build should record learned incremental state"
        );
        std::fs::remove_dir_all(gone.path()).unwrap();

        // Make the due store sweep fail after it writes its throttle stamp.
        // Target collection is independent and must not be skipped with it.
        let cas = store.path().join("actions/cas/v1");
        std::fs::remove_dir_all(&cas).unwrap();
        std::fs::write(&cas, b"not a directory").unwrap();
        build_with(
            current.path(),
            store.path(),
            &reports.path().join("current.json"),
            &[
                ("MBX_TARGET_VIEWS", "1"),
                ("MBX_GC_AUTO", "1"),
                ("MBX_GC_INTERVAL", "0"),
            ],
        );

        // Target collection removes the gone checkout's directory, and that
        // is what the sweep reports even though the store half failed.
        wait_for_sweep_report(store.path());
        let log = std::fs::read_to_string(store.path().join("actions/gc/v1/sweep.log")).unwrap();
        assert!(log.contains("the store was not swept"), "{log}");
        assert!(
            !directory.exists(),
            "target collection should still run when store collection fails"
        );
        let report =
            std::fs::read_to_string(store.path().join("actions/gc/v1/last-sweep-report")).unwrap();
        assert!(
            report.contains("removed 1 target directories"),
            "the next build should hear about the target: {report}"
        );
    }

    #[test]
    fn explicit_gc_still_frees_targets_when_store_collection_fails() {
        let store = tempfile::tempdir().unwrap();
        let gone = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(gone.path());

        // Without baseline state: a unit rustc wrote within the last minute
        // is never collected, and this checkout's directory would stay.
        build_with(
            gone.path(),
            store.path(),
            &reports.path().join("gone.json"),
            &[("MBX_TARGET_VIEWS", "1"), ("MBX_SHARED_INCREMENTAL", "0")],
        );
        let directory = managed(gone.path());
        std::fs::remove_dir_all(gone.path()).unwrap();
        let cas = store.path().join("actions/cas/v1");
        std::fs::remove_dir_all(&cas).unwrap();
        std::fs::write(&cas, b"not a directory").unwrap();
        // A deleted checkout's incremental state is kept for new checkouts to
        // start from until it expires; expiry is measured in whole seconds.
        std::thread::sleep(std::time::Duration::from_millis(1100));

        let output = mbx_command()
            .args(["gc", "--max-size", "20GiB"])
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_GC_INCREMENTAL_MAX_AGE", "0s")
            .output()
            .expect("mbx should run");

        assert!(
            !output.status.success(),
            "the broken store should be reported"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("removed 1 target directories"),
            "successful target collection should still be reported"
        );
        assert!(
            stdout.contains("learned incremental units and 1 checkout directories"),
            "successful incremental collection should still be reported: {stdout}"
        );
        assert!(
            !directory.exists(),
            "explicit gc should collect targets independently of the store"
        );
    }

    #[test]
    fn a_noninteractive_build_adopts_a_real_target_directory() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_TARGET_VIEWS", "0")],
        );
        assert!(project.path().join("target").is_dir());

        // Captured stdio makes this non-interactive, as an agent's build is.
        let (_, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join("warm.json"),
            &[("CI", "0"), ("GITHUB_ACTIONS", "0")],
        );

        let link = std::fs::read_link(project.path().join("target"))
            .expect("the existing target directory should be adopted");
        assert!(
            link.starts_with(store.path()),
            "{} is not under the managed root",
            link.display()
        );
        assert!(stderr.contains("moved the existing target/ directory"));
        assert!(!stderr.contains("Compiling"), "adoption kept the outputs");
        assert!(fixture_rlib_exists(&project.path().join("target/debug")));
    }

    #[test]
    fn a_ci_build_leaves_a_real_target_directory_in_place() {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_project(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("cold.json"),
            &[("MBX_TARGET_VIEWS", "0")],
        );

        // A CI cache step saves target/ itself and would save only a link.
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("warm.json"),
            &[("CI", "true")],
        );

        assert!(
            std::fs::read_link(project.path().join("target")).is_err(),
            "CI outputs stay where the cache step expects them"
        );
        assert!(fixture_rlib_exists(&project.path().join("target/debug")));
    }
}

/// Build `project` into an explicit target directory, so two builds of the
/// same checkout differ only in where their outputs land.
fn build_into_target(
    project: &Path,
    store: &Path,
    target: &Path,
    settings: &[(&str, &str)],
) -> String {
    let mut command = mbx_command();
    command
        .current_dir(project)
        .args(["build", "--offline"])
        .env("MBX_CACHE_DIR", store)
        .env("CARGO_TARGET_DIR", target)
        .env_remove("MBX_INCREMENTAL")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("MBX_LEARNED_INCREMENTAL")
        .env_remove("MBX_VERIFY")
        .env_remove("MBX_VERIFY_SAMPLE_RATE")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("MBX_SHARE_OUT_DIR")
        .env_remove("MBX_SOCKET")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER");
    for (name, value) in settings {
        command.env(name, value);
    }
    let output = command.output().expect("mbx should run");
    assert!(
        output.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Read the dep-info rustc wrote for the fixture's library.
fn dep_info_contents(target: &Path) -> String {
    let path = find_files(&target.join("debug"), |path| {
        file_name_is(path, |name| {
            name.starts_with("fixture-") && name.ends_with(".d")
        })
    })
    .into_iter()
    .next()
    .expect("the library's dep-info should exist");
    std::fs::read_to_string(path).expect("dep-info should be readable")
}

/// A restored compilation must describe the checkout it was restored into.
///
/// Dep-info rules are keyed by absolute output paths, so a result stored
/// verbatim hands the next target directory rules naming the one that
/// published them. Cargo reads that file, and `MBX_VERIFY=1` compares it, so
/// the stale spelling is both a wrong artifact and a permanent divergence.
#[test]
fn a_restored_dep_info_names_the_target_directory_it_was_restored_into() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_project(project.path());

    build_into_target(project.path(), store.path(), first.path(), &[]);
    build_into_target(project.path(), store.path(), second.path(), &[]);

    let restored = dep_info_contents(second.path());
    let foreign = first.path().to_string_lossy().into_owned();
    assert!(
        !restored.contains(&foreign),
        "restored dep-info still names the publishing target directory:\n{restored}"
    );
    assert!(
        restored.contains(&*second.path().to_string_lossy()),
        "restored dep-info should name this target directory:\n{restored}"
    );
}

/// The same compilation restored into a different target directory is what a
/// fresh compilation there would have produced.
///
/// Unix only, and the reason is worth stating. On Windows the compiled
/// artifact itself is not byte-identical between two target directories: with
/// everything else held constant -- one checkout, one set of sources,
/// incremental off -- the rlib still differs, because the debug information
/// records where the compilation wrote its objects. Nothing this fix does can
/// change that, and rewriting inside a compiled artifact would be corruption
/// rather than translation, so verification there reports a difference that is
/// real.
#[cfg(unix)]
#[test]
fn verification_is_clean_across_target_directories() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_project(project.path());

    // Stored without state, so verification has a result to compare with.
    build_into_target(
        project.path(),
        store.path(),
        first.path(),
        &[("MBX_SHARED_INCREMENTAL", "0")],
    );
    let report = reports.path().join("verify.json");
    let stderr = build_into_target(
        project.path(),
        store.path(),
        second.path(),
        &[
            ("MBX_VERIFY", "1"),
            ("MBX_STATS_REPORT", report.to_str().unwrap()),
        ],
    );
    let reported = stderr
        .lines()
        .filter(|line| line.contains("diverged"))
        .collect::<Vec<_>>()
        .join("\n");

    let stats: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report).expect("a report should be written"))
            .expect("the report should be JSON");
    assert!(
        count(&stats, "verifications") > 0,
        "the run should have verified something: {stats}"
    );
    assert_eq!(
        count(&stats, "divergences"),
        0,
        "a restore into another target directory diverged: {reported}"
    );
}

/// Runtime-only writes in an implicit package input withhold publication but
/// must still audit a predicted result in full and sampled verification runs.
#[cfg(unix)]
#[test]
fn verification_audits_results_when_implicit_build_script_inputs_change() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(project.path().join("build.rs"), "fn main() {}\n").unwrap();
    let runtime = project.path().join("runtime.txt");
    std::fs::write(&runtime, "original\n").unwrap();
    let wrapper = reports.path().join("mutating-rustc");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
"$TEST_REAL_RUSTC" "$@"
status=$?
case " $* " in
  *" --crate-name fixture "*)
    if [ "$status" -eq 0 ] && [ "$TEST_MUTATE_DURING_COMPILE" = 1 ]; then
      printf 'changed\n' > "$TEST_RUNTIME_PATH"
    fi
    ;;
esac
exit "$status"
"#,
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    let rustc = which::which("rustc").unwrap();
    let settings = [
        ("MBX_INCREMENTAL", "0"),
        // Stored without state, so verification has a result to audit.
        ("MBX_SHARED_INCREMENTAL", "0"),
        ("MBX_CACHE_LINKS", "0"),
        ("RUSTC", wrapper.to_str().unwrap()),
        ("TEST_REAL_RUSTC", rustc.to_str().unwrap()),
        ("TEST_RUNTIME_PATH", runtime.to_str().unwrap()),
    ];
    cargo_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &["check", "--offline"],
        &settings,
    );
    for mode in ["MBX_VERIFY", "MBX_VERIFY_SAMPLE_RATE"] {
        std::fs::remove_dir_all(project.path().join("target")).unwrap();
        std::fs::write(&runtime, "original\n").unwrap();
        let mut settings = settings.to_vec();
        settings.extend([
            (mode, if mode == "MBX_VERIFY" { "1" } else { "100" }),
            ("TEST_MUTATE_DURING_COMPILE", "1"),
        ]);
        let (stats, stderr) = cargo_with(
            project.path(),
            store.path(),
            &reports.path().join("verify.json"),
            &["check", "--offline"],
            &settings,
        );
        assert!(
            stderr.contains("implicit build-script inputs changed"),
            "{stderr}"
        );
        assert_eq!(
            count(&stats, "verifications"),
            1,
            "{mode}: {stats}\n{stderr}"
        );
        assert_eq!(count(&stats, "divergences"), 0, "{mode}: {stats}\n{stderr}");
        assert_eq!(
            count(&stats["compiler"]["verification"], "invocations"),
            1,
            "the verification compile must be recorded exactly once: {stats}"
        );
    }
}

/// Write a fixture whose build script compiles C through `$CC`.
///
/// Deliberately hand-rolled rather than using the `cc` crate: this suite
/// resolves offline and takes no dependencies, and what is under test is the
/// shim the build script inherits, not the crate that would call it.
#[cfg(unix)]
fn write_c_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::create_dir_all(directory.join("include")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("include/hello.h"),
        "int hello_value(void);\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/hello.c"),
        "#include \"hello.h\"\nint hello_value(void) { return 7; }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // The `cc` crate reads HOST_CC before CC when host and target agree, and
    // that is the variable mbx sets; mirroring its precedence is what makes
    // this fixture exercise the same path a real build script takes.
    let compiler = env::var("HOST_CC")
        .or_else(|_| env::var("CC"))
        .unwrap_or_else(|_| "cc".into());
    let status = Command::new(&compiler)
        .arg("-O2")
        .arg("-Iinclude")
        .arg("-c")
        .arg("-o")
        .arg(out.join("hello.o"))
        .arg("src/hello.c")
        .status()
        .expect("the C compiler should run");
    assert!(status.success(), "the fixture's C should compile");
    // The tests disable build-script execution caching so the second checkout
    // reaches the compiler shim whose behavior is under test.
    println!("cargo:rustc-cfg=c_compiled");
}
"#,
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Whether a C compiler is available to compile the fixture at all.
#[cfg(unix)]
fn has_c_compiler() -> bool {
    // Deliberately a real compilation rather than `cc -v`, which is what the
    // adapter's own identity probe runs. Sharing that signal would mean a
    // regression in the probe skipped these tests instead of failing them --
    // the feature would go dead and the suite would stay green.
    let Ok(directory) = tempfile::tempdir() else {
        return false;
    };
    let source = directory.path().join("probe.c");
    if std::fs::write(&source, "int probe(void) { return 0; }\n").is_err() {
        return false;
    }
    Command::new("cc")
        .arg("-c")
        .arg("-o")
        .arg(directory.path().join("probe.o"))
        .arg(&source)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Build the fixture in two fresh checkouts sharing one store, and report how
/// much the second one reused.
///
/// The hit count is the measure: a C compilation that crosses checkouts is one
/// more cached action than the same build without it. Compiler statistics are
/// keyed by outcome rather than by what was compiled, so they cannot tell the
/// C compile apart from the Rust one.
#[cfg(unix)]
fn warm_checkout_hits(settings: &[(&str, &str)]) -> u64 {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_c_project(first.path());
    write_c_project(second.path());

    let settings: Vec<(&str, &str)> = [("MBX_BUILD_SCRIPT_EXECUTION", "0")]
        .into_iter()
        .chain(settings.iter().copied())
        .collect();
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );
    count(&warm, "hits")
}

/// A build script's C compilation is cached, and a second checkout restores it
/// rather than compiling again.
#[cfg(unix)]
#[test]
fn a_build_script_c_compilation_crosses_checkouts() {
    if !has_c_compiler() {
        return;
    }
    let cached = warm_checkout_hits(&[]);
    let uncached = warm_checkout_hits(&[("MBX_CC", "0")]);
    assert_eq!(
        cached,
        uncached + 1,
        "the C compilation should be exactly one more restored action"
    );
}

/// Write a fixture whose build script generates a header into `OUT_DIR` and
/// compiles several objects into that same directory.
///
/// This is the shape that a manifest counting every filename gets wrong: the
/// objects land beside the generated header, so what the key recorded depended
/// on how many sibling compilations had finished.
#[cfg(unix)]
fn write_generated_header_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            directory.join(format!("src/{name}.c")),
            format!("#include \"config.h\"\nint {name}(void) {{ return CONFIG_V; }}\n"),
        )
        .unwrap();
    }
    std::fs::write(
        directory.join("build.rs"),
        r##"use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("config.h"), "#define CONFIG_V 7
").unwrap();
    let compiler = env::var("HOST_CC")
        .or_else(|_| env::var("CC"))
        .unwrap_or_else(|_| "cc".into());
    for name in ["a", "b", "c"] {
        let status = Command::new(&compiler)
            .arg(format!("-I{}", out.display()))
            .arg("-c")
            .arg("-o")
            .arg(out.join(format!("{name}.o")))
            .arg(format!("src/{name}.c"))
            .status()
            .expect("the C compiler should run");
        assert!(status.success());
    }
}
"##,
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// A header generated into `OUT_DIR` is cached like any other, even though the
/// build writes its objects into that same directory.
#[cfg(unix)]
#[test]
fn objects_landing_beside_a_generated_header_still_cross_checkouts() {
    if !has_c_compiler() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_generated_header_project(first.path());
    write_generated_header_project(second.path());

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &[("MBX_BUILD_SCRIPT_EXECUTION", "0")],
    );
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &[("MBX_BUILD_SCRIPT_EXECUTION", "0")],
    );
    assert_eq!(
        count(&warm, "hits"),
        5,
        "all three C compilations, the Rust one, and the build script should be restored: {warm}"
    );
}

/// A cached C warning names the checkout it is replayed in, not the one that
/// published it.
///
/// A compiler diagnostic names the file it is about, and a generated source
/// lives at an absolute path that differs per checkout, so replaying the stored
/// bytes verbatim would point the reader at somebody else's tree.
#[cfg(unix)]
#[test]
fn a_restored_c_diagnostic_names_the_checkout_it_is_replayed_in() {
    if !has_c_compiler() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_warning_project(first.path());
    write_warning_project(second.path());

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &[],
    );
    let (warm, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &[],
    );
    assert!(
        count(&warm, "hits") > 0,
        "the second checkout should have restored the compilation: {warm}"
    );
    let diagnostic = stderr
        .lines()
        .find(|line| line.contains("CCWARN>>>"))
        .unwrap_or_default();
    assert!(
        !diagnostic.contains(&first.path().display().to_string()),
        "a replayed warning must not name the checkout that published it: {diagnostic}"
    );
}

/// A fixture whose build script compiles a generated source that warns, so the
/// diagnostic carries an absolute path.
#[cfg(unix)]
fn write_warning_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("build.rs"),
        r##"use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let source = out.join("gen.c");
    fs::write(&source, "int value(void) { int unused = 1; return 7; }
").unwrap();
    let compiler = env::var("HOST_CC")
        .or_else(|_| env::var("CC"))
        .unwrap_or_else(|_| "cc".into());
    let output = Command::new(&compiler)
        .arg("-Wall")
        .arg("-c")
        .arg("-o")
        .arg(out.join("gen.o"))
        .arg(&source)
        .output()
        .expect("the C compiler should run");
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        println!("cargo:warning=CCWARN>>>{line}");
    }
    assert!(output.status.success());
}
"##,
    )
    .unwrap();
    std::fs::write(
        directory.join("src/lib.rs"),
        "pub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// A prediction that no longer describes the tree must not strand the
/// compilation.
///
/// This adapter has no second way to build a key, so a stale prediction that
/// aborted the cache path would fail identically on every later build. The
/// recovery is what the test pins: compile, republish, and hit next time.
#[cfg(unix)]
#[test]
fn a_stale_prediction_recovers_instead_of_stranding_the_compilation() {
    if !has_c_compiler() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write_c_project(project.path());

    // Record a prediction that names the header.
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &[],
    );

    // Delete the header and stop including it. The command line is untouched,
    // so the invocation still resolves to the same prediction -- one that now
    // names a file that is gone.
    std::fs::remove_file(project.path().join("include/hello.h")).unwrap();
    std::fs::write(
        project.path().join("src/hello.c"),
        "int hello_value(void) { return 7; }\n",
    )
    .unwrap();

    let (recovered, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("recover.json"),
        &[],
    );
    assert_eq!(
        recovered["bypasses"].get("cc-input-read"),
        None,
        "a stale prediction is not a bypass: {recovered}"
    );

    // A second checkout of the same modified sources shares the store but none
    // of the outputs, so what it restores is what the recovery republished.
    let second = tempfile::tempdir().unwrap();
    write_c_project(second.path());
    std::fs::remove_file(second.path().join("include/hello.h")).unwrap();
    std::fs::write(
        second.path().join("src/hello.c"),
        "int hello_value(void) { return 7; }\n",
    )
    .unwrap();
    let (warm, _) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &[],
    );
    assert_eq!(
        count(&warm, "hits"),
        3,
        "the Rust, the C, and the build script's own compilation should be restored: {warm}"
    );
}

/// A build that chose its own compiler keeps it.
///
/// `CC` is commonly exported machine-wide, so the shim standing aside is the
/// difference between redirecting a build the user configured and leaving it
/// alone.
#[cfg(unix)]
#[test]
fn an_existing_cc_setting_is_left_alone() {
    if !has_c_compiler() {
        return;
    }
    let chosen = which::which("cc").expect("cc should resolve");
    let preset = warm_checkout_hits(&[("HOST_CC", chosen.to_str().unwrap())]);
    let uncached = warm_checkout_hits(&[("MBX_CC", "0")]);
    assert_eq!(
        preset, uncached,
        "mbx should not have intercepted a compiler the build chose"
    );
}

/// The object a cache hit restores is the object the compiler produced.
#[cfg(unix)]
#[test]
fn a_restored_object_is_byte_identical_to_a_compiled_one() {
    if !has_c_compiler() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_c_project(first.path());
    write_c_project(second.path());

    build_with(
        first.path(),
        store.path(),
        &reports.path().join("first.json"),
        &[],
    );
    build_with(
        second.path(),
        store.path(),
        &reports.path().join("second.json"),
        &[],
    );

    let compiled = find_object(first.path()).expect("the first checkout should have an object");
    let restored = find_object(second.path()).expect("the second checkout should have an object");
    assert_eq!(
        std::fs::read(&compiled).unwrap(),
        std::fs::read(&restored).unwrap(),
        "a restored object must match the one that was compiled"
    );
}

/// Find the fixture's object file beneath a checkout's target directory.
#[cfg(unix)]
fn find_object(project: &Path) -> Option<std::path::PathBuf> {
    let target = project.join("target");
    let root = std::fs::read_link(&target).unwrap_or(target);
    let mut pending = vec![root];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name == "hello.o") {
                return Some(path);
            }
        }
    }
    None
}

#[test]
fn wrapper_phase_reports_and_trace_cover_real_cold_and_warm_builds() {
    let project = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    let settings = [("MBX_TARGET_VIEWS", "0"), ("MBX_INCREMENTAL", "0")];
    let (cold, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &settings,
    );
    assert!(
        cold["wrapper_phases_ns"]["compiler"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "cold report: {cold}\n{stderr}"
    );
    assert!(cold["wrapper_phases_ns"]["store"].as_u64().unwrap() > 0);
    std::fs::remove_dir_all(project.path().join("target")).unwrap();
    let (warm, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("warm.json"),
        &settings,
    );
    assert!(count(&warm, "hits") > 0);
    for name in ["startup", "key", "lookup", "restore", "unattributed"] {
        assert!(
            warm["wrapper_phases_ns"][name].as_u64().unwrap() > 0,
            "{name}: {warm}"
        );
    }
    // Follow the same discovery a user does: session streams live under the
    // store, and cache trace reads their published JSONL contract.
    let store_path = store.path().join("actions/sessions/v1");
    let mut exported = 0;
    for entry in std::fs::read_dir(&store_path).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let output = mbx_command()
            .args(["cache", "trace"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let trace: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(!trace["traceEvents"].as_array().unwrap().is_empty());
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event["type"] != "wrapper_timing" {
                continue;
            }
            let timing = &event["timing"];
            let total: u64 = timing["phases_ns"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v.as_u64().unwrap())
                .sum();
            assert_eq!(total, timing["duration_ns"].as_u64().unwrap());
        }
        exported += 1;
    }
    assert!(exported >= 2);
}

#[test]
fn sampled_verification_reaches_wrappers_and_full_verification_overrides_it() {
    let project = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    // Verification compares against a result compiled without state, which a
    // local build only stores for a workspace crate with the baseline off.
    let settings = [
        ("MBX_TARGET_VIEWS", "0"),
        ("MBX_INCREMENTAL", "0"),
        ("MBX_SHARED_INCREMENTAL", "0"),
    ];
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("cold.json"),
        &settings,
    );
    for (rate, full, should_verify) in [("100", "0", true), ("0", "0", false), ("0", "1", true)] {
        std::fs::remove_dir_all(project.path().join("target")).unwrap();
        let mut settings = settings.to_vec();
        settings.extend([("MBX_VERIFY_SAMPLE_RATE", rate), ("MBX_VERIFY", full)]);
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join("warm.json"),
            &settings,
        );
        if should_verify {
            assert!(count(&stats, "verifications") > 0, "{stats}\n{stderr}");
            assert_eq!(count(&stats, "divergences"), 0, "{stats}\n{stderr}");
        } else {
            assert!(count(&stats, "hits") > 0, "{stats}\n{stderr}");
            assert_eq!(count(&stats, "verifications"), 0);
        }
    }
}

#[test]
fn routine_shim_logs_obey_session_filters_without_fingerprint_pollution() {
    for (filter, visible) in [
        ("info", false),
        ("off,mbx::session=debug", true),
        ("debug,mbx::session=off", false),
        ("off,mbx::session=debug/never-match-this-message", false),
    ] {
        let project = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        write_project(project.path());
        let report = project.path().join("report.json");
        // rustc queries made by Cargo take the routine bypass path.
        let (_, stderr) = build_with(
            project.path(),
            store.path(),
            &report,
            &[("MBX_LOG", filter)],
        );
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| line.contains("rustc cache bypassed:"))
            .collect();
        assert_eq!(!lines.is_empty(), visible, "filter {filter}: {stderr}");
        for line in lines {
            assert!(line.contains("DEBUG"), "wrong severity: {line}");
        }
        let mut pending = vec![project.path().join("target")];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(
                    std::fs::read_dir(path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("output-"))
            {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !String::from_utf8_lossy(&bytes).contains("cache bypassed:"),
                    "polluted fingerprint: {}",
                    path.display()
                );
            }
        }
        let (_, fresh_stderr) =
            build_with(project.path(), store.path(), &report, &[("MBX_LOG", "off")]);
        assert!(
            !fresh_stderr.contains("cache bypassed:"),
            "replayed diagnostic: {fresh_stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn routine_shim_logs_stay_off_compiler_stderr_when_delivery_fails() {
    let directory = tempfile::tempdir().unwrap();
    let shim = mbx::session::install_shim(
        Path::new(env!("CARGO_BIN_EXE_mbx")),
        directory.path(),
        mbx::session::ShimLink::Tracking,
    )
    .unwrap();
    // A query bypasses compilation before running this stand-in compiler.
    let compiler = directory.path().join("compiler");
    std::fs::write(
        &compiler,
        "#!/bin/sh\nprintf 'compiler stdout\\n'\nprintf 'compiler stderr\\n' >&2\n",
    )
    .unwrap();
    std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = isolated_command(shim)
        .arg(compiler)
        .arg("--version")
        .env("MBX_SOCKET", directory.path().join("missing-agent.sock"))
        .env("MBX_LOG", "debug")
        .env_remove("MBX_PREVIOUS_RUSTC_WRAPPER")
        .env_remove("MBX_PREVIOUS_RUSTC_WORKSPACE_WRAPPER")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"compiler stdout\n");
    assert_eq!(output.stderr, b"compiler stderr\n");
}

/// Publication can refuse a successful compile. The reason must remain
/// available in release builds without contaminating the compiler's stderr.
#[cfg(unix)]
#[test]
fn cc_publication_failures_are_visible_without_counting_a_second_outcome() {
    if !has_c_compiler() {
        return;
    }
    for (filter, visible) in [("off", false), ("debug", true)] {
        let project = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_c_project(project.path());
        std::fs::write(
            project.path().join("src/hello.c"),
            "const char *build_date(void) { return __DATE__; }\n",
        )
        .unwrap();
        let script = project.path().join("build.rs");
        let source = std::fs::read_to_string(&script).unwrap()
            .replace(".status()", ".output()")
            .replace("status.success()", "status.status.success()")
            .replace("// The tests disable", "assert!(status.stderr.is_empty(), \"compiler stderr was polluted: {:?}\", status.stderr);\n    // The tests disable");
        std::fs::write(script, source).unwrap();
        let log = reports.path().join("bypass.log");
        let (stats, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join("stats.json"),
            &[
                ("MBX_LOG", filter),
                ("MBX_BYPASS_LOG", log.to_str().unwrap()),
            ],
        );
        let diagnostics: Vec<_> = stderr
            .lines()
            .filter(|line| line.contains("cc result was not published for cc:hello.c"))
            .collect();
        assert_eq!(!diagnostics.is_empty(), visible, "{stderr}");
        assert!(
            diagnostics.iter().all(|line| line.contains("DEBUG")),
            "{stderr}"
        );
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("input expands a timestamp macro:"), "{log}");
        assert!(log.contains("unit=cc:hello.c"), "{log}");
        assert!(
            stats["bypasses"]
                .get("cc-embedded-timestamp-macro")
                .is_none(),
            "publication must not double-count the compilation: {stats}"
        );
        assert!(
            stats["wrapper_phases_ns"]["include_scan"]
                .as_u64()
                .unwrap_or(0)
                > 0,
            "{stats}"
        );
    }
}

#[cfg(unix)]
#[test]
fn private_shims_keep_native_builds_cached_across_checkouts() {
    if !has_c_compiler() {
        return;
    }
    let cached = private_shims_warm_hits(&[]);
    let uncached = private_shims_warm_hits(&[("MBX_CC", "0")]);
    assert_eq!(
        cached,
        uncached + 1,
        "private shims should restore exactly one additional C compilation"
    );
}

#[cfg(unix)]
fn private_shims_warm_hits(settings: &[(&str, &str)]) -> u64 {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut warm_hits = 0;
    for name in ["first", "second"] {
        let project = directory.path().join(name);
        write_c_project(&project);
        let shims = directory.path().join(format!("{name} shims"));
        let report = directory.path().join(format!("{name}.json"));
        let settings: Vec<(&str, &str)> = [
            ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
            ("MBX_SHIMS_DIR", shims.to_str().unwrap()),
        ]
        .into_iter()
        .chain(settings.iter().copied())
        .collect();
        let (stats, _) = build_with(&project, &cache, &report, &settings);
        if name == "second" {
            warm_hits = count(&stats, "hits");
        }
        if !settings.contains(&("MBX_CC", "0")) {
            let cc = native_shim(&shims, mbx::session::CC_SHIM_STEM);
            assert!(
                cc.is_file(),
                "the configured persistent compiler should exist"
            );
            let probe = isolated_command(&cc).arg("--version").output().unwrap();
            assert!(
                probe.status.success(),
                "the compiler path must outlive its session: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
        }
        // The same directory works on a later invocation with retained outputs.
        build_with(&project, &cache, &report, &settings);
    }
    assert!(
        !cache.join("shims").exists(),
        "the shared default must remain untouched"
    );
    warm_hits
}

/// The one native shim named `stem` a single mbx binary installed under
/// `shims`.
#[cfg(unix)]
fn native_shim(shims: &Path, stem: &str) -> PathBuf {
    let binaries: Vec<_> = std::fs::read_dir(shims.join("native"))
        .expect("sessions should install native shims per binary")
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(binaries.len(), 1, "one binary built here: {binaries:?}");
    binaries[0].join(stem)
}

/// Two mbx installations sharing one cache, as concurrent CI jobs on a
/// self-hosted runner do, each with its own tool directory.
///
/// The C shim handed to build scripts used to be one machine-wide symlink,
/// repointed at whichever binary started a session last. A job whose binary
/// was then cleaned up left every other job's `HOST_CC` dangling, and their
/// next C compile failed with `ToolNotFound`.
///
/// `HOST_CC` is now one path for every installation, so an update does not
/// rerun the build scripts watching it, and each build reaches its own
/// installation through `MBX_NATIVE_SHIMS_DIR`.
#[cfg(unix)]
#[test]
fn another_installation_leaving_does_not_strand_the_c_shim() {
    if !has_c_compiler() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut recorded = Vec::new();
    for name in ["staying", "leaving"] {
        let install = directory.path().join(format!("{name} install"));
        std::fs::create_dir(&install).unwrap();
        let executable = install.join("mbx");
        std::fs::copy(env!("CARGO_BIN_EXE_mbx"), &executable).unwrap();
        let project = directory.path().join(name);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(project.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            project.join("build.rs"),
            r#"fn main() {
    let compiler = std::env::var("HOST_CC").unwrap_or_default();
    let native = std::env::var("MBX_NATIVE_SHIMS_DIR").unwrap_or_default();
    std::fs::write(std::env::var("HOST_CC_RECORD").unwrap(), format!("{compiler}\n{native}")).unwrap();
}
"#,
        )
        .unwrap();
        generate_lockfile(&project);
        let record = directory.path().join(format!("{name}.host-cc"));
        cargo_with_command(
            isolated_command(&executable),
            &project,
            &cache,
            &directory.path().join(format!("{name}.json")),
            &["build", "--offline"],
            &[
                ("MBX_GC_AUTO", "0"),
                ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
                ("HOST_CC_RECORD", record.to_str().unwrap()),
            ],
        );
        let recorded_text = std::fs::read_to_string(&record).unwrap();
        let (host_cc, native) = recorded_text.split_once('\n').unwrap();
        let (host_cc, native) = (PathBuf::from(host_cc), PathBuf::from(native));
        assert!(
            host_cc.starts_with(cache.join("shims")),
            "{name} should build through a C shim: {}",
            host_cc.display()
        );
        assert!(
            native.join(mbx::session::CC_SHIM_STEM).is_symlink(),
            "{name} should name its own shim directory: {}",
            native.display()
        );
        recorded.push((host_cc, native));
    }
    assert_eq!(
        recorded[0].0, recorded[1].0,
        "every installation hands build scripts the same HOST_CC"
    );
    assert_ne!(
        recorded[0].1, recorded[1].1,
        "each installation owns its shim"
    );
    std::fs::remove_dir_all(directory.path().join("leaving install")).unwrap();

    // The staying job's build is still running with the environment it was
    // handed, and a build system that recorded the path may run it later
    // outside any build.
    for native in [Some(&recorded[0].1), None] {
        let mut probe = isolated_command(&recorded[0].0);
        probe.arg("--version").env_remove("MBX_NATIVE_SHIMS_DIR");
        if let Some(native) = native {
            probe.env("MBX_NATIVE_SHIMS_DIR", native);
        }
        let probe = probe.output().unwrap();
        assert!(
            probe.status.success(),
            "the shim a build was handed must survive another install leaving: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
    }
}

/// A version manager or the GitHub action installs each mbx version at a
/// new path. The C shim handed to build scripts used to be named after that
/// path, so the first build after every update saw `HOST_CC` change and
/// reran every build script that watches it -- the `cc` crate's -- and
/// rebuilt everything that depends on those crates.
#[cfg(unix)]
#[test]
fn updating_mbx_does_not_rerun_build_scripts_that_watch_host_cc() {
    if !has_c_compiler() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let project = directory.path().join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.join("src/lib.rs"), "").unwrap();
    // Declares what the `cc` crate declares, and counts its runs.
    std::fs::write(
        project.join("build.rs"),
        r#"use std::io::Write;
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=HOST_CC");
    let mut runs = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var("BUILD_SCRIPT_RUNS").unwrap())
        .unwrap();
    writeln!(runs, "{}", std::env::var("HOST_CC").unwrap_or_default()).unwrap();
}
"#,
    )
    .unwrap();
    generate_lockfile(&project);
    let runs = directory.path().join("runs");
    for version in ["old", "new"] {
        let install = directory.path().join(format!("{version} install"));
        std::fs::create_dir(&install).unwrap();
        let executable = install.join("mbx");
        std::fs::copy(env!("CARGO_BIN_EXE_mbx"), &executable).unwrap();
        cargo_with_command(
            isolated_command(&executable),
            &project,
            &cache,
            &directory.path().join(format!("{version}.json")),
            &["build", "--offline"],
            &[
                ("MBX_GC_AUTO", "0"),
                ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
                ("BUILD_SCRIPT_RUNS", runs.to_str().unwrap()),
            ],
        );
    }
    let recorded = std::fs::read_to_string(&runs).unwrap();
    let recorded: Vec<_> = recorded.lines().collect();
    assert_eq!(
        recorded.len(),
        1,
        "the build script should run once, not again after the update: {recorded:?}"
    );
    assert!(
        recorded[0].starts_with(cache.join("shims").to_str().unwrap()),
        "the build should have gone through a C shim: {recorded:?}"
    );
}

#[cfg(unix)]
#[test]
fn private_shims_support_nested_exec_and_survive_the_command() {
    if !has_c_compiler() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let shims = directory.path().join("private shims");
    std::fs::write(
        directory.path().join("input.c"),
        "int value(void) { return 7; }\n",
    )
    .unwrap();
    let output = mbx_command()
        .current_dir(directory.path())
        .env("MBX_CACHE_DIR", &cache)
        .env("MBX_SHIMS_DIR", &shims)
        .env("MBX_GC_AUTO", "0")
        .env("TEST_MBX_BINARY", env!("CARGO_BIN_EXE_mbx"))
        .args([
            "exec",
            "sh",
            "-c",
            "command -v cc; \"$TEST_MBX_BINARY\" exec sh -c 'cc -c input.c -o result.o'",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        shims.join("cc").to_str().unwrap()
    );
    assert!(directory.path().join("result.o").is_file());
    assert!(!cache.join("shims").exists());
    let probe = isolated_command(shims.join("cc"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(probe.status.success());
}

#[test]
fn mbx_clean_under_reports_when_a_deleted_root_has_no_records() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("cache");
    let root = directory.path().join("deleted").join("session");
    assert!(!root.exists());

    let output = mbx_command()
        .args(["clean", "--under"])
        .arg(&root)
        .env("MBX_CACHE_DIR", &store)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx clean --under should run");

    assert!(
        output.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("nothing found under {}", root.display())
    );
}

#[cfg(unix)]
#[test]
fn mbx_clean_under_does_not_invoke_cargo_for_a_missing_root() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("cache");
    let root = directory.path().join("deleted/session");
    let cargo = directory.path().join("cargo-that-must-not-run");
    let invoked = directory.path().join("cargo-was-invoked");
    std::fs::write(
        &cargo,
        "#!/bin/sh\nprintf called > \"$MBX_TEST_CARGO_INVOKED\"\nexit 1\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&cargo).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&cargo, permissions).unwrap();

    let output = mbx_command()
        .args(["clean", "--under"])
        .arg(&root)
        .env("CARGO", &cargo)
        .env("MBX_TEST_CARGO_INVOKED", &invoked)
        .env("MBX_CACHE_DIR", &store)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx clean --under should run");

    assert!(
        output.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!invoked.exists(), "clean --under must not run Cargo");
}

#[test]
fn mbx_clean_under_rejects_relative_and_root_paths_and_conflicting_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("cache");
    for arguments in [
        vec!["clean", "--under", "relative/root"],
        vec!["clean", "--under", "/"],
        vec!["clean", "workspace", "--under", "/tmp/session"],
    ] {
        let output = mbx_command()
            .current_dir(directory.path())
            .args(arguments)
            .env("MBX_CACHE_DIR", &store)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .expect("mbx clean should run");
        assert!(
            !output.status.success(),
            "arguments unexpectedly succeeded: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn private_build_script_rustc_keeps_absolute_source_paths() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(
        project.path().join("build.rs"),
        r#"include!(concat!(env!("CARGO_MANIFEST_DIR"), "/embedded.rs"));
fn main() {
    println!("cargo:rerun-if-changed=embedded.rs");
    println!("cargo:rustc-env=WHERE={WHERE}");
}
"#,
    )
    .unwrap();
    std::fs::write(
        project.path().join("embedded.rs"),
        "const WHERE: &str = file!();\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"WHERE\")); }\n",
    )
    .unwrap();
    let stats = build_with(
        project.path(),
        store.path(),
        &reports.path().join("build.json"),
        &[
            ("MBX_EAGER_INCREMENTAL", "1"),
            ("MBX_BUILD_SCRIPT_EXECUTION", "1"),
        ],
    )
    .0;
    assert!(compiled_incrementally(&stats) >= 1, "{stats}");
    let output = Command::new(project.path().join(format!(
        "target/debug/fixture{}",
        std::env::consts::EXE_SUFFIX
    )))
    .output()
    .unwrap();
    assert!(output.status.success());
    let path = String::from_utf8(output.stdout).unwrap();
    let path = Path::new(path.trim());
    assert!(path.is_absolute(), "build script saw {}", path.display());
    // Windows can spell the temp directory with a short name; compare the
    // files the two spellings name.
    assert_eq!(
        path.canonicalize().unwrap(),
        project.path().join("embedded.rs").canonicalize().unwrap()
    );
}

#[cfg(unix)]
/// Write a binary-only fixture called `objects` whose `main` depends on
/// `revision`, so each revision compiles to new code.
#[cfg(unix)]
fn write_object_project(directory: &Path, revision: u32) {
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[package]\nname = \"objects\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("src/main.rs"),
        format!(
            "fn helper(value: u32) -> u32 {{\n    value + {revision}\n}}\n\n\
             fn main() {{\n    println!(\"revision {{}}\", helper(0));\n}}\n"
        ),
    )
    .unwrap();
}

/// Whether `name` is an object file of the binary unit: `objects-<hash>.…`
/// through Cargo 1.99, `objects.…` in the directory the unit owns from 1.100.
#[cfg(unix)]
fn is_unit_object(name: &str) -> bool {
    (name.starts_with("objects-") || name.starts_with("objects.")) && name.ends_with(".rcgu.o")
}

/// The binary unit's object files: each name with its inode.
#[cfg(unix)]
fn object_files(project: &Path) -> std::collections::BTreeMap<String, u64> {
    use std::os::unix::fs::MetadataExt as _;
    // Not `incremental/`: rustc's own sessions are not ours to clean.
    find_files(&project.join("target/debug"), |path| {
        !path
            .components()
            .any(|part| part.as_os_str() == "incremental")
            && file_name_is(path, is_unit_object)
    })
    .iter()
    .map(|path| {
        (
            path.file_name().unwrap().to_string_lossy().into_owned(),
            std::fs::metadata(path).unwrap().ino(),
        )
    })
    .collect()
}

/// The object files the linked `binary`'s debug map names, by file name.
#[cfg(unix)]
fn debug_map_objects(binary: &Path) -> std::collections::BTreeSet<String> {
    let map = Command::new("dsymutil")
        .arg("-dump-debug-map")
        .arg(binary)
        .output()
        .expect("dsymutil should run");
    assert!(map.status.success());
    String::from_utf8_lossy(&map.stdout)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- filename:"))
        .map(|path| path.trim().trim_matches('\'').trim_matches('"').to_string())
        .filter_map(|path| {
            Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .filter(|name| is_unit_object(name))
        .collect()
}

/// Each compilation of a unit leaves its object files beside the previous
/// compilation's on macOS. A later successful compilation removes the ones it
/// made redundant: what the program's debug map names stays, older names of
/// objects it linked anew go, and a superseded object goes once rustc has
/// dropped its own link to it. The names stay bounded however often the unit
/// compiles.
#[cfg(unix)]
#[test]
fn a_compilation_removes_the_object_files_its_predecessors_left() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_object_project(project.path(), 1);
    generate_lockfile(project.path());
    let settings = [("MBX_INCREMENTAL", "1")];
    let binary = project.path().join("target/debug/objects");
    for revision in 1..=6 {
        if revision > 1 {
            // Objects must be older than a compilation by a margin before it
            // removes them, and a change time cannot be backdated.
            std::thread::sleep(std::time::Duration::from_millis(2100));
            write_object_project(project.path(), revision);
        }
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
            &settings,
        );
        let run = Command::new(&binary).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            format!("revision {revision}\n")
        );
        let objects = object_files(project.path());
        if cfg!(not(target_os = "macos")) {
            // Debug info is packed, or kept in the program, and rustc
            // deletes its objects itself.
            assert!(objects.is_empty(), "{objects:?}");
            return;
        }
        let named = debug_map_objects(&binary);
        assert!(!named.is_empty());
        for name in &named {
            assert!(objects.contains_key(name), "{name} is in the debug map");
        }
        // Each compilation names its objects with a suffix of its own. rustc
        // keeps the previous incremental session beside the current one and
        // deletes the older one during the next compilation, which moves the
        // change time of the objects only that session still linked; those go
        // one compilation later. So at most three suffixes are left: this
        // compilation's, and superseded objects of the two before it.
        let compilations: std::collections::BTreeSet<&str> = objects
            .keys()
            .filter_map(|name| name.split('.').nth(2))
            .collect();
        assert!(
            compilations.len() <= 3,
            "build {revision} left {compilations:?}: {objects:?}"
        );
    }
    assert!(
        incremental_sessions(project.path()) > 0,
        "still incremental"
    );
}

struct TargetLease(std::fs::File);

impl Drop for TargetLease {
    fn drop(&mut self) {
        // A concurrently forked child can retain the open file description
        // until it execs. Explicitly unlock so dropping this guard releases
        // the lease even while that child still has the descriptor.
        let _ = self.0.unlock();
    }
}

/// Hold the existing sibling lock while a CLI process tries to reserve it.
///
/// The view is keyed by the workspace root as Cargo reports it, which on
/// Windows is not what `canonicalize` returns (that adds a `\\?\` prefix), so
/// ask Cargo for it the way mbx does.
fn hold_target_lease(root: &Path, workspace: &Path) -> TargetLease {
    let metadata = Command::new(cargo())
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(workspace)
        .output()
        .unwrap();
    assert!(
        metadata.status.success(),
        "{}",
        String::from_utf8_lossy(&metadata.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
    let workspace = metadata["workspace_root"].as_str().unwrap();
    let key = mbx_cache_core::CacheDigest::blake3(workspace.as_bytes()).hash;
    std::fs::create_dir_all(root.join("v1")).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("v1").join(format!("{key}.lock")))
        .unwrap();
    file.lock_shared().unwrap();
    TargetLease(file)
}

#[test]
fn standalone_adopt_refuses_a_busy_target() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let targets = tempfile::tempdir().unwrap();
    write_project(project.path());
    let target = project.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"outputs").unwrap();
    let lease = hold_target_lease(targets.path(), project.path());
    let output = mbx_command()
        .current_dir(project.path())
        .arg("adopt")
        // The caller's target choice would let adopt skip before it checks the lease.
        .env_remove("CARGO_TARGET_DIR")
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_TARGET_ROOT", targets.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("another command is using the target directory"),
        "{error}"
    );
    assert!(error.contains(project.path().to_str().unwrap()), "{error}");
    assert!(error.contains("retry when it finishes"), "{error}");
    assert!(
        !std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(target.join("artifact")).unwrap(), b"outputs");
    drop(lease);
    let output = mbx_command()
        .current_dir(project.path())
        .arg("adopt")
        // The caller's target choice would let adopt skip before it checks the lease.
        .env_remove("CARGO_TARGET_DIR")
        .env("MBX_CACHE_DIR", store.path())
        .env("MBX_TARGET_ROOT", targets.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::read_link(&target).is_ok());
    assert_eq!(std::fs::read(target.join("artifact")).unwrap(), b"outputs");
}

/// Exercise Cargo's late workspace-wrapper selection while mbx owns the outer
/// rustc wrapper, including the config-only path Cargo does not export.
#[cfg(target_os = "macos")]
#[test]
fn late_workspace_wrappers_keep_objects_when_they_skip_rustc() {
    for mode in ["environment", "config"] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        write_object_project(project.path(), 1);
        generate_lockfile(project.path());
        build_with(
            project.path(),
            store.path(),
            &reports.path().join("seed.json"),
            &[("MBX_INCREMENTAL", "1")],
        );
        let old_objects = object_files(project.path());
        assert!(!old_objects.is_empty(), "the seed build left debug objects");

        let wrapper = project.path().join("workspace-wrapper");
        let wrapper_log = project.path().join("workspace-wrapper.log");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nfor arg do\n  case \"$arg\" in\n    -vV|--print|--print=*) exec \"$@\" ;;\n  esac\ndone\nprintf 'called\\n' >> \"$MBX_TEST_WRAPPER_LOG\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cargo_shim = project.path().join("cargo-shim");
        std::fs::write(
            &cargo_shim,
            "#!/bin/sh\ncase \"$MBX_TEST_WORKSPACE_MODE\" in\n  environment)\n    export RUSTC_WORKSPACE_WRAPPER=\"$MBX_TEST_WORKSPACE_WRAPPER\"\n    unset CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER\n    ;;\n  config)\n    unset RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER\n    set -- \"$@\" --config \"build.rustc-workspace-wrapper=\\\"$MBX_TEST_WORKSPACE_WRAPPER\\\"\"\n    ;;\nesac\nexec \"$MBX_TEST_REAL_CARGO\" \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&cargo_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2_100));
        write_object_project(project.path(), 2);
        let cargo_path = cargo();
        let settings = [
            ("CARGO", cargo_shim.to_str().unwrap()),
            ("MBX_TEST_REAL_CARGO", cargo_path.to_str().unwrap()),
            ("MBX_TEST_WORKSPACE_WRAPPER", wrapper.to_str().unwrap()),
            ("MBX_TEST_WRAPPER_LOG", wrapper_log.to_str().unwrap()),
            ("MBX_TEST_WORKSPACE_MODE", mode),
            ("MBX_INCREMENTAL", "1"),
        ];
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{mode}.json")),
            &["build", "--offline"],
            &settings,
        );

        assert!(
            std::fs::read_to_string(&wrapper_log).is_ok_and(|log| log.contains("called")),
            "Cargo did not call the workspace wrapper selected by {mode}"
        );
        let after = object_files(project.path());
        for (name, inode) in old_objects {
            assert_eq!(
                after.get(&name),
                Some(&inode),
                "the no-op workspace wrapper must not remove {name} ({mode})"
            );
        }
    }
}

/// A workspace edit must compile even while another build holds an old
/// invocation lock. Cache lookup and scheduler admission still apply.
#[cfg(unix)]
#[test]
fn workspace_compilations_skip_flights_but_keep_scheduler_admission() {
    workspace_compilation_skips_flight(false);
}

/// A dependency member has no CARGO_PRIMARY_PACKAGE marker. Its exemption
/// therefore has to reach the compiler through the session membership file.
#[cfg(unix)]
#[test]
fn unselected_workspace_members_skip_flights_but_keep_scheduler_admission() {
    workspace_compilation_skips_flight(true);
}

/// Exercise a selected crate or an unselected member under its invocation lock.
#[cfg(unix)]
fn workspace_compilation_skips_flight(as_dependency: bool) {
    use std::time::{Duration, Instant};

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    let store = directory.path().join("store");
    write_project(&project);
    if as_dependency {
        let manifest = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            format!("{manifest}\n[workspace]\nmembers = [\"consumer\"]\nresolver = \"2\"\n"),
        )
        .unwrap();
        std::fs::create_dir_all(project.join("consumer/src")).unwrap();
        std::fs::write(
            project.join("consumer/Cargo.toml"),
            "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nfixture = { path = \"..\" }\n",
        )
        .unwrap();
        std::fs::write(project.join("consumer/src/lib.rs"), "pub use fixture::*;\n").unwrap();
        generate_lockfile(&project);
    }
    let arguments: &[&str] = if as_dependency {
        &["build", "--offline", "-p", "consumer"]
    } else {
        &["build", "--offline"]
    };
    let settings = [
        ("MBX_TARGET_VIEWS", "0"),
        ("MBX_LEARNED_INCREMENTAL", "0"),
        ("CARGO_INCREMENTAL", "0"),
    ];
    cargo_with(
        &project,
        &store,
        &directory.path().join("seed.json"),
        arguments,
        &settings,
    );
    let prediction = find_files(&store.join("actions/task-manifests/v1"), |path| {
        path.extension()
            .is_some_and(|ext| ext == "bin" || ext == "json")
    })
    .into_iter()
    .flat_map(|path| {
        let task = path.file_stem().unwrap().to_str().unwrap();
        mbx_cache_core::read_task_manifest(&store.join("actions"), task)
            .unwrap()
            .unwrap()
            .predictions
    })
    .find(|prediction| {
        prediction.adapter == "rustc"
            && serde_json::from_str::<serde_json::Value>(&prediction.payload).unwrap()["crate_name"]
                == "fixture"
    })
    .expect("the workspace compilation published a cache prediction");
    let flights = store.join("scheduler/inflight");
    std::fs::create_dir_all(&flights).unwrap();
    let lock_path = flights.join(format!("rustc-{}", prediction.invocation.hash));
    let mut holder = fslock::LockFile::open(&lock_path).unwrap();
    assert!(holder.try_lock().unwrap());
    std::fs::write(
        project.join("src/lib.rs"),
        "pub fn changed() -> u32 { 42 }\n",
    )
    .unwrap();

    let report = directory.path().join("edited.json");
    let log = directory.path().join("edited.stderr");
    let mut command = isolated_cargo_command(
        mbx_command(),
        &project,
        &store,
        &report,
        arguments,
        &settings,
    );
    command
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap());
    let mut child = BuildChildGuard::spawn_group(&mut command).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "workspace compilation waited for a dependency flight: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    let stderr = std::fs::read_to_string(&log).unwrap();
    assert!(output.status.success(), "{stderr}");
    let stats: serde_json::Value = serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap();
    assert!(stats["misses"].as_u64().unwrap() > 0, "{stats}");
    assert!(
        stats["wrapper_phases_ns"]["permit_wait"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "workspace compilation must still request scheduler admission: {stats}"
    );

    // A completed workspace result remains shareable even though its compile
    // does not participate in invocation deduplication.
    std::fs::remove_dir_all(project.join("target")).unwrap();
    let (warm, stderr) = cargo_with(
        &project,
        &store,
        &directory.path().join("warm.json"),
        arguments,
        &settings,
    );
    assert!(warm["hits"].as_u64().unwrap() > 0, "{warm}\n{stderr}");
}

/// Two checkouts of one workspace wait for each other only when the workspace
/// crate's inputs match and it compiles without incremental state.
#[cfg(unix)]
#[test]
fn workspace_flights_are_shared_only_by_identical_stateless_compiles() {
    use std::time::{Duration, Instant};

    struct ReleaseCompiler(PathBuf);
    impl Drop for ReleaseCompiler {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }

    // (learned incremental, the second checkout's edit, whether it waits)
    let edit = "pub fn changed() -> u32 { 42 }\n";
    let other = "pub fn changed() -> u32 { 43 }\n";
    for (learned, second_edit, waits) in
        [("0", edit, true), ("0", other, false), ("1", edit, false)]
    {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        write_project(&first);
        write_project(&second);
        let wrapper = directory.path().join("gated-rustc");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
case " $* " in
  *" --crate-name fixture "*)
    : > "$TEST_GATE.entered"
    while [ ! -e "$TEST_GATE.release" ]; do sleep 0.02; done
    ;;
esac
exec "$TEST_REAL_RUSTC" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let real_rustc = which::which("rustc").unwrap();
        let gate = |name: &str| directory.path().join(name);
        let settings = |gate: &Path| {
            [
                ("MBX_LOG", "debug".to_string()),
                ("MBX_TARGET_VIEWS", "0".to_string()),
                ("MBX_SHARE_WORKSPACE_ROOT", "1".to_string()),
                ("MBX_LEARNED_INCREMENTAL", learned.to_string()),
                ("CARGO_INCREMENTAL", "0".to_string()),
                ("RUSTC", wrapper.display().to_string()),
                ("TEST_REAL_RUSTC", real_rustc.display().to_string()),
                ("TEST_GATE", gate.display().to_string()),
            ]
        };
        let command = |project: &Path, name: &str| {
            let settings = settings(&gate(name));
            let settings = settings
                .each_ref()
                .map(|(key, value)| (*key, value.as_str()));
            let mut command = isolated_cargo_command(
                mbx_command(),
                project,
                &store,
                &gate(&format!("{name}.json")),
                &["build", "--offline"],
                &settings,
            );
            command
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(gate(&format!("{name}.stderr"))).unwrap());
            command
        };
        let log = |name: &str| std::fs::read_to_string(gate(&format!("{name}.stderr"))).unwrap();
        let open_gate = |name: &str| std::fs::write(gate(&format!("{name}.release")), "").unwrap();
        let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // The seed leaves the prediction both checkouts key their compile by.
        open_gate("seed");
        assert!(command(&first, "seed").status().unwrap().success());
        std::fs::write(first.join("src/lib.rs"), edit).unwrap();
        std::fs::write(second.join("src/lib.rs"), second_edit).unwrap();

        let leader = BuildChildGuard::spawn_group(&mut command(&first, "leader")).unwrap();
        let _release_leader = ReleaseCompiler(gate("leader.release"));
        wait_for("the first compiler", &mut || {
            gate("leader.entered").exists()
        });
        let mut follower = BuildChildGuard::spawn_group(&mut command(&second, "follower")).unwrap();
        let _release_follower = ReleaseCompiler(gate("follower.release"));
        if waits {
            wait_for("the second build to join the flight", &mut || {
                log("follower").contains("waiting for flight rustc-action-")
            });
            open_gate("leader");
        } else {
            // It reaches its own compiler while the first is still in its.
            wait_for("the second compiler", &mut || {
                gate("follower.entered").exists()
            });
        }
        open_gate("follower");
        wait_for("the second build", &mut || {
            follower.try_wait().unwrap().is_some()
        });
        open_gate("leader");
        for (child, name) in [(leader, "leader"), (follower, "follower")] {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", log(name));
        }
        assert_eq!(
            !gate("follower.entered").exists(),
            waits,
            "learned={learned}: {}",
            log("follower")
        );
    }
}

/// A dependency waiter with different inputs must not serialize the builds behind it.
/// With no new publication it must retain occupancy, so the next build can
/// reuse its own result. Compiler and flight barriers make both cases exact.
#[cfg(unix)]
#[test]
fn a_flight_waiter_releases_only_after_a_fresh_prediction_misses() {
    use std::time::{Duration, Instant};

    struct ReleaseCompiler(PathBuf);
    impl Drop for ReleaseCompiler {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }

    for (publishes, vendored) in [(true, false), (false, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let dependency = if vendored {
            project.join("vendor/fixture")
        } else {
            directory.path().join("dependency")
        };
        let store = directory.path().join("store");
        write_named_project(&project, "consumer");
        write_project(&dependency);
        let manifest = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
        let dependency_path = if vendored {
            "vendor/fixture"
        } else {
            "../dependency"
        };
        std::fs::write(
            project.join("Cargo.toml"),
            format!("{manifest}\n[workspace]\nexclude = [\"vendor/fixture\"]\n\n[dependencies]\nfixture = {{ path = \"{dependency_path}\" }}\n"),
        )
        .unwrap();
        generate_lockfile(&project);
        let wrapper = directory.path().join("gated-rustc");
        let entered = directory.path().join("compiler-entered");
        let release = directory.path().join("release-compiler");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
case " $* " in
  *" --crate-name fixture "*)
    : > "$TEST_COMPILER_ENTERED"
    while [ ! -e "$TEST_RELEASE_COMPILER" ]; do sleep 0.02; done
    ;;
esac
exec "$TEST_REAL_RUSTC" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let real_rustc = which::which("rustc").unwrap();
        let settings = [
            ("MBX_LOG", "debug"),
            ("MBX_TARGET_VIEWS", "0"),
            ("MBX_LEARNED_INCREMENTAL", "0"),
            ("CARGO_INCREMENTAL", "0"),
            ("RUSTC", wrapper.to_str().unwrap()),
            ("TEST_REAL_RUSTC", real_rustc.to_str().unwrap()),
            ("TEST_COMPILER_ENTERED", entered.to_str().unwrap()),
            ("TEST_RELEASE_COMPILER", release.to_str().unwrap()),
        ];
        std::fs::write(&release, "").unwrap();
        build_with(
            &project,
            &store,
            &directory.path().join("seed.json"),
            &settings,
        );
        let records = find_files(&store.join("scheduler/inflight"), |path| {
            path.extension().is_some_and(|ext| ext == "prediction")
        });
        assert_eq!(records.len(), 1, "one fixture invocation: {records:?}");
        let record_path = &records[0];
        let original = std::fs::read(record_path).unwrap();
        let lock_path = record_path.with_extension("");
        let mut holder = fslock::LockFile::open(&lock_path).unwrap();
        assert!(holder.try_lock().unwrap());
        // Model a new holder and publish before the waiter even arrives.
        // Its seeded inputs cannot restore the waiter's changed source.
        let attempt = lock_path.with_extension("attempt");
        std::fs::write(&attempt, "test-holder-attempt").unwrap();
        if publishes {
            let mut record: serde_json::Value = serde_json::from_slice(&original).unwrap();
            record["attempt"] = serde_json::json!("test-holder-attempt");
            std::fs::write(record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        }
        std::fs::write(
            dependency.join("src/lib.rs"),
            "pub fn changed() -> u32 { 42 }\n",
        )
        .unwrap();
        std::fs::remove_file(&entered).unwrap();
        std::fs::remove_file(&release).unwrap();
        let log = directory.path().join("waiter.stderr");
        let mut command = isolated_cargo_command(
            mbx_command(),
            &project,
            &store,
            &directory.path().join("waiter.json"),
            &["build", "--offline"],
            &settings,
        );
        command
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap());
        let mut waiter = BuildChildGuard::spawn_group(&mut command).unwrap();
        // Declared after the child so unwinding opens the barrier before the
        // direct child is killed. TempDir outlives both guards.
        let _release_compiler = ReleaseCompiler(release.clone());
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let text = std::fs::read_to_string(&log).unwrap();
            if text.contains("waiting for flight rustc-") {
                break;
            }
            assert!(
                waiter.try_wait().unwrap().is_none(),
                "waiter exited: {text}"
            );
            assert!(
                Instant::now() < deadline,
                "waiter did not join flight: {text}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(holder);
        while !entered.exists() {
            assert!(
                waiter.try_wait().unwrap().is_none(),
                "waiter exited: {}",
                std::fs::read_to_string(&log).unwrap()
            );
            assert!(
                Instant::now() < deadline,
                "compiler did not reach barrier: {}",
                std::fs::read_to_string(&log).unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut third_party = fslock::LockFile::open(&lock_path).unwrap();
        let available_during_compile = third_party.try_lock().unwrap();
        // Release the compiler even if the occupancy assertion will fail.
        std::fs::write(&release, "").unwrap();
        drop(third_party);
        let output = waiter.wait_with_output().unwrap();
        let stderr = std::fs::read_to_string(&log).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            available_during_compile, publishes,
            "fresh publication={publishes}; third-party lock availability during the waiter's real compile: {stderr}"
        );
        assert!(
            stderr.contains(if publishes {
                "restore missed, flight released"
            } else {
                "restore missed, flight kept"
            }),
            "{stderr}"
        );
    }
}

/// Cleanup must close pipes inherited by grandchildren, even after a panic.
#[cfg(unix)]
#[test]
fn build_child_guard_kills_the_compiler_process_group_on_unwind() {
    use std::io::{BufRead as _, Read as _};

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("sleep 60 & echo ready; wait")
        .stdout(Stdio::piped());
    let mut child = BuildChildGuard::spawn_group(&mut command).unwrap();
    let mut stdout = std::io::BufReader::new(child.0.as_mut().unwrap().stdout.take().unwrap());
    let mut ready = String::new();
    stdout.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    let result = std::panic::catch_unwind(move || {
        let _child = child;
        panic!("exercise compiler cleanup on a failed assertion");
    });
    assert!(result.is_err());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut remaining = String::new();
        let result = stdout.read_to_string(&mut remaining);
        let _ = sender.send(result);
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("a compiler descendant still holds the output pipe open")
        .unwrap();
}

#[test]
fn retired_seed_setting_keeps_the_same_private_history() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    for (revision, seed) in [(0, "1"), (1, "0"), (2, "1")] {
        edit_project(project.path(), revision);
        let (stats, _) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{revision}.json")),
            &[
                ("MBX_SEED_INCREMENTAL", seed),
                ("MBX_LEARNED_INCREMENTAL", "1"),
            ],
        );
        assert_eq!(
            compiled_incrementally(&stats),
            u64::from(revision > 0),
            "{stats}"
        );
    }
    let records = find_files(
        &incremental_checkout(store.path(), project.path()).join("blake3"),
        |path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        },
    );
    assert_eq!(
        records.len(),
        1,
        "the retired setting must not change unit identity"
    );
}

/// A damaged shared tree must not poison a compilation in a new checkout.
#[test]
fn damaged_shared_out_dir_falls_back_in_a_second_checkout() {
    for damage in ["missing", "truncated"] {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        let settings = [
            ("MBX_TARGET_VIEWS", "0"),
            ("MBX_BUILD_SCRIPT_EXECUTION", "0"),
        ];
        for project in [&first, &second] {
            write_generated_project(project, Generated::Include);
            std::fs::write(project.join("src/main.rs"), "fn main() { assert_eq!(fixture::value(), 7); println!(\"{}\", fixture::value()); }\n").unwrap();
        }
        build_with(
            &first,
            &store,
            &directory.path().join("first.json"),
            &settings,
        );
        let shared = find_files(&store.join("out-dirs/v1"), |path| {
            path.file_name().is_some_and(|name| name == "generated.rs")
        });
        assert_eq!(shared.len(), 1, "fixture must actually share OUT_DIR");
        let generated = &shared[0];
        #[cfg(unix)]
        std::fs::set_permissions(
            generated.parent().unwrap(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        #[cfg(windows)]
        {
            let mut permissions = std::fs::metadata(generated).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(generated, permissions).unwrap();
        }
        std::fs::remove_file(generated).unwrap();
        if damage == "truncated" {
            std::fs::write(generated, "pub const VALUE: u32 = 0;").unwrap();
        }
        build_with(
            &second,
            &store,
            &directory.path().join("second.json"),
            &settings,
        );
        let output = Command::new(
            second
                .join("target/debug")
                .join(format!("fixture{}", std::env::consts::EXE_SUFFIX)),
        )
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"7\n");
        if damage == "missing" {
            assert!(!generated.exists(), "leave damaged shared tree untouched");
        } else {
            assert_eq!(
                std::fs::read_to_string(generated).unwrap(),
                "pub const VALUE: u32 = 0;"
            );
        }
    }
}

/// A package whose `paths` test holds two paths that a proc macro read from
/// Cargo's environment, which rustc does not report, and whose `plain` test
/// holds neither.
fn write_project_with_macro_read_paths(path: &Path) {
    for directory in ["src", "tests", "macros/src"] {
        std::fs::create_dir_all(path.join(directory)).unwrap();
    }
    for (file, contents) in [
        (
            "Cargo.toml",
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmacros = { path = \"macros\" }\n",
        ),
        ("src/main.rs", "fn main() {}\n"),
        (
            "macros/Cargo.toml",
            "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
        ),
        (
            "macros/src/lib.rs",
            r#"use proc_macro::{Literal, TokenStream, TokenTree};

#[proc_macro]
pub fn variable(name: TokenStream) -> TokenStream {
    let value = std::env::var(name.to_string()).unwrap();
    TokenTree::Literal(Literal::string(&value)).into()
}
"#,
        ),
        (
            "tests/paths.rs",
            r#"#[test]
fn paths_are_in_this_checkout() {
    // Cargo sets this again when it runs a test.
    let checkout = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    for path in [
        macros::variable!(CARGO_TARGET_TMPDIR),
        macros::variable!(CARGO_BIN_EXE_tool),
    ] {
        assert!(path.starts_with(&checkout), "{path} is not in {checkout}");
    }
}
"#,
        ),
        ("tests/plain.rs", "#[test]\nfn passes() {}\n"),
    ] {
        std::fs::write(path.join(file), contents).unwrap();
    }
    generate_lockfile(path);
}

#[test]
fn a_test_holding_paths_a_proc_macro_read_is_not_restored_in_another_checkout() {
    // The optimizer can hide a path from the search, so an optimized test is
    // compiled in each checkout whether or not it holds one.
    for (profile, hits, misses) in [(None, 3, 1), (Some("--release"), 2, 2)] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let checkouts = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let arguments: Vec<&str> = ["test", "--offline", "--test", "paths", "--test", "plain"]
            .into_iter()
            .chain(profile)
            .collect();
        for checkout in &checkouts {
            write_project_with_macro_read_paths(checkout.path());
        }
        cargo_with(
            checkouts[0].path(),
            store.path(),
            &reports.path().join("first.json"),
            &arguments,
            &[],
        );
        let (stats, _) = cargo_with(
            checkouts[1].path(),
            store.path(),
            &reports.path().join("second.json"),
            &arguments,
            &[],
        );
        assert_eq!(
            (count(&stats, "hits"), count(&stats, "misses")),
            (hits, misses),
            "{profile:?}: {stats}"
        );

        // The first checkout's own results still answer for it.
        wipe_target(checkouts[0].path());
        let (stats, _) = cargo_with(
            checkouts[0].path(),
            store.path(),
            &reports.path().join("again.json"),
            &arguments,
            &[],
        );
        assert_eq!(count(&stats, "hits"), 4, "{profile:?}: {stats}");
    }
}

/// A workspace whose `direct`, `generic`, `constant` and `app` members put their
/// package directory into generated code, while `plain` does not.
fn write_workspace_with_macro_read_directories(path: &Path) {
    let member = |name: &str, dependencies: &str, source: (&str, &str)| {
        let root = path.join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{dependencies}"
            ),
        )
        .unwrap();
        std::fs::write(root.join(source.0), source.1).unwrap();
    };
    std::fs::write(
        path.join("Cargo.toml"),
        "[workspace]\nmembers = [\"macros\", \"direct\", \"generic\", \"constant\", \"plain\", \"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    member(
        "macros",
        "[lib]\nproc-macro = true\n",
        (
            "src/lib.rs",
            "#[proc_macro]\npub fn directory(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    format!(\"{:?}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap() + \"/assets\").parse().unwrap()\n}\n\n#[proc_macro]\npub fn package(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    format!(\"{:?}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap()).parse().unwrap()\n}\n",
        ),
    );
    let macros = "[dependencies]\nmacros = { path = \"../macros\" }\n";
    member(
        "direct",
        macros,
        (
            "src/lib.rs",
            "pub fn directory() -> String {\n    macros::directory!().to_string()\n}\n",
        ),
    );
    member(
        "generic",
        macros,
        (
            "src/lib.rs",
            "pub fn directory<T: From<&'static str>>() -> T {\n    macros::directory!().into()\n}\n",
        ),
    );
    // Only the metadata of this one holds the directory.
    member(
        "constant",
        macros,
        (
            "src/lib.rs",
            "pub const DIRECTORY: &str = macros::package!();\n",
        ),
    );
    member(
        "plain",
        "",
        (
            "src/lib.rs",
            "pub fn first(values: &[u8]) -> u8 {\n    values[0]\n}\n",
        ),
    );
    member(
        "app",
        &format!(
            "{macros}direct = {{ path = \"../direct\" }}\ngeneric = {{ path = \"../generic\" }}\nconstant = {{ path = \"../constant\" }}\nplain = {{ path = \"../plain\" }}\n"
        ),
        (
            "src/main.rs",
            "fn main() {\n    plain::first(&[1]);\n    println!(\"{}\", direct::directory());\n    println!(\"{}\", generic::directory::<String>());\n    println!(\"{}/assets\", constant::DIRECTORY);\n    println!(\"{}\", macros::directory!());\n}\n",
        ),
    );
    generate_lockfile(path);
}

#[test]
fn a_crate_holding_its_directory_from_a_proc_macro_is_not_restored_in_another_checkout() {
    // Cargo marks only `app` as selected, and without the scheduler nothing else
    // says which packages are in the workspace.
    for scheduler in ["1", "0"] {
        let store = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let checkouts = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for (index, checkout) in checkouts.iter().enumerate() {
            write_workspace_with_macro_read_directories(checkout.path());
            let (stats, _) = cargo_with(
                checkout.path(),
                store.path(),
                &reports.path().join(format!("{index}.json")),
                &["build", "--offline", "-p", "app"],
                &[("MBX_SCHEDULER", scheduler)],
            );
            // `macros` and `plain` hold no path of this checkout.
            assert_eq!(count(&stats, "hits"), 2 * index as u64, "{stats}");
            let output = std::process::Command::new(checkout.path().join("target/debug/app"))
                .output()
                .unwrap();
            let printed = String::from_utf8(output.stdout).unwrap();
            // Cargo may spell the way to the checkout differently.
            let printed: Vec<PathBuf> = printed
                .lines()
                .map(|line| {
                    Path::new(line.strip_suffix("/assets").unwrap())
                        .canonicalize()
                        .unwrap()
                })
                .collect();
            let expected = ["direct", "generic", "constant", "app"]
                .map(|member| checkout.path().join(member).canonicalize().unwrap());
            assert_eq!(printed, expected);
        }
    }
}

/// A proc macro linked twice from the same inputs need not have the same bytes,
/// and a checkout holding the other copy must still hit for what expands it.
#[test]
fn a_dependent_hits_across_proc_macro_builds_that_differ_by_bytes() {
    let project = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let path = project.path();
    std::fs::create_dir_all(path.join("src")).unwrap();
    std::fs::create_dir_all(path.join("macros/src")).unwrap();
    std::fs::write(
        path.join("Cargo.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmacros = { path = \"macros\" }\n",
    )
    .unwrap();
    std::fs::write(path.join("src/lib.rs"), "macros::nothing!();\n").unwrap();
    std::fs::write(
        path.join("macros/Cargo.toml"),
        "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    std::fs::write(
        path.join("macros/src/lib.rs"),
        "#[proc_macro]\npub fn nothing(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    Default::default()\n}\n",
    )
    .unwrap();
    generate_lockfile(path);
    // Verification never carries state, so it shares keys only with a build
    // that carried none either.
    let without_state = ("MBX_SHARED_INCREMENTAL", "0");
    build_with(
        path,
        store.path(),
        &reports.path().join("cold.json"),
        &[without_state],
    );

    // Verifying the macro has to leave its dependents keyed as a restore
    // does, or they miss instead of being verified.
    wipe_target(path);
    let (stats, _) = build_with(
        path,
        store.path(),
        &reports.path().join("verified.json"),
        &[without_state, ("MBX_VERIFY", "1")],
    );
    assert_eq!(count(&stats, "verifications"), 2, "{stats}");

    // Stand in for another link of the same compilation: other bytes, recorded
    // as produced by the same action.
    let records = find_files(&path.join("target"), |path| {
        file_name_is(path, |name| name.ends_with(".mbx-action"))
            && path.to_string_lossy().contains("macros")
    });
    assert_eq!(records.len(), 1, "{records:?}");
    let library = records[0].with_extension("");
    let mut bytes = std::fs::read(&library).unwrap();
    bytes.extend_from_slice(b"another link");
    // The restored or stored file may be a read-only link into the store.
    std::fs::remove_file(&library).unwrap();
    std::fs::write(&library, &bytes).unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&records[0]).unwrap()).unwrap();
    record["artifact"] = serde_json::to_value(mbx_cache_core::CacheDigest::blake3(&bytes)).unwrap();
    std::fs::write(
        &records[0],
        mbx_cache_core::canonical_json(&record).unwrap(),
    )
    .unwrap();

    let clean = Command::new(cargo())
        .current_dir(path)
        .args(["clean", "--offline", "-p", "consumer"])
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(clean.success());
    let (stats, _) = build_with(
        path,
        store.path(),
        &reports.path().join("relinked.json"),
        &[without_state],
    );

    assert_eq!(count(&stats, "misses"), 0, "{stats}");
    assert_eq!(count(&stats, "hits"), 1, "{stats}");
}

/// rustc gives a proc macro another crate hash in another directory, under the
/// same key. A crate compiled against one copy must not be restored beside the
/// other, which rustc refuses to load it with.
#[test]
fn a_dependent_is_not_restored_beside_a_proc_macro_with_another_crate_hash() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let one = directory.path().join("one");
    let two = directory.path().join("two");
    for project in [&one, &two] {
        let write = |path: &str, contents: &str| {
            let path = project.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"macros\", \"other\", \"user\"]\nresolver = \"2\"\n",
        );
        write(
            "macros/Cargo.toml",
            "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
        );
        write(
            "macros/src/lib.rs",
            "#[proc_macro]\npub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    \"42\".parse().unwrap()\n}\n",
        );
        for name in ["other", "user"] {
            write(
                &format!("{name}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmacros = {{ path = \"../macros\" }}\n"
                ),
            );
            write(
                &format!("{name}/src/lib.rs"),
                "pub use macros::answer;\npub const ANSWER: u8 = macros::answer!();\n",
            );
        }
        write(
            "user/tests/it.rs",
            "#[test]\nfn answer() {\n    assert_eq!(user::ANSWER, user::answer!());\n}\n",
        );
        generate_lockfile(project);
    }
    let build = |project: &Path, arguments: &[&str]| {
        let arguments = [&["build", "--offline"], arguments].concat();
        // Target views would take the target directories away with the store.
        cargo_with(
            project,
            &store,
            &directory.path().join("report.json"),
            &arguments,
            &[
                ("MBX_TARGET_VIEWS", "0"),
                ("MBX_LEARNED_INCREMENTAL", "0"),
                ("MBX_SHARED_INCREMENTAL", "0"),
            ],
        )
        .0
    };
    build(&one, &["-p", "other"]);
    // The store is evicted, but the first checkout keeps the macro it built.
    std::fs::rename(&store, directory.path().join("evicted")).unwrap();
    build(&two, &["-p", "other"]);
    // Without a record the dependents are keyed by bytes, which would avoid the
    // bad restore without reading the metadata of a real library.
    let record = |project: &Path| -> serde_json::Value {
        let records = find_files(&project.join("target"), |path| {
            file_name_is(path, |name| name.ends_with(".mbx-action"))
                && path.to_string_lossy().contains("macros")
        });
        assert_eq!(records.len(), 1, "{records:?}");
        serde_json::from_slice(&std::fs::read(&records[0]).unwrap()).unwrap()
    };
    let (first, second) = (record(&one), record(&two));
    assert_eq!(first["action"], second["action"]);
    assert!(first["metadata"].is_object() || first["metadata"].is_string());
    assert_ne!(first["metadata"], second["metadata"]);
    // A crate the store has never seen is unconsulted rather than missed.
    let compiled = |stats: &serde_json::Value| count(stats, "misses") + count(stats, "unconsulted");
    let stats = build(&one, &["-p", "user"]);
    assert_eq!(count(&stats, "hits"), 0, "{stats}");
    assert_eq!(compiled(&stats), 1, "{stats}");
    let stats = build(&two, &["--tests"]);
    assert_eq!(count(&stats, "hits"), 0, "{stats}");
    assert!(compiled(&stats) > 0, "{stats}");
    // Beside the macro it was compiled against, the same crate is restored.
    std::fs::remove_dir_all(two.join("target")).unwrap();
    let stats = build(&two, &["-p", "user"]);
    assert_eq!(count(&stats, "hits"), 2, "{stats}");
    assert_eq!(compiled(&stats), 0, "{stats}");
}

/// A binary whose build script asks the MSVC linker to export symbols is
/// cached with the import library and export file `link.exe` writes beside it,
/// and a second checkout restores all three.
#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn an_msvc_executable_with_exports_is_restored_with_its_side_files() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut programs = Vec::new();
    for checkout in ["first", "second"] {
        let project = directory.path().join(checkout);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"viewer\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
        )
        .unwrap();
        std::fs::write(
            project.join("build.rs"),
            "fn main() {\n    println!(\"cargo:rustc-link-arg-bin=viewer=/EXPORT:NvOptimusEnablement,DATA\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            project.join("src/main.rs"),
            "#[unsafe(no_mangle)]\npub static NvOptimusEnablement: u32 = 1;\nfn main() {\n    println!(\"{}\", NvOptimusEnablement);\n}\n",
        )
        .unwrap();
        generate_lockfile(&project);
        let targets = project.join("target");
        let (stats, stderr) = cargo_with(
            &project,
            &cache,
            &directory.path().join(format!("{checkout}.json")),
            &["build", "--offline"],
            &[("CARGO_TARGET_DIR", targets.to_str().unwrap())],
        );
        // The link itself must be modeled in both checkouts: a bypass counts as
        // neither a hit nor a miss, so the counts below cannot show it.
        assert!(
            stats["bypasses"].get("unmodeled-link-argument").is_none(),
            "{checkout}: the export link bypassed the cache: {stats}"
        );
        if checkout == "second" {
            assert!(
                count(&stats, "hits") > 0 && count(&stats, "misses") == 0,
                "the second checkout was not answered from the cache: {stats}"
            );
        }
        // `link.exe` writes both next to the program, and a restore must too.
        for extension in ["exe", "lib", "exp"] {
            let found = find_files(&targets, |path| {
                file_name_is(path, |name| {
                    name.starts_with("viewer") && name.ends_with(&format!(".{extension}"))
                })
            });
            assert!(
                !found.is_empty(),
                "{checkout}: no viewer .{extension} under {}: {stderr}",
                targets.display()
            );
        }
        programs.push(find_files(&targets, |path| {
            file_name_is(path, |name| name == "viewer.exe")
        }));
    }
    for program in programs.iter().flatten() {
        let output = Command::new(program).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
    }
}

/// A binary whose build script compiles an icon or version block with `rc.exe`
/// and hands the `.res` to the linker is cached: a second checkout hits, and
/// a changed resource links again and lands in the program.
#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn an_msvc_executable_linking_a_build_script_resource_is_keyed_by_its_content() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    for (checkout, marker) in [("first", "AAAA"), ("second", "AAAA"), ("third", "BBBB")] {
        let project = directory.path().join(checkout);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"viewer\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
        )
        .unwrap();
        // The empty entry every `.res` starts with, then one RCDATA resource
        // holding the marker, written the way `rc.exe` lays it out.
        std::fs::write(
            project.join("build.rs"),
            format!(
                r#"fn main() {{
    let mut bytes = vec![0u8, 0, 0, 0, 0x20, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0];
    bytes.extend_from_slice(&[0u8; 16]);
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&0x20u32.to_le_bytes());
    bytes.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0xFF, 0xFF, 1, 0]);
    bytes.extend_from_slice(&[0u8; 4]);
    bytes.extend_from_slice(&0x30u16.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 10]);
    bytes.extend_from_slice(b"{marker}");
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("viewer_res.res");
    std::fs::write(&path, bytes).unwrap();
    println!("cargo:rustc-link-arg-bin=viewer={{}}", path.display());
}}
"#
            ),
        )
        .unwrap();
        std::fs::write(
            project.join("src/main.rs"),
            "fn main() {\n    println!(\"ok\");\n}\n",
        )
        .unwrap();
        generate_lockfile(&project);
        let targets = project.join("target");
        let (stats, stderr) = cargo_with(
            &project,
            &cache,
            &directory.path().join(format!("{checkout}.json")),
            &["build", "--offline"],
            &[("CARGO_TARGET_DIR", targets.to_str().unwrap())],
        );
        assert!(
            stats["bypasses"].get("unmodeled-link-argument").is_none(),
            "{checkout}: the resource link bypassed the cache: {stats}\n{stderr}"
        );
        if checkout == "second" {
            assert!(
                count(&stats, "hits") > 0
                    && count(&stats, "misses") == 0
                    && count(&stats, "unconsulted") == 0,
                "the second checkout was not answered from the cache: {stats}"
            );
        } else if checkout == "third" {
            assert!(count(&stats, "misses") > 0, "{stats}");
        }
        let programs = find_files(&targets, |path| {
            file_name_is(path, |name| name == "viewer.exe")
        });
        assert!(!programs.is_empty(), "{checkout}: no viewer.exe");
        let bytes = std::fs::read(&programs[0]).unwrap();
        let holds = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
        assert!(
            holds(marker.as_bytes()),
            "{checkout}: its resource is missing"
        );
        assert!(
            !holds(if marker == "AAAA" { b"BBBB" } else { b"AAAA" }),
            "{checkout}: another checkout's resource"
        );
    }
}

/// Two clones of one commit whose `ver` library's build script watches the
/// checkout's reflog, which every clone writes for itself. Returns the second
/// clone's statistics after the first has filled the shared cache.
fn build_two_clones_watching_the_reflog(ver_takes_an_extern: bool) -> serde_json::Value {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let origin = root.path().join("origin");
    std::fs::create_dir_all(origin.join("ver/src")).unwrap();
    std::fs::create_dir_all(origin.join("app/src")).unwrap();
    std::fs::create_dir_all(origin.join("helper/src")).unwrap();
    std::fs::write(
        origin.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ver\", \"app\", \"helper\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    let manifest = |name: &str, dependencies: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependencies}"
        )
    };
    let helper_dependency = if ver_takes_an_extern {
        "helper = { path = \"../helper\" }\n"
    } else {
        ""
    };
    std::fs::write(
        origin.join("ver/Cargo.toml"),
        manifest("ver", helper_dependency),
    )
    .unwrap();
    std::fs::write(origin.join("helper/Cargo.toml"), manifest("helper", "")).unwrap();
    std::fs::write(origin.join("helper/src/lib.rs"), "pub fn help() {}\n").unwrap();
    std::fs::write(
        origin.join("app/Cargo.toml"),
        manifest("app", "ver = { path = \"../ver\" }\n"),
    )
    .unwrap();
    std::fs::write(
        origin.join("ver/build.rs"),
        r#"fn main() {
    let root = std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .parent()
        .unwrap()
        .to_path_buf();
    println!("cargo:rerun-if-changed={}/.git/HEAD", root.display());
    println!("cargo:rerun-if-changed={}/.git/logs/HEAD", root.display());
    println!("cargo:rustc-env=VERSION=1.0.0");
}
"#,
    )
    .unwrap();
    std::fs::write(
        origin.join("ver/src/lib.rs"),
        "pub fn version() -> &'static str { env!(\"VERSION\") }\n",
    )
    .unwrap();
    std::fs::write(
        origin.join("app/src/lib.rs"),
        "pub fn show() -> &'static str { ver::version() }\n",
    )
    .unwrap();
    std::fs::write(origin.join(".gitignore"), "target\n").unwrap();
    generate_lockfile(&origin);
    fixture_git(&origin, &["init", "-q", "-b", "main"]);
    fixture_git(&origin, &["add", "-A"]);
    fixture_git(&origin, &["commit", "-q", "-m", "initial"]);
    let settings = [("MBX_SHARE_WORKSPACE_ROOT", "1")];
    let mut second = None;
    for name in ["a", "b"] {
        let clone = root.path().join(name);
        fixture_git(
            root.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        // Each clone's reflog is its own.
        let reflog = clone.join(".git/logs/HEAD");
        let mut text = std::fs::read_to_string(&reflog).unwrap_or_default();
        text.push_str(&format!("checkout of clone {name}\n"));
        std::fs::create_dir_all(reflog.parent().unwrap()).unwrap();
        std::fs::write(&reflog, text).unwrap();
        let (stats, stderr) = build_with(
            &clone,
            store.path(),
            &reports.path().join(format!("{name}.json")),
            &settings,
        );
        if name == "b" {
            let _ = stderr;
            second = Some(stats);
        }
    }
    second.unwrap()
}

/// A library that takes no extern and builds only as a library cannot run a
/// proc macro, so a reflog that differs per clone no longer splits its key.
#[test]
fn clones_with_different_reflogs_share_a_library_that_can_run_no_proc_macro() {
    let stats = build_two_clones_watching_the_reflog(false);
    // The only miss is the build script's own compile, which reads the
    // checkout's manifest directory.
    assert_eq!(
        count(&stats, "misses"),
        1,
        "`ver` and the crate built on it should hit in the second clone: {stats}"
    );
    assert!(count(&stats, "hits") >= 4, "{stats}");
}

/// With an `--extern` the library might run a proc macro that reads the
/// reflog, so the reflog stays in its key and the second clone recompiles it.
#[test]
fn clones_with_different_reflogs_do_not_share_a_library_that_takes_an_extern() {
    let stats = build_two_clones_watching_the_reflog(true);
    let slow = stats["slow_compilations"].to_string();
    assert!(
        slow.contains("\"ver\""),
        "`ver` should be recompiled in the second clone: {stats}"
    );
}

/// Compilations that were keyed and then had to run, whether mbx looked the
/// key up or already knew the store could not hold it.
fn compiled(stats: &serde_json::Value) -> u64 {
    count(stats, "misses") + count(stats, "unconsulted")
}

/// Write a compiler that answers for the processor `TEST_HOST_CPU` names, so
/// one machine can stand in for two.
#[cfg(unix)]
fn write_rustc_for_host_cpu(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let wrapper = directory.join("rustc-for-host-cpu");
    std::fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" --crate-name=mbx_host_cpu "*)
    [ -n "$TEST_HOST_CPU" ] || exit 1
    printf 'attributes #0 = {{ "target-cpu"="%s" "target-features"="" }}\n' "$TEST_HOST_CPU"
    ;;
  *) exec {:?} "$@" ;;
esac
"#,
            which::which("rustc").unwrap()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    wrapper
}

/// `target-cpu=native` reads the same on every machine and compiles for each
/// one's own processor, so a store two machines share must tell them apart.
#[cfg(unix)]
#[test]
fn native_code_is_restored_only_on_the_processor_it_was_built_for() {
    let store = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let rustc = write_rustc_for_host_cpu(scratch.path());
    let run = |cpu: &str, flags: &str| {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        let (stats, _) = build_with(
            project.path(),
            store.path(),
            &scratch.path().join("report.json"),
            &[
                ("RUSTC", rustc.to_str().unwrap()),
                ("RUSTFLAGS", flags),
                ("TEST_HOST_CPU", cpu),
            ],
        );
        (
            count(&stats, "hits"),
            compiled(&stats),
            stats["bypasses"]["host-cpu-unknown"].as_u64().unwrap_or(0),
        )
    };

    let native = "-Ctarget-cpu=native";
    assert_eq!(run("znver4", native), (0, 1, 0));
    assert_eq!(run("znver4", native), (1, 0, 0));
    assert_eq!(run("nehalem", native), (0, 1, 0), "another processor");
    assert_eq!(run("nehalem", native), (1, 0, 0));
    assert_eq!(run("", native), (0, 0, 1), "an unknown processor");

    // Every other build is shared between processors, as it always was.
    assert_eq!(run("znver4", "-Copt-level=1"), (0, 1, 0));
    assert_eq!(run("nehalem", "-Copt-level=1"), (1, 0, 0));
}

/// A build script passes `CFLAGS` to a C compiler mbx never sees, so the
/// output it caches is bound to the processor as well.
#[cfg(unix)]
#[test]
fn build_script_output_built_with_native_cflags_stays_with_its_processor() {
    let store = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let rustc = write_rustc_for_host_cpu(scratch.path());
    let executed = |cpu: &str, cflags: &str| {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        std::fs::write(
            project.path().join("build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    std::fs::write("target/ran", "").unwrap();
}
"#,
        )
        .unwrap();
        build_with(
            project.path(),
            store.path(),
            &scratch.path().join("report.json"),
            &[
                ("RUSTC", rustc.to_str().unwrap()),
                ("MBX_CACHE_LINKS", "0"),
                ("CFLAGS", cflags),
                ("TEST_HOST_CPU", cpu),
            ],
        );
        project.path().join("target/ran").exists()
    };

    let native = "-O2 -march=native";
    assert!(executed("znver4", native));
    assert!(!executed("znver4", native));
    assert!(executed("nehalem", native), "another processor");
    assert!(!executed("nehalem", native));

    assert!(executed("znver4", "-O2"));
    assert!(!executed("nehalem", "-O2"));
}

/// A crate `app` that depends on a stand-in for `sqlx`.
fn write_sqlx_workspace(root: &Path) {
    for (name, manifest, source) in [
        ("sqlx", "", "pub fn connect() {}\n"),
        (
            "app",
            "\n[dependencies]\nsqlx = { path = \"../sqlx\" }\n",
            "pub fn run() { sqlx::connect() }\n",
        ),
    ] {
        std::fs::create_dir_all(root.join(name).join("src")).unwrap();
        std::fs::write(
            root.join(name).join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}"
            ),
        )
        .unwrap();
        std::fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
    }
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"sqlx\"]\nresolver = \"2\"\n",
    )
    .unwrap();
}

/// SQLx's query macros compile a crate against a database's schema and leave
/// no record of it, so only a crate checked against saved query data is cached.
#[test]
fn a_crate_checked_against_a_live_database_is_not_restored() {
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let run = |saved: Option<&str>, settings: &[(&str, &str)]| {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        write_sqlx_workspace(root);
        if let Some(saved) = saved {
            std::fs::create_dir(root.join(".sqlx")).unwrap();
            std::fs::write(root.join(".sqlx/query-1.json"), saved).unwrap();
        }
        generate_lockfile(root);
        let (stats, _) = build_with(
            root,
            store.path(),
            &reports.path().join("report.json"),
            settings,
        );
        (
            count(&stats, "hits"),
            compiled(&stats),
            stats["bypasses"]["live-database"].as_u64().unwrap_or(0),
        )
    };

    let live = [("DATABASE_URL", "sqlite:app.db"), ("SQLX_OFFLINE", "false")];
    let offline = [("DATABASE_URL", "sqlite:app.db"), ("SQLX_OFFLINE", "true")];
    // `sqlx` itself is cached either way; only the crate that uses it is not.
    assert_eq!(run(None, &live), (0, 1, 1));
    assert_eq!(run(None, &live), (1, 0, 1));
    assert_eq!(run(Some("{}"), &offline), (1, 1, 0));
    assert_eq!(run(Some("{}"), &offline), (2, 0, 0));
    assert_eq!(run(Some("{\"changed\":true}"), &offline), (1, 1, 0));
}

/// Whether a crate may be cached has no bearing on whether its query data
/// changed while it compiled.
#[cfg(unix)]
#[test]
fn query_data_that_changes_during_a_compilation_discards_its_result() {
    use std::os::unix::fs::PermissionsExt as _;

    for assembly in ["", "// `.incbin`\ncore::arch::global_asm!(\"\");\n"] {
        let store = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        write_sqlx_workspace(root);
        let source = root.join("app/src/lib.rs");
        let given = std::fs::read_to_string(&source).unwrap();
        std::fs::write(&source, format!("{given}{assembly}")).unwrap();
        let query = root.join(".sqlx/query-1.json");
        std::fs::create_dir(root.join(".sqlx")).unwrap();
        std::fs::write(&query, "{}").unwrap();
        generate_lockfile(root);
        let wrapper = root.join("preparing-rustc");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\n\"$TEST_REAL_RUSTC\" \"$@\" || exit\ncase \" $* \" in\n  *\" --crate-name app \"*) echo '{\"changed\":true}' > \"$TEST_QUERY\" ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let output = mbx_command()
            .current_dir(root)
            .args(["build", "--offline"])
            .env("MBX_CACHE_DIR", store.path())
            .env("MBX_TARGET_VIEWS", "0")
            .env("CARGO_INCREMENTAL", "0")
            .env("DATABASE_URL", "sqlite:app.db")
            .env("SQLX_OFFLINE", "true")
            .env("RUSTC", &wrapper)
            .env("TEST_REAL_RUSTC", which::which("rustc").unwrap())
            .env("TEST_QUERY", &query)
            .env_remove("MBX_SOCKET")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{assembly}: {stderr}");
        assert!(
            stderr.contains("compilation result was discarded"),
            "{assembly}: {stderr}"
        );
    }
}

/// Restored scheduler state must not vouch for a crate that was checked against
/// a database, or against saved answers the restoring checkout may not have.
#[test]
fn exported_scheduler_state_leaves_out_crates_that_use_sqlx() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write_sqlx_workspace(root);
    generate_lockfile(root);
    let store = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bundle = scratch.path().join("bundle");
    let settings = [
        ("DATABASE_URL", "sqlite:app.db"),
        ("SQLX_OFFLINE", "false"),
        ("MBX_TARGET_VIEWS", "0"),
    ];
    let report = scratch.path().join("report.json");
    build_with(root, store.path(), &report, &settings);
    let imported = tempfile::tempdir().unwrap();
    for (command, store) in [("export", store.path()), ("import", imported.path())] {
        if command == "import" {
            std::fs::remove_dir_all(root.join("target")).unwrap();
            std::fs::create_dir(root.join("target")).unwrap();
        }
        let output = mbx_command()
            .current_dir(root)
            .args(["cache", command])
            .arg(&bundle)
            .envs(settings)
            .env("MBX_CACHE_DIR", store)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(root.join("target/debug").exists());
    let (stats, _) = build_with(root, imported.path(), &report, &settings);
    // `app` runs rustc again, and Cargo starts none for `sqlx` itself.
    assert_eq!(stats["bypasses"]["live-database"], 1, "{stats}");
    assert_eq!((count(&stats, "hits"), compiled(&stats)), (0, 0), "{stats}");
}

/// Cargo takes restored scheduler state for fresh and runs no compiler, so
/// state built for one processor must not reach another.
#[cfg(unix)]
#[test]
fn exported_scheduler_state_is_not_restored_on_another_processor() {
    let scratch = tempfile::tempdir().unwrap();
    let rustc = write_rustc_for_host_cpu(scratch.path());
    // Whether an import restored the target directory on each processor.
    let restored = |flags: &str| {
        let store = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let bundle = bundle.path().join("bundle");
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        let settings = [
            ("RUSTC", rustc.to_str().unwrap()),
            ("RUSTFLAGS", flags),
            ("TEST_HOST_CPU", "znver4"),
            ("MBX_TARGET_VIEWS", "0"),
        ];
        build_with(
            project.path(),
            store.path(),
            &scratch.path().join("report.json"),
            &settings,
        );
        let cache = |store: &Path, cpu: &str, command: &str| {
            let output = mbx_command()
                .current_dir(project.path())
                .args(["cache", command])
                .arg(&bundle)
                .envs(settings)
                .env("TEST_HOST_CPU", cpu)
                .env("MBX_CACHE_DIR", store)
                .env_remove("CARGO_TARGET_DIR")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        cache(store.path(), "znver4", "export");
        ["znver4", "nehalem"].map(|cpu| {
            std::fs::remove_dir_all(project.path().join("target")).unwrap();
            std::fs::create_dir(project.path().join("target")).unwrap();
            let imported = tempfile::tempdir().unwrap();
            cache(imported.path(), cpu, "import");
            project.path().join("target/debug").exists()
        })
    };

    assert_eq!(restored("-Ctarget-cpu=native"), [true, false]);
    assert_eq!(restored("-Copt-level=1"), [true, true]);
}

/// A crate `app` whose text comes from `app/locales`, read by a proc macro that
/// `app` reaches through the library `i18n`, and a crate `plain` beside it that
/// uses a macro reading nothing.
fn write_file_reading_macro_workspace(root: &Path) {
    let write = |path: &str, contents: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    let package = |name: &str, rest: &str| {
        write(
            &format!("{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}"
            ),
        );
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\", \"i18n\", \"plain\", \"quiet\", \"reader\"]\nresolver = \"2\"\n",
    );
    package("reader", "\n[lib]\nproc-macro = true\n");
    write(
        "reader/src/lib.rs",
        r#"use proc_macro::TokenStream;

#[proc_macro]
pub fn label(_: TokenStream) -> TokenStream {
    let package = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let locales = package.join("locales");
    let en = std::fs::read_to_string(locales.join("en.txt")).unwrap();
    let ko = std::fs::read_to_string(locales.join("ko.txt")).unwrap_or_else(|_| en.clone());
    format!("{:?}", format!("en={} ko={}", en.trim(), ko.trim())).parse().unwrap()
}
"#,
    );
    package("quiet", "\n[lib]\nproc-macro = true\n");
    write(
        "quiet/src/lib.rs",
        "#[proc_macro]\npub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    \"42\".parse().unwrap()\n}\n",
    );
    package(
        "i18n",
        "\n[dependencies]\nreader = { path = \"../reader\" }\n",
    );
    write("i18n/src/lib.rs", "pub use reader::label;\n");
    package("app", "\n[dependencies]\ni18n = { path = \"../i18n\" }\n");
    write(
        "app/src/main.rs",
        "fn main() {\n    println!(\"{}\", i18n::label!());\n}\n",
    );
    write("app/locales/en.txt", "one\n");
    package(
        "plain",
        "\n[dependencies]\nquiet = { path = \"../quiet\" }\n",
    );
    write(
        "plain/src/lib.rs",
        "pub const ANSWER: u8 = quiet::answer!();\n",
    );
    generate_lockfile(root);
}

/// Neither Cargo nor rustc knows which files a macro opened, so a crate must
/// not be restored in a checkout where those files differ.
#[test]
fn a_crate_is_not_restored_where_files_its_macro_reads_differ() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let checkout = |name: &str, files: &[(&str, &str)]| {
        let root = directory.join(name);
        write_file_reading_macro_workspace(&root);
        for (path, contents) in files {
            std::fs::write(root.join(path), contents).unwrap();
        }
        root
    };
    let first = checkout("first", &[]);
    let same = checkout("same", &[]);
    let edited = checkout("edited", &[("app/locales/en.txt", "two\n")]);
    let added = checkout("added", &[("app/locales/ko.txt", "three\n")]);
    // `plain` uses no macro that reads files, so its package may differ.
    let unrelated = checkout("unrelated", &[("plain/README.md", "text\n")]);
    std::thread::scope(|scope| {
        for profile in ["debug", "release"] {
            let (first, same, edited, added, unrelated) =
                (&first, &same, &edited, &added, &unrelated);
            scope.spawn(move || {
                let store = directory.join(format!("store-{profile}"));
                let run = |root: &Path| {
                    let mut arguments = vec!["build", "--offline"];
                    if profile == "release" {
                        arguments.push("--release");
                    }
                    let target = root.join(format!("target-{profile}"));
                    let (stats, _) = cargo_with(
                        root,
                        &store,
                        &directory.join(format!("{profile}.json")),
                        &arguments,
                        &[
                            ("CARGO_TARGET_DIR", target.to_str().unwrap()),
                            ("MBX_TARGET_VIEWS", "0"),
                        ],
                    );
                    let program = target
                        .join(profile)
                        .join(format!("app{}", std::env::consts::EXE_SUFFIX));
                    let output = Command::new(program).output().unwrap();
                    let text = String::from_utf8(output.stdout).unwrap();
                    (text.trim().to_owned(), compiled(&stats))
                };
                assert_eq!(run(first).0, "en=one ko=one");
                assert_eq!(run(same), ("en=one ko=one".into(), 0));
                assert_eq!(run(edited), ("en=two ko=two".into(), 1));
                assert_eq!(run(added), ("en=one ko=three".into(), 1));
                assert_eq!(run(unrelated), ("en=one ko=one".into(), 0));
            });
        }
    });
}

/// Restored scheduler state must not vouch for a crate whose macro read files
/// that Cargo does not check.
#[test]
fn exported_scheduler_state_leaves_out_crates_whose_macros_read_files() {
    let stats = export_leaves_out_crates_whose_macros_read_files(&[]);
    // Cargo still takes every other crate as built.
    assert_eq!(compiled(&stats), 1, "{stats}");
    // mbx does not cache the program here, and Cargo's state for it is
    // exported all the same.
    export_leaves_out_crates_whose_macros_read_files(&[("MBX_CACHE_LINKS", "0")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let wrapper = directory.path().join("wrapper");
        std::fs::write(&wrapper, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrapper = wrapper.to_str().unwrap();
        for name in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
            export_leaves_out_crates_whose_macros_read_files(&[(name, wrapper)]);
        }
    }
}

fn export_leaves_out_crates_whose_macros_read_files(
    settings: &[(&str, &str)],
) -> serde_json::Value {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write_file_reading_macro_workspace(root);
    let store = tempfile::tempdir().unwrap();
    let imported = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let bundle = scratch.path().join("bundle");
    let report = scratch.path().join("report.json");
    let settings = [&[("MBX_TARGET_VIEWS", "0")], settings].concat();
    // mbx exports only after a build it took part in, which one that runs
    // wholly through another wrapper is not.
    let arguments = ["build", "--offline", "-p", "plain"];
    cargo_with(root, store.path(), &report, &arguments, &settings[..1]);
    build_with(root, store.path(), &report, &settings);
    for (command, store) in [("export", store.path()), ("import", imported.path())] {
        if command == "import" {
            std::fs::remove_dir_all(root.join("target")).unwrap();
            std::fs::create_dir(root.join("target")).unwrap();
        }
        let output = mbx_command()
            .current_dir(root)
            .args(["cache", command])
            .arg(&bundle)
            .envs(settings.iter().copied())
            .env("MBX_CACHE_DIR", store)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(root.join("target/debug").exists());
    std::fs::write(root.join("app/locales/en.txt"), "two\n").unwrap();
    let (stats, _) = build_with(root, imported.path(), &report, &settings);
    let program = root
        .join("target/debug")
        .join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let output = Command::new(program).output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "en=two ko=two"
    );
    stats
}

/// Accounts that share a cache through a group each open its locks for writing.
#[cfg(unix)]
#[test]
fn lock_files_in_the_cache_follow_the_umask() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;
    let store = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"locks\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.path().join("src/lib.rs"), "").unwrap();
    // A session removes its shim lease when it ends, so the mode has to be
    // read while one runs.
    std::fs::write(
        project.path().join("build.rs"),
        r#"use std::os::unix::fs::PermissionsExt;
fn main() {
    let mut modes = String::new();
    for shims in std::fs::read_dir(std::env::var("TEST_RUST_SHIMS").unwrap()).unwrap() {
        let Ok(leases) = std::fs::read_dir(shims.unwrap().path().join(".mbx-leases")) else {
            continue;
        };
        for lease in leases {
            let mode = lease.unwrap().metadata().unwrap().permissions().mode() & 0o777;
            modes.push_str(&format!("{mode:o}\n"));
        }
    }
    std::fs::write(std::env::var("TEST_LEASE_MODES").unwrap(), modes).unwrap();
}
"#,
    )
    .unwrap();
    let lease_modes = reports.path().join("lease-modes");
    let shims = store.path().join("shims/rust");
    let mut command = isolated_cargo_command(
        mbx_command(),
        project.path(),
        store.path(),
        &reports.path().join("report.json"),
        &["build", "--offline"],
        &[
            ("TEST_RUST_SHIMS", shims.to_str().unwrap()),
            ("TEST_LEASE_MODES", lease_modes.to_str().unwrap()),
        ],
    );
    // SAFETY: `umask` is async-signal-safe and cannot fail.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o002);
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(lease_modes).unwrap(), "664\n");
    // rustc makes the locks of its own incremental sessions.
    let locks = find_files(store.path(), |path| {
        let name = path.file_name().unwrap().to_string_lossy();
        (name.ends_with(".lock") || name == ".registrar") && !name.starts_with("s-")
    });
    let names = |wanted: &str| locks.iter().any(|path| path.ends_with(wanted));
    assert!(names("shims/rust/.registrar"), "{locks:?}");
    assert!(names("scheduler/pool.lock"), "{locks:?}");
    for lock in locks {
        let mode = std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o664, "{}", lock.display());
    }
}
