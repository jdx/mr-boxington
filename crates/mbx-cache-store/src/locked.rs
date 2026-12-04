//! Which recorded compilations still belong to a dependency version that a
//! checkout asks for.
//!
//! A checkout claim keeps rooting its identity's manifest for weeks after the
//! checkout's lockfile has moved on, and the manifest of a new lockfile starts
//! from the old one's, so a replaced dependency version stays predicted, and
//! rooted, long after nothing can ask for it. The lockfiles on disk say which
//! registry versions are still wanted.

use mbx_cache_core::ActionPrediction;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// How a prediction names a file inside an unpacked registry package.
const REGISTRY_SOURCES: &str = "${cargo_registry}/src/";

/// The largest input list read back from a compacted prediction, matching what
/// the adapters accept.
const MAX_DECODED_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// The registry packages the live checkouts' lockfiles name.
#[derive(Debug, Default)]
pub(crate) struct LockedPackages {
    /// `<name>-<version>`, as the registry names a package's source directory.
    directories: HashSet<String>,
    /// Identities claimed by a checkout whose lockfile could not be read, so
    /// nothing is known about what it still wants.
    unknown: BTreeSet<String>,
}

impl LockedPackages {
    /// Read the lockfile of every claim, given as identity and workspace root.
    pub(crate) fn read(claims: &[(String, PathBuf)]) -> Self {
        let mut locked = Self::default();
        let mut workspaces = BTreeMap::<&Path, bool>::new();
        for (identity, workspace_root) in claims {
            let known = *workspaces.entry(workspace_root).or_insert_with(|| {
                match registry_directories(workspace_root) {
                    Some(directories) => {
                        locked.directories.extend(directories);
                        true
                    }
                    None => false,
                }
            });
            if !known {
                locked.unknown.insert(identity.clone());
            }
        }
        locked
    }

    /// Whether `prediction`, recorded under `identity`, compiled only registry
    /// packages that no lockfile names any more.
    ///
    /// Anything uncertain answers no: an identity with an unreadable lockfile,
    /// a payload this cannot read, or a compilation that names no registry
    /// source, such as a workspace crate.
    pub(crate) fn supersedes(&self, identity: &str, prediction: &ActionPrediction) -> bool {
        if self.unknown.contains(identity) {
            return false;
        }
        let Some(inputs) = inputs(&prediction.payload) else {
            return false;
        };
        let mut packages = inputs
            .iter()
            .filter_map(|input| package_directory(input))
            .peekable();
        packages.peek().is_some() && packages.all(|package| !self.directories.contains(package))
    }
}

/// The source directory names of the registry packages in a workspace's
/// `Cargo.lock`, or nothing when there is no lockfile this can read.
fn registry_directories(workspace_root: &Path) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Lockfile {
        #[serde(default)]
        package: Vec<Package>,
    }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: String,
        source: Option<String>,
    }
    let text = std::fs::read_to_string(workspace_root.join("Cargo.lock")).ok()?;
    let lockfile = toml::from_str::<Lockfile>(&text).ok()?;
    Some(
        lockfile
            .package
            .into_iter()
            .filter(|package| {
                package.source.as_deref().is_some_and(|source| {
                    source.starts_with("registry+") || source.starts_with("sparse+")
                })
            })
            .map(|package| format!("{}-{}", package.name, package.version))
            .collect(),
    )
}

/// The input paths a rustc or C prediction recorded.
fn inputs(payload: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Payload {
        inputs: Vec<String>,
    }
    let inputs = serde_json::from_str::<Payload>(payload).ok()?.inputs;
    // A compacted list always opens with a path that shares nothing; a plain
    // path starts with a placeholder, a root, or a file name.
    if inputs.first().is_some_and(|input| input.starts_with("0:")) {
        mbx_cache_core::prefix_coding::expand_paths(&inputs, MAX_DECODED_INPUT_BYTES).ok()
    } else {
        Some(inputs)
    }
}

/// The package directory an input lies in, if it is a registry source.
fn package_directory(input: &str) -> Option<&str> {
    let (_, below) = input.split_once(REGISTRY_SOURCES)?;
    let mut components = below.split(['/', '\\']);
    let _index = components.next()?;
    let package = components.next()?;
    components.next().map(|_| package)
}
