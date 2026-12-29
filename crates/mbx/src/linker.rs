//! Identity of the toolchain that links a native program.
//!
//! rustc hands a native link to a driver -- `cc` on the platforms this tier
//! admits -- which chooses the real linker, the startup objects, and on macOS
//! the SDK. None of that appears in rustc dep-info, so a link is only
//! cacheable once it does appear in the key.
//!
//! What enters the key is identity rather than content wherever a compiler's
//! own identity is: `cc --version` names a toolchain as precisely as
//! `rustc -vV` names rustc, and far more cheaply than hashing the binary. The
//! startup objects are hashed instead, because nothing else pins the libc a
//! link resolves against.

use crate::session;
use jdx_err::{Context, Result, bail};
use mbx_cache_core::{AgentRequest, AgentResponse, CacheDigest, PinnedFile, canonical_json};
use mbx_cache_rustc::LinkerIdentity;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// Environment that selects what the probes below report.
///
/// The search paths are here because they decide which `ld` a driver names,
/// and the identity is kept across sessions: one recorded under a shell that
/// found one linker must not answer for a shell that would find another.
const IDENTITY_ENVIRONMENT: &[&str] = &[
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "LIBRARY_PATH",
    "PATH",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "LIB",
    "UCRTVersion",
    "UniversalCRTSdkDir",
    "VCToolsInstallDir",
    "VCToolsVersion",
    "WindowsSdkDir",
    "WindowsSDKVersion",
];

/// What the driver is asked to place, and which of it a key cannot do without.
///
/// The names are platform knowledge; the rule about them is not, so the two are
/// separated and only the names are chosen by `cfg`. A host this build cannot
/// run on is still a host whose logic can be tested here.
#[derive(Clone, Copy)]
struct FileProbes {
    /// The object that starts a program. One of these must resolve, or nothing
    /// pins what the link began with.
    startup: &'static [&'static str],
    /// Names a libc goes by, across the C libraries and linkage modes this
    /// tier admits. One must resolve too: libc is the input a statically
    /// linked program carries inside it, so a key that does not pin it lets
    /// one distribution's binary restore onto another's.
    libc: &'static [&'static str],
    /// Everything else a link pulls in. Individually optional -- a toolchain
    /// that does not use one is not thereby unidentifiable.
    rest: &'static [&'static str],
}

/// GNU-style hosts link against loose objects the driver can place.
const GNU_PROBES: FileProbes = FileProbes {
    startup: &["Scrt1.o", "crt1.o"],
    libc: &["libc.so.6", "libc.so", "libc.a", "libc.musl-x86_64.so.1"],
    // Both spellings of the constructor objects: GNU drivers place the `S`
    // variants for shared and position-independent links and the plain or `T`
    // ones for static and non-PIE links. Naming only the first pair would
    // leave a static link's own CRT out of the key, so changing it would not
    // change the key.
    rest: &[
        "crti.o",
        "crtn.o",
        "crtbegin.o",
        "crtbeginS.o",
        "crtbeginT.o",
        "crtend.o",
        "crtendS.o",
    ],
};

/// macOS links against the SDK rather than loose objects, and the SDK identity
/// below covers what those would have pinned.
const NO_PROBES: FileProbes = FileProbes {
    startup: &[],
    libc: &[],
    rest: &[],
};

/// What this platform asks the driver to place.
///
/// Chosen with `cfg!` rather than `#[cfg]` so that both tables are compiled
/// wherever this builds. A table only one platform compiles is a table only
/// that platform's CI can find a mistake in.
fn file_probes() -> FileProbes {
    if cfg!(target_os = "linux") {
        GNU_PROBES
    } else {
        NO_PROBES
    }
}

/// Describe the linker rustc will use for a native link on this host.
///
/// Memoized through the agent for the life of the build, since the answer is
/// the same for every link in it and the probes are several processes.
/// Describe the default linker, a GCC or Clang driver named by a Unix override,
/// or a recognized Windows linker override.
///
/// `fuse_ld` is a `-fuse-ld=<name>` selection the adapter modeled for a
/// native link: the driver stays `cc`, but the linker it invokes becomes
/// `ld.<name>`, which is resolved and pinned in place of the default `ld`.
/// The resolved linker path joins the memoization key, never the raw
/// selector: which `ld.<name>` a driver invokes depends on its own search
/// path, COMPILER_PATH, and PATH, so a key holding only `mold` could stand
/// for two different linkers.
///
/// `driver_link` holds the options rustc passes for a link it selects no
/// linker for, so the one the driver runs by default does it. It is resolved
/// and pinned the same way, by asking the driver what it would run.
/// Without it or `fuse_ld`, a Linux link runs the LLD in the toolchain, which
/// the compiler's identity covers; the `ld` named here is then only part of a
/// key that predates that.
///
/// `prefixes` are the `-B<dir>` directories the driver searches before its
/// own. Everything they hold joins the identity; see [`DriverPrefix`].
///
/// Returned with the state of the files a `driver_link` was described from,
/// which a caller compares once the link has run; see [`DriverLink`].
pub(crate) fn identity_for(
    override_linker: Option<&Path>,
    fuse_ld: Option<&str>,
    driver_link: Option<&[&str]>,
    prefixes: &[&Path],
    rustc: &OsStr,
    sysroot: Option<&Path>,
) -> Result<(LinkerIdentity, Option<String>)> {
    if fuse_ld.is_some() && cfg!(windows) {
        bail!("a `-fuse-ld` selection with a Windows linker is not one mbx can identify");
    }
    // Read on every link rather than remembered with the identity: a file
    // added to one of these directories changes what the driver finds without
    // changing any file the identity was read from.
    let prefixes = read_prefixes(prefixes)?;
    let driver = if let Some(linker) = override_linker {
        let name = linker
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let recognized = if cfg!(windows) {
            matches!(
                name.as_str(),
                "link" | "link.exe" | "lld-link" | "lld-link.exe" | "rust-lld" | "rust-lld.exe"
            )
        } else {
            unix_driver(linker).is_some()
        };
        if !recognized {
            bail!("the selected linker is not one mbx can identify");
        }
        // rustc puts its own tool directories ahead of PATH for a linker
        // named without a directory, so the bundled `rust-lld` wins over one
        // on PATH, and the one recorded must be the one that will run.
        let bundled = if cfg!(windows) && is_rust_lld(linker) && is_bare_name(linker) {
            bundled_rust_lld(linker, rustc, sysroot)?
        } else {
            None
        };
        match bundled {
            Some(found) => found,
            None => which::which(linker)
                .wrap_err_with(|| format!("failed to find linker `{}`", linker.display()))?,
        }
    } else if cfg!(windows) {
        msvc_tool("link.exe").wrap_err("failed to find the linker `link.exe`")?
    } else {
        which::which("cc").wrap_err("failed to find the linker driver `cc`")?
    };
    let mut environment = IDENTITY_ENVIRONMENT
        .iter()
        .map(|name| ((*name).into(), std::env::var(name).ok()))
        .collect::<BTreeMap<_, _>>();
    // A search that looks in the working directory finds different files in
    // different checkouts, so an identity recorded in one must not answer for
    // another. Told from the variables rather than by asking the driver, for
    // the same reason the search map below is asked for lazily.
    if search_depends_on_working_directory(|name| std::env::var_os(name))
        && let Ok(directory) = std::env::current_dir()
    {
        environment.insert(
            "MBX_WORKING_DIRECTORY".into(),
            Some(working_directory_key(&directory)),
        );
    }
    // The map of where the driver looks, which is what the pins have to
    // cover. Asked once, and only on the way to a probe: a memoized identity
    // must not cost a process to find.
    let search_dirs_once = std::cell::OnceCell::new();
    let search = || {
        search_dirs_once
            .get_or_init(|| {
                if cfg!(windows) {
                    None
                } else {
                    search_dirs(&driver)
                }
            })
            .as_ref()
    };
    // Asked on every link rather than remembered with the identity: a Clang
    // configuration file can change the link without changing any file the
    // identity was read from, and a remembered one is not checked again
    // before the result of the link is stored.
    let driver_link = driver_link
        .map(|mode| resolve_driver_link(&driver, mode, &prefixes, search()))
        .transpose()?;
    let (selected, content, state) = match driver_link {
        Some(link) => (Some(link.linker), Some(link.content), Some(link.state)),
        None => {
            let selected = match (prefixed_linker(&prefixes, fuse_ld), fuse_ld) {
                (Some(located), _) => Some(located),
                (None, Some(selection)) => Some(resolve_fuse_ld(&driver, selection, search())?),
                (None, None) => None,
            };
            (selected, None, None)
        }
    };
    if !prefixes.is_empty() {
        environment.insert(
            "MBX_DRIVER_PREFIXES".into(),
            Some(prefix_listing(&prefixes)),
        );
    }
    if let Some(located) = &selected {
        environment.insert(
            "MBX_FUSE_LD".into(),
            Some(located.path.display().to_string()),
        );
    }
    let mut identity = match find_recorded(&driver, &environment)? {
        Some(cached) => cached,
        None => {
            let (identity, pins) = probe(&driver, selected.as_ref(), &prefixes, search())?;
            record(&driver, &environment, &identity, pins)?;
            identity
        }
    };
    if let Some(content) = content {
        identity.linker_version = format!("{}; link {}", identity.linker_version, content.hash);
    }
    Ok((identity, state))
}

