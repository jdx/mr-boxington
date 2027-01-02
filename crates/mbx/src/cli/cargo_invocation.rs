//! Resolve aliases only from configuration that preserves argument boundaries.
//!
//! `cargo --list` is a command inventory, not an argument serialization format.
//! Never parse its alias descriptions: an array element containing whitespace
//! is indistinguishable there from several elements. A description can only
//! contradict an alias that was read from configuration. Unsupported configuration
//! leaves the invocation unresolved, so failed metadata cannot authorize a build.

use super::cargo_alias::{Alias, Aliases, environment_key};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

pub(super) enum Kind {
    Unknown,
    Proxy,
    Build,
    External,
}

pub(super) struct Invocation {
    pub arguments: Vec<OsString>,
    pub kind: Kind,
}

/// The aliases Cargo's configuration files define here.
///
/// Nothing where they cannot be read in full. An `include` that cannot be
/// followed can define an alias or redefine one, so an alias read past it could
/// name a different package, and the shorthand names are configuration that an
/// include can redefine too. The caller reads nothing from configuration in
/// that case and lets the listing answer, which refuses whatever Cargo calls
/// an alias. A command that is no alias at all is unaffected: no include turns
/// `cargo binstall` into something else.
fn aliases(cwd: &Path) -> Option<Aliases> {
    Aliases::load(cwd, super::launch::cargo_home_for(cwd, &BTreeMap::new()))
}

fn builtin(command: &str) -> bool {
    mbx_cache_cargo::is_builtin_command(command)
}

fn unsupported(arguments: &[OsString]) -> bool {
    mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|arg| {
            let arg = arg.to_string_lossy();
            // Directory changes and single-file scripts need different probing.
            arg.starts_with("-Z") || arg.starts_with("-C") || arg.starts_with("--directory")
        })
}

fn config_override(arguments: &[OsString]) -> bool {
    mbx_cache_cargo::cargo_arguments(arguments)
        .iter()
        .any(|arg| arg == "--config" || arg.to_string_lossy().starts_with("--config="))
}

/// The command line Cargo runs once aliases are expanded, for a caller that
/// needs to look inside it.
///
/// Commands Cargo will not let configuration redefine are answered from the
/// command line alone. `clippy` is one of them here: it is an external command,
/// and a lane is chosen on every run, so reading configuration for it would
/// cost a lookup on the path this exists to keep short. Only a shorthand such
/// as `c` or a configured alias reads configuration.
///
/// Cargo is asked to classify what the expansion leaves only when the
/// configuration cannot be read in full. An alias the configuration could not
/// show then reaches the listing, which refuses it, rather than staying
/// unexpanded under its typed name while its options go unseen. Readable
/// configuration already shows every alias, so skipping the listing there
/// keeps a `cargo --list` off every run of an external command such as
/// `cargo nextest`.
pub(super) fn expanded_arguments(cargo: &OsStr, arguments: &[String]) -> Option<Vec<String>> {
    let typed = super::launch::cargo_subcommand(arguments)?;
    if builtin(typed) || typed == "clippy" {
        return Some(arguments.to_vec());
    }
    let typed_arguments = arguments.iter().map(OsString::from).collect::<Vec<_>>();
    // An `include` can define the typed command as an alias that only Cargo's
    // listing shows.
    let classify = aliases(&std::env::current_dir().ok()?).is_none();
    let resolved =
        super::strings(&resolve_with(cargo, &typed_arguments, classify)?.arguments).ok()?;
    // An expansion that brings its own `--` would hand a flag added after the
    // alias to the compiler rather than to Cargo.
    let separator = |arguments: &[String]| arguments.iter().any(|argument| argument == "--");
    if separator(&resolved) && !separator(arguments) {
        return None;
    }
    Some(resolved)
}

pub(super) fn resolve(cargo: &OsStr, arguments: &[OsString]) -> Option<Invocation> {
    resolve_with(cargo, arguments, true)
}

