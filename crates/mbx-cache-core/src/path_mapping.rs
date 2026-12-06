use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Mapping from a host-specific absolute root to a stable key placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMapping {
    /// Absolute host path to replace.
    pub root: PathBuf,
    /// Placeholder name without the surrounding `${...}` syntax.
    pub placeholder: String,
}

impl PathMapping {
    /// Map an absolute host path to a stable cache-key placeholder.
    pub fn new(root: impl Into<PathBuf>, placeholder: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            placeholder: placeholder.into(),
        }
    }

    /// Order mappings deepest root first, which is what normalization needs.
    pub fn ordered(mappings: &[PathMapping]) -> Vec<PathMapping> {
        let mut ordered = mappings.to_vec();
        ordered.sort_by_key(|mapping| std::cmp::Reverse(mapping.root.components().count()));
        ordered
    }
}

/// Why a path could not be represented with the configured mappings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathNormalizationError {
    /// An absolute path has no matching stable placeholder.
    UnmappedAbsolutePath(PathBuf),
    /// A path component cannot be represented in the UTF-8 cache key.
    NonUtf8Path(PathBuf),
}

impl fmt::Display for PathNormalizationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmappedAbsolutePath(path) => {
                write!(
                    formatter,
                    "absolute path has no stable cache mapping: {}",
                    path.display()
                )
            }
            Self::NonUtf8Path(path) => {
                write!(
                    formatter,
                    "cache key paths must be valid UTF-8: {}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for PathNormalizationError {}

/// Map an absolute path to its cache-key placeholder form.
///
/// `mappings` must already be ordered by [`PathMapping::ordered`]. Existing
/// path aliases are resolved while a not-yet-created suffix is preserved.
pub fn normalize_mapped_path(
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    // One memo for the roots and the path, which share the directories above
    // them.
    let aliases = PathAliases::default();
    let mappings = resolve_path_mappings_with(&aliases, mappings);
    normalize_resolved_mapped_path_with(&aliases, path, working_dir, &mappings)
}

/// Resolve filesystem aliases in mapping roots once for repeated lookups.
///
/// The returned mappings retain the caller's order and can be passed to
/// [`normalize_resolved_mapped_path`].
pub fn resolve_path_mappings(mappings: &[PathMapping]) -> Vec<PathMapping> {
    resolve_mapping_roots(mappings, resolve_path_aliases)
}

/// [`resolve_path_mappings`], for a caller that goes on to normalize paths
/// through `aliases`.
///
/// The roots and the paths beneath them share most of their directories. On
/// Windows the roots are resolved through the memo, so those directories are
/// resolved once for both. On Unix a root is one `realpath` call, which the
/// memo cannot improve on, and it is resolved exactly as
/// [`resolve_path_mappings`] does.
pub fn resolve_path_mappings_with(
    aliases: &PathAliases,
    mappings: &[PathMapping],
) -> Vec<PathMapping> {
    #[cfg(windows)]
    {
        resolve_mapping_roots(mappings, |root| resolve_path_aliases_with(aliases, root))
    }
    #[cfg(not(windows))]
    {
        let _ = aliases;
        resolve_path_mappings(mappings)
    }
}

fn resolve_mapping_roots(
    mappings: &[PathMapping],
    resolve: impl Fn(&Path) -> PathBuf,
) -> Vec<PathMapping> {
    mappings
        .iter()
        .map(|mapping| {
            let root = normalize_components(&mapping.root);
            PathMapping {
                root: if root.is_absolute() {
                    resolve(&root)
                } else {
                    root
                },
                placeholder: mapping.placeholder.clone(),
            }
        })
        .collect()
}

/// Normalize a path against mapping roots already resolved by
/// [`resolve_path_mappings`].
pub fn normalize_resolved_mapped_path(
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    normalize_resolved_through(path, working_dir, mappings, resolve_path_aliases)
}

/// Directories whose aliases a caller has already resolved.
///
/// One compilation normalizes hundreds of input paths that share a handful of
/// parent directories, and `realpath` walks every component of every one of
/// them. Resolving a parent once and then only the last component of each
/// path costs one `lstat` per path instead of one per component. The memo
/// belongs to the caller and lives as long as the caller wants it to: one
/// action's worth of paths, in practice, which is no longer than a link is
/// assumed to hold between two `realpath` calls today.
///
/// On Windows the call saved is `canonicalize` itself, which opens what it
/// names and asks the system for the path of that handle. A cold build of 343
/// compilations made 157 of those calls for each one, at 190 microseconds
/// apiece while the compilers ran, where asking a directory for one of its
/// entries by name took 15. With nothing else running the call takes 26
/// microseconds and the lookup 13, so the memo never asks more often than
/// the plain call would: the first path in a directory takes that call, and
/// every other name in the directory is looked up there.
#[derive(Debug, Default)]
pub struct PathAliases {
    #[cfg(unix)]
    directories:
        std::cell::RefCell<std::collections::HashMap<PathBuf, std::rc::Rc<ResolvedDirectory>>>,
    /// Each directory as a caller spelled it, and as `canonicalize` names it.
    #[cfg(windows)]
    directories: std::cell::RefCell<std::collections::HashMap<PathBuf, PathBuf>>,
}

/// Maximum names remembered per directory. Large stores must not make a
/// single path lookup proportional to their entire listing. Unlisted names
/// fall back to `canonicalize`, preserving its case and symlink handling.
#[cfg(unix)]
const MAX_DIRECTORY_ENTRIES: usize = 256;

/// A directory as `realpath` would name it, and some names it holds, so a
/// child can be checked against the listing rather than resolved again.
#[cfg(unix)]
#[derive(Debug)]
struct ResolvedDirectory {
    path: PathBuf,
    entries: std::collections::HashSet<std::ffi::OsString>,
}

/// [`normalize_resolved_mapped_path`], resolving directory aliases through
/// `aliases` rather than from scratch.
pub fn normalize_resolved_mapped_path_with(
    aliases: &PathAliases,
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
) -> Result<String, PathNormalizationError> {
    normalize_resolved_through(path, working_dir, mappings, |absolute| {
        resolve_path_aliases_with(aliases, absolute)
    })
}

fn normalize_resolved_through(
    path: &Path,
    working_dir: &Path,
    mappings: &[PathMapping],
    resolve: impl Fn(&Path) -> PathBuf,
) -> Result<String, PathNormalizationError> {
    let absolute = if path.is_absolute() {
        normalize_components(path)
    } else {
        normalize_components(&working_dir.join(path))
    };
    let resolved = if absolute.is_absolute() {
        resolve(&absolute)
    } else {
        absolute.clone()
    };
    for mapping in mappings {
        if let Ok(relative) = resolved.strip_prefix(&mapping.root) {
            let suffix = slash_path(relative)?;
            return Ok(if suffix.is_empty() {
                format!("${{{}}}", mapping.placeholder)
            } else {
                format!("${{{}}}/{suffix}", mapping.placeholder)
            });
        }
    }
    Err(PathNormalizationError::UnmappedAbsolutePath(absolute))
}

#[cfg(unix)]
fn resolve_path_aliases(path: &Path) -> PathBuf {
    resolve_path_aliases_with(&PathAliases::default(), path)
}

/// A path resolved on its own has no sibling to share a parent with, so it
/// takes the one call that resolves it whole.
#[cfg(windows)]
fn resolve_path_aliases(path: &Path) -> PathBuf {
    resolve_existing_prefix(path, |existing| std::fs::canonicalize(existing))
}

#[cfg(any(unix, windows))]
fn resolve_path_aliases_with(aliases: &PathAliases, path: &Path) -> PathBuf {
    resolve_existing_prefix(path, |existing| aliases.canonicalize(existing))
}

/// Resolve the longest prefix of `path` that exists and keep the rest as
/// written.
#[cfg(any(unix, windows))]
fn resolve_existing_prefix(
    path: &Path,
    canonicalize: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> PathBuf {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match canonicalize(existing) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return normalize_components(&resolved);
            }
            Err(_) => {
                let Some(name) = existing.file_name() else {
                    return path.to_path_buf();
                };
                missing.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    return path.to_path_buf();
                };
                existing = parent;
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn resolve_path_aliases(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[cfg(not(any(unix, windows)))]
fn resolve_path_aliases_with(_aliases: &PathAliases, path: &Path) -> PathBuf {
    path.to_path_buf()
}

impl PathAliases {
    /// `std::fs::canonicalize`, through the directories already resolved.
    #[cfg(unix)]
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return std::fs::canonicalize(path);
        };
        if parent.as_os_str().is_empty() {
            return std::fs::canonicalize(path);
        }
        // Release the lookup before inserting a newly resolved parent.
        let known = self.directories.borrow().get(parent).cloned();
        let resolved_parent = match known {
            Some(resolved) => resolved,
            None => {
                // Resolve ancestors with realpath, which looks up their names
                // without enumerating them. Recursing through this memo would
                // list /nix/store just to reach a header inside one package.
                let resolved = std::fs::canonicalize(parent)?;
                // A listing that cannot be read is an empty one: every child
                // then takes the full call, which is where it started.
                let entries = std::fs::read_dir(&resolved)
                    .map(|listing| {
                        listing
                            .take(MAX_DIRECTORY_ENTRIES)
                            .filter_map(Result::ok)
                            .map(|entry| entry.file_name())
                            .collect()
                    })
                    .unwrap_or_default();
                let resolved = std::rc::Rc::new(ResolvedDirectory {
                    path: resolved,
                    entries,
                });
                self.directories
                    .borrow_mut()
                    .insert(parent.to_path_buf(), resolved.clone());
                resolved
            }
        };
        let candidate = resolved_parent.path.join(name);
        // The name has to be in the listing as written: on a volume that
        // folds case, `realpath` would answer with the name on disk, and a
        // spelling the listing does not contain takes the full call so that
        // it still does. So does a link, anything beyond the listing budget,
        // and anything the listing predates.
        if resolved_parent.entries.contains(name)
            && !std::fs::symlink_metadata(&candidate)?
                .file_type()
                .is_symlink()
        {
            Ok(candidate)
        } else {
            std::fs::canonicalize(&candidate)
        }
    }

    /// `std::fs::canonicalize`, through the directories already resolved.
    ///
    /// A name whose parent is resolved is taken from that parent, when the
    /// directory holds it exactly as written and as an ordinary entry:
    /// `canonicalize` names such a file or directory by its resolved parent
    /// and that same name, so the two agree byte for byte. Anything else is
    /// asked of `canonicalize` itself, with the path as the caller wrote it: a
    /// link or a junction or any other reparse point, a name spelled in
    /// another case or by its short alias, a name Win32 rewrites before
    /// opening it, a name in a directory that may not be listed, and a name
    /// that is not there.
    ///
    /// A path whose parent is not resolved yet takes the call too, and its
    /// answer resolves the directories above it when it names the same drive
    /// and spells every name as the caller did. No link was followed on the
    /// way then, since a link would have led to a path spelled otherwise, so
    /// each of those directories resolves to the same spelling of itself.
    ///
    /// Only the directories above a path are remembered, never the path, so a
    /// name asked for twice is looked up twice.
    #[cfg(windows)]
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        use std::os::windows::ffi::OsStrExt as _;

        // A drive or a share has nothing above it to be looked up in.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return std::fs::canonicalize(path);
        };
        // Release the lookup before the call below remembers more.
        let candidate = self
            .directories
            .borrow()
            .get(parent)
            .map(|directory| directory.join(name));
        let Some(candidate) = candidate else {
            let resolved = std::fs::canonicalize(path)?;
            if is_spelled_as_written(path, &resolved) {
                let mut directories = self.directories.borrow_mut();
                for (written, resolved) in path.ancestors().zip(resolved.ancestors()).skip(1) {
                    // A directory already here came with everything above it.
                    if directories.contains_key(written) {
                        break;
                    }
                    directories.insert(written.to_path_buf(), resolved.to_path_buf());
                }
            }
            return Ok(resolved);
        };
        let units = name.encode_wide().collect::<Vec<_>>();
        if !win32_rewrites_name(&units) && is_ordinary_entry_named(&candidate, &units) {
            Ok(candidate)
        } else {
            std::fs::canonicalize(path)
        }
    }
}

