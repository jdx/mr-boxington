//! The paths Cargo gives a compilation that a proc macro can embed unseen.
//!
//! For an integration test or benchmark, Cargo names the package's test directory
//! and each of its programs in the environment, as absolute paths in this checkout's
//! target directory. rustc records the ones the crate reads through `env!`. A
//! proc macro on a stable toolchain can only read them with `std::env::var`,
//! which nothing records, and can put the path into the test it generates. A
//! key without the path restores that test in another checkout, where it runs
//! the first checkout's programs and writes to its directory.
//!
//! Every test compilation is given these variables and few use them, so keying
//! them all would stop tests being shared between checkouts. An unoptimized
//! program is searched for the paths instead, and those found are added to its
//! dep-info as if the crate had read them. An optimizer may split a path
//! between instructions, where a search would miss it, so an optimized test is
//! keyed by all of them.
//!
//! Every target of a package is given `CARGO_MANIFEST_DIR` too, and a macro that
//! embeds assets commonly puts it into the code it generates. A package outside
//! the workspace has the same directory in every checkout, so only a workspace
//! member's outputs are searched for it. rustc writes the directory itself, in
//! debug information and as the names of the crate's sources in its metadata,
//! and neither counts. An optimized output is searched as well, though a path
//! may be missed there: keying every one would end sharing for release builds.
//!
//! A path the macro changes, such as by taking its parent, is not found.

use jdx_err::{Context, Result};
use mbx_cache_rustc::{RustcDepInfo, RustcInvocation, environment_record_line};
use object::{Object, ObjectSection, SectionKind};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The key entry every such compilation carries. Results stored before mbx
/// looked for the paths may hold another checkout's, so they must not answer
/// for one stored since. No variable has `=` in its name, so this cannot
/// collide with one a crate reads.
pub(crate) const KEY: &str = "mbx=embedded-paths";

/// Set for integration tests and benchmarks and for no other target.
const DIRECTORY: &str = "CARGO_TARGET_TMPDIR";

/// Followed by the name of a program the package builds.
const PROGRAM_PREFIX: &str = "CARGO_BIN_EXE_";

/// The package's own directory.
const MANIFEST_DIRECTORY: &str = "CARGO_MANIFEST_DIR";

/// The path variables Cargo set for this compilation, or `None` when it does
/// not link an integration test or benchmark.
pub(crate) fn variables(
    invocation: &RustcInvocation,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<BTreeMap<String, String>> {
    if !invocation.links_program() {
        return None;
    }
    // A value that is not UTF-8 cannot be read with `std::env::var`, nor
    // written into generated source.
    let variables: BTreeMap<String, String> = environment
        .into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, value)| {
            !value.is_empty() && (name == DIRECTORY || name.starts_with(PROGRAM_PREFIX))
        })
        .collect();
    variables.contains_key(DIRECTORY).then_some(variables)
}

