//! Name a proc macro by the compilation that produced it.
//!
//! Every crate that expands a macro lists the proc macro's dynamic library as
//! an input. Two compilations of one proc macro from the same inputs need not
//! write the same bytes: a linker stamps identifiers and timestamps into the
//! image, and a toolchain installed somewhere else leaves its own paths there.
//! A dependent keyed on those bytes misses in every checkout that holds
//! another copy, though nothing that decides the expansion differs.
//!
//! So mbx leaves the compilation's action digest beside each proc macro it
//! builds or restores, and a dependent's key names that instead. This is what
//! a build script's own key already does for the executable it runs.
//!
//! The action alone is not enough. A dependent's own metadata names the crate
//! hash of the macro it was compiled against, and rustc refuses to load it
//! beside a macro with another one (E0463). That hash can differ under one
//! action: it covers source paths, and the standard library's sources when the
//! toolchain has them. So the identity also names the metadata rustc embeds in
//! the library, which holds the crate hash and nothing the linker adds.

use jdx_err::{Context, Result};
use mbx_cache_core::{CacheDigest, canonical_json};
use mbx_cache_rustc::{ActionInput, RustcOutputs};
use object::{Object, ObjectSection};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u8 = 2;
const KIND: &str = "proc-macro";
const SUFFIX: &str = ".mbx-action";
/// Where rustc looks for a dynamic library's crate metadata, in every object
/// format it writes.
pub(crate) const METADATA_SECTION: &str = ".rustc";

/// The record kept beside a proc macro.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    /// The compilation that produced the library.
    action: CacheDigest,
    /// The library's bytes when the record was written. A library rebuilt
    /// without mbx no longer matches and is keyed by its bytes again.
    artifact: CacheDigest,
    /// The crate metadata embedded in the library.
    metadata: CacheDigest,
    version: u8,
}

#[derive(Serialize)]
struct Identity<'a> {
    action: &'a CacheDigest,
    kind: &'static str,
    metadata: &'a CacheDigest,
    version: u8,
}

fn is_dynamic_library(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == std::env::consts::DLL_EXTENSION)
}

fn record_path(library: &Path) -> Option<PathBuf> {
    let mut name = library.file_name()?.to_owned();
    name.push(SUFFIX);
    Some(library.with_file_name(name))
}

/// Remember which compilation produced the proc macro among `outputs`.
pub(crate) fn record(outputs: &RustcOutputs, action: &CacheDigest) -> Result<()> {
    for library in outputs.files.iter().filter(|path| is_dynamic_library(path)) {
        record_library(library, action)?;
    }
    Ok(())
}

fn record_library(library: &Path, action: &CacheDigest) -> Result<()> {
    let Some(path) = record_path(library) else {
        return Ok(());
    };
    let bytes = std::fs::read(library).wrap_err("failed to identify the proc macro")?;
    let metadata =
        metadata_digest(&bytes).wrap_err("failed to read the proc macro's crate metadata")?;
    let record = Record {
        action: action.clone(),
        artifact: CacheDigest::blake3(&bytes),
        metadata,
        version: VERSION,
    };
    crate::util::write_advisory(&path, &canonical_json(&record)?)
}

fn metadata_digest(library: &[u8]) -> Result<CacheDigest> {
    let file = object::File::parse(library)?;
    let section = file
        .section_by_name(METADATA_SECTION)
        .ok_or_else(|| jdx_err::err!("the library has no {METADATA_SECTION} section"))?;
    let metadata = section.data()?;
    if metadata.is_empty() {
        jdx_err::bail!("the library's {METADATA_SECTION} section is empty");
    }
    Ok(CacheDigest::blake3(metadata))
}

/// Replace the byte digest of every recorded proc macro in `inputs` with the
/// identity of its compilation and crate metadata.
///
/// Anything without a record that matches its bytes keeps its byte digest,
/// which is never wrong, only less widely shared.
pub(crate) fn apply(inputs: &mut [ActionInput]) {
    for input in inputs {
        if let Some(identity) = identity(input) {
            input.digest = identity;
        }
    }
}

