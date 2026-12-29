//! Key the files a proc macro reads from the package that uses it.
//!
//! A macro can open any file while it expands. Stable Rust gives it no way to
//! say so, and rustc's dep-info does not list the file. In one checkout Cargo
//! has the same blind spot, but a new checkout compiles the crate at least
//! once. A key built from dep-info alone would instead restore what another
//! checkout's files expanded to.
//!
//! A macro that looks for files in the package using it has to ask Cargo where
//! that package is, through `CARGO_MANIFEST_DIR`, and the variable's name is
//! then in the macro's library. A crate that can call such a macro is keyed on
//! the files of its package. Every other crate keeps its key, so derives such
//! as `serde_derive` cost nothing.
//!
//! A macro usually arrives through a library that exports it again, as `sqlx`
//! does for `sqlx_macros`. rustc is not told, so the compilation of such a
//! library leaves a marker beside its outputs for the crates that name it.

use crate::package_files::Listing;
use crate::session;
use jdx_err::Result;
use mbx_cache_core::{CacheDigest, canonical_json};
use mbx_cache_rustc::{ActionInput, BypassReason, RustcInvocation, RustcOutputs};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

/// What a macro's library holds when it can find the package that uses it.
const PACKAGE_VARIABLE: &[u8] = b"CARGO_MANIFEST_DIR";
/// Macros that take the variable's name from their caller's source instead.
const NAMED_READERS: &[&str] = &["include_dir_macros"];
/// Beside a library: whether crates that name it can call such a macro.
const EXPORTS: &str = "mbx-macros";
/// Beside a crate's outputs: its key covers its package's files.
const READS: &str = "mbx-package-files";
/// What the key calls the package's files. No file has this name.
const INPUT: &str = ".mbx-package-files";

/// Leave the markers that later compilations and exports look for.
///
/// This runs before the compiler, because Cargo starts a dependent as soon as
/// the metadata is written. A marker that cannot be written is not an error:
/// the build works without it.
pub(crate) fn mark(
    invocation: &RustcInvocation,
    arguments: &[OsString],
    outputs: &RustcOutputs,
    working_dir: &Path,
) {
    let readers = reading_externs(invocation, working_dir);
    let source = working_dir.join(invocation.source());
    let exports = !readers.is_empty()
        && source
            .parent()
            .is_some_and(|directory| exports_any(directory, &readers));
    if let Some(library) = outputs.files.iter().find(|path| {
        path.extension()
            .is_some_and(|extension| extension == "rlib" || extension == "rmeta")
    }) {
        set_marker(&library.with_extension(EXPORTS), exports);
    }
    if let (Some(unit), _) = crate::unit_graph::rustc_unit(arguments, None) {
        set_marker(
            &outputs.directory.join(format!("mbx-{unit}.{READS}")),
            !readers.is_empty(),
        );
    }
}

fn set_marker(path: &Path, present: bool) {
    let result = if present {
        crate::util::write_advisory(path, b"")
    } else {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    };
    if let Err(error) = result {
        session::report_shim_debug(&format!("could not record macro file reads: {error:#}"));
    }
}

/// The unit whose crate is keyed on its package's files, if `path` marks one.
pub(crate) fn marked_unit(path: &Path) -> Option<&str> {
    if path.extension()? != READS {
        return None;
    }
    path.file_stem()?.to_str()?.strip_prefix("mbx-")
}

/// The files of the package being compiled, for a crate that can call a macro
/// that reads them.
///
/// A package from a registry or a Git dependency is left out: its files do not
/// change under its version.
pub(crate) fn package_input(
    invocation: &RustcInvocation,
    working_dir: &Path,
) -> Result<Option<ActionInput>, BypassReason> {
    // One compilation builds its key several times.
    static APPLIES: OnceLock<Option<PathBuf>> = OnceLock::new();
    let package = APPLIES.get_or_init(|| {
        let package = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
        (!crate::sqlx::is_published(&package)
            && !reading_externs(invocation, working_dir).is_empty())
        .then_some(package)
    });
    let Some(package) = package else {
        return Ok(None);
    };
    let workspace = std::env::var_os(session::WORKSPACE_ROOT_ENV).map(PathBuf::from);
    let unreadable = |error: jdx_err::Report| BypassReason::InputRead {
        path: package.clone(),
        message: format!("{error:#}"),
    };
    let excluded = excluded(package).map_err(unreadable)?;
    let digest = package_digest(package, workspace.as_deref(), &excluded).map_err(unreadable)?;
    // The last of the keys is built after rustc has run. When a file changed in
    // between, the macro may have read either version, so the result goes under
    // a key no other compilation has. The outputs stay: most such files, a
    // README for one, have nothing to do with the macro.
    static FIRST: OnceLock<CacheDigest> = OnceLock::new();
    let first = FIRST.get_or_init(|| digest.clone());
    let digest = if *first == digest {
        digest
    } else {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
        CacheDigest::blake3(format!("changed {} {now}", std::process::id()).as_bytes())
    };
    Ok(Some(ActionInput {
        path: package.join(INPUT),
        digest,
    }))
}