/// A driver that a Unix `-C linker` override can name, and still be described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnixDriver {
    /// The name rustc uses by itself. Spelling it out changes nothing: where
    /// rustc selects the LLD it bundles, it still does.
    Default,
    /// A compiler rustc knows by name, for which it leaves the linker to the
    /// driver on every host.
    Compiler,
}

/// The driver `linker` names, told from its file name as rustc tells it.
pub(crate) fn unix_driver(linker: &Path) -> Option<UnixDriver> {
    match linker.file_name()?.to_str()? {
        "cc" => Some(UnixDriver::Default),
        "gcc" | "clang" | "clang++" => Some(UnixDriver::Compiler),
        _ => None,
    }
}

/// The `-B` directories of one link, watched from before its linker is
/// identified until after it has run.
///
/// A link can wait a long time between the two. If nothing here changed, the
/// linkers in the key are the ones the driver had to choose from.
pub(crate) struct PrefixWatch<'a> {
    prefixes: Vec<&'a Path>,
    before: Option<String>,
}

impl<'a> PrefixWatch<'a> {
    pub(crate) fn start(prefixes: Vec<&'a Path>) -> Self {
        let before = Self::state(&prefixes);
        Self { prefixes, before }
    }

    /// Refuse a link whose linkers changed, or could not be described at
    /// either end: two failures say nothing about what ran between them.
    pub(crate) fn require_unchanged(&self) -> Result<()> {
        if self.before.is_none() || Self::state(&self.prefixes) != self.before {
            bail!("a linker in a `-B` directory changed while this link was compiling");
        }
        Ok(())
    }

    fn state(prefixes: &[&Path]) -> Option<String> {
        read_prefixes(prefixes)
            .ok()
            .map(|prefixes| prefix_listing(&prefixes))
    }
}

fn read_prefixes(prefixes: &[&Path]) -> Result<Vec<DriverPrefix>> {
    prefixes
        .iter()
        .map(|directory| DriverPrefix::read(directory))
        .collect()
}

fn prefix_listing(prefixes: &[DriverPrefix]) -> String {
    prefixes
        .iter()
        .map(DriverPrefix::listing)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Names a linker goes by in a directory made to hold one, as lld, mold, wild,
/// and binutils install themselves.
const LINKER_NAMES: &[&str] = &[
    "ld", "ld.bfd", "ld.gold", "ld.lld", "ld.mold", "ld.wild", "ld64.lld", "lld", "lld-link",
    "mold", "wasm-ld", "wild",
];

/// A `-B<dir>` directory, known to hold linkers and nothing else.
///
/// GCC and Clang look there first, and not only for `ld`: startup objects,
/// libraries, GCC's specs and helper programs, and per-target subdirectories
/// all come from it too. None of those would be in the key, so a directory
/// holding anything but linkers is refused.
///
/// Every linker found is hashed, not only the one the driver would name.
/// rustc can put its own `-B` and `-fuse-ld=lld` ahead of these, so which name
/// the driver ends up looking for is not known here. Whichever it is, the
/// linker is either one of these, one the driver finds elsewhere, or the LLD
/// that ships with rustc and is covered by the compiler's own identity.
#[derive(Debug)]
struct DriverPrefix {
    directory: PathBuf,
    /// The directory itself, and the link to it when it is one. A linker, or a
    /// symlink to one, that is replaced and put back leaves its own state as
    /// it was, but not the state of what holds it.
    state: String,
    /// Each linker by name, as it was when the directory was read.
    linkers: BTreeMap<&'static str, PinnedFile>,
}

impl DriverPrefix {
    fn read(directory: &Path) -> Result<Self> {
        // A value that is not a directory is a text prefix to the driver:
        // `-B/opt/x86-` finds `/opt/x86-ld`. Listing it fails, which refuses it.
        let state = path_state(directory)?;
        let entries = std::fs::read_dir(directory).wrap_err_with(|| {
            format!(
                "failed to list the `-B` directory `{}`",
                directory.display()
            )
        })?;
        let mut linkers = BTreeMap::new();
        for entry in entries {
            let entry = entry.wrap_err_with(|| {
                format!(
                    "failed to list the `-B` directory `{}`",
                    directory.display()
                )
            })?;
            let name = entry.file_name();
            let known = LINKER_NAMES.iter().find(|known| name == **known);
            let Some(known) = known.filter(|_| is_linker_program(&entry.path())) else {
                bail!(
                    "the `-B` directory `{}` holds `{}`, which is not a linker mbx can identify",
                    directory.display(),
                    name.to_string_lossy()
                );
            };
            let path = directory.join(known);
            let pin = PinnedFile::describe(path.clone())
                .ok_or_else(|| jdx_err::err!("failed to describe the linker {}", path.display()))?;
            linkers.insert(*known, pin);
        }
        Ok(Self {
            directory: directory.to_path_buf(),
            state,
            linkers,
        })
    }

    /// The directory and the state of each linker in it, which a recorded
    /// identity is looked up by.
    ///
    /// The state is here and not only in the pins because the agent checks
    /// pins once a session: a linker replaced during a build would otherwise
    /// keep the identity of the one before it until the build ended.
    fn listing(&self) -> String {
        let linkers = self
            .linkers
            .iter()
            .map(|(name, pin)| format!("{name}={:?}", pin.state))
            .collect::<Vec<_>>()
            .join(",");
        format!("{} {}:{linkers}", self.directory.display(), self.state)
    }

    /// Content of each linker in the directory, pinned to the state the
    /// identity is looked up by.
    fn contents(&self, pins: &mut Pins) -> Result<String> {
        let mut contents = Vec::new();
        for (name, pin) in &self.linkers {
            pins.extend(Pins(Some(vec![pin.clone()])));
            let digest = CacheDigest::blake3_file(&pin.path)
                .wrap_err_with(|| format!("failed to hash the linker {}", pin.path.display()))?;
            // The agent remembers this content under the state above, so the
            // two have to describe the same file.
            if !pin.holds() {
                bail!(
                    "the linker {} changed while it was read",
                    pin.path.display()
                );
            }
            contents.push(format!("{name}={digest:?}"));
        }
        Ok(format!(
            "{}: {}",
            self.directory.display(),
            contents.join(", ")
        ))
    }
}

/// What tells whether the file or directory at `path`, or the symlink it is
/// reached through, was touched, even if it was put back since.
fn path_state(path: &Path) -> Result<String> {
    let target = PinnedFile::describe(path).and_then(|pin| pin.state);
    // Rebuilt from its components to drop a trailing slash, which would make
    // the filesystem follow the symlink.
    let link: PathBuf = path.components().collect();
    let link = std::fs::symlink_metadata(link)
        .wrap_err_with(|| format!("failed to describe `{}`", path.display()))?;
    #[cfg(unix)]
    let link = {
        use std::os::unix::fs::MetadataExt as _;

        (link.ino(), link.ctime(), link.ctime_nsec())
    };
    #[cfg(not(unix))]
    let link = link.modified().ok();
    Ok(format!("{target:?} {link:?}"))
}

/// Whether `path` is a compiled program the driver could run as a linker.
///
/// A script is refused because its content does not say which linker it runs,
/// and a file without the executable bit because the driver passes over it.
fn is_linker_program(path: &Path) -> bool {
    use std::io::Read as _;

    if !crate::doctor::is_executable_file(path) {
        return false;
    }
    let mut magic = [0; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == b"\x7fELF"
}

/// Variables from which nixpkgs' `cc` and `ld` wrappers take linker options,
/// or that decide which they take. Each also has forms with a suffix.
const NIX_LINK_VARIABLES: &[&str] = &[
    "NIX_BINTOOLS_WRAPPER_",
    "NIX_BUILD_ID_STYLE",
    "NIX_CC_WRAPPER_",
    "NIX_CFLAGS_LINK",
    "NIX_CXXSTDLIB_LINK",
    "NIX_DONT_SET_RPATH",
    "NIX_DYNAMIC_LINKER",
    "NIX_HARDENING_ENABLE",
    "NIX_IGNORE_LD_THROUGH_GCC",
    "NIX_LDFLAGS",
    "NIX_LINK_TYPE",
    "NIX_SET_BUILD_ID",
    "NIX_STORE",
];

/// What nixpkgs' `ld` wrapper adds to a link: the linker it runs, and the
/// options it takes from the environment, which a dry run does not show.
///
/// The wrapper is a script, which in general says nothing about the linker it
/// runs. This one runs the `ld` of the package its own names, by its path in
/// the `store`, and store entries never change. Any other script is refused,
/// and so is a wrapper with a hook, which can run anything.
fn nix_wrapper_link(
    script: &Path,
    store: &Path,
    environment: impl Iterator<Item = (OsString, OsString)>,
) -> Result<(PathBuf, BTreeMap<String, String>)> {
    let in_store = |path: &Path| {
        path.canonicalize()
            .ok()
            .filter(|path| path.starts_with(store) && path != store)
    };
    let wrapped = || {
        let script = in_store(script)?;
        let support = script.parent()?.parent()?.join("nix-support");
        let hooked = [
            "add-local-ldflags-before.sh",
            "ld-wrapper-hook",
            "post-link-hook",
        ]
        .iter()
        .any(|hook| support.join(hook).exists());
        let package = std::fs::read_to_string(support.join("orig-bintools")).ok()?;
        let program = Path::new(package.trim())
            .join("bin")
            .join(script.file_name()?);
        let named = std::fs::read_to_string(&script)
            .ok()?
            .contains(program.to_str()?);
        in_store(&program).filter(|program| named && !hooked && is_linker_program(program))
    };
    let Some(program) = wrapped() else {
        bail!(
            "the linker driver runs `{}`, which is not a compiled program",
            script.display()
        );
    };
    let mut options = BTreeMap::new();
    for (name, value) in environment {
        let Some(name) = name.to_str() else {
            continue;
        };
        // It drops paths by where the build's temporary directories are.
        if name == "NIX_ENFORCE_PURITY" && value == "1" {
            bail!("`NIX_ENFORCE_PURITY` makes the linker depend on the build directory");
        }
        if !NIX_LINK_VARIABLES
            .iter()
            .any(|variable| name.starts_with(variable))
        {
            continue;
        }
        // The wrapper of `cc` adds these options once it has a file to link,
        // which a dry run has not. They can select another linker.
        let hidden = ["NIX_CFLAGS_LINK", "NIX_CXXSTDLIB_LINK"]
            .iter()
            .any(|variable| name.starts_with(variable));
        let value = value.to_str().filter(|value| {
            if hidden {
                value.trim().is_empty()
            } else {
                !name.starts_with("NIX_LDFLAGS") || reads_only_the_store(value, store)
            }
        });
        let Some(value) = value else {
            bail!("`{name}` has an option that mbx cannot describe");
        };
        options.insert(name.to_owned(), value.to_owned());
    }
    Ok((program, options))
}

/// Whether the linker options in `value` read nothing outside the `store`.
///
/// Only options known to read nothing, and directories, are accepted. Any other
/// word can name a file, or a library that is looked up elsewhere.
fn reads_only_the_store(value: &str, store: &Path) -> bool {
    // The wrapper leaves the value unquoted, so its shell expands patterns.
    if value.contains(['*', '?', '[']) {
        return false;
    }
    let in_store = |path: &Path| {
        path.is_absolute()
            && path
                .canonicalize()
                .is_ok_and(|path| path.starts_with(store))
    };
    let mut words = value.split_ascii_whitespace();
    while let Some(word) = words.next() {
        let described = if VALUED_LINK_OPTIONS.contains(&word) {
            words.next().is_some()
        } else if word == "-rpath" {
            // The linker looks there for what a shared library needs. A shell
            // names the directory it would install to, which need not exist.
            words.next().is_some_and(|paths| {
                paths.split(':').map(Path::new).all(|path| {
                    in_store(path) || (path.is_absolute() && path.symlink_metadata().is_err())
                })
            })
        } else if let Some(directory) = word.strip_prefix("-L") {
            in_store(Path::new(directory))
        } else {
            PLAIN_LINK_OPTIONS.contains(&word)
                || (!word.contains('/')
                    && PLAIN_LINK_PREFIXES
                        .iter()
                        .any(|option| word.starts_with(option)))
        };
        if !described {
            return false;
        }
    }
    true
}

/// The linker the driver finds in a `-B` directory, where the first one that
/// has the name wins. An absolute `-fuse-ld` is not searched for.
fn prefixed_linker(prefixes: &[DriverPrefix], fuse_ld: Option<&str>) -> Option<Located> {
    let name = match fuse_ld {
        Some(selection) => format!("ld.{selection}"),
        None => "ld".to_owned(),
    };
    prefixes
        .iter()
        .find(|prefix| prefix.linkers.contains_key(name.as_str()))
        .map(|prefix| Located::named(prefix.directory.join(name)))
}

/// Whether the driver's search for programs and objects reaches into the
/// working directory.
///
/// GCC searches every element of `COMPILER_PATH` and `LIBRARY_PATH` as
/// given, and an empty element as `.`, so an element without a root names a
/// directory that moves with the process; a `GCC_EXEC_PREFIX` without a root
/// moves the same way. The environment is the whole answer: the driver is
/// not asked, because this decides whether a recorded identity can be looked
/// up at all. The variables are read as the driver receives them, bytes and
/// all, so a value that is not UTF-8 is still searched for a rootless element.
fn search_depends_on_working_directory(
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    ["COMPILER_PATH", "LIBRARY_PATH"].iter().any(|name| {
        variable(name).is_some_and(|value| {
            std::env::split_paths(&value).any(|directory| !directory.has_root())
        })
    }) || variable("GCC_EXEC_PREFIX").is_some_and(|prefix| !Path::new(&prefix).has_root())
}

/// The working directory as an identity key: the path itself when it is
/// UTF-8, and otherwise its bytes spelled out, so two directories that differ
/// only where a lossy conversion would replace a byte still key apart. No
/// absolute path begins with the marker, so the two spellings cannot meet.
fn working_directory_key(directory: &Path) -> String {
    match directory.to_str() {
        Some(directory) => directory.to_owned(),
        None => format!(
            "hex:{}",
            hex::encode(directory.as_os_str().as_encoded_bytes())
        ),
    }
}

/// Where the driver looks for programs and for startup objects, in the
/// order it looks, as `-print-search-dirs` reports them.
///
/// This is the map the pins have to cover. A linker or a CRT object the
/// driver names today was found in one of these directories, or in none of
/// them; a same-named file appearing in an earlier one would be found first
/// tomorrow, under an unchanged `COMPILER_PATH` or `LIBRARY_PATH`, with the
/// file the probe pinned still exactly as it was. So every candidate the
/// search rejected on its way is pinned too, absent as it is. A driver that
/// cannot report its search directories leaves the identity unpinned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SearchDirs {
    programs: Vec<PathBuf>,
    libraries: Vec<PathBuf>,
}

fn search_dirs(driver: &Path) -> Option<SearchDirs> {
    // The field names are translated strings in GCC, so the question is
    // asked in the C locale, and an answer without both lists is no map:
    // a driver that accepts the flag but prints something else would
    // otherwise pass for one that searched nowhere.
    let output = Command::new(driver)
        .arg("-print-search-dirs")
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_search_dirs(&String::from_utf8_lossy(&output.stdout))
}

/// A directory without a root comes back under the working directory. GCC
/// searches an empty element of `LIBRARY_PATH` or `COMPILER_PATH` as the
/// current directory and reports it as `./`, and WSL sets
/// `LIBRARY_PATH=/usr/lib/wsl/lib:` with exactly that trailing empty element
/// on every shell. The driver ran with this process's working directory, so
/// that is the directory it searched; a pin has to say so, because pins are
/// checked later from other working directories, where `./crt1.o` would name
/// a different file in every checkout. A working directory that cannot be
/// read leaves no map at all rather than a relative pin: the identity is then
/// probed again next session, which is the safe side.
fn parse_search_dirs(text: &str) -> Option<SearchDirs> {
    let list = |field: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(field))
            .map(|value| value.trim().trim_start_matches('='))
            .and_then(|value| {
                std::env::split_paths(value)
                    .filter(|directory| !directory.as_os_str().is_empty())
                    .map(|directory| {
                        if directory.has_root() {
                            Ok(directory)
                        } else {
                            std::path::absolute(&directory)
                        }
                    })
                    .collect::<std::io::Result<Vec<_>>>()
                    .ok()
            })
            .filter(|directories| !directories.is_empty())
    };
    Some(SearchDirs {
        programs: list("programs:")?,
        libraries: list("libraries:")?,
    })
}

