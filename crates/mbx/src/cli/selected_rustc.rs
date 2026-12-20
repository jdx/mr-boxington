//! The Rust compiler a `cargo` invocation will use, and the host it reports.
//!
//! Cargo picks it in this order: `RUSTC`, then `build.rustc` (a `--config`
//! value, a configuration file, or `CARGO_BUILD_RUSTC`), then the `rustc` on
//! `PATH`, which rustup points at the toolchain a `+toolchain` argument or
//! `RUSTUP_TOOLCHAIN` chose. mbx needs the host to know whether a C compiler
//! it has to look for is MSVC's, so it asks that compiler and never another:
//! answering with the default `rustc` would hand an MSVC `cl.exe` to a
//! `windows-gnu` build.

use super::cargo::invocation_dir;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Upper bound on the optional `rustc -vV` probe so a wedged compiler never
/// prevents Cargo from starting or being interrupted.
const VERSION_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_QUERY_POLL: Duration = Duration::from_millis(10);

/// How Cargo's configuration names the compiler.
#[derive(Debug, PartialEq, Eq)]
enum Configured {
    /// Nothing names one.
    No,
    /// `build.rustc` names this program.
    Program(OsString),
    /// Something names one that mbx cannot read, such as a `--config` file or
    /// an `include`.
    Unresolvable,
}