fn identity(input: &ActionInput) -> Option<CacheDigest> {
    if !is_dynamic_library(&input.path) {
        return None;
    }
    let bytes = std::fs::read(record_path(&input.path)?).ok()?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    if record.version != VERSION
        || record.artifact != input.digest
        || record.action.validate().is_err()
        || record.metadata.validate().is_err()
    {
        return None;
    }
    let identity = canonical_json(&Identity {
        action: &record.action,
        kind: KIND,
        metadata: &record.metadata,
        version: VERSION,
    })
    .ok()?;
    Some(CacheDigest::blake3(&identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A library holding `metadata` where rustc puts it, and `linked` where
    /// only the linker's output differs.
    fn image(metadata: &[u8], linked: &[u8]) -> Vec<u8> {
        use object::write;
        let mut image = write::Object::new(
            object::BinaryFormat::Elf,
            object::Architecture::X86_64,
            object::Endianness::Little,
        );
        for (name, data) in [(METADATA_SECTION, metadata), (".comment", linked)] {
            let section = image.add_section(
                Vec::new(),
                name.as_bytes().to_vec(),
                object::SectionKind::ReadOnlyData,
            );
            image.append_section_data(section, data, 1);
        }
        image.write().unwrap()
    }

    fn library(directory: &Path, bytes: &[u8]) -> ActionInput {
        let path = directory.join(format!("libmacros.{}", std::env::consts::DLL_EXTENSION));
        std::fs::write(&path, bytes).unwrap();
        ActionInput {
            digest: CacheDigest::blake3(bytes),
            path,
        }
    }

    fn keyed(mut input: ActionInput) -> CacheDigest {
        apply(std::slice::from_mut(&mut input));
        input.digest
    }

    #[test]
    fn equivalent_builds_with_different_bytes_share_an_identity() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let action = CacheDigest::blake3(b"one compilation");
        let first = library(first.path(), &image(b"metadata", b"first link"));
        let second = library(second.path(), &image(b"metadata", b"second link"));
        record_library(&first.path, &action).unwrap();
        record_library(&second.path, &action).unwrap();

        assert_ne!(first.digest, second.digest);
        assert_eq!(keyed(first), keyed(second));
    }

    /// rustc rejects a dependent restored beside a macro whose crate hash is
    /// not the one it was compiled against.
    #[test]
    fn one_compilation_with_other_crate_metadata_has_another_identity() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let action = CacheDigest::blake3(b"one compilation");
        let first = library(first.path(), &image(b"one crate hash", b"link"));
        let second = library(second.path(), &image(b"another crate hash", b"link"));
        record_library(&first.path, &action).unwrap();
        record_library(&second.path, &action).unwrap();

        assert_ne!(keyed(first), keyed(second));
    }

    #[test]
    fn a_library_without_crate_metadata_is_keyed_by_its_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let action = CacheDigest::blake3(b"compilation");
        for bytes in [b"not an object".to_vec(), image(b"", b"link")] {
            let input = library(directory.path(), &bytes);
            assert!(record_library(&input.path, &action).is_err());
            assert_eq!(keyed(input.clone()), input.digest);
        }
    }

    #[test]
    fn another_compilation_has_another_identity() {
        let directory = tempfile::tempdir().unwrap();
        let input = library(directory.path(), &image(b"metadata", b"linked"));
        record_library(&input.path, &CacheDigest::blake3(b"before")).unwrap();
        let before = keyed(input.clone());
        record_library(&input.path, &CacheDigest::blake3(b"after")).unwrap();

        assert_ne!(before, keyed(input));
    }

    #[test]
    fn a_library_rebuilt_without_a_record_is_keyed_by_its_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let input = library(directory.path(), &image(b"metadata", b"linked"));
        assert_eq!(keyed(input.clone()), input.digest);

        record_library(&input.path, &CacheDigest::blake3(b"compilation")).unwrap();
        let rebuilt = library(directory.path(), b"rebuilt elsewhere");

        assert_eq!(keyed(rebuilt.clone()), rebuilt.digest);
    }
}