/// Whether `candidate` is the file the driver printed as `found`.
///
/// The driver prints the directory it searched joined to the name, so the
/// two usually compare equal as written; a directory listed under one
/// spelling and printed under another is settled on disk.
fn same_file(candidate: &Path, found: &Path) -> bool {
    candidate == found
        || matches!(
            (std::fs::canonicalize(candidate), std::fs::canonicalize(found)),
            (Ok(left), Ok(right)) if left == right
        )
}

/// Pin `found`, which a search for `name` through `directories` in order
/// produced, together with every candidate that search rejected first.
///
/// A file the search never reached is not pinned: it could not shadow the
/// one found. A `found` that is under none of the directories, which a
/// `-B` prefix can produce, pins every candidate and itself.
fn pin_search(pins: &mut Pins, name: &OsStr, found: &Path, directories: &[PathBuf]) {
    for directory in directories {
        let candidate = directory.join(name);
        let present = pins.add(&candidate);
        if pins.0.is_none() || candidate == found || (present && same_file(&candidate, found)) {
            return;
        }
    }
    pins.add(found);
}

/// A program the probe resolved, and where a search for it looked first.
///
/// A name found on PATH is pinned with every place the search passed over
/// on the way: a linker appearing in one of those would be the one found
/// next time, under the same PATH string, and the identity must notice.
#[derive(Debug)]
struct Located {
    path: PathBuf,
    pins: Pins,
}

impl Located {
    /// A program named outright, pinned by itself.
    fn named(path: PathBuf) -> Self {
        let mut pins = Pins::default();
        pins.add(&path);
        Self { path, pins }
    }

    /// A program the driver was asked for by `name`, given what it printed:
    /// an absolute path it found in one of its own program directories, or
    /// the bare name, meaning it would leave the search to PATH when it
    /// runs. Either way the directories the driver searched first are
    /// pinned, and so are the ones on PATH before the program when PATH is
    /// where it was found.
    fn program(name: &OsStr, printed: &Path, search: Option<&SearchDirs>) -> Result<Self> {
        let programs = search.map(|search| search.programs.as_slice());
        if printed.is_absolute() {
            let mut pins = Pins::default();
            match programs {
                Some(programs) => pin_search(&mut pins, name, printed, programs),
                None => pins.0 = None,
            }
            return Ok(Self {
                path: printed.to_path_buf(),
                pins,
            });
        }
        let mut pins = Pins::default();
        match programs {
            Some(programs) => {
                for directory in programs {
                    pins.add(&directory.join(name));
                }
            }
            None => pins.0 = None,
        }
        let searched = Located::searched(name)?;
        pins.extend(searched.pins);
        Ok(Self {
            path: searched.path,
            pins,
        })
    }

