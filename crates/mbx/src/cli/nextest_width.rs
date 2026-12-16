//! How many tests a `cargo nextest run` will run at once.
//!
//! The run's reservation is made while nextest is still listing, and nothing
//! nextest says then states the number, so mbx resolves it the way nextest
//! does: the command line, then `NEXTEST_TEST_THREADS`, then the profile in
//! the repository's and tools' config files, then one per CPU.

use std::path::{Path, PathBuf};

/// Where nextest reads a repository's config, under the workspace root.
const REPOSITORY_CONFIG: &str = ".config/nextest.toml";

/// The environment variables that change the answer.
#[derive(Debug, Default)]
pub(super) struct Environment {
    pub(super) test_threads: Option<String>,
    pub(super) profile: Option<String>,
}

impl Environment {
    pub(super) fn current() -> Self {
        Self {
            test_threads: std::env::var("NEXTEST_TEST_THREADS").ok(),
            profile: std::env::var("NEXTEST_PROFILE").ok(),
        }
    }
}

/// The options of a `nextest run` command line that bear on its width.
#[derive(Debug, Default)]
struct Options<'a> {
    threads: Option<&'a str>,
    profile: Option<&'a str>,
    config_file: Option<&'a str>,
    /// `tool:path` pairs, the first taking precedence.
    tool_config_files: Vec<&'a str>,
    workspace_remap: Option<&'a str>,
    /// Capture off, or a debugger or tracer: one test at a time.
    serial: bool,
}

impl<'a> Options<'a> {
    fn parse(arguments: &'a [String]) -> Self {
        let mut options = Self::default();
        let mut arguments = arguments
            .iter()
            .map(String::as_str)
            .take_while(|argument| *argument != "--");
        while let Some(argument) = arguments.next() {
            if let Some(rest) = argument.strip_prefix("--") {
                let (name, attached) = match rest.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (rest, None),
                };
                let mut value = || attached.or_else(|| arguments.next());
                match name {
                    "test-threads" | "jobs" => options.threads = value(),
                    "profile" => options.profile = value(),
                    "config-file" => options.config_file = value(),
                    "tool-config-file" => options.tool_config_files.extend(value()),
                    "workspace-remap" => options.workspace_remap = value(),
                    "debugger" | "tracer" => {
                        value();
                        options.serial = true;
                    }
                    "no-capture" | "nocapture" => options.serial = true,
                    _ => {}
                }
            } else if let Some(group) = argument.strip_prefix('-') {
                // Short options group, as in `-vj4`, and the first one that
                // takes a value takes the rest of the group.
                let Some((at, option)) = group
                    .char_indices()
                    .find(|(_, option)| !matches!(option, 'v' | 'r'))
                else {
                    continue;
                };
                if !matches!(option, 'j' | 'P' | 'p' | 'F' | 'E' | 'R') {
                    continue;
                }
                let rest = &group[at + 1..];
                let value = match rest.strip_prefix('=').unwrap_or(rest) {
                    "" => arguments.next(),
                    attached => Some(attached),
                };
                match option {
                    'j' => options.threads = value,
                    'P' => options.profile = value,
                    _ => {}
                }
            }
        }
        options
    }
}

/// The tests `cargo nextest` with `arguments` runs at once on `cpus` CPUs.
pub(super) fn test_threads(
    arguments: &[String],
    environment: &Environment,
    workspace_root: &Path,
    cpus: u64,
) -> u64 {
    let options = Options::parse(arguments);
    if options.serial {
        return 1;
    }
    let stated = options
        .threads
        .or(environment.test_threads.as_deref())
        .map(|value| count(value, cpus));
    stated
        .unwrap_or_else(|| {
            let profile = options
                .profile
                .or(environment.profile.as_deref())
                .filter(|profile| !profile.is_empty())
                .unwrap_or("default");
            profile_threads(&config_files(&options, workspace_root), profile)
                .and_then(|value| match value {
                    toml::Value::Integer(number) => Some(from_number(number, cpus)),
                    toml::Value::String(text) => Some(count(&text, cpus)),
                    _ => None,
                })
                .unwrap_or(cpus)
        })
        .max(1)
}

/// A thread count as nextest writes one: a number, a negative number counted
/// down from the CPUs, or `num-cpus`. Anything else is an error nextest
/// reports itself, and is taken here for its default.
fn count(value: &str, cpus: u64) -> u64 {
    value
        .parse()
        .map_or(cpus, |number: i64| from_number(number, cpus))
}

fn from_number(number: i64, cpus: u64) -> u64 {
    match u64::try_from(number) {
        Ok(0) => cpus,
        Ok(number) => number,
        Err(_) => cpus.saturating_sub(number.unsigned_abs()).max(1),
    }
}

/// The config files nextest layers for this command, the winning one first.
/// The user's own config is not among them: it holds no profiles.
fn config_files(options: &Options<'_>, workspace_root: &Path) -> Vec<toml::Table> {
    let root = options.workspace_remap.map_or(workspace_root, Path::new);
    let repository = options
        .config_file
        .map_or_else(|| root.join(REPOSITORY_CONFIG), PathBuf::from);
    let tools = options
        .tool_config_files
        .iter()
        .filter_map(|pair| Some(PathBuf::from(pair.split_once(':')?.1)));
    std::iter::once(repository)
        .chain(tools)
        .filter_map(|path| std::fs::read_to_string(path).ok()?.parse().ok())
        .collect()
}

/// `test-threads` as `profile` sees it: its own, else the one it inherits
/// from. Every profile inherits from `default` unless it names another.
fn profile_threads(files: &[toml::Table], profile: &str) -> Option<toml::Value> {
    let setting = |profile: &str, key: &str| {
        files
            .iter()
            .find_map(|file| file.get("profile")?.get(profile)?.get(key).cloned())
    };
    let mut seen = Vec::new();
    let mut profile = profile.to_owned();
    loop {
        if let Some(threads) = setting(&profile, "test-threads") {
            return Some(threads);
        }
        if profile == "default" {
            return None;
        }
        let parent = setting(&profile, "inherits")
            .and_then(|parent| parent.as_str().map(str::to_owned))
            .unwrap_or_else(|| "default".into());
        seen.push(profile);
        // nextest rejects a cycle itself.
        if seen.contains(&parent) {
            return None;
        }
        profile = parent;
    }
}

#[cfg(test)]
#[path = "nextest_width_tests.rs"]
mod tests;
