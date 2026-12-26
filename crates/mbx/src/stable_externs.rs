//! Dependency paths that are the same in every checkout, for a program that
//! carries incremental state.
//!
//! A program with debug info embeds the GDB pretty-printers of its whole
//! dependency graph in every codegen unit. To collect them rustc asks where
//! each dependency was loaded from, so those absolute paths are part of what
//! makes a unit reusable: state from another checkout had every unit rebuilt.
//! Targets without that section, such as macOS, and libraries are unaffected.
//!
//! Cargo keeps dependencies under the checkout's target directory, so rustc is
//! given hard links to them in one directory named for the unit. Only the
//! compiler sees those paths; the links are removed once it exits.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail};

/// A compiler command line whose dependencies are read from `directory`.
pub(crate) struct StableExterns {
    pub(crate) arguments: Vec<OsString>,
    directory: PathBuf,
    /// Rewritten response files, kept until rustc has read them.
    _response_files: Vec<tempfile::TempPath>,
    /// Held so that no other checkout relinks the directory meanwhile.
    _lock: fslock::LockFile,
}

impl Drop for StableExterns {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Whether rustc writes the section whose content depends on where the
/// dependencies are. `arguments` have their response files expanded.
pub(crate) fn needed(arguments: &[OsString], target: Option<&str>) -> bool {
    let gdb_target = match target {
        Some(target) => ["-apple-", "-windows-msvc", "wasm"]
            .iter()
            .all(|without| !target.contains(without)),
        None => !cfg!(any(target_os = "macos", target_env = "msvc")),
    };
    gdb_target && has_debug_info(arguments) && !records_dependency_paths(arguments)
}

/// Whether what rustc writes would name the links, which do not outlive it:
/// an rpath in the binary, or every dependency in the dep-info.
fn records_dependency_paths(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .filter_map(|argument| argument.to_str())
        .any(|argument| {
            let option = argument.strip_prefix("-C").unwrap_or(argument);
            option == "rpath"
                || option.starts_with("rpath=")
                || argument.ends_with("binary-dep-depinfo")
        })
}

fn has_debug_info(arguments: &[OsString]) -> bool {
    let mut debug_info = false;
    let mut codegen_follows = false;
    for argument in arguments {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        let option = if std::mem::take(&mut codegen_follows) {
            argument
        } else if matches!(argument, "-C" | "--codegen") {
            codegen_follows = true;
            continue;
        } else if argument == "-g" {
            debug_info = true;
            continue;
        } else if let Some(option) = argument
            .strip_prefix("--codegen=")
            .or_else(|| argument.strip_prefix("-C"))
        {
            option
        } else {
            continue;
        };
        if let Some(level) = option.strip_prefix("debuginfo=") {
            debug_info = !matches!(level, "0" | "none");
        }
    }
    debug_info
}

/// Link every dependency `arguments` name under `directory` and name them
/// there instead. `None` when another compilation is using the directory, or
/// there are no dependencies. An error leaves nothing behind.
pub(crate) fn link(
    arguments: &[OsString],
    working_dir: &Path,
    directory: &Path,
) -> Result<Option<StableExterns>> {
    let parent = directory
        .parent()
        .ok_or_else(|| eyre::eyre!("no directory to link dependencies into"))?;
    std::fs::create_dir_all(parent)?;
    let mut lock = fslock::LockFile::open(&directory.with_extension("lock"))?;
    if !lock.try_lock()? {
        return Ok(None);
    }
    // Left by a compilation that was killed.
    match std::fs::remove_dir_all(directory) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    std::fs::create_dir(directory)?;
    let mut linked = StableExterns {
        arguments: arguments.to_vec(),
        directory: directory.to_path_buf(),
        _response_files: Vec::new(),
        _lock: lock,
    };
    let mut links = Links {
        working_dir,
        directory,
        sources: HashMap::new(),
    };
    links.rewrite(&mut linked.arguments)?;
    for argument in &mut linked.arguments {
        let Some(path) = argument.to_str().and_then(|a| a.strip_prefix('@')) else {
            continue;
        };
        // Cargo moves a long command line into an `@argfile`.
        let mut lines: Vec<OsString> = std::fs::read_to_string(working_dir.join(path))?
            .lines()
            .map(OsString::from)
            .collect();
        links.rewrite(&mut lines)?;
        let mut file = tempfile::NamedTempFile::new()?;
        for line in lines {
            file.write_all(line.as_encoded_bytes())?;
            file.write_all(b"\n")?;
        }
        let file = file.into_temp_path();
        let mut flag = OsString::from("@");
        flag.push(&file);
        *argument = flag;
        linked._response_files.push(file);
    }
    Ok((!links.sources.is_empty()).then_some(linked))
}

struct Links<'a> {
    working_dir: &'a Path,
    directory: &'a Path,
    /// What each name in `directory` links to.
    sources: HashMap<OsString, PathBuf>,
}