    /// A program found by searching PATH for `name`, pinned by itself and by
    /// every candidate the search rejected before it.
    fn searched(name: &OsStr) -> Result<Self> {
        let path = which::which(name)
            .wrap_err_with(|| format!("failed to find `{}`", name.to_string_lossy()))?;
        let mut pins = Pins::default();
        if let Some(search) = std::env::var_os("PATH") {
            for directory in std::env::split_paths(&search) {
                if Some(directory.as_path()) == path.parent() {
                    break;
                }
                pins.add(&directory.join(name));
            }
        }
        pins.add(&path);
        Ok(Self { path, pins })
    }
}

/// The files a probe has read, or nothing once one of them could not be
/// described.
///
/// The probe itself is unaffected: a file the filesystem will not describe
/// is still run or hashed as before, and the identity it contributes to is
/// as valid as ever. It is only not one a later session can trust without
/// probing again, so it is kept for this session alone.
#[derive(Debug, Clone)]
struct Pins(Option<Vec<PinnedFile>>);

impl Default for Pins {
    fn default() -> Self {
        Self(Some(Vec::new()))
    }
}

impl Pins {
    /// Return whether the candidate exists, retaining absence pins as well.
    fn add(&mut self, path: &Path) -> bool {
        let Some(pins) = &mut self.0 else {
            return false;
        };
        let Some(pin) = PinnedFile::describe(path) else {
            self.0 = None;
            return false;
        };
        let present = pin.state.is_some();
        pins.push(pin);
        present
    }

    fn extend(&mut self, more: Pins) {
        match (&mut self.0, more.0) {
            (Some(pins), Some(more)) => pins.extend(more),
            _ => self.0 = None,
        }
    }

    fn into_vec(self) -> Vec<PinnedFile> {
        self.0.unwrap_or_default()
    }
}

fn find_recorded(
    driver: &Path,
    environment: &BTreeMap<String, Option<String>>,
) -> Result<Option<LinkerIdentity>> {
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: driver.to_path_buf(),
        environment: environment.clone(),
    }])?;
    let Some(AgentResponse::ExecutableIdentity { stdout }) = responses.into_iter().next() else {
        bail!("cache agent did not return the linker identity");
    };
    stdout
        .map(|stdout| serde_json::from_slice(&stdout).wrap_err("invalid recorded linker identity"))
        .transpose()
}

fn record(
    driver: &Path,
    environment: &BTreeMap<String, Option<String>>,
    identity: &LinkerIdentity,
    pins: Vec<PinnedFile>,
) -> Result<()> {
    let responses = session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable: driver.to_path_buf(),
        environment: environment.clone(),
        stdout: canonical_json(identity)?,
        pins,
    }])?;
    match responses.into_iter().next() {
        Some(AgentResponse::ExecutableIdentity { .. }) => Ok(()),
        Some(AgentResponse::Error { message }) => bail!(message),
        _ => bail!("cache agent returned an unexpected linker identity response"),
    }
}

/// Describe the linker, and name the files the description was read from.
///
/// Those files pin the identity across sessions: the driver, the linker it
/// names, and the objects it places, each described as the probe reads it.
/// A platform whose identity comes from tools rather than files -- a Windows
/// toolset, a macOS SDK -- pins nothing and is probed every session.
fn probe(
    driver: &Path,
    selected: Option<&Located>,
    prefixes: &[DriverPrefix],
    search: Option<&SearchDirs>,
) -> Result<(LinkerIdentity, Vec<PinnedFile>)> {
    if cfg!(windows) {
        return Ok((probe_windows(driver)?, Vec::new()));
    }
    let mut pins = Pins::default();
    pins.add(driver);
    require_no_collect2_override(search)?;
    for path in collect2_overrides(search) {
        pins.add(&path);
    }
    let (mut linker_version, linker) = linker_version(driver, selected, search)?;
    pins.extend(linker);
    if let Some((content, collect2)) = named_gcc_collect2(driver, search)? {
        pins.extend(collect2);
        linker_version = format!("{linker_version}; collect2 {content}");
    }
    for prefix in prefixes {
        linker_version = format!("{linker_version}; -B{}", prefix.contents(&mut pins)?);
    }
    let (crt_objects, objects) = crt_objects(driver, search)?;
    pins.extend(objects);
    let sdk = sdk_identity()?;
    let pins = if sdk.is_some() {
        Vec::new()
    } else {
        pins.into_vec()
    };
    let identity = LinkerIdentity {
        driver: driver
            .to_str()
            .ok_or_else(|| jdx_err::err!("the linker driver path is not valid UTF-8"))?
            .to_owned(),
        driver_version: run(driver, &["--version"])?,
        linker_version,
        crt_objects,
        sdk,
        deployment_target: std::env::var("MACOSX_DEPLOYMENT_TARGET").ok(),
    };
    Ok((identity, pins))
}

/// Whether `linker` names the `rust-lld` that ships with rustc.
fn is_rust_lld(linker: &Path) -> bool {
    linker
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("rust-lld"))
}

/// Whether a linker is named without any directory.
fn is_bare_name(linker: &Path) -> bool {
    linker.components().count() == 1
}

/// Find the `rust-lld` that `rustc` ships, which is not on PATH: rustc adds
/// its own tool directory to the linker's search path, so a bare `rust-lld`
/// works for Cargo and has to be found the same way here. Asked of the
/// compiler that is compiling, never of whichever `rustc` PATH names.
fn bundled_rust_lld(
    linker: &Path,
    rustc: &OsStr,
    sysroot: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let rustc = Path::new(rustc);
    // A question the compiler cannot answer is not the same as a linker it
    // does not ship: only the second lets PATH be searched, since in the
    // first the linker rustc runs is unknown and no identity can vouch for it.
    let report = run(rustc, &["-vV"]).wrap_err("could not ask rustc for its host")?;
    let host = report
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or_else(|| jdx_err::err!("rustc did not report its host"))?
        .trim()
        .to_owned();
    let Some(file_name) = linker.file_name() else {
        return Ok(None);
    };
    let mut name = file_name.to_owned();
    // Windows adds `.exe` to a program named without an extension.
    if linker.extension().is_none() {
        name.push(".exe");
    }
    let in_sysroot = |sysroot: &Path| -> Option<PathBuf> {
        // Absolute, because the identity is recorded under this path and a
        // relative one means a different file in every package directory.
        let candidate = std::path::absolute(
            sysroot
                .join("lib")
                .join("rustlib")
                .join(&host)
                .join("bin")
                .join(&name),
        )
        .ok()?;
        candidate.is_file().then_some(candidate)
    };
    // rustc searches an explicit `--sysroot` first and then its own, so the
    // compiler's is asked only when the explicit one does not supply it.
    if let Some(found) = sysroot.and_then(in_sysroot) {
        return Ok(Some(found));
    }
    let default =
        run(rustc, &["--print", "sysroot"]).wrap_err("could not ask rustc for its sysroot")?;
    Ok(in_sysroot(Path::new(&default)))
}

/// Resolve the compiler banner and SDK identity for a Windows link.
///
/// MSVC `link.exe` always requires both `cl.exe` and a Visual Studio / Windows
/// SDK version identity. When linking with `lld-link` or `rust-lld` on a
/// Visual-Studio-free host (such as an `xwin` sysroot passed through `LIB`),
/// `cl.exe` and the VS SDK variables are absent while the linker version and
/// the hashed CRT/UCRT and core Windows SDK import libraries from
/// `windows_crt_objects()` pin the link ABI. Falling back without a Windows SDK
/// version identity requires `kernel32.lib` to have been found and hashed so
/// the SDK cannot go completely unpinned.
fn resolve_windows_driver_and_sdk(
    is_lld: bool,
    linker_version: &str,
    has_kernel32: bool,
    probe_cl: impl FnOnce() -> Result<String>,
    probe_sdk: impl FnOnce() -> Result<String>,
) -> Result<(String, String)> {
    let driver_version = match probe_cl() {
        Ok(version) => version,
        Err(_) if is_lld => linker_version.to_owned(),
        Err(error) => return Err(error),
    };
    let sdk = match probe_sdk() {
        Ok(sdk) => sdk,
        Err(_) if is_lld && has_kernel32 => "crt-sdk-digests".to_owned(),
        Err(error) if is_lld => {
            return Err(error.wrap_err(
                "Windows SDK identity could not be determined and `kernel32.lib` was not found",
            ));
        }
        Err(error) => return Err(error),
    };
    Ok((driver_version, sdk))
}

