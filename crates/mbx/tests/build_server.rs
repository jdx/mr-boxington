//! A compilation offered to a build server runs there, and a server that
//! cannot be used never fails a build.
//!
//! The "server" is this same mbx started as a local process with a cache
//! directory of its own, which is everything a second machine would be except
//! the network. The real transport is `ssh`, which these tests do not run;
//! one of them runs a stand-in for it.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

mod support;

/// bubblewrap needs unprivileged user namespaces, which some CI runners and
/// containers do not allow. A server there declines every compilation, so
/// there is nothing remote to test.
fn sandbox_works() -> bool {
    Command::new("bwrap")
        .args(["--unshare-pid", "--ro-bind", "/", "/", "--dev", "/dev"])
        .args(["--proc", "/proc", "true"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// An application with one dependency that sits where Cargo unpacks registry
/// packages. The dependency includes a file from beside `src`, as real
/// crates do. The application itself is a binary, which stays on this
/// machine.
fn fixture(root: &Path) -> PathBuf {
    let dependency = root.join("cargo-home/registry/src/test-index/served-0.1.0");
    std::fs::create_dir_all(dependency.join("src")).unwrap();
    std::fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname='served'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(dependency.join("README.md"), "from the server\n").unwrap();
    std::fs::write(
        dependency.join("src/lib.rs"),
        "pub const README: &str = include_str!(\"../README.md\");\n\
         pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    let application = root.join("app");
    std::fs::create_dir_all(application.join("src")).unwrap();
    std::fs::write(
        application.join("Cargo.toml"),
        format!(
            "[package]\nname='app'\nversion='0.0.0'\nedition='2021'\n\n\
             [dependencies]\nserved = {{ path = {:?} }}\n",
            dependency
        ),
    )
    .unwrap();
    std::fs::write(
        application.join("src/main.rs"),
        "fn main() { print!(\"{} {}\", served::answer(), served::README); }\n",
    )
    .unwrap();
    application
}

fn mbx(root: &Path, application: &Path, server_command: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
    command.env_clear();
    for name in ["PATH", "HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    support::isolate_host(&mut command);
    command
        .current_dir(application)
        // After `isolate_host`, which points this at the real one.
        .env("CARGO_HOME", root.join("cargo-home"))
        .env("MBX_CACHE_DIR", root.join("cache"))
        .env("MBX_LINKER", "system")
        .env("MBX_SUMMARY", "off")
        .env("MBX_BUILD_SERVERS", "test-server")
        .env("MBX_BUILD_SERVER_COMMAND", server_command)
        // Deterministic: the dependency is offered whether or not this
        // machine happens to have a free slot.
        .env("MBX_BUILD_SERVER_OFFER", "first");
    command
}

/// A server that is a machine of its own as far as mbx can tell: nothing of
/// the client's environment, and its own cache directory under `root`.
fn server_command(root: &Path) -> String {
    server_command_with(root, &[])
}

/// [`server_command`] with settings of the server's own.
fn server_command_with(root: &Path, settings: &[(&str, &str)]) -> String {
    // For `sh -c`, so a path with a space or an apostrophe in it survives.
    let quoted =
        |value: &std::ffi::OsStr| format!("'{}'", value.to_str().unwrap().replace('\'', "'\\''"));
    let assignment = |name: &str, value: &std::ffi::OsStr| {
        let mut pair = std::ffi::OsString::from(format!("{name}="));
        pair.push(value);
        quoted(&pair)
    };
    let settings: Vec<String> = settings
        .iter()
        .map(|(name, value)| assignment(name, std::ffi::OsStr::new(value)))
        .collect();
    format!(
        "env -i {} {} {} {} {} build-server",
        assignment("HOME", root.join("server-home").as_os_str()),
        assignment("PATH", &std::env::var_os("PATH").unwrap()),
        assignment("MBX_CACHE_DIR", root.join("server-cache").as_os_str()),
        settings.join(" "),
        quoted(std::ffi::OsStr::new(env!("CARGO_BIN_EXE_mbx"))),
    )
}

/// What the client recorded about compilations it sent to a server.
fn sent(root: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(root.join("cache/build-server/client/log/compilations.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// A workspace whose library includes a file from beside its member.
fn workspace_library(root: &Path) -> PathBuf {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("member/src")).unwrap();
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"member\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(workspace.join("note.txt"), "from the workspace\n").unwrap();
    std::fs::write(
        workspace.join("member/Cargo.toml"),
        "[package]\nname='member'\nversion='0.0.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("member/src/lib.rs"),
        "pub const NOTE: &str = include_str!(\"../../note.txt\");\n\
         pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join("member/src")).unwrap();
    // The library is the package's only target. A binary would be linked
    // here, and this test is about the library compilation.
    workspace
}

#[test]
fn a_workspace_library_compiles_on_a_build_server_and_the_build_uses_its_output() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = workspace_library(&root);
    let server = server_command(&root);
    // Release, because a local development build compiles a workspace crate
    // with incremental state, and incremental compilations stay local.
    let build = mbx(&root, &workspace, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    let member: Vec<_> = records
        .iter()
        .filter(|record| record["crate_name"] == "member")
        .collect();
    assert_eq!(member.len(), 1, "{records:?}");
    assert_eq!(member[0]["outcome"], "remote", "{records:?}");
    assert!(member[0]["sent"].as_u64().unwrap() >= 2, "{records:?}");
    // The file the library includes from outside its own directory went too.
    let held = Command::new("grep")
        .args(["-rl", "from the workspace"])
        .arg(root.join("server-cache/build-server/inputs"))
        .output()
        .unwrap();
    assert!(held.status.success() && !held.stdout.is_empty(), "{held:?}");
}

#[test]
fn a_linked_dependency_source_is_sent_to_the_build_server() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let dependency = root.join("cargo-home/registry/src/test-index/served-0.1.0");
    std::fs::write(dependency.join("shared.txt"), "linked source\n").unwrap();
    std::os::unix::fs::symlink("shared.txt", dependency.join("note.txt")).unwrap();
    std::fs::write(
        dependency.join("src/lib.rs"),
        "pub const README: &str = include_str!(\"../note.txt\");\n\
         pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &application, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    let served: Vec<_> = records
        .iter()
        .filter(|record| record["crate_name"] == "served")
        .collect();
    assert_eq!(served.len(), 1, "{records:?}");
    assert_eq!(served[0]["outcome"], "remote", "{records:?}");
    let held = Command::new("grep")
        .args(["-rl", "linked source"])
        .arg(root.join("server-cache/build-server/inputs"))
        .output()
        .unwrap();
    assert!(held.status.success() && !held.stdout.is_empty(), "{held:?}");
}

#[test]
fn a_link_to_a_credential_file_is_not_stored_on_the_build_server() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let dependency = root.join("cargo-home/registry/src/test-index/served-0.1.0");
    std::fs::write(
        dependency.join(".env"),
        "BUILD_SERVER_SECRET=alias-do-not-send\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(".env", dependency.join("note.txt")).unwrap();
    std::fs::write(
        dependency.join("src/lib.rs"),
        "pub const README: &str = include_str!(\"../note.txt\");\n\
         pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &application, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let held = Command::new("grep")
        .args(["-rl", "alias-do-not-send"])
        .arg(root.join("server-cache/build-server/inputs"))
        .output()
        .unwrap();
    assert!(
        !held.status.success() || held.stdout.is_empty(),
        "credential bytes reached the server through a link: {held:?}"
    );
}

#[test]
fn a_workspace_credential_file_is_not_stored_on_the_build_server() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = workspace_library(&root);
    std::fs::write(workspace.join(".env"), "BUILD_SERVER_SECRET=do-not-send\n").unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &workspace, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    let member: Vec<_> = records
        .iter()
        .filter(|record| record["crate_name"] == "member")
        .collect();
    assert_eq!(member.len(), 1, "{records:?}");
    assert_eq!(member[0]["outcome"], "remote", "{records:?}");
    let held = Command::new("grep")
        .args(["-rl", "do-not-send"])
        .arg(root.join("server-cache/build-server/inputs"))
        .output()
        .unwrap();
    assert!(
        !held.status.success() || held.stdout.is_empty(),
        "credential file was stored on the server: {held:?}"
    );
}

#[test]
fn a_workspace_link_that_does_not_resolve_keeps_the_library_here() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = workspace_library(&root);
    std::os::unix::fs::symlink("missing-target", workspace.join("dangling")).unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &workspace, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    assert!(
        records
            .iter()
            .any(|record| { record["crate_name"] == "member" && record["outcome"] != "remote" }),
        "{records:?}"
    );
}

#[test]
fn a_development_build_keeps_a_workspace_library_here() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = workspace_library(&root);
    let server = server_command(&root);
    let build = mbx(&root, &workspace, &server)
        .args(["build"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    assert!(
        records
            .iter()
            .all(|record| record["crate_name"] != "member"),
        "{records:?}"
    );
}

#[test]
fn a_workspace_library_that_depends_on_a_path_outside_the_workspace_compiles_here() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = workspace_library(&root);
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.join("src")).unwrap();
    std::fs::write(
        outside.join("Cargo.toml"),
        "[package]\nname='outside'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(
        outside.join("src/lib.rs"),
        "pub fn mark() -> &'static str { \"outside the workspace\" }\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join("member/Cargo.toml"),
        format!(
            "[package]\nname='member'\nversion='0.0.0'\nedition='2021'\n\n\
             [dependencies]\noutside = {{ path = {outside:?} }}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        workspace.join("member/src/lib.rs"),
        "pub const NOTE: &str = include_str!(\"../../note.txt\");\n\
         pub fn answer() -> &'static str { outside::mark() }\n",
    )
    .unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &workspace, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    let member = records
        .iter()
        .find(|record| record["crate_name"] == "member")
        .unwrap_or_else(|| panic!("member was not offered: {records:?}"));
    assert!(
        member["outcome"]
            .as_str()
            .unwrap()
            .contains("a crate Cargo did not download"),
        "{member}"
    );
    let held = Command::new("grep")
        .args(["-rl", "outside the workspace"])
        .arg(root.join("server-cache"))
        .output()
        .unwrap();
    assert_eq!(held.status.code(), Some(1), "{held:?}");
    assert!(held.stdout.is_empty(), "{held:?}");
}

#[test]
fn a_dependency_compiles_on_a_build_server_and_the_build_uses_its_output() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let server = server_command(&root);
    // Release, because a path dependency is compiled incrementally in the
    // development profile and incremental compilations stay local.
    let build = mbx(&root, &application, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    let served: Vec<_> = records
        .iter()
        .filter(|record| record["crate_name"] == "served")
        .collect();
    assert_eq!(served.len(), 1, "{records:?}");
    assert_eq!(served[0]["outcome"], "remote", "{records:?}");
    assert!(served[0]["sent"].as_u64().unwrap() >= 3, "{records:?}");
    // The binary was linked here against what the server compiled, including
    // the file the dependency includes from outside `src`.
    let run = mbx(&root, &application, &server)
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "42 from the server\n",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    // Nothing of the compilation is left on the server but the inputs it
    // keeps for the next one.
    let sandboxes = std::fs::read_dir(root.join("server-cache/build-server/work"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(sandboxes, 0);
}

#[test]
fn a_build_server_keeps_what_it_receives_under_its_budget() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    // Left by an earlier client, and used less recently than anything this
    // build sends.
    let inputs = root.join("server-cache/build-server/inputs");
    let earlier = inputs.join("00/00-16");
    std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
    std::fs::write(&earlier, [0; 16]).unwrap();
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 60 * 60);
    std::fs::File::open(&earlier)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(long_ago))
        .unwrap();
    // Room for what one compilation of the dependency reads, and not for
    // that and what the earlier client left as well.
    let server = server_command_with(&root, &[("MBX_GC_BUILD_SERVER_MAX_SIZE", "300B")]);

    let build = mbx(&root, &application, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();

    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    assert!(
        records
            .iter()
            .any(|record| record["crate_name"] == "served" && record["outcome"] == "remote"),
        "{records:?}"
    );
    assert!(!earlier.exists(), "the least recently used input went");
    let mut kept = 0_u64;
    for shard in std::fs::read_dir(&inputs).unwrap() {
        for file in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            kept += file.unwrap().metadata().unwrap().len();
        }
    }
    assert!(kept <= 300, "{kept} bytes kept");
    let stats = Command::new(env!("CARGO_BIN_EXE_mbx"))
        .env_clear()
        .env("HOME", root.join("server-home"))
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("MBX_CACHE_DIR", root.join("server-cache"))
        .args(["stats", "--json"])
        .output()
        .unwrap();
    let stats: serde_json::Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert!(
        stats["savings"]["automatically_pruned_bytes"].as_u64() >= Some(16),
        "the server's own prune counts toward its savings: {stats}"
    );
}

#[test]
fn a_server_that_cannot_be_reached_is_reported_once_and_the_build_succeeds() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let build = mbx(&root, &application, "exit 7")
        .args(["build", "--release"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    assert_eq!(
        stderr
            .matches("build server test-server could not be used")
            .count(),
        1,
        "{stderr}"
    );
    assert!(sent(&root).is_empty());
    let run = mbx(&root, &application, "exit 7")
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42 from the server\n");
}

#[test]
fn a_server_that_fails_after_accepting_leaves_the_compilation_to_this_machine() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    // The server accepts and then cannot receive anything: the directory it
    // keeps received inputs in is a file.
    std::fs::create_dir_all(root.join("server-cache/build-server")).unwrap();
    std::fs::write(root.join("server-cache/build-server/inputs"), "").unwrap();
    let server = server_command(&root);
    let build = mbx(&root, &application, &server)
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_ne!(records[0]["outcome"], "remote", "{records:?}");
    let run = mbx(&root, &application, &server)
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42 from the server\n");
}

#[test]
fn a_crate_that_reads_a_variable_the_server_is_not_given_compiles_here() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    std::fs::write(
        root.join("cargo-home/registry/src/test-index/served-0.1.0/src/lib.rs"),
        "pub const README: &str = include_str!(\"../README.md\");\n\
         pub fn answer() -> &'static str {\n\
             option_env!(\"SERVED_API_TOKEN\").unwrap_or(\"absent\")\n\
         }\n",
    )
    .unwrap();
    let server = server_command(&root);
    // The name looks like a credential, so it is not sent.
    let build = mbx(&root, &application, &server)
        .env("SERVED_API_TOKEN", "kept")
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let records = sent(&root);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0]["outcome"]
            .as_str()
            .unwrap()
            .contains("reads SERVED_API_TOKEN"),
        "{records:?}"
    );
    // What was linked is the crate as this machine compiles it, not the
    // server's version without the variable.
    let run = mbx(&root, &application, &server)
        .env("SERVED_API_TOKEN", "kept")
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        "kept from the server\n",
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// `outer` and `inner` sit where Cargo unpacks registry packages; `local` is
/// a crate of the user's own that `inner` was pointed at, as a `[patch]` to
/// a path does.
#[test]
fn a_crate_that_depends_on_one_cargo_did_not_download_compiles_here() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let package = |directory: &Path, name: &str, dependency: Option<(&str, &Path)>, body: &str| {
        std::fs::create_dir_all(directory.join("src")).unwrap();
        let dependencies = dependency.map_or(String::new(), |(name, path)| {
            format!("\n[dependencies]\n{name} = {{ path = {path:?} }}\n")
        });
        std::fs::write(
            directory.join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{dependencies}"),
        )
        .unwrap();
        std::fs::write(directory.join("src/lib.rs"), body).unwrap();
    };
    let registry = root.join("cargo-home/registry/src/test-index");
    let local = root.join("local");
    let inner = registry.join("inner-0.1.0");
    let outer = registry.join("outer-0.1.0");
    package(
        &local,
        "local",
        None,
        "#[macro_export]\nmacro_rules! seven { () => { 7u32 } }\n",
    );
    package(
        &inner,
        "inner",
        Some(("local", &local)),
        "pub use local::seven;\n",
    );
    package(
        &outer,
        "outer",
        Some(("inner", &inner)),
        "pub fn answer() -> u32 { inner::seven!() * 6 }\n",
    );
    let application = root.join("app");
    std::fs::create_dir_all(application.join("src")).unwrap();
    std::fs::write(
        application.join("Cargo.toml"),
        format!(
            "[package]\nname='app'\nversion='0.0.0'\nedition='2021'\n\n\
             [dependencies]\nouter = {{ path = {outer:?} }}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        application.join("src/main.rs"),
        "fn main() { print!(\"{}\", outer::answer()); }\n",
    )
    .unwrap();

    let server = server_command(&root);
    let run = mbx(&root, &application, &server)
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42");
    // `inner` names `local` on its command line; `outer` reaches it only
    // through `inner`. Neither is compiled anywhere `local` is not.
    let records = sent(&root);
    for name in ["inner", "outer"] {
        let record = records
            .iter()
            .find(|record| record["crate_name"] == name)
            .unwrap_or_else(|| panic!("{name} was not offered: {records:?}"));
        assert!(
            record["outcome"]
                .as_str()
                .unwrap()
                .contains("a crate Cargo did not download"),
            "{record}"
        );
    }
    // Nothing of `local` went to the server.
    let held = Command::new("grep")
        .args(["-rl", "macro_rules! seven"])
        .arg(root.join("server-cache"))
        .output()
        .unwrap();
    // 1 is "searched and found nothing"; anything else did not search.
    assert_eq!(held.status.code(), Some(1), "{held:?}");
    assert!(held.stdout.is_empty(), "{held:?}");
}

#[test]
fn a_server_that_never_answers_is_given_up_on_and_the_build_succeeds() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    // Connected and silent, which is what a stopped `mbx build-server`
    // behind a working sshd looks like. The shell stays as the transport
    // and `sleep` is its child holding the same pipes, so ending the
    // transport would not end the wait: the client has to stop on its own.
    let silent = "sleep 45; true";
    let started = std::time::Instant::now();
    let build = mbx(&root, &application, silent)
        .args(["build", "--release"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    // Well before the silent transport would have ended by itself.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(40),
        "{stderr}"
    );
    assert_eq!(
        stderr
            .matches("it did not answer within 10 seconds")
            .count(),
        1,
        "{stderr}"
    );
    assert!(sent(&root).is_empty());
    let run = mbx(&root, &application, silent)
        .args(["run", "--release", "--quiet"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42 from the server\n");
}

#[test]
fn a_server_that_answers_slowly_is_used_once_and_then_left_alone() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let server = server_command(&root);
    // A server with so much to do that it takes four seconds to answer.
    let build = mbx(&root, &application, &format!("sleep 4; {server}"))
        .args(["build", "--release"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("seconds to answer; not asking it").count(),
        1,
        "{stderr}"
    );
    // It accepted, so the compilation it had made room for ran there.
    let remote = |records: &[serde_json::Value]| {
        records
            .iter()
            .filter(|record| record["crate_name"] == "served" && record["outcome"] == "remote")
            .count()
    };
    assert_eq!(remote(&sent(&root)), 1, "{:?}", sent(&root));
    // The same dependency compiled another way, so that it is compiled
    // again, with a server that would now answer at once. It is not asked:
    // the next compilation does not pay for finding out again.
    let again = mbx(&root, &application, &server)
        .env("RUSTFLAGS", "--cfg again")
        .args(["build", "--release"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(again.status.success(), "{stderr}");
    assert!(!stderr.contains("seconds to answer"), "{stderr}");
    assert_eq!(sent(&root).len(), 1, "{:?}", sent(&root));
}

#[test]
fn a_compilation_offered_first_waits_for_the_ssh_connection_being_opened() {
    if !sandbox_works() {
        eprintln!("skipped: bubblewrap cannot create a sandbox here");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    // In place of `ssh`. Asked to open the connection sessions share, it
    // notes where they would look for it and ends, as ssh does once it has
    // signed in and left the connection in the background. Asked for a
    // session, it is the server.
    let noted = root.join("control-path");
    let stand_in = root.join("ssh");
    std::fs::write(
        &stand_in,
        format!(
            "case \" $* \" in\n*' ControlMaster=yes '*)\n  for argument; do\n    case \"$argument\" in\n    \
             ControlPath=*) printf '%s' \"${{argument#ControlPath=}}\" > '{noted}.new' ;;\n    esac\n  done\n  \
             mv '{noted}.new' '{noted}'\n  ;;\n*) exec {server} ;;\nesac\n",
            noted = noted.display(),
            server = server_command(&root),
        ),
    )
    .unwrap();
    // The connection itself: something listening where ssh was told to put
    // it, a second after the sign-in, which is long after the compilation
    // first asked.
    let connection = std::thread::spawn({
        let noted = noted.clone();
        move || {
            let asked = std::time::Instant::now();
            let socket = loop {
                if let Ok(socket) = std::fs::read_to_string(&noted) {
                    break socket;
                }
                assert!(
                    asked.elapsed() < std::time::Duration::from_secs(120),
                    "no connection was asked for"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            std::thread::sleep(std::time::Duration::from_secs(1));
            std::os::unix::net::UnixListener::bind(socket).unwrap()
        }
    });
    let build = mbx(&root, &application, "")
        .env_remove("MBX_BUILD_SERVER_COMMAND")
        // Run by `sh`, not as a program, so it need not be executable.
        .env("MBX_BUILD_SERVER_SSH", format!("sh {}", stand_in.display()))
        .args(["build", "--release"])
        .output()
        .unwrap();
    let _connection = connection.join().unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    // Offered before it asked for a slot here, where there was room: had it
    // not waited for the connection, it would have compiled here.
    let records = sent(&root);
    let served: Vec<_> = records
        .iter()
        .filter(|record| record["crate_name"] == "served")
        .collect();
    assert_eq!(served.len(), 1, "{records:?}");
    assert_eq!(served[0]["outcome"], "remote", "{records:?}");
}

/// Accounts that share a cache through a group each open its locks for writing.
#[test]
fn locks_for_reaching_a_server_follow_the_umask() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let application = fixture(&root);
    let mut command = mbx(&root, &application, "");
    command
        .env_remove("MBX_BUILD_SERVER_COMMAND")
        // No connection can be made, so everything compiles here.
        .env("MBX_BUILD_SERVER_SSH", "false")
        .args(["build", "--release"]);
    // SAFETY: `umask` is async-signal-safe and cannot fail.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o002);
            Ok(())
        });
    }
    let build = command.output().unwrap();
    assert!(build.status.success(), "{build:?}");

    let files = |directory: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    };
    let client = root.join("cache/build-server/client");
    let connections: Vec<_> = files(&client.join("hints"))
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "lock")
        })
        .collect();
    let slots: Vec<_> = files(&client.join("slots"))
        .iter()
        .flat_map(|server| files(server))
        .collect();
    assert!(!connections.is_empty() && !slots.is_empty());
    for lock in connections.iter().chain(&slots) {
        let mode = std::fs::metadata(lock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o664, "{}", lock.display());
    }
}
