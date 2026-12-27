//! What SQLx's query macros read while a crate compiles.
//!
//! `query!` and its siblings check their SQL when they expand, and generate
//! code from the answer. Online, the answer comes from the database named by
//! `DATABASE_URL`, whose schema nothing on this machine records. Offline, it
//! comes from the files `cargo sqlx prepare` wrote to `.sqlx`. On a stable
//! toolchain rustc's dep-info names none of this, not even the variables, so
//! a key built from dep-info alone restores code for a schema that has since
//! changed, where Cargo would have reported the error.
//!
//! The macros expand to paths under `::sqlx`, so a crate depends on `sqlx` by
//! that name to use them. One that renames the dependency and names it back
//! with `extern crate db as sqlx` is not recognized.

use mbx_cache_core::CacheDigest;
use mbx_cache_rustc::{ActionInput, BypassReason, RustcInvocation};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The key entry every crate that may expand a query macro carries. Results
/// stored before mbx looked for a live database name no database, so they
/// must not answer for one stored since.
pub(crate) const KEY: &str = "mbx=sqlx-offline";

/// What a crate's query macros read in place of a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryData {
    /// The value of [`KEY`]: which saved answers win where two directories
    /// hold one for the same query.
    pub(crate) selection: String,
    pub(crate) inputs: Vec<ActionInput>,
}

/// The variable SQLx reads its database from, unless `sqlx.toml` renames it.
const DATABASE_URL: &str = "DATABASE_URL";

/// The files that stand in for the database, or `None` for a crate that
/// expands no query macro.
///
/// A crate checked against a live database is refused: no key can name the
/// schema it was compiled for.
pub(crate) fn query_inputs(
    invocation: &RustcInvocation,
    working_dir: &Path,
) -> Result<Option<QueryData>, BypassReason> {
    if !invocation.has_extern("sqlx") {
        return Ok(None);
    }
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| working_dir.to_path_buf(), PathBuf::from);
    // One compilation builds its key several times, all for one package.
    static UNAFFECTED: OnceLock<bool> = OnceLock::new();
    if *UNAFFECTED.get_or_init(|| is_published(&manifest_dir) && !uses_query_macros(&manifest_dir))
    {
        return Ok(None);
    }
    let data = offline_data(&manifest_dir, working_dir, |name| std::env::var_os(name))?;
    // The last of those keys is built after rustc has run. A file rewritten in
    // between may or may not be the one the macros read, so the result cannot
    // be stored under either version.
    static FIRST: OnceLock<QueryData> = OnceLock::new();
    let first = FIRST.get_or_init(|| data.clone());
    if *first != data {
        return Err(BypassReason::InputChanged(manifest_dir.join(".sqlx")));
    }
    Ok(Some(data))
}

/// Whether Cargo unpacked the package `path` is, or is in, from a registry or a
/// Git repository.
pub(crate) fn is_published(path: &Path) -> bool {
    let Some(cargo_home) = crate::target_seed::cargo_home() else {
        return false;
    };
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    ["registry", "git"].into_iter().any(|kind| {
        cargo_home
            .join(kind)
            .canonicalize()
            .is_ok_and(|root| path.starts_with(root))
    })
}

/// Whether a package's sources name a query macro.
///
/// Libraries built on SQLx mostly call its functions, and keep their cache
/// hits this way. Only a published package is asked: its sources never change,
/// while a workspace crate could reach the macros through one of its own.
/// Anything that cannot be read counts as a use. A macro reached some other
/// way, such as by handing `query` to a macro of the package's own, is missed.
fn uses_query_macros(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return true;
    };
    entries.into_iter().any(|entry| {
        let Ok(entry) = entry else { return true };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => uses_query_macros(&path),
            Ok(_) if path.extension().is_some_and(|extension| extension == "rs") => {
                std::fs::read(&path).map_or(true, |text| {
                    names_query_macro(&String::from_utf8_lossy(&text))
                })
            }
            Ok(_) => false,
            Err(_) => true,
        }
    })
}