/// Bind a Windows link to the MSVC/LLVM linker, toolset, SDK, and CRT import
/// libraries selected by the developer environment.
fn probe_windows(linker: &Path) -> Result<LinkerIdentity> {
    let is_rust_lld = is_rust_lld(linker);
    let is_lld = is_rust_lld
        || linker
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("lld-link"));
    // The generic `rust-lld` driver refuses `--version` until it is told which
    // linker to act as.
    let probe_arguments: &[&str] = if is_rust_lld {
        &["-flavor", "link", "--version"]
    } else if is_lld {
        &["--version"]
    } else {
        &["/?"]
    };
    // The generic LLD driver must answer successfully: a failure's first
    // diagnostic line is not a version, and two linkers failing alike would
    // share an identity.
    let linker_report = if is_rust_lld {
        run(linker, probe_arguments)?
    } else {
        run_allowing_status(linker, probe_arguments)?
    };
    if !is_lld && !linker_report.contains("Microsoft (R) Incremental Linker") {
        bail!(
            "{} is not the MSVC linker, so the link cannot be identified",
            linker.display()
        );
    }
    let mut linker_version = linker_report
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned();
    // A version line does not tell two builds of `rust-lld` apart, and a
    // copy can be replaced in place, so its bytes join the identity.
    if is_rust_lld {
        let digest = CacheDigest::blake3_file(linker)
            .wrap_err_with(|| format!("failed to hash the linker {}", linker.display()))?;
        linker_version = format!("{linker_version}; content={digest:?}");
    }
    let crt_objects = windows_crt_objects()?;
    let has_kernel32 = crt_objects.contains_key("kernel32.lib");
    let (driver_version, sdk) = resolve_windows_driver_and_sdk(
        is_lld,
        &linker_version,
        has_kernel32,
        || {
            let cl = msvc_tool("cl.exe")
                .wrap_err("failed to find `cl.exe` for the MSVC toolchain identity")?;
            let report = run_allowing_status(&cl, &["/Bv"])?;
            msvc_toolset_identity(&report)
                .ok_or_else(|| jdx_err::err!("{} did not report its compiler passes", cl.display()))
        },
        windows_sdk_identity,
    )?;
    Ok(LinkerIdentity {
        driver: linker
            .to_str()
            .ok_or_else(|| jdx_err::err!("the linker path is not valid UTF-8"))?
            .to_owned(),
        driver_version,
        linker_version,
        crt_objects,
        sdk: Some(sdk),
        deployment_target: None,
    })
}

/// Reduce a `cl.exe /Bv` report to the compiler passes it lists and their
/// versions, or `None` when it does not list `cl.exe`.
///
/// The rest of the report is prose in the toolset's language, written in the
/// console's code page, so hashing it gave one compiler a different identity in
/// each console. Only the file names, the directories naming the host and
/// target architectures, and the version numbers are read.
fn msvc_toolset_identity(report: &str) -> Option<String> {
    let mut identity = String::new();
    let mut lists_cl = false;
    for line in report.lines() {
        let line = line.trim();
        // ASCII lowercasing keeps every byte offset.
        let lower = line.to_ascii_lowercase();
        // The last one: a directory can carry either extension too.
        let Some(end) = [".exe", ".dll"]
            .iter()
            .flat_map(|extension| lower.match_indices(extension))
            .map(|(start, extension)| start + extension.len())
            .filter(|&end| {
                !lower[end..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '\\')
            })
            .max()
        else {
            continue;
        };
        let Some(version) = lower[end..]
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .rfind(|run| run.split('.').filter(|part| !part.is_empty()).count() >= 3)
        else {
            continue;
        };
        let mut components: Vec<&str> = lower[..end].rsplit(['\\', '/']).take(3).collect();
        let name = components[0];
        // The message resources carry the language, not the compiler.
        if components.len() < 2 || name == "clui.dll" {
            continue;
        }
        lists_cl |= name == "cl.exe";
        components.reverse();
        identity.push_str(&format!("{} {version}\n", components.join("/")));
    }
    lists_cl.then_some(identity)
}

/// Locate one MSVC tool in the developer environment rustc itself uses.
///
/// GitHub's Windows runners do not consistently put `cl.exe` on the Git Bash
/// `PATH`, and that path may contain an unrelated GNU `link.exe`. Visual
/// Studio's environment variables name the selected toolset unambiguously.
fn msvc_tool(name: &str) -> Result<PathBuf> {
    let tools = std::env::var_os("VCToolsInstallDir")
        .map(PathBuf::from)
        .or_else(visual_studio_tools_dir);
    if let Some(root) = tools {
        let host = std::env::var("VSCMD_ARG_HOST_ARCH")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(native_msvc_arch);
        let target = selected_msvc_arch();
        let candidate = root
            .join("bin")
            .join(format!("Host{host}"))
            .join(target)
            .join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(which::which(name)?)
}

fn selected_msvc_arch() -> String {
    std::env::var("VSCMD_ARG_TGT_ARCH")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(native_msvc_arch)
}

/// Ask Visual Studio Installer which MSVC toolset rustc will use when no
/// developer-shell environment has been exported.
///
/// Asked once per build rather than once per link. Every wrapper that links
/// needs the answer before it can even look up the linker identity the
/// session already holds, and a probe needs it four times over; `vswhere.exe`
/// is a process each time, which a build with dozens of build scripts and
/// procedural macros starting together pays for in the wrappers that gate
/// everything after them. So the answer is kept for the life of this process,
/// and between the processes of one build by the agent, beside the linker
/// identity it leads to. It is not kept across builds: nothing on disk pins
/// which toolset the installer would name next time.
fn visual_studio_tools_dir() -> Option<PathBuf> {
    static TOOLS: OnceLock<Option<PathBuf>> = OnceLock::new();
    TOOLS
        .get_or_init(|| {
            if !cfg!(windows) {
                return None;
            }
            let program_files = std::env::var_os("ProgramFiles(x86)")
                .or_else(|| std::env::var_os("ProgramFiles"))?;
            let vswhere = PathBuf::from(program_files)
                .join("Microsoft Visual Studio")
                .join("Installer")
                .join("vswhere.exe");
            tools_dir_asked_once(
                || find_recorded_tools_dir(&vswhere),
                || ask_vswhere(&vswhere),
                |tools| record_tools_dir(&vswhere, tools),
            )
        })
        .clone()
}

/// The toolset directory the build already knows, or else the installer's
/// answer, left where the build's next process finds it.
///
/// A lookup that fails records nothing: the next process asks again, as every
/// process did before the answer was kept.
fn tools_dir_asked_once(
    recorded: impl FnOnce() -> Option<PathBuf>,
    ask: impl FnOnce() -> Option<PathBuf>,
    record: impl FnOnce(&Path),
) -> Option<PathBuf> {
    if let Some(tools) = recorded() {
        return Some(tools);
    }
    let tools = ask()?;
    record(&tools);
    Some(tools)
}

fn ask_vswhere(vswhere: &Path) -> Option<PathBuf> {
    let output = Command::new(vswhere)
        .args([
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let installation = String::from_utf8(output.stdout).ok()?;
    let installation = PathBuf::from(installation.trim());
    let version = std::fs::read_to_string(
        installation.join("VC/Auxiliary/Build/Microsoft.VCToolsVersion.default.txt"),
    )
    .ok()?;
    Some(installation.join("VC/Tools/MSVC").join(version.trim()))
}

/// What an earlier process of this build recorded as the installer's answer.
///
/// Kept in the agent's executable-identity memo under `vswhere.exe` itself,
/// with no environment and no pinned files, which is what makes it an answer
/// for this build only. Any failure to ask is the same as nothing recorded.
fn find_recorded_tools_dir(vswhere: &Path) -> Option<PathBuf> {
    let responses = session::request_agent(&[AgentRequest::FindExecutableIdentity {
        executable: vswhere.to_path_buf(),
        environment: BTreeMap::new(),
    }])
    .ok()?;
    match responses.into_iter().next()? {
        AgentResponse::ExecutableIdentity { stdout } => recorded_tools_dir(&stdout?),
        _ => None,
    }
}

/// Read a recorded answer back. Only an absolute path is one: the directory is
/// about to be searched for `link.exe`, and a relative one would be searched
/// from wherever this compilation happens to run.
fn recorded_tools_dir(recorded: &[u8]) -> Option<PathBuf> {
    let tools = PathBuf::from(std::str::from_utf8(recorded).ok()?);
    tools.is_absolute().then_some(tools)
}

fn record_tools_dir(vswhere: &Path, tools: &Path) {
    // A path that is not UTF-8 is simply asked for again by the next process.
    let Some(tools) = tools.to_str() else {
        return;
    };
    let _ = session::request_agent(&[AgentRequest::StoreExecutableIdentity {
        executable: vswhere.to_path_buf(),
        environment: BTreeMap::new(),
        stdout: tools.as_bytes().to_vec(),
        pins: Vec::new(),
    }]);
}

fn native_msvc_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "x86",
        "aarch64" => "arm64",
        other => other,
    }
    .to_owned()
}

fn run_allowing_status(program: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .wrap_err_with(|| format!("failed to run {}", program.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let reported = text.trim();
    if reported.is_empty() {
        bail!("{} {arguments:?} reported nothing", program.display());
    }
    Ok(reported.to_owned())
}

fn windows_sdk_identity() -> Result<String> {
    let mut values = ["VCToolsVersion", "WindowsSDKVersion", "UCRTVersion"]
        .into_iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| format!("{name}={value}"))
        })
        .collect::<Vec<_>>();
    if !values
        .iter()
        .any(|value| value.starts_with("VCToolsVersion="))
        && let Some(version) = std::env::var_os("VCToolsInstallDir")
            .map(PathBuf::from)
            .or_else(visual_studio_tools_dir)
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
    {
        values.push(format!("VCToolsVersion={}", version.to_string_lossy()));
    }
    if !values
        .iter()
        .any(|value| value.starts_with("WindowsSDKVersion="))
        && let Some((_, version)) = windows_sdk_root_and_version()
    {
        values.push(format!("WindowsSDKVersion={version}"));
    }
    if values.len() < 2 {
        bail!("the MSVC toolset and Windows SDK versions could not be identified");
    }
    Ok(values.join("; "))
}

