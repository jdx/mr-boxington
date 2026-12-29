//! Whether a unit's packed state would show an environment value that the rest
//! of its result does not.
//!
//! rustc's state holds what a compilation read through `env!` and
//! `option_env!`, including a value used only while compiling, which no output
//! keeps. rustc's formats cannot safely be rewritten, so such state is not
//! stored. A value the outputs hold reaches a shared cache either way, so its
//! state is kept.
//!
//! Only the unit's own dep-info is consulted. A value that arrives through a
//! dependency's constant is that dependency's to show or not.

use jdx_err::{Context, Result};
use memchr::memmem::Finder;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

const SEARCH_CHUNK: usize = 64 * 1024;

/// The name of a variable whose value the state packed at `packed` holds and
/// none of `outputs` does.
///
/// `environment` is what the compilation's dep-info says it read. Values are
/// looked for as the bytes rustc read, which is how its state and its
/// uncompressed outputs keep a string.
pub(crate) fn unshown_variable<'a, 'o>(
    packed: &Path,
    outputs: impl IntoIterator<Item = &'o Path>,
    environment: &'a BTreeMap<String, Option<String>>,
) -> Result<Option<&'a str>> {
    let mut values: Vec<(&str, &[u8])> = environment
        .iter()
        .filter(|(name, _)| !set_for_every_compilation(name))
        .filter_map(|(name, value)| Some((name.as_str(), value.as_deref()?.as_bytes())))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    if values.is_empty() {
        return Ok(None);
    }
    let state = std::fs::File::open(packed)
        .and_then(zstd::stream::read::Decoder::new)
        .and_then(|state| occurrences(state, &values))
        .wrap_err_with(|| format!("could not search {}", packed.display()))?;
    let mut state = state.into_iter();
    values.retain(|_| state.next() == Some(true));
    for output in outputs {
        if values.is_empty() {
            break;
        }
        let shown = std::fs::File::open(output)
            .and_then(|output| occurrences(output, &values))
            .wrap_err_with(|| format!("could not search {}", output.display()))?;
        let mut shown = shown.into_iter();
        values.retain(|_| shown.next() == Some(false));
    }
    Ok(values.first().map(|(name, _)| *name))
}

/// Whether `name` is one Cargo sets itself. Their values name packages,
/// targets and paths that the state holds in any case, and the outputs need
/// not. The match is by name alone: for a unit Cargo does not set one for, an
/// inherited value goes unchecked.
///
/// Each is named in full. Cargo does not reserve the `CARGO_` prefixes, so a
/// build can inherit a `CARGO_PKG_DEPLOY_TOKEN`, and
/// `CARGO_REGISTRY_TOKEN` is a secret Cargo reads. `CARGO_BIN_EXE_<name>` is
/// left to the search, since its names cannot be listed.
fn set_for_every_compilation(name: &str) -> bool {
    matches!(
        name,
        "CARGO"
            | "CARGO_BIN_NAME"
            | "CARGO_CRATE_NAME"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_LINKS"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_PKG_AUTHORS"
            | "CARGO_PKG_DESCRIPTION"
            | "CARGO_PKG_HOMEPAGE"
            | "CARGO_PKG_LICENSE"
            | "CARGO_PKG_LICENSE_FILE"
            | "CARGO_PKG_NAME"
            | "CARGO_PKG_README"
            | "CARGO_PKG_REPOSITORY"
            | "CARGO_PKG_RUST_VERSION"
            | "CARGO_PKG_VERSION"
            | "CARGO_PKG_VERSION_MAJOR"
            | "CARGO_PKG_VERSION_MINOR"
            | "CARGO_PKG_VERSION_PATCH"
            | "CARGO_PKG_VERSION_PRE"
            | "CARGO_PRIMARY_PACKAGE"
            | "CARGO_RUSTC_CURRENT_DIR"
            | "CARGO_TARGET_TMPDIR"
            | "OUT_DIR"
    )
}

/// Which of `values`, none of them empty, occur in what `reader` yields.
fn occurrences(mut reader: impl Read, values: &[(&str, &[u8])]) -> std::io::Result<Vec<bool>> {
    let finders: Vec<Finder> = values.iter().map(|(_, value)| Finder::new(value)).collect();
    // What is carried from one read to the next, so that a value split between
    // them is seen.
    let overlap = values
        .iter()
        .map(|(_, value)| value.len())
        .max()
        .unwrap_or(1)
        - 1;
    let mut found = vec![false; values.len()];
    let mut buffer = vec![0; overlap + SEARCH_CHUNK];
    let mut kept = 0;
    while !found.iter().all(|found| *found) {
        let read = match reader.read(&mut buffer[kept..]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let filled = kept + read;
        for (finder, found) in finders.iter().zip(&mut found) {
            *found = *found || finder.find(&buffer[..filled]).is_some();
        }
        kept = filled.min(overlap);
        buffer.copy_within(filled - kept..filled, 0);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Yields one byte at a time, so every value is split between reads.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            buffer[0] = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    #[test]
    fn finds_values_split_between_reads_and_across_chunks() {
        let values: [(&str, &[u8]); 3] = [("A", b"canary"), ("B", b"c"), ("C", b"absent")];
        assert_eq!(
            occurrences(Trickle(b"a canary"), &values).unwrap(),
            [true, true, false]
        );
        let mut long = vec![0; SEARCH_CHUNK + values[0].1.len() - 4];
        long.extend_from_slice(b"canary");
        assert_eq!(
            occurrences(long.as_slice(), &values).unwrap(),
            [true, true, false]
        );
    }

    #[test]
    fn names_only_a_value_the_state_holds_and_no_output_does() {
        let directory = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &[u8]| {
            let path = directory.path().join(name);
            std::fs::write(&path, contents).unwrap();
            path
        };
        let packed = write(
            "state",
            &zstd::stream::encode_all(&b"shown-value hidden-value /some/out/dir"[..], 0).unwrap(),
        );
        let first = write("first", b"nothing");
        let second = write("second", b"a shown-value here");
        let outputs = [first.as_path(), second.as_path()];
        let read = |pairs: &[(&str, Option<&str>)]| {
            let environment: BTreeMap<String, Option<String>> = pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.map(str::to_string)))
                .collect();
            unshown_variable(&packed, outputs, &environment)
                .unwrap()
                .map(str::to_string)
        };

        assert_eq!(
            read(&[
                ("SHOWN", Some("shown-value")),
                ("ELSEWHERE", Some("value the state lacks")),
                ("EMPTY", Some("")),
                ("UNSET", None),
                ("OUT_DIR", Some("/some/out/dir")),
            ]),
            None
        );
        // Cargo's prefixes are not Cargo's alone.
        for name in [
            "HIDDEN",
            "CARGO_REGISTRY_TOKEN",
            "CARGO_PKG_DEPLOY_TOKEN",
            "CARGO_BIN_EXE_DEPLOY_TOKEN",
            "CLIPPY_ARGS",
        ] {
            assert_eq!(
                read(&[("SHOWN", Some("shown-value")), (name, Some("hidden-value"))]),
                Some(name.to_string())
            );
        }
    }
}