/// `query!`, `query_as!`, `query_file_scalar_unchecked!` and the rest, or an
/// import that gives one of them another name.
fn names_query_macro(source: &str) -> bool {
    source.match_indices("query").any(|(start, name)| {
        let rest = source[start + name.len()..]
            .trim_start_matches(|c: char| c == '_' || c.is_ascii_lowercase());
        let rest = skip_trivia(rest);
        rest.starts_with('!') || rest.strip_prefix("as").is_some_and(ends_a_renaming_import)
    })
}

/// Whether what follows `as` is a new name and the end of a `use` item,
/// rather than prose or a cast.
fn ends_a_renaming_import(after_as: &str) -> bool {
    let name = skip_trivia(after_as);
    let rest = name.trim_start_matches(|c: char| matches!(c, '_' | '#') || c.is_alphanumeric());
    name.len() < after_as.len()
        && rest.len() < name.len()
        && skip_trivia(rest).starts_with([';', ',', '}'])
}

/// `source` from its first character that is neither whitespace nor part of a
/// comment.
fn skip_trivia(mut source: &str) -> &str {
    loop {
        source = source.trim_start();
        if source.starts_with("//") {
            source = source.split_once('\n').map_or("", |(_, rest)| rest);
        } else if source.starts_with("/*") {
            // Comments nest.
            let mut depth = 0_usize;
            loop {
                if let Some(rest) = source.strip_prefix("/*") {
                    depth += 1;
                    source = rest;
                } else if let Some(rest) = source.strip_prefix("*/") {
                    depth -= 1;
                    source = rest;
                } else {
                    let mut characters = source.chars();
                    if characters.next().is_none() {
                        return "";
                    }
                    source = characters.as_str();
                }
                if depth == 0 {
                    break;
                }
            }
        } else {
            return source;
        }
    }
}

/// The offline query data and `sqlx.toml` a crate's macros read, or a bypass
/// when they would ask a live database instead.
///
/// SQLx releases differ in which `.env` files they read and which of them
/// wins, so any file one of them could read is enough to count as online.
fn offline_data(
    manifest_dir: &Path,
    working_dir: &Path,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<QueryData, BypassReason> {
    let dotenv = manifest_dir
        .ancestors()
        .filter_map(|directory| read_dotenv(directory).transpose())
        .collect::<Result<Vec<_>, _>>()?;
    // A variable that is set wins over every file, even when it is empty.
    let values = |files: &[Variables], name: &str| -> Vec<String> {
        environment(name).map_or_else(
            || {
                files
                    .iter()
                    .filter_map(|file| file.get(name))
                    .flatten()
                    .cloned()
                    .collect()
            },
            |value| vec![value.to_string_lossy().into_owned()],
        )
    };
    let config = manifest_dir.join("sqlx.toml");
    let config_text = read_if_present(&config)?;
    let url_variable = config_text
        .as_deref()
        .and_then(|text| toml::from_slice::<toml::Table>(text).ok())
        .and_then(|table| {
            let name = table.get("common")?.get("database-url-var")?.as_str()?;
            Some(name.to_owned())
        });
    // SQLx 0.9 merges the files; earlier releases read one, the package's own
    // or else the nearest above the directory rustc runs in.
    let nearest = std::iter::once(manifest_dir)
        .chain(working_dir.ancestors())
        .find_map(|directory| read_dotenv(directory).transpose())
        .transpose()?;
    for files in [&dotenv[..], nearest.as_slice()] {
        let offline = values(files, "SQLX_OFFLINE");
        if !offline.is_empty() && offline.iter().all(|value| is_true(value)) {
            continue;
        }
        // SQLx only honors a renamed variable since 0.9.
        for name in [DATABASE_URL].into_iter().chain(url_variable.as_deref()) {
            if values(files, name).iter().any(|value| !value.is_empty()) {
                return Err(BypassReason::LiveDatabase(name.to_owned()));
            }
        }
    }
    let mut inputs = Vec::new();
    if let Some(text) = config_text {
        inputs.push(ActionInput {
            digest: CacheDigest::blake3(&text),
            path: config,
        });
    }
    // SQLx asks the directory a variable selects before the ones above the
    // package. The inputs name files by path and not by who asked for them, so
    // the selected answers go into the key by themselves too.
    let mut selection = String::from("1");
    let mut directories = values(&dotenv, "SQLX_OFFLINE_DIR");
    for directory in values(nearest.as_slice(), "SQLX_OFFLINE_DIR") {
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    for directory in directories {
        // An empty value selects the working directory.
        let saved = saved_queries(&working_dir.join(directory))?;
        for input in &saved {
            let name = input.path.file_name().unwrap_or_default();
            selection += &format!("\n{} {}", name.to_string_lossy(), input.digest.hash);
        }
        selection.push_str("\n;");
        inputs.extend(saved);
    }
    for directory in manifest_dir.ancestors() {
        inputs.extend(saved_queries(&directory.join(".sqlx"))?);
        // Where SQLx kept every answer before 0.7.
        let single = directory.join("sqlx-data.json");
        if let Some(text) = read_if_present(&single)? {
            inputs.push(ActionInput {
                digest: CacheDigest::blake3(&text),
                path: single,
            });
        }
    }
    inputs.sort_by(|a, b| a.path.cmp(&b.path));
    inputs.dedup();
    if selection != "1" {
        selection = CacheDigest::blake3(selection.as_bytes()).hash;
    }
    Ok(QueryData { selection, inputs })
}

/// The `query-*.json` files in `directory`, sorted by name.
///
/// SQLx opens them by name, which can work where listing them does not, so
/// only a directory that is not there has none.
fn saved_queries(directory: &Path) -> Result<Vec<ActionInput>, BypassReason> {
    let entries = std::fs::read_dir(directory)
        .and_then(Iterator::collect::<std::io::Result<Vec<_>>>)
        .map(Some)
        .or_else(|error| absent(directory, &error))?;
    let mut paths = entries
        .unwrap_or_default()
        .iter()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("query-") && name.ends_with(".json"))
        })
        .map(std::fs::DirEntry::path)
        .collect::<Vec<_>>();
    paths.sort();
    paths.into_iter().map(input).collect()
}

