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
use jdx_err::{Result, bail};
use mbx_cache_core::{CacheDigest, FileIdentity, canonical_json};
use mbx_cache_rustc::{ActionInput, BypassReason, RustcInvocation};
use proc_macro2::{TokenStream, TokenTree};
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
/// Beside a macro's library: the kept answer of [`library_finds_package`].
const SCANNED: &str = "mbx-macro-scan";
/// Beside a crate's outputs: its key covers its package's files.
const READS: &str = "mbx-package-files";
/// What the key calls the package's files. No file has this name.
const INPUT: &str = ".mbx-package-files";

/// Leave the markers that later compilations and exports look for.
///
/// This runs before the compiler, because Cargo starts a dependent as soon as
/// the metadata is written, and for every invocation, because Cargo's state
/// for a crate mbx does not cache is exported all the same. A marker that
/// cannot be written is a warning: the build itself works without it.
pub(crate) fn mark(arguments: &[OsString], working_dir: &Path) {
    let out_dir = std::env::var_os("OUT_DIR").map(PathBuf::from);
    mark_with(arguments, working_dir, out_dir.as_deref());
}

fn mark_with(arguments: &[OsString], working_dir: &Path, out_dir: Option<&Path>) {
    let Some(outputs) = crate::rustc::flag_value(arguments, "--out-dir") else {
        return;
    };
    let outputs = working_dir.join(outputs);
    let readers = reading_externs(extern_arguments(arguments), working_dir);
    if let Some(name) = session::crate_name_argument(arguments) {
        let suffix = crate::unit_graph::codegen_options(arguments)
            .filter_map(|option| option.split_once('='))
            .filter(|(name, _)| {
                crate::unit_graph::codegen_option_name(name).as_ref() == "extra-filename"
            })
            .last()
            .map_or("", |(_, value)| value);
        let exports = !readers.is_empty()
            && source_directory(arguments, working_dir).is_none_or(|sources| {
                // Generated sources can hold the export as well.
                [Some(sources.as_path()), out_dir]
                    .into_iter()
                    .flatten()
                    .any(|directory| exports_any(directory, &readers))
            });
        set_marker(
            &export_marker(&outputs.join(format!("lib{name}{suffix}.rlib"))),
            exports,
        );
    }
    if let (Some(unit), _) = crate::unit_graph::rustc_unit(arguments, None) {
        set_marker(
            &outputs.join(format!("mbx-{unit}.{READS}")),
            !readers.is_empty(),
        );
    }
}

/// The `--extern name=path` arguments of an invocation that is not parsed yet.
fn extern_arguments(arguments: &[OsString]) -> impl Iterator<Item = (&str, &Path)> {
    let mut arguments = arguments.iter().filter_map(|argument| argument.to_str());
    std::iter::from_fn(move || {
        loop {
            let value = match arguments.next()? {
                "--extern" => arguments.next()?,
                argument => match argument.strip_prefix("--extern=") {
                    Some(value) => value,
                    None => continue,
                },
            };
            if let Some((name, path)) = value.split_once('=') {
                // Options such as `priv,noprelude` come before the name.
                let name = name.rsplit(':').next().unwrap_or(name);
                return Some((name, Path::new(path)));
            }
        }
    })
}

/// The directory of the crate's root source file, or `None` when no argument
/// has the extension of one. Cargo accepts a root by any name, and that crate
/// then counts as exporting what it can call.
fn source_directory(arguments: &[OsString], working_dir: &Path) -> Option<PathBuf> {
    let source = arguments.iter().map(Path::new).find(|argument| {
        argument
            .extension()
            .is_some_and(|extension| extension == "rs")
            && !argument.to_string_lossy().starts_with('-')
    })?;
    Some(working_dir.join(source).parent()?.to_path_buf())
}

