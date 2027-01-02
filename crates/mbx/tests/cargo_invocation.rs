//! Real Cargo is the oracle for alias expansion. A wrapper can fail metadata
//! without changing Cargo's configuration loading, listing, or execution.
#![cfg(unix)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
    cargo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join(".cargo")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let cargo = root.join("bin/cargo");
        executable(
            &cargo,
            r#"#!/bin/sh
for arg do
  if [ "$arg" = metadata ] && { [ "$REJECT_METADATA" = 1 ] || [ "$PWD" = "$REJECT_METADATA_ROOT" ]; }; then
    echo 'error: metadata probe fixture failed to download component' >&2
    exit 17
  fi
done
exec "$REAL_CARGO" "$@"
"#,
        );
        executable(
            &root.join("bin/cargo-probe"),
            r#"#!/bin/sh
printf '%s\n' "$@"
touch "$EXTERNAL_MARKER"
"#,
        );
        Self {
            _temp: temp,
            root,
            outside,
            cargo,
        }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.outside.join(".cargo/config.toml"), text).unwrap();
    }

    fn project(&self, name: &str) -> PathBuf {
        let project = self.root.join(name);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname='alias-fixture'\nversion='0.0.0'\nedition='2021'\n",
        )
        .unwrap();
        std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
        // Successful recovery must actually manage the build.
        std::fs::write(
            project.join("build.rs"),
            r#"fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_some(), "unmanaged build");
}
"#,
        )
        .unwrap();
        project
    }

    fn command(&self, shim: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
        support::isolate_host(&mut command);
        let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let real = which::which(real).unwrap();
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("MBX_") || name.starts_with("CARGO_") || name.starts_with("RUSTC_")
            {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.outside)
            .env("PATH", path)
            .env("REAL_CARGO", real)
            .env("CARGO", &self.cargo)
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("CARGO_BUILD_JOBS", "1")
            .env("CARGO_INCREMENTAL", "0")
            .env("MBX_CACHE_DIR", self.root.join("cache"))
            .env("MBX_TARGET_ROOT", self.root.join("targets"))
            .env("MBX_GC_AUTO", "0")
            .env("MBX_INCREMENTAL", "0")
            .env("MBX_LINKER", "system")
            .env("MBX_SUMMARY", "off")
            .env("EXTERNAL_MARKER", self.root.join("external-ran"));
        if shim {
            command.env("MBX_CARGO_SHIM_MODE", "1");
        }
        command
    }

    fn cargo_command(&self) -> Command {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let cargo = which::which(cargo).unwrap();
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        std::fs::create_dir_all(self.root.join("cargo-home")).unwrap();
        let mut command = Command::new(&cargo);
        command
            .current_dir(&self.outside)
            .env_clear()
            .env("PATH", path)
            .env("CARGO", cargo)
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("CARGO_BUILD_JOBS", "1")
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_TARGET_DIR", self.root.join("cargo-target"))
            .env("EXTERNAL_MARKER", self.root.join("external-ran"));
        for variable in ["RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "RUSTC"] {
            if let Some(value) = std::env::var_os(variable) {
                command.env(variable, value);
            }
        }
        command
    }

    fn assert_behavior_matches_cargo(&self, arguments: &[&str]) {
        self.assert_cargo_behavior(arguments, false);
    }

    fn assert_delegated_or_storage_rejected(&self, arguments: &[&str]) {
        self.assert_cargo_behavior(arguments, true);
    }

    fn assert_cargo_behavior(&self, arguments: &[&str], allow_storage_refusal: bool) {
        let cargo = self.cargo_command().args(arguments).output().unwrap();
        let marker = self.root.join("external-ran");
        let cargo_ran_external = marker.is_file();
        let _ = std::fs::remove_file(&marker);

        for shim in [false, true] {
            let output = self
                .command(shim)
                .args(arguments)
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap();
            if allow_storage_refusal
                && !output.status.success()
                && String::from_utf8_lossy(&output.stderr)
                    .contains("could not verify Cargo build storage")
            {
                assert!(
                    !marker.exists(),
                    "a refused invocation ran an external command"
                );
                assert!(!String::from_utf8_lossy(&output.stderr).contains("Compiling"));
                continue;
            }
            assert_eq!(
                output.status.code(),
                cargo.status.code(),
                "mbx status differs from Cargo for {arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                output.stdout, cargo.stdout,
                "mbx stdout differs from Cargo for {arguments:?}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            let cargo_stderr = String::from_utf8_lossy(&cargo.stderr);
            // An external command outside a manifest gets mbx's documented
            // informational note. The Cargo diagnostic must still be intact.
            let stderr: String = stderr
                .split_inclusive('\n')
                .filter(|line| {
                    !line.contains(
                        "no Cargo manifest in scope; running `cargo probe` without the cache.",
                    )
                })
                .collect();
            assert_eq!(
                stderr, cargo_stderr,
                "mbx stderr differs from Cargo for {arguments:?}"
            );
            assert_eq!(
                marker.is_file(),
                cargo_ran_external,
                "mbx external-command classification differs from Cargo for {arguments:?}"
            );
            let _ = std::fs::remove_file(&marker);
        }
    }
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn rejected(output: Output) {
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not verify Cargo build storage"),
        "{stderr}"
    );
    assert!(!stderr.contains("Compiling"), "{stderr}");
}