#[cfg(test)]
fn windows_sdk_identity_for(lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
    let values = ["VCToolsVersion", "WindowsSDKVersion", "UCRTVersion"]
        .into_iter()
        .filter_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(|value| format!("{name}={value}"))
        })
        .collect::<Vec<_>>();
    if values.len() < 2 {
        bail!("the MSVC toolset and Windows SDK versions could not be identified");
    }
    Ok(values.join("; "))
}

fn windows_crt_objects() -> Result<BTreeMap<String, CacheDigest>> {
    let mut directories = std::env::var_os("LIB")
        .map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_default();
    let arch = selected_msvc_arch();
    if let Some(tools) = std::env::var_os("VCToolsInstallDir")
        .map(PathBuf::from)
        .or_else(visual_studio_tools_dir)
    {
        directories.push(tools.join("lib").join(&arch));
    }
    if let Some((sdk, version)) = windows_sdk_root_and_version() {
        directories.push(sdk.join("Lib").join(&version).join("ucrt").join(&arch));
        directories.push(sdk.join("Lib").join(version).join("um").join(&arch));
    }
    windows_crt_objects_in(&directories)
}

fn windows_sdk_root_and_version() -> Option<(PathBuf, String)> {
    let root = std::env::var_os("WindowsSdkDir")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("ProgramFiles(x86)")
                .or_else(|| std::env::var_os("ProgramFiles"))
                .map(PathBuf::from)
                .map(|path| path.join("Windows Kits/10"))
        })?;
    let version = std::env::var("WindowsSDKVersion")
        .ok()
        .map(|version| version.trim_matches(['/', '\\']).to_owned())
        .filter(|version| !version.is_empty())
        .or_else(|| {
            let mut versions = std::fs::read_dir(root.join("Lib"))
                .ok()?
                .filter_map(Result::ok)
                .filter(|entry| entry.path().join("ucrt").is_dir())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect::<Vec<_>>();
            versions.sort();
            versions.pop()
        })?;
    Some((root, version))
}

fn windows_crt_objects_in(directories: &[PathBuf]) -> Result<BTreeMap<String, CacheDigest>> {
    // CRT/UCRT libraries plus the core Windows SDK import libraries that Rust's
    // standard library links against. Hashing the core SDK import libraries
    // pins the Windows SDK ABI on Visual-Studio-free hosts (such as `xwin`)
    // where `WindowsSDKVersion` is unset; less common SDK import libraries
    // outside this set are not hashed individually, so an SDK update that only
    // modifies an unlisted library without changing these core libraries would
    // not invalidate a VS-free cache key.
    const NAMES: &[&str] = &[
        "libcmt.lib",
        "libcmtd.lib",
        "msvcrt.lib",
        "msvcrtd.lib",
        "vcruntime.lib",
        "vcruntimed.lib",
        "ucrt.lib",
        "ucrtd.lib",
        "kernel32.lib",
        "advapi32.lib",
        "bcrypt.lib",
        "ntdll.lib",
        "ole32.lib",
        "shell32.lib",
        "user32.lib",
        "userenv.lib",
        "ws2_32.lib",
    ];
    let mut found = BTreeMap::<&str, PathBuf>::new();
    for dir in directories {
        let mut missing = Vec::new();
        for &name in NAMES {
            if found.contains_key(name) {
                continue;
            }
            let exact = dir.join(name);
            if exact.is_file() {
                found.insert(name, exact);
            } else {
                missing.push(name);
            }
        }
        if missing.is_empty() {
            break;
        }
        // Windows SDK import libraries (such as `Kernel32.Lib`) may differ in
        // casing from lowercase probe names on case-sensitive filesystems.
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut candidates = BTreeMap::<&str, Vec<PathBuf>>::new();
            for entry in entries.filter_map(Result::ok) {
                let entry_name = entry.file_name();
                let Some(entry_str) = entry_name.to_str() else {
                    continue;
                };
                if let Some(&matched) = missing
                    .iter()
                    .find(|&&name| entry_str.eq_ignore_ascii_case(name))
                {
                    let path = entry.path();
                    if path.is_file() {
                        candidates.entry(matched).or_default().push(path);
                    }
                }
            }
            for (name, mut paths) in candidates {
                paths.sort();
                if let Some(path) = paths.into_iter().next() {
                    found.insert(name, path);
                }
            }
        }
    }
    let mut resolved = BTreeMap::<String, CacheDigest>::new();
    for (name, path) in found {
        let digest = CacheDigest::blake3_file(&path)
            .wrap_err_with(|| format!("failed to hash Windows library {}", path.display()))?;
        resolved.insert(name.into(), digest);
    }
    if !resolved.keys().any(|name| name.starts_with("vcruntime"))
        || !resolved.keys().any(|name| name.starts_with("ucrt"))
    {
        bail!("the MSVC and Universal CRT libraries could not both be identified");
    }
    Ok(resolved)
}

/// Resolve a `-fuse-ld=<name>` selection to the linker binary the driver
/// will invoke. The driver answers from its own search path first, which
/// covers COMPILER_PATH and toolchain-internal linkers; a name it does not
/// know falls back to PATH. An absolute selection names the linker directly.
fn resolve_fuse_ld(driver: &Path, selection: &str, search: Option<&SearchDirs>) -> Result<Located> {
    if Path::new(selection).is_absolute() {
        return Ok(Located::named(PathBuf::from(selection)));
    }
    let name = format!("ld.{selection}");
    let argument = format!("-print-prog-name={name}");
    let printed = run(driver, &[argument.as_str()])
        .wrap_err_with(|| format!("the linker driver named nothing for `{name}`"))?;
    let candidate = PathBuf::from(&printed);
    let printed = if candidate.is_absolute() && candidate.exists() {
        candidate
    } else {
        PathBuf::from(&name)
    };
    Located::program(OsStr::new(&name), &printed, search).wrap_err_with(|| {
        format!(
            "`-fuse-ld={selection}` selects `{name}`, which neither the driver nor PATH provides"
        )
    })
}

/// The link a driver runs when nothing on its command line selects a linker.
#[derive(Debug)]
struct DriverLink {
    linker: Located,
    /// Digest of the linker, the link command, and the objects it names. One
    /// path and version can stand for different linkers, and a Clang
    /// configuration file or a GCC specs file can add options and objects to
    /// every link. Nothing else in the key would show any of it.
    content: CacheDigest,
    /// State of the driver, of the configuration it read, and of every file
    /// in `content`. One replaced for the link and put back after it leaves
    /// the content as it was, but not this.
    state: String,
}

/// Ask the driver which link it would run by default, given the options in
/// `mode` that say what kind of link it is and the `-B` directories it searches
/// first.
///
/// `-print-prog-name=ld` is not the answer: a configuration file, a specs
/// file, or a build-time default can select another linker, and the driver
/// still prints the `ld` it would have run without it. A dry run shows the
/// command itself.
fn resolve_driver_link(
    driver: &Path,
    mode: &[&str],
    prefixes: &[DriverPrefix],
    search: Option<&SearchDirs>,
) -> Result<DriverLink> {
    // `-lc` is an input that needs no file, which a dry run requires.
    let output = Command::new(driver)
        .arg("-###")
        .args(mode)
        .args(prefixes.iter().map(|prefix| {
            let mut option = OsString::from("-B");
            option.push(&prefix.directory);
            option
        }))
        .arg("-lc")
        .env("LC_ALL", "C")
        .output()
        .wrap_err_with(|| format!("failed to run {}", driver.display()))?;
    let report = String::from_utf8_lossy(&output.stderr);
    let command = output
        .status
        .success()
        .then(|| parse_link_command(&report))
        .flatten()
        .ok_or_else(|| {
            jdx_err::err!(
                "the linker driver {} did not say which linker it runs",
                driver.display()
            )
        })?;
    let program = Path::new(&command[0]);
    // GCC runs `collect2`, which reads `-fuse-ld` from its own command line
    // and then looks for the linker itself.
    let collect2 = program.file_name() == Some(OsStr::new("collect2"));
    let linker = if collect2 {
        if !program.is_absolute() || !is_linker_program(program) {
            bail!(
                "the linker driver runs `{}`, which is not a program mbx can describe",
                program.display()
            );
        }
        require_no_collect2_override(search)?;
        let selection = command
            .iter()
            .rev()
            .find_map(|word| word.strip_prefix("-fuse-ld="));
        match (prefixed_linker(prefixes, selection), selection) {
            (Some(located), _) => located,
            (None, Some(selection)) => resolve_fuse_ld(driver, selection, search)?,
            (None, None) => locate_printed(
                Path::new(
                    &run(driver, &["-print-prog-name=ld"])
                        .wrap_err("the linker driver named no linker")?,
                ),
                search,
            )?,
        }
    } else {
        locate_printed(program, search)?
    };
    let wrapper = (!is_linker_program(&linker.path))
        .then(|| nix_wrapper_link(&linker.path, Path::new(NIX_STORE), std::env::vars_os()))
        .transpose()?;
    let mut files = link_files(
        &linker.path,
        &command,
        &known_library_directories(prefixes, search),
    )?;
    if collect2 {
        files.push(program.to_owned());
    }
    let mut content = link_digest(&command, &files)?;
    if let Some((program, options)) = wrapper {
        content = CacheDigest::blake3(&canonical_json(&(
            content,
            link_digest(&[], std::slice::from_ref(&program))?,
            options,
        ))?);
        files.push(program);
    }
    let configuration = report.lines().filter_map(|line| {
        line.strip_prefix("Configuration file: ")
            .or_else(|| line.strip_prefix("Reading specs from "))
    });
    let state = std::iter::once(driver)
        .chain(configuration.map(Path::new))
        .chain(files.iter().map(PathBuf::as_path))
        .map(|path| Ok(format!("{} {}", path.display(), path_state(path)?)))
        .collect::<Result<Vec<_>>>()?
        .join("\n");
    Ok(DriverLink {
        linker,
        content,
        state,
    })
}