impl Links<'_> {
    /// Rewrite the values of `--extern` and `-L dependency=`.
    fn rewrite(&mut self, arguments: &mut [OsString]) -> Result<()> {
        let mut flag_before = None;
        for argument in arguments {
            let (flag, value) = match flag_before.take() {
                Some(flag) => (flag, argument.to_str()),
                None => match argument.to_str() {
                    Some(flag @ ("--extern" | "-L")) => {
                        flag_before = Some(flag.to_string());
                        continue;
                    }
                    Some(text) => match text
                        .strip_prefix("--extern=")
                        .map(|value| ("--extern=", value))
                        .or_else(|| text.strip_prefix("-L").map(|value| ("-L", value)))
                    {
                        Some((flag, value)) => (flag.to_string(), Some(value)),
                        None => continue,
                    },
                    None => continue,
                },
            };
            let Some(value) = value else {
                continue;
            };
            let replacement = if flag.starts_with("--extern") {
                // `--extern proc_macro` names no file.
                let Some((name, path)) = value.split_once('=') else {
                    continue;
                };
                let link = self.file(&self.working_dir.join(path))?;
                joined(&format!("{name}="), link.as_os_str())
            } else {
                let Some(path) = value.strip_prefix("dependency=") else {
                    continue;
                };
                self.search_directory(&self.working_dir.join(path))?;
                joined("dependency=", self.directory.as_os_str())
            };
            // A value of its own stays one; a joined one keeps its flag.
            *argument = if argument.to_str() != Some(value) {
                joined(&flag, &replacement)
            } else {
                replacement
            };
        }
        Ok(())
    }

    /// Link the crates a search directory offers. Their names carry a hash, so
    /// one directory can hold all of them.
    fn search_directory(&mut self, source: &Path) -> Result<()> {
        let listing = match std::fs::read_dir(source) {
            Ok(listing) => listing,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in listing {
            let path = entry?.path();
            if path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|extension| matches!(extension, "rlib" | "rmeta" | "so" | "dll"))
                && path.is_file()
            {
                self.file(&path)?;
            }
        }
        Ok(())
    }

    fn file(&mut self, source: &Path) -> Result<PathBuf> {
        let name = source
            .file_name()
            .ok_or_else(|| eyre::eyre!("a dependency has no file name"))?;
        let link = self.directory.join(name);
        match self.sources.get(name) {
            Some(linked) if linked == source => {}
            Some(linked) => bail!(
                "two dependencies are named alike: {} and {}",
                linked.display(),
                source.display()
            ),
            None => {
                // A symlink would not do: rustc resolves it.
                std::fs::hard_link(source, &link)
                    .wrap_err_with(|| format!("could not link {}", source.display()))?;
                self.sources.insert(name.to_owned(), source.to_path_buf());
            }
        }
        Ok(link)
    }
}

fn joined(prefix: &str, value: &OsStr) -> OsString {
    let mut joined = OsString::from(prefix);
    joined.push(value);
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_debug_info_on_a_gdb_target_needs_links() {
        let linux = Some("x86_64-unknown-linux-gnu");
        let debug = arguments(&["-C", "debuginfo=2"]);
        assert!(needed(&debug, linux));
        assert!(needed(&arguments(&["-g"]), linux));
        assert!(needed(&arguments(&["-Cdebuginfo=line-tables-only"]), linux));
        assert!(!needed(&debug, Some("aarch64-apple-darwin")));
        assert!(!needed(&debug, Some("x86_64-pc-windows-msvc")));
        assert!(!needed(&arguments(&["-g", "-Cdebuginfo=0"]), linux));
        assert!(!needed(&arguments(&["-C", "opt-level=3"]), linux));
        assert!(!needed(&arguments(&["-g", "-C", "rpath"]), linux));
        assert!(!needed(&arguments(&["-g", "-Zbinary-dep-depinfo"]), linux));
    }

    #[test]
    fn dependencies_are_named_under_one_directory_until_dropped() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let deps = root.join("target/deps");
        std::fs::create_dir_all(&deps).unwrap();
        for name in ["liba-1.rlib", "libb-2.rlib", "b-2.d"] {
            std::fs::write(deps.join(name), name).unwrap();
        }
        let directory = root.join("stable/unit");
        let given = arguments(&[
            "--extern",
            "a=target/deps/liba-1.rlib",
            "--extern=priv:a=target/deps/liba-1.rlib",
            "--extern",
            "proc_macro",
            "-L",
            "dependency=target/deps",
            "-Ldependency=target/deps",
            "-L",
            "native=target/deps",
        ]);

        let linked = link(&given, root, &directory).unwrap().unwrap();

        let dir = directory.display();
        assert_eq!(
            linked.arguments,
            arguments(&[
                "--extern",
                &format!("a={dir}/liba-1.rlib"),
                &format!("--extern=priv:a={dir}/liba-1.rlib"),
                "--extern",
                "proc_macro",
                "-L",
                &format!("dependency={dir}"),
                &format!("-Ldependency={dir}"),
                "-L",
                "native=target/deps",
            ])
        );
        assert!(directory.join("libb-2.rlib").is_file());
        assert!(!directory.join("b-2.d").exists());
        // Another compilation of the unit leaves the directory alone.
        assert!(link(&given, root, &directory).unwrap().is_none());
        drop(linked);
        assert!(!directory.exists());
        assert!(deps.join("liba-1.rlib").is_file());
    }

    #[test]
    fn response_files_are_rewritten() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        std::fs::write(root.join("liba-1.rlib"), "a").unwrap();
        std::fs::write(root.join("args"), "--extern\na=liba-1.rlib\n").unwrap();
        let directory = root.join("stable/unit");

        let linked = link(&arguments(&["@args"]), root, &directory)
            .unwrap()
            .unwrap();

        let file = linked.arguments[0].to_str().unwrap();
        let rewritten = std::fs::read_to_string(file.strip_prefix('@').unwrap()).unwrap();
        assert_eq!(
            rewritten,
            format!("--extern\na={}\n", directory.join("liba-1.rlib").display())
        );
    }

    #[test]
    fn a_missing_dependency_leaves_nothing_behind() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("stable/unit");

        let given = arguments(&["--extern", "a=liba-1.rlib"]);

        assert!(link(&given, temporary.path(), &directory).is_err());
        assert!(!directory.exists());
    }
}