fn succeeded(output: Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

fn array(words: &[&str]) -> String {
    toml::Value::Array(
        words
            .iter()
            .map(|word| toml::Value::String((*word).into()))
            .collect(),
    )
    .to_string()
}

#[test]
fn path_aliases_preserve_boundaries_and_fail_closed() {
    let f = Fixture::new();
    for name in [
        "ordinary",
        "space suffix",
        "space -suffix",
        "space --help",
        "tab\tsuffix",
    ] {
        let project = f.project(name);
        let path = project.to_str().unwrap();
        for attached in [false, true] {
            let attached_path = format!("--path={path}");
            let words = if attached {
                vec!["install", &attached_path]
            } else {
                vec!["install", "--path", path]
            };
            f.config(&format!("[alias]\ni={}\nchain='i'\n", array(&words)));
            for shim in [false, true] {
                rejected(
                    f.command(shim)
                        .args(["chain", "--offline"])
                        .env("REJECT_METADATA", "1")
                        .output()
                        .unwrap(),
                );
            }
        }
        assert!(!project.join("target").exists());
    }
}

#[test]
fn real_path_installs_are_managed_even_with_spaces_and_dashes() {
    let f = Fixture::new();
    let project = f.project("package -suffix");
    f.config(&format!(
        "[alias]\ni={}\n",
        array(&["install", "--path", project.to_str().unwrap()])
    ));
    for shim in [false, true] {
        succeeded(
            f.command(shim)
                .args(["i", "--offline", "--root"])
                .arg(f.root.join(format!("installed-{shim}")))
                .output()
                .unwrap(),
        );
        assert!(
            f.root
                .join(format!("installed-{shim}/bin/alias-fixture"))
                .is_file()
        );
    }
}

#[test]
fn outside_commands_and_external_aliases_reach_real_cargo() {
    let f = Fixture::new();
    let template = f.project("template -suffix");
    f.config(&format!(
        "[alias]\nexternal={}\nchain='external'\n",
        array(&["probe", "--path", template.to_str().unwrap(), "ripgrep"])
    ));
    for shim in [false, true] {
        succeeded(
            f.command(shim)
                .args(["probe", "--manifest-path"])
                .arg(template.join("Cargo.toml"))
                .output()
                .unwrap(),
        );
        for command in ["probe", "chain"] {
            let stdout = succeeded(f.command(shim).arg(command).output().unwrap());
            assert!(stdout.starts_with("probe\n"));
            if command == "chain" {
                assert!(stdout.contains(template.to_str().unwrap()));
                assert!(stdout.ends_with("ripgrep\n"));
            }
        }
        let output = f.command(shim).arg("build").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("could not find `Cargo.toml`"), "{stderr}");
        assert!(!stderr.contains("could not verify"), "{stderr}");
        assert!(!stderr.contains("without the cache"), "{stderr}");
    }
}