/// Whether `resolved`, which `canonicalize` answered for `written`, is on the
/// same drive and spells every name beneath it exactly as `written` does.
///
/// A share is never the same: its two spellings name the server differently.
#[cfg(windows)]
fn is_spelled_as_written(written: &Path, resolved: &Path) -> bool {
    use std::path::{Component, Prefix};

    let drive = |component: Option<Component<'_>>| match component {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        },
        _ => None,
    };
    let (mut written, mut resolved) = (written.components(), resolved.components());
    match (drive(written.next()), drive(resolved.next())) {
        (Some(written_drive), Some(resolved_drive)) => {
            written_drive == resolved_drive && Iterator::eq(written, resolved)
        }
        _ => false,
    }
}

/// Whether Win32 opens something other than the entry called `name`.
///
/// A path that is not verbatim loses trailing dots and spaces from each
/// component, and a component that names a DOS device opens the device. An
/// entry can still carry such a name, because a verbatim path creates it, so
/// finding one in a directory says nothing about what the path as written
/// opens.
#[cfg(any(windows, test))]
fn win32_rewrites_name(name: &[u16]) -> bool {
    let (Some(last), true) = (name.last(), name.len() <= 255) else {
        return true;
    };
    if *last == u16::from(b'.') || *last == u16::from(b' ') {
        return true;
    }
    // A device is named by what precedes the first dot or colon, whatever
    // spaces follow it: `NUL.txt` and `con .log` are devices to older Windows.
    let stem = name
        .iter()
        .take_while(|unit| **unit != u16::from(b'.') && **unit != u16::from(b':'))
        .map(|unit| char::from_u32(u32::from(*unit)).map_or('\u{fffd}', |c| c.to_ascii_uppercase()))
        .collect::<String>();
    let stem = stem.trim_end_matches(' ');
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let mut characters = stem.chars();
    let numbered = characters.by_ref().take(3).collect::<String>();
    matches!(numbered.as_str(), "COM" | "LPT")
        && matches!(
            (characters.next(), characters.next()),
            (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
        )
}

/// Whether the directory holding `candidate` has an entry spelled exactly
/// `name` that is not a reparse point.
///
/// This asks the directory for one entry and opens nothing else. The lookup
/// folds case and also matches short names, so the name the directory answers
/// with is compared with the one asked for; a wildcard in `name` can only
/// fail that comparison, because no entry contains one.
#[cfg(windows)]
fn is_ordinary_entry_named(candidate: &Path, name: &[u16]) -> bool {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FindClose, FindExInfoBasic, FindExSearchNameMatch,
        FindFirstFileExW, WIN32_FIND_DATAW,
    };

    let mut wide = candidate.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return false;
    }
    wide.push(0);
    let mut entry = std::mem::MaybeUninit::<WIN32_FIND_DATAW>::zeroed();
    // SAFETY: `wide` is NUL-terminated and outlives the call, and `entry`
    // points to writable storage of the size the basic level fills in.
    let search = unsafe {
        FindFirstFileExW(
            wide.as_ptr(),
            FindExInfoBasic,
            entry.as_mut_ptr().cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            0,
        )
    };
    if search == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: `search` is the open search handle returned above, closed once.
    unsafe { FindClose(search) };
    // SAFETY: the search succeeded, which initialized `entry`.
    let entry = unsafe { entry.assume_init() };
    let length = entry
        .cFileName
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(entry.cFileName.len());
    entry.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 && entry.cFileName[..length] == *name
}