/// Refuse a GCC whose `collect2` would run a linker that nothing reports.
///
/// `collect2` looks for these two names before `ld`, even when `-fuse-ld`
/// selects another, in the directories GCC searches for programs. Those include
/// the ones in `COMPILER_PATH`. GCC still prints the `ld` it would have run.
fn require_no_collect2_override(search: Option<&SearchDirs>) -> Result<()> {
    if let Some(path) = collect2_overrides(search).find(|path| path.exists()) {
        bail!(
            "GCC runs `{}` in place of the linker it reports",
            path.display()
        );
    }
    Ok(())
}

/// Where `collect2` would find those linkers.
fn collect2_overrides(search: Option<&SearchDirs>) -> impl Iterator<Item = PathBuf> {
    search
        .into_iter()
        .flat_map(|search| &search.programs)
        .flat_map(|directory| ["real-ld", "collect-ld"].map(|name| directory.join(name)))
}

/// Digest the `collect2` that a driver named `gcc` links through, whichever
/// linker is selected, with the pins that say it is still the one found first.
///
/// The default `cc` can be GCC too. Its `collect2` is described only where a
/// dry run is: adding it here would change the key of every other Linux link.
/// A `gcc` that is really Clang, as on macOS, has none, and repeats the name.
/// A relative path is refused: it names another file in another directory.
fn named_gcc_collect2(
    driver: &Path,
    search: Option<&SearchDirs>,
) -> Result<Option<(String, Pins)>> {
    if driver.file_name() != Some(OsStr::new("gcc")) {
        return Ok(None);
    }
    let collect2 = PathBuf::from(run(driver, &["-print-prog-name=collect2"])?);
    if is_bare_name(&collect2) {
        return Ok(None);
    }
    if !collect2.is_absolute() || !is_linker_program(&collect2) {
        bail!(
            "GCC links through `{}`, which is not a program mbx can describe",
            collect2.display()
        );
    }
    let located = Located::program(OsStr::new("collect2"), &collect2, search)?;
    let digest = CacheDigest::blake3_file(&located.path)
        .wrap_err_with(|| format!("failed to hash {}", located.path.display()))?;
    Ok(Some((digest.hash, located.pins)))
}

/// Linker options that read no file and take no separate value.
const PLAIN_LINK_OPTIONS: &[&str] = &[
    "--as-needed",
    "--build-id",
    "--disable-new-dtags",
    "--eh-frame-hdr",
    "--enable-new-dtags",
    "--end-group",
    "--export-dynamic",
    "--fix-cortex-a53-835769",
    "--fix-cortex-a53-843419",
    "--gc-sections",
    "--no-add-needed",
    "--no-as-needed",
    "--no-copy-dt-needed-entries",
    "--no-dynamic-linker",
    "--no-undefined",
    "--pop-state",
    "--push-state",
    "--start-group",
    "-Bdynamic",
    "-Bstatic",
    "-Bsymbolic",
    "-EB",
    "-EL",
    "-X",
    "-export-dynamic",
    "-no-pie",
    "-pie",
    "-shared",
    "-static",
];

/// Linker options whose value is attached, and names nothing the linker reads
/// as an input.
const PLAIN_LINK_PREFIXES: &[&str] = &[
    "--build-id=",
    "--compress-debug-sections=",
    "--dynamic-linker=",
    "--hash-style=",
    "--icf=",
    "--sysroot=",
    "--threads=",
    "-O",
    "-dynamic-linker=",
    "-fuse-ld=",
    "-hash-style=",
    "-maarch64",
    "-melf",
];

/// Linker options followed by a value that is not an input.
const VALUED_LINK_OPTIONS: &[&str] = &["--dynamic-linker", "-dynamic-linker", "-m", "-o", "-z"];

/// The files a link command reads: the linker, and each one the command names.
///
/// A configuration file can also add a linker script, a response file, or a
/// library, and each can lead to more files. Only what is known to read
/// nothing else is described, and any other word refuses the link.
/// `library_directories` are the ones the driver searches by itself. Another
/// one would decide which file a library rustc links by name comes from.
fn link_files(
    linker: &Path,
    command: &[String],
    library_directories: &BTreeSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut files = vec![linker.to_owned()];
    let mut words = command.iter().skip(1);
    while let Some(word) = words.next() {
        let word = word.as_str();
        let described = if VALUED_LINK_OPTIONS.contains(&word) {
            words.next();
            true
        } else if word == "-plugin" {
            let plugin = words.next().map(PathBuf::from);
            let plugin = plugin.filter(|plugin| plugin.is_absolute());
            let known = plugin.is_some();
            files.extend(plugin);
            known
        } else if let Some(value) = word.strip_prefix("-plugin-opt=") {
            // GCC names the `lto-wrapper` its plugin runs. Any other option
            // can name a file or a library.
            let wrapper = Path::new(value);
            let known = wrapper.is_absolute()
                && wrapper.file_name() == Some(OsStr::new("lto-wrapper"))
                && is_linker_program(wrapper);
            if known {
                files.push(wrapper.to_owned());
            }
            known
        } else if let Some(directory) = word.strip_prefix("-L") {
            std::fs::canonicalize(directory)
                .is_ok_and(|directory| library_directories.contains(&directory))
        } else if Path::new(word).is_absolute() {
            require_plain_object(Path::new(word))?;
            files.push(word.into());
            true
        } else {
            // `-lc` is the input the dry run was given.
            word == "-lc"
                || PLAIN_LINK_OPTIONS.contains(&word)
                || PLAIN_LINK_PREFIXES
                    .iter()
                    .any(|prefix| word.starts_with(prefix))
        };
        if !described {
            bail!("the linker driver adds `{word}` to every link, which mbx cannot describe");
        }
    }
    // glibc's `libc.so` is a script that names this archive next to it. The
    // probes describe the rest of libc, but not this.
    files.extend(
        command
            .iter()
            .filter_map(|word| word.strip_prefix("-L"))
            .map(|directory| Path::new(directory).join("libc_nonshared.a"))
            .find(|archive| archive.exists()),
    );
    Ok(files)
}