#[test]
fn external_command_without_a_manifest_says_it_runs_uncached() {
    let f = Fixture::new();
    for shim in [false, true] {
        let output = f.command(shim).arg("probe").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.contains("no Cargo manifest in scope; running `cargo probe` without the cache"),
            "{stderr}"
        );
        // Cargo's global options precede the subcommand only through the shim.
        if shim {
            // The note names the subcommand, not the value of a global option.
            let output = f
                .command(shim)
                .args(["--config", "build.jobs=1", "probe"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            assert!(stderr.contains("running `cargo probe` without"), "{stderr}");
            // A quiet run stays quiet.
            let output = f.command(shim).args(["--quiet", "probe"]).output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            assert!(!stderr.contains("without the cache"), "{stderr}");
        }
        let output = f.command(shim).args(["--version"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("without the cache"), "{stderr}");
    }
}

#[test]
fn environment_and_hierarchical_aliases_keep_cargo_precedence() {
    let f = Fixture::new();
    let project = f.project("package -suffix");
    let install = array(&["install", "--path", project.to_str().unwrap()]);
    // The lower-priority array contributes its command, the local one its path.
    std::fs::create_dir_all(f.root.join(".cargo")).unwrap();
    std::fs::write(
        f.root.join(".cargo/config.toml"),
        "[alias]\ni=['install']\n",
    )
    .unwrap();
    f.config(&format!(
        "[alias]\ni={}\n",
        array(&["--path", project.to_str().unwrap()])
    ));
    for shim in [false, true] {
        rejected(
            f.command(shim)
                .arg("i")
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap(),
        );
        rejected(
            f.command(shim)
                .env("REJECT_METADATA", "1")
                .arg("i")
                .env("CARGO_ALIAS_I", "probe")
                .output()
                .unwrap(),
        );
        rejected(
            f.command(shim)
                .args(["env-install", "--path"])
                .arg(&project)
                .env("CARGO_ALIAS_ENV_INSTALL", "install")
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap(),
        );
    }
    // Legacy config wins over config.toml, including for built-in shorthand.
    std::fs::write(
        f.outside.join(".cargo/config"),
        format!("[alias]\nb={install}\n"),
    )
    .unwrap();
    for shim in [false, true] {
        rejected(
            f.command(shim)
                .arg("b")
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap(),
        );
    }
}

#[test]
fn recursive_and_unsupported_aliases_are_not_guessed() {
    let f = Fixture::new();
    for config in [
        "[alias]\nx='y'\ny='x'\n",
        "[alias]\nx=['-Zscript','example.rs']\n",
        "[alias]\nx=['build','-C','somewhere']\n",
    ] {
        f.config(config);
        f.assert_delegated_or_storage_rejected(&["x"]);
    }
}

#[test]
fn cli_alias_overrides_match_cargo_after_initial_expansion() {
    let f = Fixture::new();
    f.config("[alias]\nx='probe'\n");

    // Cargo expands the existing alias before applying this CLI config. The
    // real Cargo invocation is the oracle for both mbx dispatch paths.
    f.assert_behavior_matches_cargo(&["x", "--config", "alias.x='build'"]);
}

#[test]
fn unrelated_cli_config_keeps_external_alias_passthrough() {
    let f = Fixture::new();
    f.config("[alias]\nx='probe'\n");
    f.assert_behavior_matches_cargo(&["x", "--config", "term.quiet=true"]);
}

#[test]
fn inline_alias_config_matches_cargo_for_recursive_alias_lookup() {
    let f = Fixture::new();
    f.config("[alias]\nx=['--config','alias.y=\"probe\"','y']\n");

    // Whether Cargo applies an inline alias config before resolving the next
    // alias is version-sensitive. Compare both mbx paths to this Cargo binary.
    f.assert_delegated_or_storage_rejected(&["x"]);
}

#[test]
fn aliases_from_included_files_match_cargo() {
    let f = Fixture::new();
    std::fs::write(
        f.outside.join(".cargo/extra.toml"),
        "[alias]\nx='probe'\ny='build'\nlist=['probe', 'a b']\n",
    )
    .unwrap();
    f.config("include=['extra.toml']\n[alias]\ny='probe own'\nlist=['own']\n");
    for command in ["x", "y", "list", "probe"] {
        f.assert_behavior_matches_cargo(&[command]);
    }
    f.config("include=['missing.toml']\n[alias]\nx='probe'\n");
    f.assert_delegated_or_storage_rejected(&["x"]);
}

/// The build script fails outside a cache session. Each case has a project and
/// a cache of its own, so that it has to run there.
#[test]
fn a_build_alias_beside_or_inside_an_include_is_cached() {
    let f = Fixture::new();
    let alias = "[alias]\nbf='build --package alias-fixture'\n";
    let optional = format!("include=[{{path='host.toml',optional=true}}]\n{alias}");
    for (name, config, included) in [
        ("beside", optional.as_str(), None),
        ("inside", "include=['host.toml']\n", Some(alias)),
    ] {
        for shim in [false, true] {
            let project = f.project(&format!("{name}-{shim}"));
            let cargo = project.join(".cargo");
            std::fs::create_dir(&cargo).unwrap();
            std::fs::write(cargo.join("config.toml"), config).unwrap();
            if let Some(included) = included {
                std::fs::write(cargo.join("host.toml"), included).unwrap();
            }
            let ran = project.join("build-script-ran");
            std::fs::write(
                project.join("build.rs"),
                r#"fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_some(), "unmanaged build");
    std::fs::write("build-script-ran", "").unwrap();
}
"#,
            )
            .unwrap();
            let output = f
                .command(shim)
                .current_dir(&project)
                .env("MBX_CACHE_DIR", f.root.join(format!("cache-{name}-{shim}")))
                .arg("bf")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            succeeded(output);
            assert!(ran.is_file(), "{stderr}");
            assert!(!stderr.contains("without the cache"), "{stderr}");
        }
    }
}

/// Cargo before 1.94 ignores `include`, so an alias that only mbx finds there,
/// or that means something else there, is not one to act on.
#[test]
fn an_included_alias_that_cargo_does_not_list_runs_uncached() {
    let f = Fixture::new();
    let project = f.project("project");
    std::fs::remove_file(project.join("build.rs")).unwrap();
    std::fs::create_dir(project.join(".cargo")).unwrap();
    std::fs::write(
        project.join(".cargo/config.toml"),
        "include=['extra.toml']\n[alias]\nx=['--quiet']\n",
    )
    .unwrap();
    std::fs::write(project.join(".cargo/extra.toml"), "[alias]\nx=['build']\n").unwrap();
    executable(
        &f.cargo,
        r#"#!/bin/sh
for arg do
  if [ "$arg" = --list ]; then
    printf 'Installed Commands:\n    b    alias: build\n    x    alias: --quiet\n'
    exit 0
  fi
done
exec "$REAL_CARGO" "$@"
"#,
    );
    // The listing joins the words, so it shows neither a blank one nor the
    // space at the end of one.
    for (command, included) in [("x", "build"), ("x", ""), ("b", "build ")] {
        std::fs::write(
            project.join(".cargo/extra.toml"),
            format!("[alias]\n{command}=['{included}']\n"),
        )
        .unwrap();
        let output = f
            .command(true)
            .current_dir(&project)
            .arg(command)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "could not expand the Cargo alias `{command}`; running it without the cache"
            )),
            "{included:?}: {stderr}"
        );
    }
}

