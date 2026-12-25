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
//! The macros expand to paths under `::sqlx`, so only a crate that depends on
//! `sqlx` by that name can use them.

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
) -> Result<Option<Vec<ActionInput>>, BypassReason> {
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
    let inputs = offline_inputs(&manifest_dir, working_dir, |name| std::env::var_os(name))?;
    // The last of those keys is built after rustc has run. A file rewritten in
    // between may or may not be the one the macros read, so the result cannot
    // be stored under either version.
    static FIRST: OnceLock<Vec<ActionInput>> = OnceLock::new();
    let first = FIRST.get_or_init(|| inputs.clone());
    if *first != inputs {
        return Err(BypassReason::InputChanged(manifest_dir.join(".sqlx")));
    }
    Ok(Some(inputs))
}

/// Whether Cargo unpacked this package from a registry or a Git repository.
fn is_published(manifest_dir: &Path) -> bool {
    let Some(cargo_home) = crate::target_seed::cargo_home() else {
        return false;
    };
    let Ok(manifest_dir) = manifest_dir.canonicalize() else {
        return false;
    };
    ["registry", "git"].into_iter().any(|kind| {
        cargo_home
            .join(kind)
            .canonicalize()
            .is_ok_and(|root| manifest_dir.starts_with(root))
    })
}

/// Whether a package's sources name a query macro.
///
/// Libraries built on SQLx mostly call its functions, and keep their cache
/// hits this way. Only a published package is asked: its sources never change,
/// while a workspace crate could reach the macros through one of its own.
/// Anything that cannot be read counts as a use.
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

/// `query!`, `query_as!`, `query_file_scalar_unchecked!`, and the rest.
fn names_query_macro(source: &str) -> bool {
    source.match_indices("query").any(|(start, name)| {
        source[start + name.len()..]
            .trim_start_matches(|c: char| c == '_' || c.is_ascii_lowercase())
            .trim_start()
            .starts_with('!')
    })
}

/// The offline query data and `sqlx.toml` a crate's macros read, or a bypass
/// when they would ask a live database instead.
///
/// SQLx releases differ in which `.env` files they read and which of them
/// wins, so any file one of them could read is enough to count as online.
fn offline_inputs(
    manifest_dir: &Path,
    working_dir: &Path,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<ActionInput>, BypassReason> {
    let dotenv = manifest_dir
        .ancestors()
        .filter_map(|directory| std::fs::read(directory.join(".env")).ok())
        .map(|text| parse_dotenv(&String::from_utf8_lossy(&text)))
        .collect::<Vec<_>>();
    // A variable that is set wins over every file, even when it is empty.
    let values = |name: &str| -> Vec<String> {
        environment(name).map_or_else(
            || {
                dotenv
                    .iter()
                    .filter_map(|file| file.get(name).cloned())
                    .collect()
            },
            |value| vec![value.to_string_lossy().into_owned()],
        )
    };
    let config = manifest_dir.join("sqlx.toml");
    let config_text = std::fs::read(&config).ok();
    let url_variable = config_text
        .as_deref()
        .and_then(|text| toml::from_slice::<toml::Table>(text).ok())
        .and_then(|table| {
            let name = table.get("common")?.get("database-url-var")?.as_str()?;
            Some(name.to_owned())
        });
    let offline = values("SQLX_OFFLINE");
    let offline = !offline.is_empty()
        && offline
            .iter()
            .all(|value| value.eq_ignore_ascii_case("true") || value == "1");
    if !offline {
        // SQLx only honors a renamed variable since 0.9.
        for name in [DATABASE_URL].into_iter().chain(url_variable.as_deref()) {
            if values(name).iter().any(|value| !value.is_empty()) {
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
    let directories = values("SQLX_OFFLINE_DIR")
        .into_iter()
        .filter(|directory| !directory.is_empty())
        .map(|directory| working_dir.join(directory))
        .chain(
            manifest_dir
                .ancestors()
                .map(|directory| directory.join(".sqlx")),
        );
    for directory in directories {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !(name.starts_with("query-") && name.ends_with(".json")) {
                continue;
            }
            let path = entry.path();
            let digest =
                CacheDigest::blake3_file(&path).map_err(|error| BypassReason::InputRead {
                    path: path.clone(),
                    message: error.to_string(),
                })?;
            inputs.push(ActionInput { path, digest });
        }
    }
    inputs.sort_by(|a, b| a.path.cmp(&b.path));
    inputs.dedup();
    Ok(inputs)
}

/// The variables a `.env` file sets, read as `dotenvy` reads simple lines.
fn parse_dotenv(text: &str) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default(),
            _ => value.split(" #").next().unwrap_or_default().trim_end(),
        };
        // The first line naming a variable wins.
        variables
            .entry(name.trim().to_owned())
            .or_insert_with(|| value.to_owned());
    }
    variables
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve the inputs of a package at `root/app` with `environment` set.
    fn resolve(
        root: &Path,
        environment: &[(&str, &str)],
    ) -> Result<Vec<ActionInput>, BypassReason> {
        offline_inputs(&root.join("app"), root, |name| {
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

    #[test]
    fn reads_simple_dotenv_lines() {
        let variables = parse_dotenv(
            "# comment\nexport A=1\nB = \"two # words\" # note\nC='x'\nD=y # note\nA=2\nbroken\n",
        );
        let value = |name: &str| variables.get(name).map(String::as_str);
        assert_eq!(value("A"), Some("1"));
        assert_eq!(value("B"), Some("two # words"));
        assert_eq!(value("C"), Some("x"));
        assert_eq!(value("D"), Some("y"));
        assert_eq!(value("broken"), None);
    }

    #[test]
    fn query_macros_are_found_by_name() {
        for source in [
            "sqlx::query!(\"SELECT 1\")",
            "query_as!(User, \"\")",
            "sqlx::query_file_scalar_unchecked ! (\"a.sql\")",
        ] {
            assert!(names_query_macro(source), "{source}");
        }
        for source in ["sqlx::query(\"SELECT 1\")", "query_as::<_, User>(sql)", ""] {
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