/// The `host:` line of the compiler this invocation of Cargo will use, or
/// `None` when that compiler cannot be determined.
pub(crate) fn host_triple(
    working_dir: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> Option<String> {
    let env = |name: &str| lookup_env(environment, name);
    let expanded = expand_aliases(working_dir, arguments, environment);
    let program = match env("RUSTC") {
        Some(program) => program,
        None => {
            let expanded = expanded.as_deref()?;
            match configured_rustc_expanded(working_dir, expanded, environment) {
                Configured::Unresolvable => return None,
                Configured::Program(program) => program,
                Configured::No => "rustc".into(),
            }
        }
    };
    // A drive-relative path (`C:tools\\rustc.exe`) is relative to a per-drive
    // directory that joining cannot name, so it cannot be resolved here.
    if is_drive_relative(Path::new(&program)) {
        return None;
    }
    let toolchain = arguments
        .first()
        .and_then(|argument| argument.strip_prefix('+'))
        .map(OsString::from)
        .or_else(|| env("RUSTUP_TOOLCHAIN"));
    // Where Cargo runs the compiler: from the alias-expanded invocation when
    // aliases resolve (so `-C` in or after an alias is honoured while program
    // arguments after `run` are excluded). When an alias cannot be expanded,
    // only an explicit non-relative `RUSTC` can safely proceed.
    let directory = match expanded.as_deref() {
        Some(expanded) => invocation_dir(working_dir, expanded),
        None => {
            if Path::new(&program).is_relative() {
                return None;
            }
            let dir = invocation_dir(working_dir, cargo_globals(arguments));
            if dir.is_dir() {
                dir
            } else {
                working_dir.to_path_buf()
            }
        }
    };
    let program =
        if Path::new(&program).components().count() > 1 && Path::new(&program).is_relative() {
            directory.join(&program).into_os_string()
        } else {
            program
        };
    let mut command = Command::new(program);
    command.current_dir(&directory);
    if let Some(toolchain) = toolchain {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let output = run_version_query(
        &mut command,
        VERSION_QUERY_TIMEOUT,
        super::cargo::interrupted,
    )?;
    host_from_version_output(&output)
}

fn run_version_query(
    command: &mut Command,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> Option<String> {
    command
        .arg("-vV")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let deadline = Instant::now() + timeout;
    let mut child = loop {
        if cancelled() {
            return None;
        }
        match command.spawn() {
            Ok(child) => break child,
            // Linux refuses to run a file open for writing, and a sibling test
            // thread that forks while a test writes its compiler script holds
            // that descriptor until its own exec.
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(VERSION_QUERY_POLL);
            }
            Err(_) => return None,
        }
    };
    let stdout = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let output =
            std::io::Read::read_to_end(&mut std::io::Read::take(stdout, 64 * 1024), &mut bytes)
                .ok()
                .and_then(|_| String::from_utf8(bytes).ok());
        let _ = sender.send(output);
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) if !cancelled() && Instant::now() < deadline => {
                std::thread::sleep(VERSION_QUERY_POLL);
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // A wrapper can exit while a descendant keeps stdout open; keep enforcing
    // both cancellation and the deadline until the reader delivers EOF.
    loop {
        if cancelled() {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match receiver.recv_timeout(remaining.min(VERSION_QUERY_POLL)) {
            Ok(output) => return output,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// A Windows path with a drive but no root, which is neither absolute nor
/// relative to one directory.
fn is_drive_relative(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) && !path.has_root()
}

fn cargo_globals(arguments: &[String]) -> &[String] {
    match super::launch::cargo_subcommand_at(arguments) {
        Some((index, _)) => &arguments[..index],
        None => arguments,
    }
}

fn host_from_version_output(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_owned())
}

fn lookup_env(environment: &BTreeMap<String, String>, name: &str) -> Option<OsString> {
    environment
        .iter()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key.as_str() == name
            }
        })
        .map(|(_, value)| OsString::from(value))
        .or_else(|| std::env::var_os(name))
        .filter(|value| !value.is_empty())
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Alias {
    String(String),
    Array(Vec<String>),
}

impl Alias {
    fn words(self) -> Vec<String> {
        match self {
            Self::String(value) => value.split_whitespace().map(str::to_owned).collect(),
            Self::Array(value) => value,
        }
    }
}

fn default_alias(command: &str) -> Option<&'static str> {
    match command {
        "b" => Some("build"),
        "c" => Some("check"),
        "d" => Some("doc"),
        "r" => Some("run"),
        "t" => Some("test"),
        "rm" => Some("remove"),
        _ => None,
    }
}

/// Expand Cargo aliases so compiler options inside an alias (`--config
/// build.rustc=...`, `-C <dir>`, `install --path ...`) are visible before
/// deciding which `rustc` Cargo will invoke. Returns `None` when a non-builtin
/// command's alias definition cannot be safely resolved.
fn expand_aliases(
    working_dir: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let mut current = arguments.to_vec();
    let mut expanded = BTreeSet::new();
    loop {
        let (index, command) = super::launch::cargo_subcommand_at(&current)?;
        let command = command.to_owned();
        if mbx_cache_cargo::is_builtin_command(&command) {
            return Some(current);
        }
        // An inline `--config` file, `include`, or `[alias]` override before
        // expansion could define or redefine the typed command.
        let mut remaining = current[..index].iter();
        while let Some(argument) = remaining.next() {
            let value = match argument.strip_prefix("--config=") {
                Some(value) => value,
                None if argument == "--config" => remaining.next()?,
                None => continue,
            };
            if !value.contains('=') {
                return None;
            }
            let table: toml::Table = value.parse().ok()?;
            if table.contains_key("include") || table.contains_key("alias") {
                return None;
            }
        }
        let directory = invocation_dir(working_dir, &current[..index]);
        let home = super::launch::cargo_home_for(&directory, environment);
        if config_files_include_others(&directory, home.as_deref()) {
            return None;
        }
        let config = super::launch::load_de_config_for(&directory, environment).ok()?;
        let mut configured: BTreeMap<String, Alias> =
            serde_json::from_value(serde_json::to_value(config.alias).ok()?).ok()?;
        let env_key = format!("CARGO_ALIAS_{}", command.replace('-', "_").to_uppercase());
        let env_value = lookup_env(environment, &env_key).map(|v| v.into_string().ok());
        let env_value = match env_value {
            Some(Some(text)) => Some(text),
            Some(None) => return None,
            None => None,
        };
        let alias = match (configured.remove(&command), env_value) {
            (Some(Alias::Array(mut words)), Some(extra)) => {
                words.extend(extra.split_whitespace().map(str::to_owned));
                Some(Alias::Array(words))
            }
            (_, Some(extra)) => Some(Alias::String(extra)),
            (Some(alias), None) => Some(alias),
            (None, None) => default_alias(&command).map(|target| Alias::String(target.to_owned())),
        };
        let Some(alias) = alias else {
            if expanded.contains(&command) {
                return None;
            }
            // External subcommands (`cargo nextest`, etc.) own their trailing
            // flags; `cargo clippy` forwards Cargo's `--config` options.
            if command != "clippy" {
                current.truncate(index + 1);
            }
            return Some(current);
        };
        if expanded.len() == 32 || !expanded.insert(command) {
            return None;
        }
        let words = alias.words();
        if words.is_empty() {
            return None;
        }
        if words.iter().any(|word| word == "--") && !current.iter().any(|word| word == "--") {
            return None;
        }
        current.splice(index..index + 1, words);
    }
}

#[cfg(test)]
fn configured_rustc(
    working_dir: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> Configured {
    let Some(expanded) = expand_aliases(working_dir, arguments, environment) else {
        return Configured::Unresolvable;
    };
    configured_rustc_expanded(working_dir, &expanded, environment)
}

fn configured_rustc_expanded(
    working_dir: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> Configured {
    let mut configured = None;
    let mut remaining = mbx_cache_cargo::cargo_arguments(arguments).iter();
    while let Some(argument) = remaining.next() {
        let value = match argument.strip_prefix("--config=") {
            Some(value) => value,
            None if argument == "--config" => match remaining.next() {
                Some(value) => value,
                None => continue,
            },
            None => continue,
        };
        // A value with `=` is TOML; anything else is a file, which mbx does
        // not read for this.
        if !value.contains('=') {
            return Configured::Unresolvable;
        }
        let Ok(table) = value.parse::<toml::Table>() else {
            return Configured::Unresolvable;
        };
        if table.contains_key("include") {
            return Configured::Unresolvable;
        }
        match table
            .get("build")
            .and_then(toml::Value::as_table)
            .and_then(|build| build.get("rustc"))
        {
            Some(toml::Value::String(program)) if !program.trim().is_empty() => {
                configured = Some(OsString::from(program));
            }
            Some(_) => return Configured::Unresolvable,
            None => {}
        }
    }
    if let Some(program) = configured {
        return Configured::Program(program);
    }
    let invoked_dir = invocation_dir(working_dir, arguments);
    // Where Cargo starts reading configuration: not the caller's directory
    // for `cargo install`, which starts at `--path` or at Cargo home.
    let directory = super::launch::config_root_for(&invoked_dir, arguments, environment);
    // `cargo-config2` does not follow `include`, and an included file can
    // name the compiler.
    if config_files_include_others(
        &directory,
        super::launch::cargo_home_for(&invoked_dir, environment).as_deref(),
    ) {
        return Configured::Unresolvable;
    }
    match super::launch::load_invocation_config(&invoked_dir, arguments, environment) {
        Ok(config) => match config.build.rustc {
            Some(rustc) => Configured::Program(rustc.into()),
            None => Configured::No,
        },
        Err(_) => Configured::Unresolvable,
    }
}

/// Whether a Cargo configuration file that applies in `directory` has an
/// `include` key: the ones in it and above it, and the one in `CARGO_HOME`.
fn config_files_include_others(directory: &Path, home: Option<&Path>) -> bool {
    cargo_config2::Walk::with_cargo_home(directory, home.map(Path::to_path_buf)).any(|file| {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|table| table.contains_key("include"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn only_a_drive_without_a_root_is_drive_relative() {
        assert!(!is_drive_relative(Path::new("bin/rustc")));
        assert!(!is_drive_relative(Path::new("/opt/rustc")));
        #[cfg(windows)]
        {
            assert!(is_drive_relative(Path::new("C:tools\\rustc.exe")));
            assert!(!is_drive_relative(Path::new("C:\\tools\\rustc.exe")));
        }
    }

    #[test]
    fn reads_the_host_line() {
        let output = "rustc 1.90.0\nbinary: rustc\nhost: x86_64-pc-windows-msvc\nrelease: 1.90.0\n";
        assert_eq!(
            host_from_version_output(output).as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(host_from_version_output("rustc 1.90.0\n"), None);
    }

    #[test]
    fn a_config_value_names_the_compiler() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            configured_rustc(
                directory.path(),
                &arguments(&["build", "--config", "build.rustc='/opt/rustc'"]),
                &BTreeMap::new(),
            ),
            Configured::Program("/opt/rustc".into())
        );
        assert_eq!(
            configured_rustc(
                directory.path(),
                &arguments(&["build", "--config=build.rustc=\"/opt/other\""]),
                &BTreeMap::new(),
            ),
            Configured::Program("/opt/other".into())
        );
    }

    #[test]
    fn a_config_file_or_include_is_not_resolved() {
        let directory = tempfile::tempdir().unwrap();
        for value in ["extra.toml", "include='extra.toml'"] {
            assert_eq!(
                configured_rustc(
                    directory.path(),
                    &arguments(&["build", "--config", value]),
                    &BTreeMap::new(),
                ),
                Configured::Unresolvable,
                "{value}"
            );
        }
    }

    #[test]
    fn an_include_in_a_configuration_file_is_not_resolved() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(".cargo")).unwrap();
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "include = \"gnu.toml\"\n",
        )
        .unwrap();
        assert_eq!(
            configured_rustc(directory.path(), &arguments(&["build"]), &BTreeMap::new()),
            Configured::Unresolvable
        );
    }

    #[test]
    fn an_include_in_cargo_home_is_not_resolved() {
        let directory = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), "include = \"gnu.toml\"\n").unwrap();
        let environment =
            BTreeMap::from([("CARGO_HOME".to_string(), home.path().display().to_string())]);
        assert_eq!(
            configured_rustc(directory.path(), &arguments(&["build"]), &environment),
            Configured::Unresolvable
        );
    }

    #[test]
    fn an_install_reads_the_configuration_of_its_package_not_the_callers() {
        let caller = tempfile::tempdir().unwrap();
        std::fs::create_dir(caller.path().join(".cargo")).unwrap();
        std::fs::write(
            caller.path().join(".cargo/config.toml"),
            "[build]\nrustc = \"/opt/callers\"\n",
        )
        .unwrap();
        let package = tempfile::tempdir().unwrap();
        let arguments = arguments(&["install", "--path", &package.path().display().to_string()]);
        let home = tempfile::tempdir().unwrap();
        let environment =
            BTreeMap::from([("CARGO_HOME".to_string(), home.path().display().to_string())]);
        assert_eq!(
            configured_rustc(caller.path(), &arguments, &environment),
            Configured::No
        );
    }

    #[test]
    fn a_configuration_file_names_the_compiler() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(".cargo")).unwrap();
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "[build]\nrustc = \"/opt/from-file\"\n",
        )
        .unwrap();
        // Windows resolves a rooted path against a drive, so match the name.
        let Configured::Program(program) =
            configured_rustc(directory.path(), &arguments(&["build"]), &BTreeMap::new())
        else {
            panic!("the configuration file names a compiler");
        };
        assert!(
            Path::new(&program).ends_with("opt/from-file"),
            "{program:?}"
        );
    }

    #[test]
    fn an_unresolvable_compiler_is_not_replaced_by_the_default() {
        let directory = tempfile::tempdir().unwrap();
        let environment = BTreeMap::new();
        assert_eq!(
            host_triple(
                directory.path(),
                &arguments(&["build", "--config", "extra.toml"]),
                &environment
            ),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn asks_the_compiler_cargo_will_run() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let rustc = directory.path().join("rustc");
        std::fs::write(
            &rustc,
            "#!/bin/sh\necho \"host: x86_64-pc-windows-gnu\"\necho \"toolchain: $RUSTUP_TOOLCHAIN\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let environment = BTreeMap::from([("RUSTC".to_string(), rustc.display().to_string())]);
        assert_eq!(
            host_triple(directory.path(), &arguments(&["build"]), &environment).as_deref(),
            Some("x86_64-pc-windows-gnu")
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_relative_compiler_is_run_from_the_directory_cargo_moves_to() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir_all(project.join("bin")).unwrap();
        let rustc = project.join("bin/rustc");
        std::fs::write(&rustc, "#!/bin/sh\necho \"host: x86_64-pc-windows-msvc\"\n").unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let environment = BTreeMap::from([("RUSTC".to_string(), "bin/rustc".to_string())]);
        assert_eq!(
            host_triple(
                directory.path(),
                &arguments(&["-C", "project", "build"]),
                &environment
            )
            .as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(
            host_triple(
                directory.path(),
                &arguments(&["build", "-C", "project"]),
                &environment
            )
            .as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
    }

    #[test]
    fn config_precedes_config_toml_when_checking_includes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(".cargo")).unwrap();
        std::fs::write(
            directory.path().join(".cargo/config"),
            "[build]\nrustc = \"/opt/from-config\"\n",
        )
        .unwrap();
        // Ignored by Cargo because `.cargo/config` exists alongside it.
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "include = \"unused.toml\"\n",
        )
        .unwrap();
        let Configured::Program(program) =
            configured_rustc(directory.path(), &arguments(&["build"]), &BTreeMap::new())
        else {
            panic!("`.cargo/config` should win over an unused `config.toml`");
        };
        assert!(
            Path::new(&program).ends_with("opt/from-config"),
            "{program:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_hung_or_cancelled_version_query_returns_none() {
        let mut hung = Command::new("sh");
        hung.args(["-c", "sleep 60"]);
        let started = Instant::now();
        assert_eq!(
            run_version_query(&mut hung, Duration::from_millis(50), || false),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(5));

        let mut cancelled = Command::new("sh");
        cancelled.args(["-c", "sleep 60"]);
        assert_eq!(
            run_version_query(&mut cancelled, Duration::from_secs(5), || true),
            None
        );

        // Wrapper exits 0 while a descendant retains stdout past the deadline.
        let mut lingering_stdout = Command::new("sh");
        lingering_stdout.args([
            "-c",
            "echo 'host: x86_64-pc-windows-msvc'; sleep 2 & exit 0",
        ]);
        let started = Instant::now();
        assert_eq!(
            run_version_query(&mut lingering_stdout, Duration::from_millis(50), || false),
            None
        );
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn aliases_are_expanded_before_resolving_the_compiler() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(".cargo")).unwrap();
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "[alias]\n\
             gnu-build = [\"build\", \"--config\", \"build.rustc='/opt/gnu-rustc'\"]\n\
             clippy = [\"check\", \"--config\", \"build.rustc='/opt/clippy-rustc'\"]\n\
             install-pkg = \"install --path pkg\"\n\
             sub-before = [\"-C\", \"pkg\", \"build\"]\n\
             sub-after = [\"build\", \"-C\", \"pkg\"]\n",
        )
        .unwrap();
        let pkg = directory.path().join("pkg");
        std::fs::create_dir_all(pkg.join(".cargo")).unwrap();
        std::fs::write(
            pkg.join(".cargo/config.toml"),
            "[build]\nrustc = \"/opt/pkg-rustc\"\n",
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let environment =
            BTreeMap::from([("CARGO_HOME".to_string(), home.path().display().to_string())]);

        assert_eq!(
            configured_rustc(directory.path(), &arguments(&["gnu-build"]), &environment),
            Configured::Program("/opt/gnu-rustc".into())
        );
        assert_eq!(
            configured_rustc(directory.path(), &arguments(&["clippy"]), &environment),
            Configured::Program("/opt/clippy-rustc".into())
        );

        let Configured::Program(program) =
            configured_rustc(directory.path(), &arguments(&["install-pkg"]), &environment)
        else {
            panic!("alias expanding to `install --path pkg` should read pkg's config");
        };
        assert!(
            Path::new(&program).ends_with("opt/pkg-rustc"),
            "{program:?}"
        );
        for sub_alias in ["sub-before", "sub-after"] {
            let Configured::Program(program) =
                configured_rustc(directory.path(), &arguments(&[sub_alias]), &environment)
            else {
                panic!("alias `{sub_alias}` moving to `pkg` should read pkg's config");
            };
            assert!(
                Path::new(&program).ends_with("opt/pkg-rustc"),
                "{sub_alias}: {program:?}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(pkg.join("bin")).unwrap();
            let pkg_rustc = pkg.join("bin/rustc");
            std::fs::write(
                &pkg_rustc,
                "#!/bin/sh\necho 'host: x86_64-pc-windows-msvc'\n",
            )
            .unwrap();
            std::fs::set_permissions(&pkg_rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut relative_rustc = environment.clone();
            relative_rustc.insert("RUSTC".into(), "bin/rustc".into());
            for sub_alias in ["sub-before", "sub-after"] {
                assert_eq!(
                    host_triple(directory.path(), &arguments(&[sub_alias]), &relative_rustc)
                        .as_deref(),
                    Some("x86_64-pc-windows-msvc"),
                    "{sub_alias}"
                );
            }
            // Program arguments after `r` must not shift a relative `RUSTC`.
            std::fs::create_dir_all(directory.path().join("bin")).unwrap();
            let root_rustc = directory.path().join("bin/rustc");
            std::fs::write(
                &root_rustc,
                "#!/bin/sh\necho 'host: x86_64-pc-windows-gnu'\n",
            )
            .unwrap();
            std::fs::set_permissions(&root_rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                host_triple(
                    directory.path(),
                    &arguments(&["r", "demo", "-C", "pkg"]),
                    &relative_rustc,
                )
                .as_deref(),
                Some("x86_64-pc-windows-gnu")
            );
        }

        // Unresolvable alias configuration (`include`) declines rather than
        // falling back to the default `rustc`, unless `RUSTC` already settles it.
        std::fs::write(
            directory.path().join(".cargo/config.toml"),
            "include = \"other.toml\"\n",
        )
        .unwrap();
        assert_eq!(
            host_triple(directory.path(), &arguments(&["gnu-build"]), &environment),
            None
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let rustc = directory.path().join("explicit-rustc");
            std::fs::write(&rustc, "#!/bin/sh\necho 'host: x86_64-pc-windows-msvc'\n").unwrap();
            std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut with_rustc = environment.clone();
            with_rustc.insert("RUSTC".into(), rustc.display().to_string());
            assert_eq!(
                host_triple(directory.path(), &arguments(&["b"]), &with_rustc).as_deref(),
                Some("x86_64-pc-windows-msvc")
            );
            // Program arguments after a `run` alias (`r`) must not be read as
            // Cargo's `-C` directory flag.
            assert_eq!(
                host_triple(
                    directory.path(),
                    &arguments(&["r", "demo", "-C", "/no/such/program-dir"]),
                    &with_rustc,
                )
                .as_deref(),
                Some("x86_64-pc-windows-msvc")
            );
        }
    }
}