/// The names of the dependencies through which this crate can call a macro
/// that finds its package.
fn reading_externs(invocation: &RustcInvocation, working_dir: &Path) -> BTreeSet<String> {
    invocation
        .externs()
        .filter(|(_, path)| {
            let path = working_dir.join(path);
            if path
                .extension()
                .is_some_and(|extension| extension == std::env::consts::DLL_EXTENSION)
            {
                library_finds_package(&path)
            } else {
                path.with_extension(EXPORTS).is_file()
            }
        })
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// Whether a macro's library names [`PACKAGE_VARIABLE`]. The answer is kept
/// beside it, since every dependent asks and a library can be tens of megabytes.
fn library_finds_package(library: &Path) -> bool {
    let named = library
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.strip_prefix("lib").unwrap_or(stem))
        .map(|stem| stem.rsplit_once('-').map_or(stem, |(name, _)| name))
        .is_some_and(|name| NAMED_READERS.contains(&name));
    if named {
        return true;
    }
    let stamp = || {
        let metadata = std::fs::metadata(library).ok()?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(format!("{} {}", metadata.len(), modified.as_nanos()))
    };
    let before = stamp();
    let answer = library.with_extension(EXPORTS);
    if let Some(before) = &before
        && let Ok(kept) = std::fs::read_to_string(&answer)
        && let Some((of, finds)) = kept.rsplit_once(' ')
        && of == before
    {
        return finds == "true";
    }
    let Ok(bytes) = std::fs::read(library) else {
        // rustc cannot read it either, and says so.
        return false;
    };
    let finds = memchr::memmem::find(&bytes, PACKAGE_VARIABLE).is_some();
    if let Some(before) = before
        && stamp().as_ref() == Some(&before)
        && let Err(error) =
            crate::util::write_advisory(&answer, format!("{before} {finds}").as_bytes())
    {
        session::report_shim_debug(&format!("could not record macro file reads: {error:#}"));
    }
    finds
}

/// Whether a source below `directory` exports one of the crates in `names`.
/// Anything that cannot be read counts as an export.
fn exports_any(directory: &Path, names: &BTreeSet<String>) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return true;
    };
    entries.into_iter().any(|entry| {
        let Ok(entry) = entry else { return true };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                let name = entry.file_name();
                name != "target" && name != ".git" && exports_any(&path, names)
            }
            Ok(_) if path.extension().is_some_and(|extension| extension == "rs") => {
                std::fs::read(&path).map_or(true, |text| {
                    source_exports(&String::from_utf8_lossy(&text), names)
                })
            }
            Ok(_) => false,
            Err(_) => true,
        }
    })
}

/// Whether `source` has a `pub use` or `pub extern crate` item that mentions
/// one of `names`, or gives one another name it could be exported under.
///
/// The text is not parsed, so a comment can match. That only costs sharing.
fn source_exports(source: &str, names: &BTreeSet<String>) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    ["use", "extern"].into_iter().any(|keyword| {
        source.match_indices(keyword).any(|(at, _)| {
            let before = &source[..at];
            let item = &source[at + keyword.len()..];
            if before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                || !item.starts_with(char::is_whitespace)
            {
                return false;
            }
            let item = words(item.split(';').next().unwrap_or(item));
            if !item.iter().any(|word| names.contains(word)) {
                return false;
            }
            let before = before.trim_end();
            // `pub(crate)` and the like also count.
            let visible = before.strip_suffix(')').map_or(before, |inner| {
                inner
                    .rsplit_once('(')
                    .map_or(before, |(outside, _)| outside.trim_end())
            });
            let public = visible
                .strip_suffix("pub")
                .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'));
            let renamed = item
                .windows(2)
                .any(|pair| (names.contains(&pair[0]) || pair[0] == "self") && pair[1] == "as");
            public || renamed
        })
    })
}

/// Directories that hold what builds and tools write, not what a macro reads.
fn excluded(package: &Path) -> Result<Vec<PathBuf>> {
    let mut excluded = crate::build_script::default_package_exclusions(package)?;
    excluded.push(package.join("node_modules"));
    if let Some(cache) = std::env::var_os(session::GC_CACHE_DIR_ENV) {
        excluded.push(PathBuf::from(cache));
    }
    Ok(excluded)
}

