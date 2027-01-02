//! The aliases Cargo's configuration files define, `include` files and all.
//!
//! Every file in the hierarchy is read as Cargo reads it: the files it
//! includes come first, left to right and each after its own includes, and the
//! file's own values go on top of them. The result then goes on top of the
//! configuration further up, with `CARGO_HOME` at the bottom. A string replaces
//! the string below it, and an array is appended to the array below it.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum Alias {
    String(String),
    Array(Vec<String>),
}

impl Alias {
    /// The arguments it stands for. Cargo splits a string at whitespace and
    /// keeps each element of an array as it is.
    pub fn words(self) -> Vec<String> {
        match self {
            Self::String(value) => value.split_whitespace().map(str::to_owned).collect(),
            Self::Array(value) => value,
        }
    }
}

type Table = BTreeMap<String, Alias>;

#[derive(Debug, Default)]
pub(super) struct Aliases {
    /// What the files define with their includes.
    included: Table,
    /// What they define when `include` is ignored.
    own: Table,
}

impl Aliases {
    /// The aliases for an invocation in `directory`. `None` where the files
    /// cannot be read in full: an alias read past one could be another one in
    /// Cargo.
    pub fn load(directory: &Path, home: Option<PathBuf>) -> Option<Self> {
        let mut aliases = Self::default();
        // The walk starts with the file that wins.
        let mut files: Vec<_> = cargo_config2::Walk::with_cargo_home(directory, home).collect();
        files.reverse();
        for file in files {
            let (included, own) = read(&file, 0)?;
            merge(&mut aliases.included, included)?;
            merge(&mut aliases.own, own)?;
        }
        Some(aliases)
    }

    /// What `command` stands for, with the value of its `CARGO_ALIAS_*`
    /// variable.
    pub fn get(&self, command: &str, environment: Option<String>) -> Option<Alias> {
        lookup(&self.included, command, environment)
    }

    /// What `command` stands for to Cargo before 1.94, which ignores `include`.
    pub fn get_without_includes(
        &self,
        command: &str,
        environment: Option<String>,
    ) -> Option<Alias> {
        lookup(&self.own, command, environment)
    }
}

/// Cargo appends the environment's value to an array and replaces a string.
fn lookup(aliases: &Table, command: &str, environment: Option<String>) -> Option<Alias> {
    match (aliases.get(command), environment) {
        (Some(Alias::Array(words)), Some(extra)) => {
            let mut words = words.clone();
            words.extend(extra.split_whitespace().map(str::to_owned));
            Some(Alias::Array(words))
        }
        (_, Some(value)) => Some(Alias::String(value)),
        (Some(alias), None) => Some(alias.clone()),
        (None, None) => shorthand(command).map(|target| Alias::String(target.to_owned())),
    }
}

/// The variable that defines or extends the alias `command`.
pub(super) fn environment_key(command: &str) -> String {
    format!("CARGO_ALIAS_{}", command.replace('-', "_").to_uppercase())
}

fn shorthand(command: &str) -> Option<&'static str> {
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

/// The aliases of one file with its includes, and its own alone.
fn read(path: &Path, depth: usize) -> Option<(Table, Table)> {
    let config: toml::Value = toml::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let own: Table = match config.get("alias") {
        Some(table) => table.clone().try_into().ok()?,
        None => Table::new(),
    };
    let mut aliases = Table::new();
    for file in super::launch::included_files(path, &config, depth)? {
        merge(&mut aliases, read(&file, depth + 1)?.0)?;
    }
    merge(&mut aliases, own.clone())?;
    Some((aliases, own))
}