/// What a file holds, or `None` where there is none.
fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, BypassReason> {
    std::fs::read(path)
        .map(Some)
        .or_else(|error| absent(path, &error))
}

/// `None` if `error` says that nothing is at `path`, and otherwise a bypass:
/// SQLx may read, or report, what mbx could not.
fn absent<T>(path: &Path, error: &std::io::Error) -> Result<Option<T>, BypassReason> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match error.kind() {
        NotFound | NotADirectory => Ok(None),
        _ => Err(BypassReason::InputRead {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

fn input(path: PathBuf) -> Result<ActionInput, BypassReason> {
    match CacheDigest::blake3_file(&path) {
        Ok(digest) => Ok(ActionInput { path, digest }),
        Err(error) => Err(BypassReason::InputRead {
            path,
            message: error.to_string(),
        }),
    }
}

/// Every value a `.env` file gives each name, in order. SQLx takes the last of
/// some variables and the first of others.
type Variables = BTreeMap<String, Vec<String>>;

fn is_true(value: &str) -> bool {
    value.eq_ignore_ascii_case("true") || value == "1"
}

fn read_dotenv(directory: &Path) -> Result<Option<Variables>, BypassReason> {
    let path = directory.join(".env");
    let Some(text) = read_if_present(&path)? else {
        return Ok(None);
    };
    parse_dotenv(&text)
        .map(Some)
        .map_err(|message| BypassReason::InputRead { path, message })
}

/// The variables a `.env` file sets, read by the crate SQLx reads it with, or
/// why no single reading of it stands for every SQLx release.
fn parse_dotenv(text: &[u8]) -> Result<Variables, String> {
    // SQLx 0.9 reports a line that does not parse and earlier releases skip the
    // rest of the file. SQLx 0.5 also does that at a quoted value that spans
    // lines, which later releases accept, so each line has to parse alone. The
    // error quotes the line, which can hold a password.
    let unreadable = || "it has a line that does not parse by itself".to_owned();
    if text
        .split_inclusive(|byte| *byte == b'\n')
        .any(|line| dotenvy::from_read_iter(line).any(|line| line.is_err()))
    {
        return Err(unreadable());
    }
    let mut variables = Variables::new();
    for line in dotenvy::from_read_iter(text) {
        let (name, value) = line.map_err(|_| unreadable())?;
        variables.entry(name).or_default().push(value);
    }
    // A reference to a variable set twice expands to its first value in SQLx
    // 0.6 and to its last in later releases.
    let twice = variables
        .iter()
        .find(|(_, values)| values.iter().any(|value| *value != values[0]));
    match twice {
        Some((name, _)) if text.contains(&b'$') => Err(format!(
            "{name} is set twice in a file that refers to variables"
        )),
        _ => Ok(variables),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve the inputs of a package at `root/app` with `environment` set.
    fn resolve(
        root: &Path,
        environment: &[(&str, &str)],
    ) -> Result<Vec<ActionInput>, BypassReason> {
        data(root, environment).map(|data| data.inputs)
    }

    fn data(root: &Path, environment: &[(&str, &str)]) -> Result<QueryData, BypassReason> {
        offline_data(&root.join("app"), root, |name| {
            environment
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, value)| value.into())
        })
    }

    fn project() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(directory.path().join("app/.sqlx")).unwrap();
        std::fs::create_dir_all(directory.path().join(".sqlx")).unwrap();
        directory
    }

    fn live(name: &str) -> Result<Vec<ActionInput>, BypassReason> {
        Err(BypassReason::LiveDatabase(name.into()))
    }

    #[test]
    fn a_live_database_refuses_the_cache() {
        let project = project();
        let root = project.path();
        let url = ("DATABASE_URL", "postgres://localhost/app");
        assert_eq!(resolve(root, &[url]), live("DATABASE_URL"));
        assert_eq!(
            resolve(root, &[url, ("SQLX_OFFLINE", "false")]),
            live("DATABASE_URL")
        );
        for offline in ["true", "TRUE", "1"] {
            assert_eq!(
                resolve(root, &[url, ("SQLX_OFFLINE", offline)]),
                Ok(Vec::new())
            );
        }
        assert_eq!(resolve(root, &[]), Ok(Vec::new()));
        assert_eq!(resolve(root, &[("DATABASE_URL", "")]), Ok(Vec::new()));
    }

    #[test]
    fn a_dotenv_file_above_the_package_selects_the_database() {
        let project = project();
        let root = project.path();
        std::fs::write(root.join(".env"), "DATABASE_URL=sqlite:app.db\n").unwrap();
        assert_eq!(resolve(root, &[]), live("DATABASE_URL"));
        // The environment wins over the file, even when it is empty.
        assert_eq!(resolve(root, &[("DATABASE_URL", "")]), Ok(Vec::new()));

        std::fs::write(
            root.join("app/.env"),
            "SQLX_OFFLINE=true\nDATABASE_URL=sqlite:app.db\n",
        )
        .unwrap();
        assert_eq!(resolve(root, &[]), Ok(Vec::new()));
        // Two files that disagree may be read either way.
        std::fs::write(root.join(".env"), "SQLX_OFFLINE=false\n").unwrap();
        assert_eq!(resolve(root, &[]), live("DATABASE_URL"));
    }

    #[test]
    fn a_renamed_url_variable_counts_as_well() {
        let project = project();
        let root = project.path();
        let config = root.join("app/sqlx.toml");
        std::fs::write(&config, "[common]\ndatabase-url-var = \"APP_DB\"\n").unwrap();
        assert_eq!(resolve(root, &[("APP_DB", "sqlite:a.db")]), live("APP_DB"));
        let inputs = resolve(root, &[]).unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].path, config);
    }

    #[test]
    fn saved_query_data_is_an_input() {
        let project = project();
        let root = project.path();
        std::fs::write(root.join(".sqlx/query-a.json"), "{}").unwrap();
        std::fs::write(root.join("app/.sqlx/query-b.json"), "{}").unwrap();
        std::fs::write(root.join("app/.sqlx/notes.txt"), "ignored").unwrap();
        std::fs::create_dir(root.join("saved")).unwrap();
        std::fs::write(root.join("saved/query-c.json"), "{}").unwrap();
        let names = |inputs: &[ActionInput]| {
            inputs
                .iter()
                .map(|input| input.path.file_name().unwrap().to_str().unwrap().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = resolve(root, &[]).unwrap();
        assert_eq!(
            names(&before),
            ["query-a.json", "query-b.json"].map(String::from).into()
        );
        let elsewhere = resolve(root, &[("SQLX_OFFLINE_DIR", "saved")]).unwrap();
        assert!(names(&elsewhere).contains("query-c.json"));

        std::fs::write(root.join("app/.sqlx/query-b.json"), "{\"nullable\":[]}").unwrap();
        assert_ne!(resolve(root, &[]).unwrap(), before);
    }

    /// SQLx before 0.9 reads only the package's own `.env`, and later releases
    /// read both files.
    #[test]
    fn a_flag_in_another_dotenv_file_does_not_make_a_crate_offline() {
        let project = project();
        let root = project.path();
        std::fs::write(root.join(".env"), "SQLX_OFFLINE=true\n").unwrap();
        std::fs::write(root.join("app/.env"), "DATABASE_URL=sqlite:app.db\n").unwrap();
        assert!(matches!(
            resolve(root, &[]),
            Err(BypassReason::LiveDatabase(_))
        ));
        let both = "DATABASE_URL=sqlite:app.db\nSQLX_OFFLINE=true\nSQLX_OFFLINE=false\n";
        std::fs::write(root.join("app/.env"), both).unwrap();
        assert!(matches!(
            resolve(root, &[]),
            Err(BypassReason::LiveDatabase(_))
        ));
        std::fs::write(root.join("app/.env"), "OTHER=1\n").unwrap();
        assert!(resolve(root, &[]).is_ok());
        assert!(matches!(
            resolve(root, &[("DATABASE_URL", "sqlite:app.db")]),
            Err(BypassReason::LiveDatabase(_))
        ));
        std::fs::write(root.join("app/.env"), "SQLX_OFFLINE=true\n").unwrap();
        assert!(resolve(root, &[("DATABASE_URL", "sqlite:app.db")]).is_ok());
    }

    #[test]
    fn the_selected_directory_is_part_of_the_key() {
        let project = project();
        let root = project.path();
        std::fs::write(root.join(".sqlx/query-a.json"), "1").unwrap();
        std::fs::write(root.join("app/.sqlx/query-a.json"), "2").unwrap();
        let select = |directory| data(root, &[("SQLX_OFFLINE_DIR", directory)]).unwrap();
        // The same files either way, but another answer for query `a`.
        assert_eq!(select(".sqlx").inputs, select("app/.sqlx").inputs);
        assert_ne!(select(".sqlx"), select("app/.sqlx"));

        // An empty value is the directory rustc runs in, not an unset one.
        std::fs::write(root.join("query-a.json"), "3").unwrap();
        assert_ne!(select(""), data(root, &[]).unwrap());
        let empty = select("");
        std::fs::write(root.join("query-a.json"), "4").unwrap();
        assert_ne!(select(""), empty);
    }

    /// SQLx before 0.9 falls back on the `.env` file where rustc runs, which a
    /// path dependency outside the workspace does not sit below.
    #[test]
    fn the_workspace_selects_the_directory_for_a_package_outside_it() {
        let project = project();
        let outside = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir(root.join("queries")).unwrap();
        std::fs::write(root.join(".env"), "SQLX_OFFLINE_DIR=queries\n").unwrap();
        let saved = root.join("queries/query-a.json");
        let resolve = || offline_data(outside.path(), root, |_| None).unwrap();
        std::fs::write(&saved, "1").unwrap();
        let before = resolve();
        assert_eq!(before.inputs.len(), 1);
        std::fs::write(&saved, "2").unwrap();
        assert_ne!(resolve(), before);
    }

    #[test]
    fn a_dotenv_reference_selects_the_directory_it_expands_to() {
        let project = project();
        let root = project.path();
        std::fs::create_dir(root.join("queries")).unwrap();
        std::fs::write(root.join("queries/query-a.json"), "1").unwrap();
        std::fs::write(
            root.join(".env"),
            "MBX_TEST_SAVED=queries\nSQLX_OFFLINE_DIR=${MBX_TEST_SAVED}\n",
        )
        .unwrap();
        let before = data(root, &[]).unwrap();
        assert_eq!(before.inputs.len(), 1);
        std::fs::write(root.join("queries/query-a.json"), "2").unwrap();
        assert_ne!(data(root, &[]).unwrap(), before);
    }

    #[test]
    fn the_single_data_file_of_older_releases_is_an_input() {
        let project = project();
        let root = project.path();
        let file = root.join("sqlx-data.json");
        std::fs::write(&file, "{}").unwrap();
        let inputs = resolve(root, &[]).unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].path, file);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_a_missing_one() {
        let project = project();
        let root = project.path();
        // Reading a directory fails for every user, root included.
        for name in ["app/.env", "app/sqlx.toml", "sqlx-data.json"] {
            std::fs::create_dir(root.join(name)).unwrap();
            assert!(
                matches!(resolve(root, &[]), Err(BypassReason::InputRead { .. })),
                "{name}"
            );
            std::fs::remove_dir(root.join(name)).unwrap();
        }
        // A file where the directory of saved queries would be holds none.
        std::fs::remove_dir(root.join(".sqlx")).unwrap();
        std::fs::write(root.join(".sqlx"), "").unwrap();
        assert_eq!(resolve(root, &[]), Ok(Vec::new()));
    }

    #[test]
    fn every_dotenv_assignment_is_kept() {
        let variables = parse_dotenv(
            b"# comment\nexport A=1\nB = \"two # words\" # note\nC='x'\nD=y # note\n \nE=\"a\\nb\" \r\nA=2\n",
        )
        .unwrap();
        let value = |name: &str| variables.get(name).map(|values| values.join(","));
        assert_eq!(value("A").as_deref(), Some("1,2"));
        assert_eq!(value("B").as_deref(), Some("two # words"));
        assert_eq!(value("C").as_deref(), Some("x"));
        assert_eq!(value("D").as_deref(), Some("y"));
        assert_eq!(value("E").as_deref(), Some("a\nb"));
    }

    #[test]
    fn a_dotenv_file_releases_read_differently_refuses_the_cache() {
        let project = project();
        let root = project.path();
        for text in [
            "DATABASE_URL=\"unterminated\n",
            "KEY=\"a\nb\"\nSQLX_OFFLINE=true\n",
            "KEY='a\\'\nDATABASE_URL=sqlite:app.db\nLAST=' '\n",
            "FLAG=false\nFLAG=true\nSQLX_OFFLINE=$FLAG\nDATABASE_URL=sqlite:app.db\n",
        ] {
            std::fs::write(root.join("app/.env"), text).unwrap();
            let reason = resolve(root, &[]).unwrap_err();
            assert!(matches!(reason, BypassReason::InputRead { .. }), "{text}");
            assert!(!reason.to_string().contains("unterminated"));
        }
        let once = "FLAG=true\nSQLX_OFFLINE=$FLAG\nDATABASE_URL=sqlite:app.db\n";
        std::fs::write(root.join("app/.env"), once).unwrap();
        assert_eq!(resolve(root, &[]), Ok(Vec::new()));
    }

    #[test]
    fn query_macros_are_found_by_name() {
        for source in [
            "sqlx::query!(\"SELECT 1\")",
            "query_as!(User, \"\")",
            "sqlx::query_file_scalar_unchecked ! (\"a.sql\")",
            "use sqlx::query as checked;",
            "use sqlx::{query_as as typed, Row};",
            "use sqlx::{Row, query\n    as checked\n};",
            "use sqlx::query /* a /* b */ c */ as checked;",
            "use sqlx::query as // why\n    checked /* d */;",
            "use sqlx::query as r#try;",
        ] {
            assert!(names_query_macro(source), "{source}");
        }
        for source in [
            "sqlx::query(\"SELECT 1\")",
            "query_as::<_, User>(sql)",
            "// Run the query as a transaction.",
            "query /* as x;",
            "",
        ] {
            assert!(!names_query_macro(source), "{source}");
        }
    }

    #[test]
    fn a_package_is_searched_below_its_root() {
        let package = tempfile::tempdir().unwrap();
        let nested = package.path().join("src/store");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(package.path().join("README.md"), "query!()").unwrap();
        std::fs::write(nested.join("mod.rs"), "sqlx::query(sql)").unwrap();
        assert!(!uses_query_macros(package.path()));
        std::fs::write(nested.join("users.rs"), "sqlx::query!(\"\")").unwrap();
        assert!(uses_query_macros(package.path()));
        assert!(uses_query_macros(&package.path().join("missing")));
    }
}