/// Expand aliases, then, when `classify` is set, ask Cargo's listing what kind
/// of command remains. Without it, what remains is [`Kind::Unknown`].
fn resolve_with(cargo: &OsStr, arguments: &[OsString], classify: bool) -> Option<Invocation> {
    let mut arguments = arguments.to_vec();
    let mut aliases = None;
    let mut expanded = BTreeSet::new();
    loop {
        if unsupported(&arguments) {
            return None;
        }
        let (index, command) = super::launch::cargo_subcommand_at(&arguments)?;
        // Real builtins shadow user aliases; the shorthand names do not.
        if builtin(command) {
            let kind = if super::shim::cargo_proxy_passthrough(&arguments) {
                Kind::Proxy
            } else {
                Kind::Build
            };
            return Some(Invocation { arguments, kind });
        }
        if aliases.is_none() {
            aliases = Some(self::aliases(&std::env::current_dir().ok()?));
        }
        // Configuration that could not be read in full supplies no alias, not
        // even a shorthand: the environment merges onto what a file declared,
        // and an unread file leaves nothing to merge onto. The listing below
        // then classifies the command and refuses any alias among them.
        let configured = aliases.as_ref()?.as_ref();
        // Cargo looks up the environment by normalized key, including aliases
        // not present in any file. Do not enumerate uppercase names as
        // commands.
        let (alias, without_includes) = match configured {
            None => (None, None),
            Some(configured) => {
                let value = match std::env::var_os(environment_key(command)) {
                    Some(value) => Some(value.into_string().ok()?),
                    None => None,
                };
                (
                    configured.get(command, value.clone()),
                    configured.get_without_includes(command, value),
                )
            }
        };
        if let Some(alias) = alias {
            // Cargo expands aliases before applying command-line `--config`
            // overrides. Keep those options in the invocation for the later
            // wrapper resolver; they must not disable an otherwise supported
            // alias. Cargo's plain launch remains the fallback for wrapper
            // overrides that resolver cannot model.
            if expanded.len() == 32 || !expanded.insert(command.to_owned()) {
                return None;
            }
            let words = alias.words();
            // Cargo before 1.94 ignores `include`, so there the command stands
            // for something else, or for nothing. Its listing says which,
            // unless both read the same in it.
            let without_includes = without_includes.map(Alias::words).unwrap_or_default();
            // The listing applies `--config`, and the first expansion does not.
            let globals = if expanded.len() == 1 {
                without_config(&arguments[..index])
            } else {
                arguments[..index].to_vec()
            };
            if words != without_includes
                && (listed_words(&words).eq(listed_words(&without_includes))
                    || !listed_as(cargo, &globals, command, &words))
            {
                return None;
            }
            let expansion = words.into_iter().map(OsString::from).collect::<Vec<_>>();
            if expansion.is_empty() || config_override(&expansion) {
                return None;
            }
            arguments.splice(index..index + 1, expansion);
            continue;
        }
        if expanded.contains(command) {
            return None;
        }
        if !classify {
            return Some(Invocation {
                arguments,
                kind: Kind::Unknown,
            });
        }
        // Only classification comes from the listing. If Cargo sees an alias
        // our supported configuration did not, refuse rather than interpreting
        // the human-readable body. Carry the selected toolchain/global flags.
        let entry = listing_entry(cargo, &arguments[..index], command)?;
        let kind = match &entry {
            Some(description) if description.starts_with(ALIAS) => return None,
            Some(_) if super::shim::cargo_proxy_passthrough(&arguments) => Kind::Proxy,
            Some(_) => Kind::External,
            None => Kind::Unknown,
        };
        return Some(Invocation { arguments, kind });
    }
}

const ALIAS: &str = "alias:";

/// How Cargo's listing describes `command`. The inner `None` means it does not
/// list it, and the outer one that the listing cannot be read. `globals` are
/// the arguments before the command, such as the toolchain.
fn listing_entry(cargo: &OsStr, globals: &[OsString], command: &str) -> Option<Option<String>> {
    let output = Command::new(cargo)
        .args(globals)
        .args(["--color=never", "--list"])
        .output()
        .ok()?;
    let listing = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = listing.lines();
    if !output.status.success() || lines.next() != Some("Installed Commands:") {
        return None;
    }
    Some(lines.find_map(|line| {
        let line = line.trim();
        let end = line.find(char::is_whitespace).unwrap_or(line.len());
        (&line[..end] == command).then(|| line[end..].trim().to_owned())
    }))
}

/// `globals`, the arguments before a command, without the `--config` options.
fn without_config(globals: &[OsString]) -> Vec<OsString> {
    let mut kept = Vec::new();
    let mut globals = globals.iter();
    while let Some(argument) = globals.next() {
        if argument == "--config" {
            globals.next();
        } else if !argument.to_string_lossy().starts_with("--config=") {
            kept.push(argument.clone());
        }
    }
    kept
}

/// What a listing shows of an alias for `words`. It joins them with spaces, so
/// it does not show where one ends, or a blank one at all.
fn listed_words(words: &[String]) -> impl Iterator<Item = &str> {
    words.iter().flat_map(|word| word.split_whitespace())
}

/// Whether Cargo lists `command` as an alias for `words`, as far as a listing
/// can say.
fn listed_as(cargo: &OsStr, globals: &[OsString], command: &str, words: &[String]) -> bool {
    let Some(Some(description)) = listing_entry(cargo, globals, command) else {
        return false;
    };
    description
        .strip_prefix(ALIAS)
        .is_some_and(|listed| listed.split_whitespace().eq(listed_words(words)))
}

/// Say that an alias [`expanded_arguments`] could not expand runs without a
/// cache session, because it otherwise looks like a slow build. Cargo decides
/// what is an alias, so an installed `cargo-foo` is never reported.
pub(super) fn warn_unresolved_alias(cargo: &OsStr, arguments: &[String]) {
    if super::cargo::cargo_is_quiet(arguments) {
        return;
    }
    let Some((index, command)) = super::launch::cargo_subcommand_at(arguments) else {
        return;
    };
    let globals = arguments[..index]
        .iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    if let Some(Some(description)) = listing_entry(cargo, &globals, command)
        && description.starts_with(ALIAS)
    {
        log::warn!(
            "could not expand the Cargo alias `{command}`; running it without the cache. Run the command it stands for instead to use the cache"
        );
    }
}