fn normalize_components(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn slash_path(path: &Path) -> Result<String, PathNormalizationError> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(
                value
                    .to_str()
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| PathNormalizationError::NonUtf8Path(path.to_path_buf())),
            ),
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|components| components.join("/"))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn maps_verbatim_windows_paths_to_non_verbatim_roots() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("clippy.toml");
        std::fs::write(&input, "disallowed-methods = []").unwrap();
        let verbatim = std::fs::canonicalize(&input).unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));

        let normalized = normalize_mapped_path(
            &verbatim,
            directory.path(),
            &[PathMapping::new(directory.path(), "workspace")],
        )
        .unwrap();

        assert_eq!(normalized, "${workspace}/clippy.toml");
    }

    #[test]
    fn a_parent_is_resolved_once_for_all_its_children() {
        let directory = tempfile::tempdir().unwrap();
        // Spelled as it resolves, which the temporary directory of a CI
        // runner is not: that one is named through a short alias.
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let source = root.join("src");
        std::fs::create_dir(&source).unwrap();
        for name in ["lib.rs", "main.rs", "util.rs"] {
            std::fs::write(source.join(name), "").unwrap();
        }
        let mappings = resolve_path_mappings(&[PathMapping::new(&root, "workspace")]);
        let aliases = PathAliases::default();
        for name in ["lib.rs", "main.rs", "util.rs", "missing.rs"] {
            assert_eq!(
                normalize_resolved_mapped_path_with(&aliases, &source.join(name), &root, &mappings)
                    .unwrap(),
                format!("${{workspace}}/src/{name}")
            );
        }
        // The parent and every directory above it, each once.
        let remembered = aliases.directories.borrow();
        assert_eq!(remembered.len(), source.ancestors().count());
        assert!(
            source
                .ancestors()
                .all(|above| remembered.contains_key(above))
        );
    }

    #[test]
    fn mapping_roots_resolve_through_a_memo_as_they_do_without_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir_all(root.join("Physical").join("target")).unwrap();
        let junction = root.join("alias");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(root.join("Physical"))
            .output()
            .unwrap();
        assert!(made.status.success());
        let upper = PathBuf::from(root.to_str().unwrap().to_uppercase());
        let verbatim = std::fs::canonicalize(root).unwrap();
        let mappings = [
            PathMapping::new(root.join("Physical"), "workspace"),
            PathMapping::new(root.join("physical").join("TARGET"), "target"),
            PathMapping::new(junction.join("target"), "through_junction"),
            PathMapping::new(&junction, "junction"),
            PathMapping::new(upper.join("PHYSICAL"), "upper"),
            PathMapping::new(verbatim.join("Physical"), "verbatim"),
            PathMapping::new(root.join("Physical").join("not").join("there"), "missing"),
            PathMapping::new(root.join("physical.").join("target "), "rewritten"),
            PathMapping::new("relative/root", "relative"),
        ];
        let plain = resolve_path_mappings(&mappings);
        for (mapping, resolved) in mappings.iter().zip(&plain) {
            if mapping.root.is_absolute() {
                let expected =
                    resolve_existing_prefix(&normalize_components(&mapping.root), |path| {
                        std::fs::canonicalize(path)
                    });
                assert_eq!(resolved.root, expected);
            }
        }
        let aliases = PathAliases::default();
        assert_eq!(resolve_path_mappings_with(&aliases, &mappings), plain);
        // And again, now that the memo holds every directory above them.
        assert_eq!(resolve_path_mappings_with(&aliases, &mappings), plain);
        let physical = verbatim.join("Physical");
        assert_eq!(plain[0].root, physical);
        assert_eq!(plain[1].root, physical.join("target"));
        assert_eq!(plain[2].root, physical.join("target"));
        assert_eq!(plain[3].root, physical);
        assert_eq!(plain[6].root, physical.join("not").join("there"));
    }
}

