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

/// The adapters whose predictions list what a compilation read. Others, such
/// as build-script runs, list inputs that say less about what was compiled.
const RUSTC_ADAPTER: &str = "rustc";

/// What the adapter name of every C prediction starts with, whichever payload
/// version follows. Cleanup matches this rather than one version, because a
/// store holds records of several releases at once. A record whose payload
/// cleanup cannot read is kept, but a version that gives `inputs` or
/// `source_name` another meaning needs a name without this prefix.
pub const CC_PREDICTION_ADAPTER_PREFIX: &str = "cc-path-binding-v";

/// Roots holding the sources of whoever is building: the workspace, and a path
/// dependency outside it.
const OWN_SOURCES: [&str; 2] = ["${workspace}", "${package}"];

/// Marks an input that is a directory a crate links from, not a file it was
/// compiled from.
const NATIVE_DIRECTORY: &str = "@native-directory:";

/// Marks an input that is a C include directory's list of names.
const INCLUDE_MANIFEST: &str = "@include-manifest:";

/// The largest input list read back from a compacted prediction, matching what
/// the adapters accept.
const MAX_DECODED_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// The registry packages the live checkouts' lockfiles name.
#[derive(Debug, Default)]
pub(crate) struct LockedPackages {
    /// `<name>-<version>`, as the registry names a package's source directory.
    directories: HashSet<String>,
    /// Identities claimed by a checkout whose lockfile could not be read, or
    /// took too long to, so nothing is known about what it still wants.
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

    /// Whether `prediction`, recorded under `identity`, compiled a registry
    /// package, and read no registry package that a lockfile still names.
    ///
    /// Anything uncertain answers no: an identity with an unreadable lockfile,
    /// a payload this cannot read, a compilation that read the builder's own
    /// sources or names no registry source, and a C compilation whose source
    /// file is not in a registry package. Linking against a library that a
    /// package ships does not count as reading it.
    pub(crate) fn supersedes(&self, identity: &str, prediction: &ActionPrediction) -> bool {
        let compiles_c = match prediction.adapter.as_str() {
            RUSTC_ADAPTER => false,
            adapter if adapter.starts_with(CC_PREDICTION_ADAPTER_PREFIX) => true,
            _ => return false,
        };
        if self.unknown.contains(identity) {
            return false;
        }
        let Some(payload) = Payload::read(&prediction.payload) else {
            return false;
        };
        let read = payload
            .inputs
            .iter()
            .filter(|input| !input.starts_with(NATIVE_DIRECTORY));
        if read.clone().any(|input| {
            let path = input.strip_prefix(INCLUDE_MANIFEST).unwrap_or(input);
            OWN_SOURCES.iter().any(|root| path.starts_with(root))
        }) {
            return false;
        }
        // A C compilation reads headers from anywhere, so only its source says
        // whose it is. One generated into the target directory may be a
        // workspace crate's, whatever it includes.
        if compiles_c && !source_is_in_registry(&payload) {
            return false;
        }
        let mut packages = read.filter_map(|input| package_directory(input)).peekable();
        packages.peek().is_some() && packages.all(|package| !self.directories.contains(package))
    }
}

/// Whether every input bearing the source file's name is a registry source,
/// and there is at least one.
fn source_is_in_registry(payload: &Payload) -> bool {
    let mut sources = payload
        .inputs
        .iter()
        .filter(|input| !input.starts_with(INCLUDE_MANIFEST))
        .filter(|input| input.rsplit(['/', '\\']).next() == Some(payload.source_name.as_str()))
        .peekable();
    sources.peek().is_some() && sources.all(|source| package_directory(source).is_some())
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
    let bytes = crate::checkout_reads::read(&workspace_root.join("Cargo.lock")).ok()?;
    let lockfile = toml::from_str::<Lockfile>(std::str::from_utf8(&bytes).ok()?).ok()?;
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

/// What a rustc or C prediction recorded about the files it read.
#[derive(Deserialize)]
struct Payload {
    inputs: Vec<String>,
    /// The name of a C compilation's source file.
    #[serde(default)]
    source_name: String,
}

impl Payload {
    fn read(payload: &str) -> Option<Self> {
        let mut payload = serde_json::from_str::<Self>(payload).ok()?;
        // A compacted list always opens with a path that shares nothing; a
        // plain path starts with a placeholder, a root, or a file name.
        if payload
            .inputs
            .first()
            .is_some_and(|input| input.starts_with("0:"))
        {
            payload.inputs = mbx_cache_core::prefix_coding::expand_paths(
                &payload.inputs,
                MAX_DECODED_INPUT_BYTES,
            )
            .ok()?;
        }
        Some(payload)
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