/// Cargo expands the alias before it applies `--config`, but its listing shows
/// the configuration with it. The build script fails outside a cache session.
#[test]
fn a_config_override_does_not_hide_an_included_alias() {
    let f = Fixture::new();
    for (name, global) in [
        ("separate", &["--config", "alias.bf='probe'"][..]),
        ("joined", &["--config=alias.bf='probe'"]),
    ] {
        let project = f.project(name);
        std::fs::create_dir(project.join(".cargo")).unwrap();
        std::fs::write(
            project.join(".cargo/config.toml"),
            "include=['extra.toml']\n",
        )
        .unwrap();
        std::fs::write(project.join(".cargo/extra.toml"), "[alias]\nbf='build'\n").unwrap();
        let output = f
            .command(true)
            .current_dir(&project)
            .env("MBX_CACHE_DIR", f.root.join(format!("cache-{name}")))
            .args(global)
            .arg("bf")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        succeeded(output);
        assert!(!stderr.contains("without the cache"), "{stderr}");
    }
    assert!(!f.root.join("external-ran").exists());
}

#[test]
fn only_an_alias_mbx_cannot_expand_warns_that_it_runs_uncached() {
    let f = Fixture::new();
    let project = f.project("project");
    std::fs::remove_file(project.join("build.rs")).unwrap();
    std::fs::create_dir(project.join(".cargo")).unwrap();
    std::fs::write(
        project.join(".cargo/config.toml"),
        "[alias]\nx=['build','--config','build.jobs=1']\n",
    )
    .unwrap();
    let run = |arguments: &[&str]| {
        let output = f
            .command(true)
            .current_dir(&project)
            .args(arguments)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        stderr
    };
    let stderr = run(&["x"]);
    assert!(
        stderr.contains("could not expand the Cargo alias `x`; running it without the cache"),
        "{stderr}"
    );
    for quiet in [
        &["x", "--quiet"][..],
        // An installed subcommand is no alias, whether or not mbx reads past
        // its flags.
        &["probe"],
        &["probe", "-Z", "x"],
        &["build"],
    ] {
        let stderr = run(quiet);
        assert!(!stderr.contains("without the cache"), "{quiet:?}: {stderr}");
    }
}