/// Digest a link command with the content of the files it reads.
fn link_digest(command: &[String], files: &[PathBuf]) -> Result<CacheDigest> {
    let contents = files
        .iter()
        .map(|path| {
            CacheDigest::blake3_file(path)
                .wrap_err_with(|| format!("failed to hash {}", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(CacheDigest::blake3(&canonical_json(&(command, contents))?))
}

/// Require an object or an archive. A shared library is refused because it can
/// name others the linker goes on to read, and any other file is read as a
/// script, which can do the same.
fn require_plain_object(path: &Path) -> Result<()> {
    use std::io::Read as _;

    let mut header = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(18).read_to_end(&mut header))
        .wrap_err_with(|| format!("failed to read {}", path.display()))?;
    // `e_type` is `ET_REL`, in either byte order.
    let object =
        header.starts_with(b"\x7fELF") && matches!(header.get(16..), Some([1, 0] | [0, 1]));
    if !object && !header.starts_with(b"!<arch>\n") {
        bail!(
            "the linker driver adds `{}` to every link, which is not an object or archive",
            path.display()
        );
    }
    Ok(())
}

/// Directories the driver searches for libraries without being configured to:
/// its own, those in `LIBRARY_PATH`, which Clang does not report, and the
/// `-B` directories, which are known to hold no library.
fn known_library_directories(
    prefixes: &[DriverPrefix],
    search: Option<&SearchDirs>,
) -> BTreeSet<PathBuf> {
    let environment = std::env::var_os("LIBRARY_PATH").unwrap_or_default();
    search
        .into_iter()
        .flat_map(|search| search.libraries.iter().cloned())
        .chain(std::env::split_paths(&environment))
        .chain(prefixes.iter().map(|prefix| prefix.directory.clone()))
        .filter_map(|directory| std::fs::canonicalize(directory).ok())
        .collect()
}

/// Locate a linker the driver printed: an absolute path, or a bare name that
/// it leaves to PATH. A relative path names a different file from one working
/// directory to another, so it identifies nothing.
fn locate_printed(printed: &Path, search: Option<&SearchDirs>) -> Result<Located> {
    if !printed.is_absolute() && !is_bare_name(printed) {
        bail!(
            "the linker driver runs `{}`, which depends on the working directory",
            printed.display()
        );
    }
    let name = printed
        .file_name()
        .ok_or_else(|| jdx_err::err!("the linker driver named no linker"))?;
    Located::program(name, printed, search)
        .wrap_err_with(|| format!("failed to find the linker `{}`", printed.display()))
}

/// Read the link command from what `-###` prints: each command on a line of
/// its own after a space, the link last.
fn parse_link_command(report: &str) -> Option<Vec<String>> {
    let line = report.lines().rfind(|line| line.starts_with(' '))?;
    let mut words = split_command(line)?;
    // GCC names a temporary file here, different on every run.
    words.retain(|word| !word.starts_with("-plugin-opt=-fresolution="));
    words
        .first()
        .is_some_and(|program| !program.is_empty())
        .then_some(words)
}

/// Split a printed command into words. Clang quotes every word and GCC only
/// those that need it; both escape with a backslash inside the quotes.
fn split_command(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut characters = line.chars().peekable();
    loop {
        while characters.next_if_eq(&' ').is_some() {}
        if characters.peek().is_none() {
            return Some(words);
        }
        let mut word = String::new();
        let mut quoted = false;
        loop {
            match characters.next() {
                Some('"') => quoted = !quoted,
                Some('\\') => word.push(characters.next()?),
                Some(' ') if !quoted => break,
                Some(character) => word.push(character),
                None if quoted => return None,
                None => break,
            }
        }
        words.push(word);
    }
}

/// Version of the linker the driver selects, as opposed to the driver itself,
/// and the pins that say which linker that was.
///
/// ld reports through stderr on some platforms and stdout on others, so both
/// are read; only the first line is kept, since later ones list supported
/// emulations that say nothing about the version.
fn linker_version(
    driver: &Path,
    selected: Option<&Located>,
    search: Option<&SearchDirs>,
) -> Result<(String, Pins)> {
    if let Some(located) = selected {
        let program = located.path.as_path();
        // Already resolved to the binary the driver invokes; pin both its
        // path and its version line: on content-addressed toolchains the
        // path alone identifies the build, and elsewhere the version line
        // names what a path cannot.
        let output = Command::new(program)
            .arg("-v")
            .output()
            .wrap_err_with(|| format!("failed to query the linker {}", program.display()))?;
        let combined = if output.stdout.is_empty() {
            output.stderr
        } else {
            output.stdout
        };
        let text = String::from_utf8_lossy(&combined);
        let version = text.lines().next().unwrap_or_default().trim();
        if version.is_empty() {
            bail!("{} reported no version", program.display());
        }
        return Ok((
            format!("{}: {version}", program.display()),
            located.pins.clone(),
        ));
    }
    // Asked of the driver rather than resolved from PATH: the `ld` a shell
    // would find is not necessarily the one this driver invokes, and a key
    // naming the wrong linker is worse than no key at all. A driver that
    // answers with a bare name is saying it would search PATH itself, so
    // the same search here names the file it would run.
    let named = PathBuf::from(
        run(driver, &["-print-prog-name=ld"]).wrap_err("the linker driver named no linker")?,
    );
    let located = Located::program(OsStr::new("ld"), &named, search)
        .wrap_err_with(|| format!("failed to find the linker `{}`", named.display()))?;
    let linker = located.path.as_path();
    let output = Command::new(linker)
        .arg("-v")
        .output()
        .wrap_err_with(|| format!("failed to query the linker {}", linker.display()))?;
    let combined = if output.stdout.is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    let text = String::from_utf8_lossy(&combined);
    let version = text.lines().next().unwrap_or_default().trim();
    if version.is_empty() {
        bail!("{} reported no version", linker.display());
    }
    Ok((version.to_owned(), located.pins))
}

/// Hash the startup objects and libc the driver resolves.
///
/// A probe that does not resolve is left out of the map, so a host that
/// resolves a different set keys differently. That alone is not enough: two
/// hosts failing the *same* probe would agree on a key without ever pinning
/// what that probe stood for. So the inputs a link cannot be described without
/// -- a startup object and a libc -- have to resolve, and a host where neither
/// does gets no identity and no cached link.
fn crt_objects(
    driver: &Path,
    search: Option<&SearchDirs>,
) -> Result<(BTreeMap<String, CacheDigest>, Pins)> {
    let placed = std::cell::RefCell::new(Pins::default());
    let objects = probe_files(&file_probes(), |name| {
        let resolved = run(driver, &[&format!("-print-file-name={name}")]).ok()?;
        let path = PathBuf::from(resolved.trim());
        // The driver echoes the name back when it cannot place it.
        if !path.is_absolute() {
            return None;
        }
        // Described before it is hashed, so the pin says what was hashed,
        // along with every library directory the driver looked in first.
        let mut placed = placed.borrow_mut();
        match search {
            Some(search) => pin_search(&mut placed, OsStr::new(name), &path, &search.libraries),
            None => placed.0 = None,
        }
        Some(path)
    })?;
    Ok((objects, placed.into_inner()))
}

/// Resolve each probe, hash what came back, and insist on the ones a key
/// cannot describe a link without.
fn probe_files(
    probes: &FileProbes,
    place: impl Fn(&str) -> Option<PathBuf>,
) -> Result<BTreeMap<String, CacheDigest>> {
    let resolved = probes
        .startup
        .iter()
        .chain(probes.libc)
        .chain(probes.rest)
        .filter_map(|name| {
            let digest = CacheDigest::blake3_file(&place(name)?).ok()?;
            Some(((*name).to_owned(), digest))
        })
        .collect::<BTreeMap<_, _>>();
    for (required, what) in [(probes.startup, "startup object"), (probes.libc, "libc")] {
        if !required.is_empty() && !required.iter().any(|name| resolved.contains_key(*name)) {
            bail!("the linker driver resolved no {what}, so its links cannot be identified");
        }
    }
    Ok(resolved)
}

/// Identity of the SDK a link builds against, where the platform has one.
///
/// The build version is what changes when Apple ships new libraries under an
/// unchanged SDK version, so it is the half that matters most here. A host that
/// cannot report it gets no identity rather than one that omits the SDK: two
/// such hosts would otherwise agree on a key while linking against different
/// system libraries.
/// Written for every platform and gated with `cfg!` rather than `#[cfg]`, for
/// the same reason as the probe tables: code only one platform compiles is
/// code only that platform's CI can find a mistake in.
fn sdk_identity() -> Result<Option<String>> {
    sdk_identity_for(std::env::var("SDKROOT").ok())
}

/// Split from the environment it usually reads so that a test can ask about an
/// SDK without setting a variable every other test in the process would see.
fn sdk_identity_for(root: Option<String>) -> Result<Option<String>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let describe = || {
        // Every question is asked of the SDK the link will actually use, which
        // `SDKROOT` names when it is set. Asking for `macosx` regardless would
        // report the default SDK's version beside another SDK's path, so the
        // key would describe an SDK no link was made against.
        let sdk = root.as_deref().unwrap_or("macosx");
        let version = xcrun(&["--sdk", sdk, "--show-sdk-version"])?;
        let build = xcrun(&["--sdk", sdk, "--show-sdk-build-version"])?;
        let path = match &root {
            Some(root) => root.clone(),
            None => xcrun(&["--sdk", sdk, "--show-sdk-path"])?,
        };
        Some(format!("{path} {version} ({build})"))
    };
    let from_store = || {
        let root = root.as_deref()?;
        store_sdk_identity(Path::new(root), Path::new(NIX_STORE))
    };
    describe().or_else(from_store).map(Some).ok_or_else(|| {
        jdx_err::err!("the macOS SDK could not be identified, so its links cannot be either")
    })
}

pub(crate) const NIX_STORE: &str = "/nix/store";

/// Identity of an SDK that `xcrun` cannot describe but that lives in a Nix
/// store, which is what nixpkgs' `apple-sdk` puts in `SDKROOT`.
///
/// A store entry is immutable and its name is derived from everything that
/// built it, so the entry's path already tells two SDKs apart; the version and
/// build read from the SDK's own files only make the key legible. Anything
/// outside the store, or not an SDK at all, is still refused: a path outside
/// the store can change under an unchanged name.
fn store_sdk_identity(root: &Path, store: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let store = store.canonicalize().ok()?;
    // The entry itself, `<store>/<hash>-<name>`, has to be part of the path,
    // or the store directory would vouch for whatever is put directly in it.
    let entry = root.strip_prefix(&store).ok()?.components().next()?;
    if !entry.as_os_str().to_str()?.contains('-') {
        return None;
    }
    let settings = std::fs::read(root.join("SDKSettings.json")).ok()?;
    let settings: serde_json::Value = serde_json::from_slice(&settings).ok()?;
    let version = settings.get("Version")?.as_str()?.trim();
    if version.is_empty() {
        return None;
    }
    let build =
        std::fs::read_to_string(root.join("System/Library/CoreServices/SystemVersion.plist"))
            .ok()
            .and_then(|plist| plist_string(&plist, "ProductBuildVersion"))
            .unwrap_or_else(|| "build unreported".to_owned());
    Some(format!("{} {version} ({build})", root.display()))
}

/// The string value of `key` in an XML property list. Binary plists yield
/// nothing, which leaves the build out of a key the store path already pins.
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let after_key = plist
        .split_once(&format!("<key>{key}</key>"))?
        .1
        .trim_start();
    let value = after_key
        .strip_prefix("<string>")?
        .split_once("</string>")?
        .0
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn xcrun(arguments: &[&str]) -> Option<String> {
    let output = Command::new("xcrun").args(arguments).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn run(program: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .wrap_err_with(|| format!("failed to run {}", program.display()))?;
    if !output.status.success() {
        bail!(
            "{} {arguments:?} failed: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    // A probe that answers with nothing describes nothing. Letting it through
    // would put an empty string in the key, which every host that failed the
    // same way would agree on.
    if reported.is_empty() {
        bail!("{} {arguments:?} reported nothing", program.display());
    }
    Ok(reported)
}

#[cfg(test)]
#[path = "linker_tests.rs"]
mod tests;