/// What the key records for one entry of the package.
#[derive(Default, Serialize)]
struct Entry {
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<CacheDigest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

/// Digest the names and contents of a package's files, leaving out nested
/// packages, version-control metadata and tagged cache directories.
fn package_digest(
    package: &Path,
    workspace: Option<&Path>,
    excluded: &[PathBuf],
) -> Result<CacheDigest> {
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut contents = BTreeMap::<String, PathBuf>::new();
    let real_package = std::fs::canonicalize(package)?;
    let workspace = workspace.and_then(|root| std::fs::canonicalize(root).ok());
    let mut visited = BTreeSet::new();
    let mut pending = vec![(String::new(), package.to_path_buf())];
    while let Some((prefix, root)) = pending.pop() {
        for relative in Listing::read(&root, excluded).files() {
            let path = root.join(relative);
            let name = format!("{prefix}{}", relative.to_string_lossy().replace('\\', "/"));
            let mut entry = Entry::default();
            if let Ok(link) = std::fs::read_link(&path) {
                entry.link = Some(link.to_string_lossy().replace('\\', "/"));
                // A linked directory is read when it is elsewhere in the
                // workspace. Inside the package it is listed already, and
                // outside the workspace it can be a whole file system.
                if path.is_dir()
                    && let Ok(real) = std::fs::canonicalize(&path)
                    && !real.starts_with(&real_package)
                    && workspace.as_ref().is_some_and(|root| {
                        real.starts_with(root) && !real_package.starts_with(&real)
                    })
                    && visited.insert(real.clone())
                {
                    pending.push((format!("{name}/"), real));
                }
            }
            // Sockets and pipes are keyed by name: reading one can block.
            if path.is_file() {
                contents.insert(name.clone(), path);
            }
            entries.insert(name, entry);
        }
    }
    let digests = crate::build_script::compilation_file_digests(
        contents.values().cloned().collect(),
        session::file_digest_cache(),
    )?;
    for (name, path) in &contents {
        if let Some(entry) = entries.get_mut(name) {
            entry.digest = digests.get(path).cloned();
        }
    }
    Ok(CacheDigest::blake3(&canonical_json(&entries)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exports(source: &str) -> bool {
        source_exports(source, &BTreeSet::from(["reader_macros".to_owned()]))
    }

    #[test]
    fn exported_macro_crates_are_found() {
        for source in [
            "pub use reader_macros::label;",
            "pub use reader_macros;",
            "pub use ::reader_macros::{label, other};",
            "#[doc(hidden)]\npub mod private {\n    pub use reader_macros::*;\n}",
            "pub use {\n    other::x,\n    reader_macros::label,\n};",
            "pub(crate) use reader_macros::label;",
            "pub extern crate reader_macros;",
            "extern crate reader_macros as inner;",
            "use reader_macros as inner;",
            "use reader_macros::{self as inner};",
        ] {
            assert!(exports(source), "{source}");
        }
        for source in [
            "use reader_macros::label;",
            "#[macro_use]\nextern crate reader_macros;",
            "pub use reader::label;",
            "pub use reader_macros_two::label;",
            "pub fn label() -> &'static str { reader_macros::label!() }",
            "pub use other::x;\nuse reader_macros::label;",
        ] {
            assert!(!exports(source), "{source}");
        }
    }

    #[test]
    fn a_library_that_names_the_variable_finds_its_package() {
        let directory = tempfile::tempdir().unwrap();
        let library = directory.path().join(format!(
            "libreader-0123456789abcdef.{}",
            std::env::consts::DLL_EXTENSION
        ));
        std::fs::write(&library, b"\0serde\0").unwrap();
        assert!(!library_finds_package(&library));
        assert!(!library_finds_package(&library));
        // Built again in place: the kept answer is for another library.
        std::fs::write(&library, b"\0..CARGO_MANIFEST_DIRlocales\0").unwrap();
        assert!(library_finds_package(&library));
        assert!(library_finds_package(&library));

        let named = library.with_file_name(format!(
            "libinclude_dir_macros-0123456789abcdef.{}",
            std::env::consts::DLL_EXTENSION
        ));
        std::fs::write(&named, b"").unwrap();
        assert!(library_finds_package(&named));
    }

    #[test]
    fn a_package_is_keyed_by_the_files_it_owns() {
        let workspace = tempfile::tempdir().unwrap();
        let package = workspace.path().join("app");
        let write = |path: &str, contents: &str| {
            let path = package.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        let digest = || {
            package_digest(
                &package,
                Some(workspace.path()),
                &[package.join("target"), package.join("node_modules")],
            )
            .unwrap()
        };
        write("locales/en.txt", "one");
        let first = digest();
        assert_eq!(digest(), first);
        // Not the package's own files.
        write("target/debug/app", "x");
        write("node_modules/a/index.js", "x");
        write(".git/HEAD", "x");
        write("nested/Cargo.toml", "x");
        write("nested/src/lib.rs", "x");
        write("cache/CACHEDIR.TAG", "x");
        assert_eq!(digest(), first);

        write("locales/ko.txt", "two");
        let added = digest();
        assert_ne!(added, first);
        write("locales/en.txt", "ONE");
        assert_ne!(digest(), added);
    }

    #[cfg(unix)]
    #[test]
    fn linked_directories_are_read_within_the_workspace() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let package = workspace.path().join("app");
        let shared = workspace.path().join("locales");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("en.txt"), "one").unwrap();
        symlink("../locales", package.join("locales")).unwrap();
        symlink(".", package.join("itself")).unwrap();
        symlink("..", package.join("above")).unwrap();
        symlink("missing", package.join("dangling")).unwrap();
        symlink(outside.path(), package.join("outside")).unwrap();
        let digest = || package_digest(&package, Some(workspace.path()), &[]).unwrap();
        let first = digest();
        std::fs::write(outside.path().join("file"), "x").unwrap();
        assert_eq!(digest(), first);
        std::fs::write(shared.join("en.txt"), "two").unwrap();
        assert_ne!(digest(), first);
    }
}