/// Where the export marker of a library is, whichever of its files a
/// dependent is given. A Windows DLL has no `lib` prefix, so one that starts
/// with it is of a crate whose own name does.
fn export_marker(library: &Path) -> PathBuf {
    let stem = library.file_stem().unwrap_or_default().to_string_lossy();
    let prefix = if library
        .extension()
        .is_some_and(|extension| extension == std::env::consts::DLL_EXTENSION)
    {
        std::env::consts::DLL_PREFIX
    } else {
        "lib"
    };
    let stem = stem.strip_prefix(prefix).unwrap_or(&stem);
    library.with_file_name(format!("lib{stem}.{EXPORTS}"))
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
        // Without it another checkout's result can be restored, so say so.
        session::report_shim_warning(&format!(
            "a crate that uses this one may be restored with another checkout's files: {error:#}"
        ));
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
            && !reading_externs(invocation.externs(), working_dir).is_empty())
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
    let found = package_digest(package, workspace.as_deref(), &excluded).map_err(unreadable)?;
    // The last of the keys is built after rustc has run. When a file was
    // written in between, even with what it held before, the macro may have
    // read something else, so the result goes under a key no other compilation
    // has. The outputs stay: most such files, a README for one, have nothing
    // to do with the macro.
    static FIRST: OnceLock<PackageDigest> = OnceLock::new();
    let digest = if *FIRST.get_or_init(|| found.clone()) == found {
        found.digest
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
fn reading_externs<'a>(
    externs: impl Iterator<Item = (&'a str, &'a Path)>,
    working_dir: &Path,
) -> BTreeSet<String> {
    externs
        .filter(|(_, path)| {
            let path = working_dir.join(path);
            // A `dylib` can export a macro too, without holding its code.
            export_marker(&path).is_file()
                || path
                    .extension()
                    .is_some_and(|extension| extension == std::env::consts::DLL_EXTENSION)
                    && library_finds_package(&path)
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
    let answer = library.with_extension(SCANNED);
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
/// one of `names`, or gives one another name it could be exported under. A
/// source that loads one from outside the crate's directory counts as well,
/// since that one is not searched.
fn source_exports(source: &str, names: &BTreeSet<String>) -> bool {
    let candidate = names.iter().any(|name| source.contains(name.as_str()))
        || source.contains("include")
        || source.contains("path");
    // A source that cannot be read as tokens counts as an export.
    candidate
        && source
            .parse::<TokenStream>()
            .map_or(true, |tokens| tokens_export(tokens, names, false))
}

/// Whether the path given to `include!` or `#[path]` can lead out of the
/// directories that are searched, or to a file that is not read there. `OUT_DIR`
/// is one of those directories. An absolute path, another variable and a macro's
/// own parameter can name any file.
fn leads_outside(path: &str) -> bool {
    if path.contains("..") || !path.contains(".rs\"") {
        return true;
    }
    if path.contains("\"OUT_DIR\"") {
        return false;
    }
    let literal = path.split('"').nth(1).unwrap_or_default().as_bytes();
    path.contains("env")
        || path.contains('$')
        || matches!(literal, [b'/' | b'\\', ..] | [_, b':', ..])
}

/// `argument` says that the tokens were given to a macro, which can export a
/// crate or an item it is handed: any mention there counts except a call.
fn tokens_export(tokens: TokenStream, names: &BTreeSet<String>, argument: bool) -> bool {
    let tokens = tokens.into_iter().collect::<Vec<_>>();
    let ident = |at: usize, text: &str| matches!(tokens.get(at), Some(TokenTree::Ident(found)) if found == text);
    let punct = |at: usize, text: char| matches!(tokens.get(at), Some(TokenTree::Punct(found)) if found.as_char() == text);
    let outside = |at: usize| {
        tokens
            .get(at)
            .is_some_and(|token| leads_outside(&token.to_string()))
    };
    (0..tokens.len()).any(|at| {
        match &tokens[at] {
            TokenTree::Group(group) => {
                let given =
                    at > 1 && punct(at - 1, '!') && matches!(&tokens[at - 2], TokenTree::Ident(_));
                let attribute = at > 0
                    && (punct(at - 1, '#') || at > 1 && punct(at - 1, '!') && punct(at - 2, '#'));
                return tokens_export(group.stream(), names, argument || given)
                    || attribute && attribute_exports(group.stream(), names);
            }
            TokenTree::Ident(name) if argument && names.contains(&plain(name)) => {
                let mut end = at + 1;
                while punct(end, ':') && punct(end + 1, ':') {
                    end += 3;
                }
                if !punct(end, '!') {
                    return true;
                }
            }
            _ => {}
        }
        // The attribute, and not an assignment to a variable of that name.
        let attribute = ident(at, "path")
            && punct(at + 1, '=')
            && matches!(tokens.get(at + 2), Some(TokenTree::Literal(_)))
            && (at + 3 == tokens.len() || punct(at + 3, ','));
        if ident(at, "include") && punct(at + 1, '!') || attribute {
            return outside(at + 2);
        }
        if !ident(at, "use") && !ident(at, "extern") {
            return false;
        }
        let mut item = Vec::new();
        let end = (at..tokens.len())
            .find(|at| punct(*at, ';'))
            .unwrap_or(tokens.len());
        idents(tokens[at + 1..end].iter().cloned(), &mut item);
        if !item.iter().any(|word| names.contains(word)) {
            return false;
        }
        // `pub`, `pub(crate)`, or the `$vis` of a macro.
        let public = at > 0
            && (ident(at - 1, "pub")
                || at > 1
                    && (ident(at - 2, "pub") && matches!(tokens[at - 1], TokenTree::Group(_))
                        || punct(at - 2, '$')));
        public
            || item
                .windows(2)
                .any(|pair| (names.contains(&pair[0]) || pair[0] == "self") && pair[1] == "as")
    })
}

/// Whether an attribute gives its macro one of `names`. Naming a macro as the
/// attribute, or in a `derive`, only calls it.
fn attribute_exports(attribute: TokenStream, names: &BTreeSet<String>) -> bool {
    let mut macro_name = None;
    attribute.into_iter().any(|token| match token {
        TokenTree::Ident(name) => {
            macro_name = Some(plain(&name));
            false
        }
        TokenTree::Group(group) => match macro_name.as_deref() {
            Some("derive") => false,
            Some("cfg_attr") => attribute_exports(group.stream(), names),
            _ => tokens_export(group.stream(), names, true),
        },
        _ => false,
    })
}

/// An identifier as `--extern` has it, without the mark of a raw one.
fn plain(ident: &proc_macro2::Ident) -> String {
    ident.to_string().trim_start_matches("r#").to_owned()
}

/// The identifiers among `tokens`, those inside groups included.
fn idents(tokens: impl IntoIterator<Item = TokenTree>, found: &mut Vec<String>) {
    for token in tokens {
        match token {
            TokenTree::Ident(ident) => {
                found.push(plain(&ident));
            }
            TokenTree::Group(group) => idents(group.stream(), found),
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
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

/// A package's files, and how they looked when they were read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PackageDigest {
    digest: CacheDigest,
    listings: Vec<Listing>,
    /// Of the files that were read. These follow links and hold the change
    /// time on Windows too, which a listing has only on Unix.
    files: Vec<Option<FileIdentity>>,
}

/// Digest the names and contents of a package's files, leaving out nested
/// packages, version-control metadata and tagged cache directories.
fn package_digest(
    package: &Path,
    workspace: Option<&Path>,
    excluded: &[PathBuf],
) -> Result<PackageDigest> {
    let mut listings = Vec::new();
    let mut entries = BTreeMap::<String, Entry>::new();
    let mut contents = BTreeMap::<String, PathBuf>::new();
    let real_package = std::fs::canonicalize(package)?;
    let workspace = workspace.and_then(|root| std::fs::canonicalize(root).ok());
    let mut visited = BTreeSet::new();
    let mut pending = vec![(String::new(), package.to_path_buf())];
    while let Some((prefix, root)) = pending.pop() {
        let listing = Listing::read(&root, excluded);
        // A macro that knows a file's name can still read it.
        if let Some(directory) = listing.unlisted() {
            bail!("{} cannot be listed", root.join(directory).display());
        }
        for relative in listing.files() {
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
        listings.push(listing);
    }
    // Before the contents, so that a write during the reads shows later.
    let files = contents
        .values()
        .map(|path| FileIdentity::describe(path, &std::fs::metadata(path).ok()?))
        .collect();
    let digests = crate::build_script::compilation_file_digests(
        contents.values().cloned().collect(),
        session::file_digest_cache(),
    )?;
    for (name, path) in &contents {
        if let Some(entry) = entries.get_mut(name) {
            entry.digest = digests.get(path).cloned();
        }
    }
    Ok(PackageDigest {
        digest: CacheDigest::blake3(&canonical_json(&entries)?),
        listings,
        files,
    })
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
            "pub use{reader_macros::label};",
            "pub /* a */ use/* b */reader_macros::label;",
            "macro_rules! m { ($vis:vis) => { $vis use reader_macros::label; } }",
            "#[path = \"../exports.rs\"]\nmod exports;\npub use exports::*;",
            "include!(\"../exports.rs\");",
            "#[path = \"/tmp/exports.rs\"]\nmod exports;",
            "#[path = r\"C:\\src\\exports.rs\"]\nmod exports;",
            "include!(concat!(\"/tmp\", \"/exports.rs\"));",
            "include!(env!(\"EXPORTS\"));",
            "include!(\"exports.inc\");",
            "#[cfg_attr(unix, path = \"/tmp/exports.rs\")]\nmod exports;",
            "macro_rules! m { ($file:expr) => { include!($file); } }",
            "macro_rules! m { ($r:ident) => { pub use $r::label; } }\nm!(reader_macros);",
            "mod inner { m! { a, [reader_macros::label] } }",
            "m!(r#reader_macros);",
            "#[reexport(reader_macros::label)]\nmod labels {}",
            "#[cfg_attr(unix, tools::reexport(reader_macros))]\nmod labels {}",
            "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/exports.rs\"));",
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
            "// pub use reader_macros::label;",
            "fn f() { println!(\"{}\", reader_macros::label!(\"a\")) }",
            "#[path = \"unix/label.rs\"]\nmod label;",
            "#[reader_macros::label(\"a\")]\nfn f() {}",
            "#[derive(Debug, reader_macros::Label)]\nstruct A;",
            "#[cfg_attr(unix, derive(reader_macros::Label))]\nstruct A;",
            "fn f() { let path = \"/tmp\"; let path = path; }",
            "include!(concat!(env!(\"OUT_DIR\"), \"/label.rs\"));",
            "pub const DIRECTORY: &str = env!(\"CARGO_MANIFEST_DIR\");\nfn f() { g(0..1) }",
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

    /// The macro's code is in another library, so scanning finds nothing.
    #[test]
    fn a_dynamic_library_is_recognized_by_its_marker() {
        let directory = tempfile::tempdir().unwrap();
        // Windows gives its libraries no prefix to tell the second name by.
        for name in ["facade", "libfacade"] {
            let file = |prefix: &str, extension: &str| {
                directory
                    .path()
                    .join(format!("{prefix}{name}-0123456789abcdef.{extension}"))
            };
            let library = file(
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_EXTENSION,
            );
            std::fs::write(&library, b"").unwrap();
            let readers =
                || reading_externs(std::iter::once((name, library.as_path())), directory.path());
            assert!(readers().is_empty());
            // The scan's own record is not a marker.
            assert!(readers().is_empty());
            let marker = file("lib", EXPORTS);
            assert_eq!(export_marker(&file("lib", "rlib")), marker);
            std::fs::write(marker, b"").unwrap();
            assert_eq!(readers(), BTreeSet::from([name.to_owned()]));
        }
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
            .digest
        };
        write("locales/en.txt", "one");
        let first = digest();
        assert_eq!(digest(), first);
        // Not the package's own files.
        write("target/debug/app", "x");
        write("node_modules/a/index.js", "x");
        // A linked worktree has a file here, which names the checkout.
        write(".git", "gitdir: /elsewhere/.git/worktrees/app");
        write("vendored/.git/HEAD", "x");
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

    /// Whatever keeps mbx from caching the library, its dependents and an
    /// export have to learn what its macros read.
    #[test]
    fn a_library_is_marked_from_its_arguments() {
        let root = tempfile::tempdir().unwrap();
        let path = |name: &str| root.path().join(name);
        for directory in ["src", "generated", "deps"] {
            std::fs::create_dir(path(directory)).unwrap();
        }
        let library = path("deps").join(format!(
            "libreader_macros-0123456789abcdef.{}",
            std::env::consts::DLL_EXTENSION
        ));
        std::fs::write(&library, b"CARGO_MANIFEST_DIR").unwrap();
        std::fs::write(
            path("src/lib.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/exports.rs\"));",
        )
        .unwrap();
        std::fs::write(path("generated/exports.rs"), "").unwrap();
        let arguments = [
            "--crate-name",
            "reader",
            "src/lib.rs",
            "-Cextra-filename=-fedcba9876543210",
            "--out-dir=deps",
            "--extern",
            &format!("priv:reader_macros={}", library.display()),
        ]
        .map(OsString::from);
        let exports = path("deps/libreader-fedcba9876543210.mbx-macros");
        let reads = path("deps/mbx-fedcba9876543210.mbx-package-files");
        let mark = || mark_with(&arguments, root.path(), Some(&path("generated")));
        mark();
        assert!(!exports.exists());
        assert_eq!(marked_unit(&reads), Some("fedcba9876543210"));
        assert!(reads.exists());
        for source in ["generated/exports.rs", "src/lib.rs"] {
            let before = std::fs::read(path(source)).unwrap();
            std::fs::write(path(source), "pub use reader_macros::label;").unwrap();
            mark();
            assert!(exports.exists(), "{source}");
            std::fs::write(path(source), before).unwrap();
            mark();
            assert!(!exports.exists(), "{source}");
        }

        let mut unnamed = arguments.clone();
        unnamed[2] = "src/lib".into();
        mark_with(&unnamed, root.path(), None);
        assert!(exports.exists());
    }

    /// The macro may have read what the file held in between.
    #[test]
    fn a_file_written_again_is_noticed_though_its_contents_match() {
        let package = tempfile::tempdir().unwrap();
        let file = package.path().join("en.txt");
        let write = |contents: &str, seconds: u64| {
            std::fs::write(&file, contents).unwrap();
            let time = UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        let read = || package_digest(package.path(), None, &[]).unwrap();
        // The last puts the modification time back as well.
        for restored in [1_002, 1_000] {
            write("one", 1_000);
            let before = read();
            assert_eq!(read(), before);
            // Longer than a tick of the clock that change times come from.
            std::thread::sleep(std::time::Duration::from_millis(50));
            write("two", 1_001);
            write("one", restored);
            let after = read();
            assert_eq!(after.digest, before.digest);
            assert_ne!(after, before, "{restored}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_written_again_is_noticed() {
        let package = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let file = elsewhere.path().join("en.txt");
        std::fs::write(&file, "one").unwrap();
        std::os::unix::fs::symlink(&file, package.path().join("en.txt")).unwrap();
        let read = || package_digest(package.path(), None, &[]).unwrap();
        let before = read();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&file, "one").unwrap();
        let after = read();
        assert_eq!(after.digest, before.digest);
        assert_ne!(after, before);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_has_no_digest() {
        use std::os::unix::fs::PermissionsExt as _;
        let package = tempfile::tempdir().unwrap();
        let locales = package.path().join("locales");
        std::fs::create_dir(&locales).unwrap();
        std::fs::write(locales.join("en.txt"), "one").unwrap();
        let allow = |mode| {
            std::fs::set_permissions(&locales, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o311);
        // The superuser can list it regardless.
        let refused = std::fs::read_dir(&locales).is_err();
        let digest = package_digest(package.path(), None, &[]);
        allow(0o755);
        assert_eq!(digest.is_err(), refused);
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
        let digest = || {
            package_digest(&package, Some(workspace.path()), &[])
                .unwrap()
                .digest
        };
        let first = digest();
        std::fs::write(outside.path().join("file"), "x").unwrap();
        assert_eq!(digest(), first);
        std::fs::write(shared.join("en.txt"), "two").unwrap();
        assert_ne!(digest(), first);
    }
}