#[test]
fn manifest_aliases_global_flags_and_builtin_shadowing_are_checked() {
    let f = Fixture::new();
    let project = f.project("manifest --help");
    let manifest = project.join("Cargo.toml");
    for expansion in [
        array(&["build", "--manifest-path", manifest.to_str().unwrap()]),
        array(&[
            "--offline",
            "build",
            "--manifest-path",
            manifest.to_str().unwrap(),
        ]),
        array(&["build", &format!("--manifest-path={}", manifest.display())]),
    ] {
        f.config(&format!("[alias]\nx={expansion}\nbuild='probe'\n"));
        for shim in [false, true] {
            rejected(
                f.command(shim)
                    .arg("x")
                    .env("REJECT_METADATA", "1")
                    .output()
                    .unwrap(),
            );
        }
    }
    assert!(!f.root.join("external-ran").exists());
    assert!(!project.join("target").exists());
}

#[test]
fn cargo_home_and_environment_string_aliases_are_resolved() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.root.join("cargo-home")).unwrap();
    std::fs::write(
        f.root.join("cargo-home/config.toml"),
        "[alias]\nx='build'\n",
    )
    .unwrap();
    for shim in [false, true] {
        // An environment string replaces a file string (but appends to an
        // array, covered separately). Whitespace splitting matches Cargo.
        succeeded(
            f.command(shim)
                .arg("x")
                .env("CARGO_ALIAS_X", "probe\t--example")
                .output()
                .unwrap(),
        );
    }
    let project = f.project("project");
    std::fs::write(
        f.root.join("cargo-home/config.toml"),
        format!(
            "[alias]\nx={}\n",
            array(&["install", "--path", project.to_str().unwrap()])
        ),
    )
    .unwrap();
    for shim in [false, true] {
        rejected(
            f.command(shim)
                .arg("x")
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap(),
        );
    }
}

#[test]
fn external_flags_cannot_hide_a_project_after_failed_metadata() {
    let f = Fixture::new();
    let project = f.project("project");
    for shim in [false, true] {
        rejected(
            f.command(shim)
                .current_dir(&project)
                .args(["probe", "--manifest-path", "missing/Cargo.toml"])
                .env("REJECT_METADATA", "1")
                .output()
                .unwrap(),
        );
    }
    assert!(!f.root.join("external-ran").exists());
}

#[test]
fn failed_metadata_reports_cargos_reason() {
    let f = Fixture::new();
    let project = f.project("project");
    for shim in [false, true] {
        let output = f
            .command(shim)
            .current_dir(&project)
            .arg("build")
            .env("REJECT_METADATA", "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("could not verify Cargo build storage"),
            "{stderr}"
        );
        assert!(
            stderr.contains("metadata probe fixture failed to download component"),
            "{stderr}"
        );
        assert!(stderr.contains("exit status: 17"), "{stderr}");
    }
}

#[test]
fn failed_alias_metadata_reports_the_expanded_projects_reason() {
    let f = Fixture::new();
    let project = f.project("alias project");
    f.config(&format!(
        "[alias]\ni={}\n",
        array(&["install", "--path", project.to_str().unwrap()])
    ));
    for shim in [false, true] {
        let output = f
            .command(shim)
            .arg("i")
            .env("REJECT_METADATA_ROOT", &project)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("could not verify Cargo build storage"),
            "{stderr}"
        );
        assert!(
            stderr.contains("metadata probe fixture failed to download component"),
            "{stderr}"
        );
        assert!(stderr.contains("exit status: 17"), "{stderr}");
        assert!(!stderr.contains("could not find `Cargo.toml`"), "{stderr}");
    }
}

#[test]
fn flags_after_an_external_command_go_to_it_untouched() {
    let f = Fixture::new();
    let project = f.project("project");
    for shim in [false, true] {
        for flags in [
            &["-Z", "x"][..],
            &["-Zx"],
            &["-C", "dir"],
            &["--config", "x=1", "-Z", "x"],
        ] {
            let stdout = succeeded(
                f.command(shim)
                    .current_dir(&project)
                    .arg("probe")
                    .args(flags)
                    .output()
                    .unwrap(),
            );
            let expected = std::iter::once("probe")
                .chain(flags.iter().copied())
                .map(|word| format!("{word}\n"))
                .collect::<String>();
            assert_eq!(stdout, expected);
            std::fs::remove_file(f.root.join("external-ran")).unwrap();
        }
    }
}