#[cfg(all(test, windows))]
#[path = "path_mapping_windows_tests.rs"]
mod windows_tests;

#[cfg(test)]
mod name_tests {
    use super::win32_rewrites_name;

    fn rewrites(name: &str) -> bool {
        win32_rewrites_name(&name.encode_utf16().collect::<Vec<_>>())
    }

    #[test]
    fn names_win32_opens_as_written() {
        for name in [
            "lib.rs",
            "libfoo-0123abcd.rlib",
            "Cargo.toml",
            ".cargo",
            "..hidden",
            "a b.rs",
            "con1",
            "console",
            "nulls.rs",
            "com",
            "com10",
            "lpt",
            "comx",
            "auxiliary.rs",
            "prn2",
            "COM1x.txt",
            "ünïcödé.rs",
        ] {
            assert!(!rewrites(name), "{name}");
        }
    }

    #[test]
    fn names_win32_rewrites() {
        for name in [
            "",
            "lib.rs.",
            "lib.rs ",
            "lib.rs. .",
            ".",
            "..",
            "NUL",
            "nul",
            "Nul.txt",
            "con",
            "CON .log",
            "prn",
            "AUX",
            "aux.rs",
            "COM1",
            "com9.txt",
            "lpt0",
            "LPT\u{b9}",
            "COM\u{b3}.log",
            "CONIN$",
            "conout$",
            "nul:stream",
        ] {
            assert!(rewrites(name), "{name:?}");
        }
        assert!(rewrites(&"x".repeat(256)));
        assert!(!rewrites(&"x".repeat(255)));
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn resolves_aliases_through_remembered_parents() {
        let directory = tempfile::tempdir().unwrap();
        let aliases = PathAliases::default();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let physical = root.join("physical");
        std::fs::create_dir_all(physical.join("src")).unwrap();
        std::fs::write(physical.join("src").join("lib.rs"), "").unwrap();
        std::fs::write(physical.join("real.rs"), "").unwrap();
        std::os::unix::fs::symlink(&physical, root.join("alias")).unwrap();
        std::os::unix::fs::symlink(physical.join("real.rs"), physical.join("link.rs")).unwrap();
        let mappings = [PathMapping::new(&physical, "workspace")];

        // A directory alias, then a sibling that reuses its resolved parent.
        let through_alias = root.join("alias").join("src").join("lib.rs");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &through_alias, &root, &mappings)
                .unwrap(),
            "${workspace}/src/lib.rs"
        );
        let sibling = root.join("alias").join("src").join("missing.rs");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &sibling, &root, &mappings).unwrap(),
            "${workspace}/src/missing.rs"
        );
        // A file that is itself a link resolves to what it names.
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &physical.join("link.rs"),
                &root,
                &mappings
            )
            .unwrap(),
            "${workspace}/real.rs"
        );
        // And a suffix that does not exist yet is kept as written.
        let unborn = root
            .join("alias")
            .join("target")
            .join("deps")
            .join("out.rlib");
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &unborn, &root, &mappings).unwrap(),
            "${workspace}/target/deps/out.rlib"
        );
        // A file created after its directory was listed is resolved all the
        // same, by the full call the listing cannot vouch for.
        std::fs::write(physical.join("src").join("late.rs"), "").unwrap();
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &root.join("alias").join("src").join("late.rs"),
                &root,
                &mappings
            )
            .unwrap(),
            "${workspace}/src/late.rs"
        );
    }

    #[test]
    fn large_directory_listings_are_bounded_without_losing_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        for index in 0..MAX_DIRECTORY_ENTRIES * 2 {
            std::fs::write(store.join(format!("header-{index}.h")), "").unwrap();
        }
        std::os::unix::fs::symlink(store.join("header-0.h"), store.join("link.h")).unwrap();
        let aliases = PathAliases::default();
        let mappings = [PathMapping::new(&store, "store")];
        for index in 0..MAX_DIRECTORY_ENTRIES * 2 {
            let name = format!("header-{index}.h");
            assert_eq!(
                normalize_resolved_mapped_path_with(&aliases, &store.join(&name), &root, &mappings)
                    .unwrap(),
                format!("${{store}}/{name}")
            );
        }
        // Only the immediate parent is listed, never its ancestors.
        assert_eq!(aliases.directories.borrow().len(), 1);
        assert_eq!(
            aliases.directories.borrow()[&store].entries.len(),
            MAX_DIRECTORY_ENTRIES
        );
        assert_eq!(
            normalize_resolved_mapped_path_with(&aliases, &store.join("link.h"), &root, &mappings)
                .unwrap(),
            "${store}/header-0.h"
        );
        assert_eq!(
            normalize_resolved_mapped_path_with(
                &aliases,
                &store.join("missing/subdir/header.h"),
                &root,
                &mappings
            )
            .unwrap(),
            "${store}/missing/subdir/header.h"
        );
    }

    #[test]
    fn a_retargeted_alias_is_seen_by_the_next_caller() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        for name in ["one", "two"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(root.join(name).join("src").join("lib.rs"), "").unwrap();
        }
        let alias = root.join("alias");
        std::os::unix::fs::symlink(root.join("one"), &alias).unwrap();
        let mappings = [
            PathMapping::new(root.join("one"), "one"),
            PathMapping::new(root.join("two"), "two"),
        ];
        let input = alias.join("src").join("lib.rs");

        let first = PathAliases::default();
        assert_eq!(
            normalize_resolved_mapped_path_with(&first, &input, &root, &mappings).unwrap(),
            "${one}/src/lib.rs"
        );
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(root.join("two"), &alias).unwrap();
        // The memo that resolved it is the caller's, and a new caller starts
        // from the filesystem.
        assert_eq!(
            normalize_resolved_mapped_path_with(&PathAliases::default(), &input, &root, &mappings)
                .unwrap(),
            "${two}/src/lib.rs"
        );
    }
}