/// Put `high` on top of `low`. `None` where one has a string and the other an
/// array, which Cargo refuses to merge.
fn merge(low: &mut Table, high: Table) -> Option<()> {
    for (name, alias) in high {
        match low.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(alias);
            }
            Entry::Occupied(mut entry) => match (entry.get_mut(), alias) {
                (Alias::Array(low), Alias::Array(high)) => low.extend(high),
                (Alias::String(low), Alias::String(high)) => *low = high,
                _ => return None,
            },
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new(files: &[(&str, &str)]) -> Self {
            let tree = Self(tempfile::tempdir().unwrap());
            for (name, text) in files {
                let path = tree.0.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            std::fs::create_dir_all(tree.0.path().join("project")).unwrap();
            tree
        }

        fn load(&self) -> Option<Aliases> {
            Aliases::load(
                &self.0.path().join("project"),
                Some(self.0.path().join("home")),
            )
        }

        fn words(&self, command: &str) -> Option<Vec<String>> {
            self.load()?.get(command, None).map(Alias::words)
        }
    }

    fn words(words: &str) -> Option<Vec<String>> {
        Some(words.split_whitespace().map(str::to_owned).collect())
    }

    #[test]
    fn a_missing_file_is_skipped_only_when_it_is_optional() {
        let config = |include: &str| {
            Tree::new(&[(
                "project/.cargo/config.toml",
                &format!("{include}\n[alias]\nbf = \"build --package toy\"\n"),
            )])
        };
        let optional = config("include = [{ path = \"host.toml\", optional = true }]");
        assert_eq!(optional.words("bf"), words("build --package toy"));
        assert_eq!(optional.words("b"), words("build"));
        let aliases = optional.load().unwrap();
        assert_eq!(
            aliases.get("bf", None),
            aliases.get_without_includes("bf", None)
        );

        for include in [
            "include = [\"host.toml\"]",
            "include = [{ path = \"host.toml\" }]",
            "include = [{ path = \"host.toml\", optional = false }]",
            "include = [{ optional = true }]",
            "include = [1]",
        ] {
            assert!(config(include).load().is_none(), "{include}");
        }
    }

    #[test]
    fn later_includes_and_then_the_file_itself_win() {
        let tree = Tree::new(&[
            (
                "project/.cargo/config.toml",
                "include = [\"a.toml\", { path = \"b.toml\" }]\n\
                 [alias]\nown = \"own\"\nlist = [\"own\"]\n",
            ),
            (
                "project/.cargo/a.toml",
                "[alias]\nown = \"a\"\nboth = \"a\"\nonly = \"a\"\nlist = [\"a 1\"]\n",
            ),
            (
                "project/.cargo/b.toml",
                "[alias]\nown = \"b\"\nboth = \"b\"\nlist = [\"b\"]\n",
            ),
        ]);
        assert_eq!(tree.words("own"), words("own"));
        assert_eq!(tree.words("both"), words("b"));
        assert_eq!(tree.words("only"), words("a"));
        assert_eq!(
            tree.words("list"),
            Some(vec!["a 1".into(), "b".into(), "own".into()])
        );
        let aliases = tree.load().unwrap();
        let without = |command| {
            aliases
                .get_without_includes(command, None)
                .map(Alias::words)
        };
        assert_eq!(without("own"), words("own"));
        assert_eq!(without("both"), None);
        assert_eq!(without("list"), words("own"));
        // The environment still goes on top.
        assert_eq!(
            aliases.get("list", Some("x y".into())).unwrap().words(),
            ["a 1", "b", "own", "x", "y"]
        );
        assert_eq!(
            aliases.get("both", Some("x y".into())).unwrap().words(),
            ["x", "y"]
        );
    }

    #[test]
    fn nested_includes_are_relative_to_the_file_that_names_them() {
        let tree = Tree::new(&[
            (
                "project/.cargo/config.toml",
                "[[include]]\npath = \"../shared/first.toml\"\n",
            ),
            (
                "project/shared/first.toml",
                "include = [\"deep/second.toml\"]\n[alias]\nx = \"first\"\n",
            ),
            (
                "project/shared/deep/second.toml",
                "[alias]\nx = \"second\"\ny = \"second\"\n",
            ),
        ]);
        assert_eq!(tree.words("x"), words("first"));
        assert_eq!(tree.words("y"), words("second"));
    }

    #[test]
    fn a_nearer_level_wins_with_what_it_includes() {
        let tree = Tree::new(&[
            ("home/config.toml", "[alias]\nx = \"home\"\nz = \"home\"\n"),
            (
                ".cargo/config.toml",
                "[alias]\nx = \"parent\"\ny = \"parent\"\nlist = [\"parent\"]\n",
            ),
            (
                "project/.cargo/config.toml",
                "include = [\"extra.toml\"]\n[alias]\nlist = [\"own\"]\n",
            ),
            (
                "project/.cargo/extra.toml",
                "[alias]\nx = \"included\"\nlist = [\"included\"]\n",
            ),
        ]);
        assert_eq!(tree.words("x"), words("included"));
        assert_eq!(tree.words("y"), words("parent"));
        assert_eq!(tree.words("z"), words("home"));
        assert_eq!(tree.words("list"), words("parent included own"));
    }

    #[test]
    fn what_cargo_refuses_is_not_read() {
        for included in [
            // Cargo does not merge a string and an array.
            "[alias]\nx = [\"build\"]\n",
            "include = [\"extra.toml\"]\n",
            "not toml",
            "[alias]\nx = 1\n",
        ] {
            let tree = Tree::new(&[
                (
                    "project/.cargo/config.toml",
                    "include = [\"extra.toml\"]\n[alias]\nx = \"build\"\n",
                ),
                ("project/.cargo/extra.toml", included),
            ]);
            assert!(tree.load().is_none(), "{included}");
        }
    }
}