/// What the key holds before the test is compiled.
pub(crate) fn key_entries(
    invocation: &RustcInvocation,
    member: bool,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> BTreeMap<String, Option<String>> {
    let variables = variables(invocation, environment);
    if !member && variables.is_none() {
        return BTreeMap::new();
    }
    let mut entries = BTreeMap::from([(KEY.to_string(), Some("1".to_string()))]);
    let variables = variables.unwrap_or_default();
    if invocation.is_optimized() {
        entries.extend(
            variables
                .into_iter()
                .map(|(name, value)| (name, Some(value))),
        );
    }
    entries
}

/// Record in `dep_info` each path variable whose value is in one of `outputs`,
/// the files just compiled, unless rustc already recorded it. `member` says
/// that the package belongs to the workspace.
pub(crate) fn record_embedded(
    invocation: &RustcInvocation,
    member: bool,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
    outputs: impl IntoIterator<Item = PathBuf>,
    dep_info: &Path,
) -> Result<()> {
    let environment: Vec<_> = environment.into_iter().collect();
    let mut manifest = environment
        .iter()
        .find(|(name, _)| member && name == MANIFEST_DIRECTORY)
        .and_then(|(_, value)| value.to_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    // The key already holds an optimized test's paths.
    let mut missing = if invocation.is_optimized() {
        BTreeMap::new()
    } else {
        variables(invocation, environment).unwrap_or_default()
    };
    if manifest.is_none() && missing.is_empty() {
        return Ok(());
    }
    let recorded = RustcDepInfo::read(dep_info)?;
    missing.retain(|name, _| !recorded.environment.contains_key(name));
    manifest.take_if(|_| recorded.environment.contains_key(MANIFEST_DIRECTORY));
    let mut records = String::new();
    for output in outputs {
        if missing.is_empty() && manifest.is_none() {
            break;
        }
        let contents = std::fs::read(&output)
            .wrap_err_with(|| format!("could not read {}", output.display()))?;
        missing.retain(|name, value| {
            let found = memchr::memmem::find(&contents, value.as_bytes()).is_some();
            if found {
                records.push_str(&environment_record_line(name, value));
            }
            !found
        });
        if let Some(directory) = manifest
            .take_if(|directory| embeds_directory(&output, &contents, directory, &recorded.files))
        {
            records.push_str(&environment_record_line(MANIFEST_DIRECTORY, &directory));
        }
    }
    if records.is_empty() {
        return Ok(());
    }
    let mut contents = std::fs::read_to_string(dep_info)?;
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str(&records);
    std::fs::write(dep_info, contents)
        .wrap_err_with(|| format!("could not write {}", dep_info.display()))
}

/// Whether the crate itself put `directory` into this output.
fn embeds_directory(output: &Path, contents: &[u8], directory: &str, sources: &[PathBuf]) -> bool {
    // Most outputs do not name it at all, and parsing them costs more.
    let finder = memchr::memmem::Finder::new(directory);
    if finder.find(contents).is_none() {
        return false;
    }
    match output.extension().and_then(|extension| extension.to_str()) {
        Some("rmeta") => metadata_names(contents, &finder, sources),
        Some("rlib") => {
            let Ok(archive) = object::read::archive::ArchiveFile::parse(contents) else {
                return true;
            };
            archive.members().any(|member| {
                let Ok(member) = member else { return true };
                let Ok(data) = member.data(contents) else {
                    return true;
                };
                if finder.find(data).is_none() {
                    return false;
                }
                if member.name() == b"lib.rmeta" {
                    return metadata_names(data, &finder, sources);
                }
                // A member can start at an offset the parser cannot read from.
                let copy = data.to_vec();
                loads(&copy, &finder)
            })
        }
        _ => loads(contents, &finder),
    }
}

/// Whether a program or object holds the path where running code can read it,
/// rather than in debug information. One that cannot be parsed is taken to.
fn loads(contents: &[u8], finder: &memchr::memmem::Finder<'_>) -> bool {
    let Ok(file) = object::File::parse(contents) else {
        return true;
    };
    file.sections()
        .filter(|section| {
            !matches!(
                section.kind(),
                SectionKind::Debug
                    | SectionKind::DebugString
                    | SectionKind::Metadata
                    | SectionKind::Other
                    | SectionKind::OtherString
            )
        })
        .any(|section| {
            section
                .data()
                .map_or(true, |data| finder.find(data).is_some())
        })
}

/// Whether crate metadata holds a path under the directory that is not the
/// name of one of the crate's sources. The directory alone does not count:
/// it is also the directory rustc ran in when the package is the workspace
/// root.
fn metadata_names(
    contents: &[u8],
    finder: &memchr::memmem::Finder<'_>,
    sources: &[PathBuf],
) -> bool {
    finder.find_iter(contents).any(|start| {
        let rest = &contents[start + finder.needle().len()..];
        let Some((b'/' | b'\\', rest)) = rest.split_first() else {
            return false;
        };
        // Dep-info names a source relative to the directory rustc ran in, which
        // holds the package or is it.
        !sources.iter().any(|source| {
            let mut suffix = source.as_path();
            loop {
                if !suffix.as_os_str().is_empty()
                    && rest.starts_with(suffix.as_os_str().as_encoded_bytes())
                {
                    return true;
                }
                let mut components = suffix.components();
                if components.next().is_none() || components.as_path().as_os_str().is_empty() {
                    return false;
                }
                suffix = components.as_path();
            }
        })
    })
}

#[cfg(test)]
#[path = "embedded_paths_tests.rs"]
mod tests;
