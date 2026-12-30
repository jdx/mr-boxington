use super::SHIM_STAGING_NONCE;
use super::msvc::{self, MsvcEnvironment};
use super::{
    PATH_SHIM_NAMES, REAL_CC_ENV, REAL_CXX_ENV, RUSTC_SHIM_STEM, RUSTDOC_SHIM_STEM, is_same_binary,
    legacy_cc_shim_name,
};
use jdx_err::{Context, Result};
use log::{debug, warn};
use mbx_cache_cc::CcLanguage;
use mbx_cache_core::CacheDigest;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

pub(super) struct CcShims {
    /// Installed C shim and the compiler it stands in for, when there is one.
    pub(super) cc: Option<(PathBuf, PathBuf)>,
    /// The same for C++.
    pub(super) cxx: Option<(PathBuf, PathBuf)>,
    /// Target-specific compilers the build named, each behind its own shim.
    pub(super) targeted: Vec<TargetedCompiler>,
    /// What the host `cl.exe` needs when it was found off `PATH`.
    pub(super) msvc: Option<MsvcEnvironment>,
}

/// A compiler a cross build asked for by name, and the shim standing in for it.
#[derive(Clone)]
pub(super) struct TargetedCompiler {
    /// The `cc` crate variable that named it, such as `CC_aarch64-linux-musl`.
    pub(super) variable: String,
    /// File name of the shim installed for it, which is also its pin key.
    pub(super) shim_name: String,
    /// Absolute path to the shim.
    pub(super) shim: PathBuf,
    /// The compiler the build chose, which the shim execs.
    pub(super) real: PathBuf,
}

impl CcShims {
    /// Point build scripts at whichever shims were installed.
    ///
    /// A language with no compiler on the machine contributes nothing, so a C
    /// build on an image without a C++ compiler still gets its caching.
    pub(super) fn apply_host(&self, environment: &mut BTreeMap<String, String>) {
        for (installed, host, real) in [
            (&self.cc, "HOST_CC", REAL_CC_ENV),
            (&self.cxx, "HOST_CXX", REAL_CXX_ENV),
        ] {
            if let Some((shim, compiler)) = installed {
                environment.insert(host.into(), shim.to_string_lossy().into_owned());
                environment.insert(real.into(), compiler.to_string_lossy().into_owned());
            }
        }
    }

    /// Hand the shims what the host `cl.exe` they run needs, when it was not
    /// found on `PATH`. A shim applies it only to that compiler.
    pub(super) fn apply_msvc(&self, environment: &mut BTreeMap<String, String>) {
        if let Some(encoded) = self.msvc.as_ref().and_then(MsvcEnvironment::encode) {
            environment.insert(msvc::ENV.into(), encoded);
        }
    }

    /// Point each variable that named a cross compiler at its own shim.
    pub(super) fn apply_targeted(&self, environment: &mut BTreeMap<String, String>) {
        for targeted in &self.targeted {
            environment.insert(
                targeted.variable.clone(),
                targeted.shim.to_string_lossy().into_owned(),
            );
        }
    }

    /// Pins for the shims that stand in for a named cross compiler.
    ///
    /// They share the map the standalone shims use, which is what lets one
    /// shim binary serve several compilers: it looks itself up by the name it
    /// was invoked under.
    ///
    /// Each C compiler is pinned under its pre-rename name as well, because the
    /// name a build invokes is the one its makefiles recorded, which an older
    /// mbx may have written. See [`legacy_cc_shim_name`]. The names in
    /// [`earlier_targeted_shim_names`] are pinned for the same reason.
    pub(super) fn pins(&self) -> BTreeMap<String, PathBuf> {
        let mut pins = BTreeMap::new();
        for targeted in &self.targeted {
            let mut insert = |name: String| {
                if let Some(legacy) = legacy_cc_shim_name(&name) {
                    pins.insert(legacy, targeted.real.clone());
                }
                pins.insert(name, targeted.real.clone());
            };
            if let Some(language) = targeted_compiler_language(&targeted.variable) {
                for name in
                    earlier_targeted_shim_names(language, &targeted.variable, &targeted.real)
                {
                    insert(name);
                }
            }
            insert(targeted.shim_name.clone());
        }
        pins
    }
}

/// Whether an environment variable is how the `cc` crate names a compiler for
/// a particular target.
///
/// `TARGET_CC` and `TARGET_CXX` apply to whatever the build is cross-compiling
/// for; `CC_<target>` and `CXX_<target>` name one triple outright.
pub(super) fn targeted_compiler_language(variable: &str) -> Option<CcLanguage> {
    match variable {
        "TARGET_CC" => return Some(CcLanguage::C),
        "TARGET_CXX" => return Some(CcLanguage::Cxx),
        _ => {}
    }
    // `CXX_` first: `CC_` is not a prefix of it, but reading it the other way
    // round invites the mistake.
    for (prefix, language) in [("CXX_", CcLanguage::Cxx), ("CC_", CcLanguage::C)] {
        if let Some(target) = variable.strip_prefix(prefix)
            && is_target_triple(target)
        {
            return Some(language);
        }
    }
    None
}

/// Whether a variable suffix spells a target triple rather than something else
/// that happens to start with `CC_`.
///
/// The `cc` crate hangs its own controls off that prefix -- `CC_FORCE_DISABLE`,
/// `CC_KNOWN_WRAPPER_CUSTOM`, `CC_ENABLE_DEBUG_OUTPUT` -- and autotools adds
/// `CC_FOR_BUILD`. Redirecting one of those would not miss a cache hit, it
/// would answer a question the build asked with a compiler path.
///
/// Case is what separates them: a target triple is lowercase and those knobs
/// are not. A triple also always has at least two components, which a bare word
/// does not.
pub(super) fn is_target_triple(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix.contains(['-', '_'])
        && suffix.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
}

/// Variables the `cc` crate consults before falling back to the platform
/// default. A build that sets any of them has chosen its own compiler, and mbx
/// stands aside rather than redirecting it.
pub(crate) const CC_CRATE_ENV: &[&str] = &["CC", "CXX", "HOST_CC", "HOST_CXX"];

/// Name of the marker mbx leaves in every directory it installs shims into.
///
/// Excluding the *configured* shim directory by location is not enough once
/// more than one mbx installation can be on `PATH`: a shim belonging to
/// another install is a file mbx owns, but neither its location nor its device
/// and inode match anything the running binary can compare against. A marker
/// makes the directory self-describing, so any install recognizes any other
/// install's shims.
pub(crate) const SHIM_DIR_MARKER: &str = ".mbx-shims";

/// Record that mbx owns `directory`, so other installs skip the shims in it.
///
/// An error is fatal to the install that asked: a directory of runnable shims
/// that is not marked is invisible to every `PATH` filter, and a compiler
/// driver such as ccache that searches `PATH` for itself would find the shim
/// and run it again until the machine runs out of processes.
pub(crate) fn mark_shim_directory(directory: &Path) -> std::io::Result<()> {
    // The same predicate the readers use, rather than a second spelling of it:
    // `exists` would count a `.mbx-shims` that is not a file as marked and skip
    // the write, while every reader went on treating the directory as nobody's.
    if is_shim_directory(directory) {
        return Ok(());
    }
    std::fs::write(directory.join(SHIM_DIR_MARKER), b"")
}

/// Whether mbx installed shims into `directory`.
pub(crate) fn is_shim_directory(directory: &Path) -> bool {
    directory.join(SHIM_DIR_MARKER).is_file()
}

/// Names the running installation's native shim directory to the forwarders a
/// build was handed. See [`NativeShims`].
pub(crate) const NATIVE_SHIMS_ENV: &str = "MBX_NATIVE_SHIMS_DIR";

/// Where a session installs the native shims, and which path of each it hands
/// to the build.
///
/// Each installation links its own directory, so one installation going away
/// cannot strand a build another one is running. But Cargo reruns a build
/// script when a variable it watches changes, and the `cc` and `cmake` crates
/// watch the very variables these paths go into. Handing out the
/// per-installation path would therefore rerun every C-building build script,
/// and rebuild everything depending on them, whenever mbx is installed at a new
/// path -- which a version manager or the GitHub action does on every update.
///
/// So on Unix the build is handed a forwarder instead: a small script at a path
/// that is the same for every installation sharing `shims_dir`, which runs the
/// shim of whichever installation is running the build, named by
/// [`NATIVE_SHIMS_ENV`]. Windows keeps handing out the per-installation path,
/// because a build script cannot run a script as its compiler there.
pub(super) struct NativeShims {
    /// This installation's directory: links to the running binary.
    pub(super) installation: PathBuf,
    /// The directory of forwarders, when the platform has them.
    forwarders: Option<PathBuf>,
}

impl NativeShims {
    pub(super) fn new(persistent_shims: &Path, installation: PathBuf) -> Self {
        Self {
            installation,
            forwarders: cfg!(unix).then(|| persistent_shims.join(FORWARDERS_DIR)),
        }
    }

    /// Install the shim `stem` for `executable` and return the path to hand to
    /// a build.
    pub(super) fn install(&self, executable: &Path, stem: &str) -> Result<PathBuf> {
        let file = shim_file_name(stem);
        let linked = self.installation.join(&file);
        link_path_shim(executable, &linked)?;
        let Some(forwarders) = &self.forwarders else {
            return Ok(linked);
        };
        let Some(installations) = self.installation.parent() else {
            return Ok(linked);
        };
        write_forwarder(forwarders, installations, &file)?;
        let forwarder = forwarders.join(file);
        // A symlink runs from wherever its target lives, but a script runs
        // from here, so a shim directory on a `noexec` mount keeps the
        // per-installation path it always had.
        if !runnable(&forwarder) {
            debug!(
                "{} cannot be executed where it is; build scripts get {} instead",
                forwarder.display(),
                linked.display()
            );
            return Ok(linked);
        }
        Ok(forwarder)
    }

    /// The variable a build needs for its forwarders to reach this
    /// installation, when it was handed any.
    pub(super) fn environment(&self) -> Option<(String, String)> {
        self.forwarders.as_ref().map(|_| {
            (
                NATIVE_SHIMS_ENV.into(),
                self.installation.to_string_lossy().into_owned(),
            )
        })
    }
}

/// Directory under `shims_dir` holding the forwarders [`NativeShims`] hands out.
const FORWARDERS_DIR: &str = "stable";

/// Write the forwarder for the native shim `file`, unless it is already there.
///
/// Its content depends only on the name and on where installations keep their
/// shims, so every installation writes the same bytes and a written forwarder
/// is never touched again.
///
/// Within a build it runs the shim [`NATIVE_SHIMS_ENV`] names. A build system
/// can record the path and invoke it later outside any build, which the
/// per-installation shim supports by standing aside for the real compiler, so
/// there the forwarder runs the first installation that still has the shim.
#[cfg(unix)]
fn write_forwarder(forwarders: &Path, installations: &Path, file: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let script = forwarder_script(installations, file);
    let destination = forwarders.join(file);
    if std::fs::read(&destination).is_ok_and(|existing| existing == script.as_bytes()) {
        return Ok(());
    }
    std::fs::create_dir_all(forwarders)?;
    mark_shim_directory(forwarders).wrap_err("failed to mark the shim directory")?;
    // Staged and renamed: a build may be running the forwarder right now.
    let staging = forwarders.join(format!(
        ".{file}.{}.{}",
        std::process::id(),
        SHIM_STAGING_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&staging, script)?;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staging, &destination)
        .wrap_err_with(|| format!("failed to install the shim {}", destination.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_forwarder(_forwarders: &Path, _installations: &Path, _file: &str) -> Result<()> {
    Ok(())
}

/// Whether this process may execute `path`, which a `noexec` mount forbids
/// whatever the file's mode says.
#[cfg(unix)]
pub(super) fn runnable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn runnable(_path: &Path) -> bool {
    true
}

/// The forwarder for the shim named `file`. See [`write_forwarder`].
#[cfg(unix)]
pub(super) fn forwarder_script(installations: &Path, file: &str) -> String {
    let name = shell_quote(file);
    let installations = shell_quote(&installations.to_string_lossy());
    format!(
        "#!/bin/sh\n\
         # Written by mbx. Build scripts record this path, so it stays the same when\n\
         # mbx is updated; it runs the shim of the mbx installation running the build.\n\
         name={name}\n\
         if [ -n \"${{{NATIVE_SHIMS_ENV}-}}\" ] && [ -x \"${NATIVE_SHIMS_ENV}/$name\" ]; then\n  \
         exec \"${NATIVE_SHIMS_ENV}/$name\" \"$@\"\n\
         fi\n\
         for shim in {installations}/*/\"$name\"; do\n  \
         if [ -x \"$shim\" ]; then\n    \
         exec \"$shim\" \"$@\"\n  \
         fi\n\
         done\n\
         echo \"mbx: no installed mbx provides $name; run the build under mbx again\" >&2\n\
         exit 127\n"
    )
}

/// `value` as one single-quoted word of POSIX shell.
#[cfg(unix)]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// The binary the native shims link to: the running executable with symlinks
/// resolved. The native directory is keyed by this path, so its links must
/// point there too; a link to a launch alias would be written over the real
/// path's shims and dangle once the alias went away.
pub(super) fn native_shim_target() -> Result<PathBuf> {
    let executable = std::env::current_exe().wrap_err("failed to locate the running mbx binary")?;
    Ok(std::fs::canonicalize(&executable).unwrap_or(executable))
}

/// Install the C and C++ shims, resolving the compilers they will run.
///
/// Resolution happens here rather than in the shim so the whole build agrees on
/// one compiler, and so a machine with no C compiler simply gets no shims
/// instead of a build script that fails differently than it would have.
pub(super) fn install_cc_shims(native: &NativeShims) -> Result<Option<CcShims>> {
    if !cfg!(any(unix, windows)) {
        return Ok(None);
    }
    let shims_dir = native.installation.as_path();
    let executable = native_shim_target()?;
    // Before anything resolves a compiler: the lookups below skip directories
    // mbx owns, and this one qualifies as soon as a shim lands in it.
    std::fs::create_dir_all(shims_dir)?;
    mark_shim_directory(shims_dir).wrap_err("failed to mark the shim directory")?;
    // Each language stands alone. An image with a C compiler and no C++ one is
    // ordinary, and it must not cost a C-only sys-crate its caching.
    //
    // Excluding rather than taking the first match on `PATH`: these two become
    // `MBX_REAL_CC` and `MBX_REAL_CXX`, the compiler the installed shim runs.
    // Another installation's shim recorded there is a shim standing in for a
    // shim, which recurses until the machine runs out of processes.
    let real_cc = resolve_on_path_excluding(CcLanguage::C.default_driver(), &executable, shims_dir);
    let real_cxx =
        resolve_on_path_excluding(CcLanguage::Cxx.default_driver(), &executable, shims_dir);
    // Wrapped first, because a cross image is entitled to ship the driver it
    // cross-compiles with and no host `cc` at all. Deciding there is nothing to
    // do before looking would leave exactly that build uncached.
    let targeted = wrap_targeted_compilers(&executable, native)?;
    if real_cc.is_none() && real_cxx.is_none() && targeted.is_empty() {
        debug!("no C or C++ compiler was found on PATH; build script compiles are not cached");
        return Ok(None);
    }
    let shim = |language: CcLanguage| native.install(&executable, language.shim_stem());
    let mut installed = CcShims {
        cc: None,
        cxx: None,
        targeted,
        msvc: None,
    };
    if let Some(real) = real_cc {
        installed.cc = Some((shim(CcLanguage::C)?, real));
    }
    if let Some(real) = real_cxx {
        installed.cxx = Some((shim(CcLanguage::Cxx)?, real));
    }
    Ok(Some(installed))
}

/// Install the C and C++ shims for an MSVC `cl.exe` found off `PATH`.
///
/// `cl.exe` compiles both languages, so both shims stand in for it.
pub(super) fn install_msvc_shims(native: &NativeShims, msvc: MsvcEnvironment) -> Result<CcShims> {
    let shims_dir = native.installation.as_path();
    let executable = native_shim_target()?;
    std::fs::create_dir_all(shims_dir)?;
    mark_shim_directory(shims_dir).wrap_err("failed to mark the shim directory")?;
    let compiler = msvc.compiler.clone();
    let shim = |language: CcLanguage| native.install(&executable, language.shim_stem());
    Ok(CcShims {
        cc: Some((shim(CcLanguage::C)?, compiler.clone())),
        cxx: Some((shim(CcLanguage::Cxx)?, compiler)),
        targeted: Vec::new(),
        msvc: Some(msvc),
    })
}

/// Put a shim in front of every cross compiler the build named for itself.
///
/// Deriving one is not an option: which compiler a target implies lives in the
/// `cc` crate's own tables, and guessing wrong would not cost a cache hit, it
/// would build the object with the wrong compiler. So only a compiler the build
/// asked for by name is wrapped, and only when the name resolves to a single
/// executable -- a value like `ccache gcc` is a command, not a path, and is
/// left alone.
fn wrap_targeted_compilers(
    executable: &Path,
    native: &NativeShims,
) -> Result<Vec<TargetedCompiler>> {
    wrap_targeted_compilers_from(executable, native, std::env::vars())
}

pub(super) fn wrap_targeted_compilers_from(
    executable: &Path,
    native: &NativeShims,
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<Vec<TargetedCompiler>> {
    let shims_dir = native.installation.as_path();
    let mut wrapped = Vec::new();
    for (variable, value) in vars {
        let Some(language) = targeted_compiler_language(&variable) else {
            continue;
        };
        let Some(real) = resolve_named_compiler(&value, executable, shims_dir) else {
            debug!("{variable} does not name a single executable; it is left as it is");
            continue;
        };
        let shim_name = targeted_shim_name(language, &variable, &real);
        let shim = native.install(executable, &shim_name)?;
        // Also install the earlier names in this installation so a previously
        // configured build invoking `stable/mbx-c-<variable>` still finds an
        // executable shim after mbx upgrades to a new installation path and
        // the old installation is removed.
        for name in earlier_targeted_shim_names(language, &variable, &real) {
            native.install(executable, &name)?;
        }
        wrapped.push(TargetedCompiler {
            variable,
            shim_name,
            shim,
            real,
        });
    }
    wrapped.sort_by(|left, right| left.variable.cmp(&right.variable));
    Ok(wrapped)
}

/// The unhinted shim stem for a targeted compiler variable, such as
/// `mbx-c-cc_aarch64-unknown-linux-musl`.
pub(super) fn base_targeted_shim_name(language: CcLanguage, variable: &str) -> String {
    format!(
        "{}-{}",
        language.shim_stem(),
        variable.to_ascii_lowercase().replace(['.', '/'], "_")
    )
}

/// Compiler family hint extracted from a compiler executable's file name so
/// `cc-rs` can still identify the compiler family if its `-E` probe fails and
/// it falls back to inspecting the compiler's basename.
///
/// For example, `clang-cl` on Unix treats probe paths starting with `/w`, `/o`,
/// or `/c` (such as `/work/...` or `/opt/...`) as MSVC options and exits 1 with
/// `error: no input files`. `cc-rs` handles that failure by checking the
/// compiler executable's basename for `"clang-cl"`, trailing `"cl"`, `"clang"`,
/// or `"zig"`.
fn compiler_family_hint(real: &Path) -> Option<&'static str> {
    let name = real.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if lower.contains("clang-cl") {
        return Some("clang-cl");
    }
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stem == "cl" {
        return Some("cl");
    }
    if lower.contains("clang") {
        return Some("clang");
    }
    if lower.contains("zig") {
        return Some("zig");
    }
    None
}

/// Whether `cc-rs` takes `real` for an Android NDK wrapper, such as
/// `armv7a-linux-androideabi24-clang`, which passes its own `--target`.
///
/// This is `cc-rs`'s own test: `android` somewhere before the last hyphen.
/// It leaves out its `--target` for a compiler named that way. Without the
/// hint it appends one that overrides the wrapper's, and for armv7 that one
/// drops the ARMv7 baseline.
///
/// Never on Windows, where `cc-rs` replaces a compiler so named with the
/// `clang.exe` beside it and reads the target out of the name. A shim has
/// neither to offer.
fn is_ndk_clang_wrapper(real: &Path) -> bool {
    !cfg!(windows)
        && real
            .file_name()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
            .is_some_and(|name| {
                name.contains("clang")
                    && name
                        .rsplit_once('-')
                        .is_some_and(|(prefix, _)| prefix.contains("android"))
            })
}

/// Names earlier versions of mbx gave the shim for a targeted compiler, where
/// they differ from [`targeted_shim_name`].
///
/// A configured build records the path of its compiler, so these have to keep
/// reaching the same one.
fn earlier_targeted_shim_names(language: CcLanguage, variable: &str, real: &Path) -> Vec<String> {
    let current = targeted_shim_name(language, variable, real);
    let mut names = vec![
        base_targeted_shim_name(language, variable),
        family_targeted_shim_name(language, variable, real),
    ];
    names.dedup();
    names.retain(|name| *name != current);
    names
}

/// File stem of the shim installed for a targeted compiler variable.
///
/// Named for the variable so one shim binary can serve several compilers,
/// telling them apart by the name it was invoked under. When the underlying
/// compiler's basename carries a family hint that `cc-rs` inspects on probe
/// fallback, that hint is preserved in the shim stem while keeping clear of
/// suffixes (`-cc`, `-gcc`) that `autotools` reads as cross-compiler prefixes.
/// An Android NDK wrapper keeps the shape `cc-rs` knows it by; see
/// [`is_ndk_clang_wrapper`].
pub(super) fn targeted_shim_name(language: CcLanguage, variable: &str, real: &Path) -> String {
    if is_ndk_clang_wrapper(real) {
        let var = variable.to_ascii_lowercase().replace(['.', '/'], "_");
        return format!("{}-android-{var}-clang", language.shim_stem());
    }
    family_targeted_shim_name(language, variable, real)
}

/// The shim stem carrying only the [`compiler_family_hint`].
fn family_targeted_shim_name(language: CcLanguage, variable: &str, real: &Path) -> String {
    let var = variable.to_ascii_lowercase().replace(['.', '/'], "_");
    let stem = language.shim_stem();
    match compiler_family_hint(real) {
        Some("cl") => format!("{stem}-msvc-{var}-cl"),
        Some(hint) => format!("{stem}-{hint}-{var}"),
        None => format!("{stem}-{var}"),
    }
}

/// Resolve a compiler a build named, rejecting anything that is not one path.
pub(super) fn resolve_named_compiler(
    value: &str,
    executable: &Path,
    shims: &Path,
) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() || value.split_whitespace().count() != 1 {
        return None;
    }
    let candidate = Path::new(value);
    let resolved = if candidate.is_absolute() {
        candidate.is_file().then(|| candidate.to_path_buf())
    } else {
        resolve_on_path_excluding(value, executable, shims)
    }?;
    // A build already pointed at a shim -- this session's, or one an outer
    // session left in the environment -- would otherwise be wrapped a second
    // time, and the inner shim would exec itself. Comparing the directory as
    // well as the binary catches the link that does not compare equal.
    let inside_shims = resolved
        .parent()
        .is_some_and(|parent| canonical(parent) == canonical(shims) || is_shim_directory(parent));
    (!inside_shims && !is_same_binary(&resolved, Some(executable))).then_some(resolved)
}

pub(super) fn resolve_on_path(name: &str) -> Option<PathBuf> {
    first_in_path(&std::env::var_os("PATH")?, name)
}

/// The first `name` on a `PATH` the caller supplies, skipping mbx's own
/// directories.
///
/// Separated from the environment so a test can hand it one, for the reason
/// [`resolve_in_path`] gives.
pub(super) fn first_in_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path).find_map(|directory| {
        let candidate = directory.join(name);
        (candidate.is_file() && !is_shim_directory(&directory)).then_some(candidate)
    })
}

/// A directory of compiler-named shims for builds that find their compiler on
/// `PATH`, and the compilers those shims stand in for.
pub struct PathShims {
    pub directory: PathBuf,
    pub compilers: BTreeMap<String, PathBuf>,
}

/// Install a shim under every plain compiler name that resolves on `PATH`.
///
/// Resolution happens here rather than in the shim so the whole build agrees
/// on one compiler per name, and skips the running binary so a shim directory
/// already on `PATH` cannot become its own compiler. A machine with none of
/// the names simply gets no shim directory.
///
/// `directory` outlives the session on purpose. A configure step records the
/// compiler it found by absolute path -- CMake writes it into `CMakeCache.txt`,
/// autoconf into the generated makefiles -- and a session-local directory would
/// leave that build permanently naming a path that no longer exists. A stable
/// one keeps the recorded path resolvable, and keeps a later `cmake --build`
/// running through the cache rather than around it. Nothing is added to any
/// `PATH` but the one handed to a single `mbx exec` command.
pub fn install_path_shims(directory: &Path) -> Result<Option<PathShims>> {
    if !cfg!(any(unix, windows)) {
        return Ok(None);
    }
    let executable = std::env::current_exe().wrap_err("failed to locate the running mbx binary")?;
    install_path_shims_with(
        directory,
        &executable,
        |name| resolve_on_path_excluding(name, &executable, directory),
        link_shared_path_shim,
    )
}

fn install_path_shims_with(
    directory: &Path,
    executable: &Path,
    mut resolve: impl FnMut(&str) -> Option<PathBuf>,
    mut link_shim: impl FnMut(&Path, &Path) -> Result<()>,
) -> Result<Option<PathShims>> {
    std::fs::create_dir_all(directory)?;
    mark_shim_directory(directory).wrap_err("failed to mark the shim directory")?;
    let mut compilers = BTreeMap::new();
    for (name, _) in PATH_SHIM_NAMES {
        let destination = directory.join(name);
        let Some(real) = resolve(name) else {
            continue;
        };
        // Belt and braces for the recursion the exclusion above prevents: a
        // shim that stood in for itself would exec itself forever, so leave
        // the name uncached rather than install that.
        if canonical(&real) == canonical(&destination) {
            debug!("{name} resolved to its own shim; leaving it uncached");
            continue;
        }
        if let Err(error) = link_shim(executable, &destination) {
            if is_usable_shared_shim(&destination, executable) {
                debug!(
                    "keeping existing working shim at {} after update failed: {error:#}",
                    destination.display()
                );
                compilers.insert((*name).to_string(), real);
                continue;
            }
            if is_incomplete_shim(&destination) {
                let _ = std::fs::remove_file(&destination);
            }
            if !matches!(
                std::fs::symlink_metadata(&destination),
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound
            ) {
                warn!(
                    "leaving standalone compiler caching off for this command because {} could not be repaired: {error:#}",
                    destination.display()
                );
                return Ok(None);
            }
            warn!("leaving {name} uncached for this command: {error:#}");
            continue;
        }
        compilers.insert((*name).to_string(), real);
    }
    if compilers.is_empty() {
        debug!("no C or C++ compilers were found on PATH; nothing to shim");
        return Ok(None);
    }
    Ok(Some(PathShims {
        directory: directory.to_path_buf(),
        compilers,
    }))
}

/// Point one compiler name at this binary, replacing a stale link in place.
///
/// A symlink rather than a hard link so an upgraded mbx is picked up without
/// reinstalling, and because on macOS a hard link taken while the binary is
/// replaced can be killed at exec.
///
/// The replacement goes through a temporary name and a rename because this
/// directory is shared: another build may be executing the very name being
/// replaced, and `rename` leaves it resolvable at every instant where removing
/// and recreating would not.
#[cfg(unix)]
pub(super) fn link_path_shim(executable: &Path, destination: &Path) -> Result<()> {
    // Absolutized for the same reason [`symlink_shim`] does it: a symlink is
    // resolved from the directory holding it, which here is the cache's shim
    // directory and never the caller's. `current_exe` has been absolute on
    // every platform mbx runs on, but its contract does not promise one, and a
    // relative target would point inside the shim directory itself.
    let target = std::path::absolute(executable)?;
    if std::fs::read_link(destination).is_ok_and(|existing| existing == target) {
        return Ok(());
    }
    let staging = destination.with_file_name(format!(
        ".{}.{}.{}",
        destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        std::process::id(),
        SHIM_STAGING_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&staging);
    std::os::unix::fs::symlink(&target, &staging)?;
    if let Err(error) = std::fs::rename(&staging, destination) {
        let _ = std::fs::remove_file(&staging);
        return Err(error)
            .wrap_err_with(|| format!("failed to install the shim {}", destination.display()));
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn link_shared_path_shim(executable: &Path, destination: &Path) -> Result<()> {
    match link_path_shim(executable, destination) {
        Ok(()) => Ok(()),
        Err(_) if is_usable_shared_shim(destination, executable) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn is_usable_shared_shim(destination: &Path, executable: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if !std::fs::symlink_metadata(destination).is_ok_and(|link| link.file_type().is_symlink()) {
        return false;
    }
    let Ok(target) = std::fs::read_link(destination) else {
        return false;
    };
    if !target
        .file_name()
        .is_some_and(|name| name == "mbx" || Some(name) == executable.file_name())
    {
        return false;
    }
    std::fs::metadata(destination).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() > 0 && (metadata.permissions().mode() & 0o111 != 0)
    })
}

#[cfg(windows)]
fn is_usable_shared_shim(destination: &Path, _executable: &Path) -> bool {
    std::fs::metadata(destination)
        .is_ok_and(|existing| existing.is_file() && is_complete_pe_executable(destination))
}

#[cfg(not(any(unix, windows)))]
fn is_usable_shared_shim(_destination: &Path, _executable: &Path) -> bool {
    false
}

/// Whether `destination` is confirmed to be a broken partial file or dangling
/// symlink rather than a working shim installed by another `mbx` process.
fn is_incomplete_shim(destination: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(destination) else {
        return false;
    };
    if metadata.file_type().is_symlink() {
        return matches!(
            std::fs::metadata(destination),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
    }
    if !metadata.file_type().is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        !is_complete_pe_executable(destination)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.len() == 0 || (metadata.permissions().mode() & 0o111 == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(windows)]
pub(super) fn link_path_shim(executable: &Path, destination: &Path) -> Result<()> {
    install_pinned_shim_with(executable, destination, false, |source, target| {
        std::fs::hard_link(source, target)
    })
}

#[cfg(windows)]
pub(super) fn link_shared_path_shim(executable: &Path, destination: &Path) -> Result<()> {
    install_pinned_shim_with(executable, destination, true, |source, target| {
        std::fs::hard_link(source, target)
    })
}

/// Install a persistent shim by hard link or atomic staged copy, repairing an
/// incomplete file left by an interrupted earlier copy.
///
/// When `shared_across_versions` is true (the root `mbx exec` shim directory),
/// a locked complete PE executable installed by another `mbx` version of a
/// different size is left in place while it is running.
#[cfg(any(windows, test))]
fn install_pinned_shim_with(
    executable: &Path,
    destination: &Path,
    shared_across_versions: bool,
    hard_link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let expected_len = std::fs::metadata(executable)
        .wrap_err_with(|| format!("failed to inspect {}", executable.display()))?
        .len();
    // Windows cannot replace an executable while another process has it open,
    // so a complete existing shim is kept in place. An empty or partial file
    // left behind by an interrupted copy is repaired below.
    if std::fs::metadata(destination)
        .is_ok_and(|existing| existing.is_file() && existing.len() == expected_len)
    {
        return Ok(());
    }
    let mut link_failure = None;
    if !destination.exists() {
        match hard_link(executable, destination) {
            Ok(()) => return Ok(()),
            // Another session won the installation race; accept its file once
            // it has the complete length.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::metadata(destination)
                    .is_ok_and(|existing| existing.is_file() && existing.len() == expected_len)
                {
                    return Ok(());
                }
            }
            Err(error) => link_failure = Some(error),
        }
    }
    // Stage the copy beside `destination` and publish by rename so concurrent
    // sessions never observe a half-written executable at the final path.
    let staging = destination.with_file_name(format!(
        ".{}.{}.{}",
        destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        std::process::id(),
        SHIM_STAGING_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let usable_existing = || {
        std::fs::metadata(destination).is_ok_and(|existing| {
            existing.is_file()
                && (existing.len() == expected_len
                    || (shared_across_versions && is_complete_pe_executable(destination)))
        })
    };
    let _ = std::fs::remove_file(&staging);
    if let Err(copy_error) = std::fs::copy(executable, &staging) {
        let _ = std::fs::remove_file(&staging);
        if usable_existing() {
            return Ok(());
        }
        return Err(copy_error).wrap_err_with(|| match link_failure {
            Some(link_error) => format!(
                "failed to install the shim {} by hard link ({link_error}) or copy",
                destination.display()
            ),
            None => format!("failed to repair the shim {}", destination.display()),
        });
    }
    match std::fs::rename(&staging, destination) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            let _ = std::fs::remove_file(&staging);
            // Another session of this binary may have published a complete shim
            // while we were staging ours, or in the shared `mbx exec` directory
            // a concurrent build under another `mbx` release may hold its own
            // complete PE executable open.
            if usable_existing() {
                return Ok(());
            }
            Err(rename_error)
                .wrap_err_with(|| format!("failed to install the shim {}", destination.display()))
        }
    }
}

/// Whether `path` is a complete, untruncated Windows PE executable image whose
/// headers, sections, and optional Authenticode certificate all lie within the
/// file's byte length.
#[cfg(any(windows, test))]
fn is_complete_pe_executable(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let file_len = metadata.len();
    let mut dos = [0u8; 64];
    if file.read_exact(&mut dos).is_err() || &dos[0..2] != b"MZ" {
        return false;
    }
    let pe_offset = u64::from(u32::from_le_bytes([
        dos[0x3c], dos[0x3d], dos[0x3e], dos[0x3f],
    ]));
    if file.seek(SeekFrom::Start(pe_offset)).is_err() {
        return false;
    }
    let mut pe = [0u8; 24];
    if file.read_exact(&mut pe).is_err() || &pe[0..4] != b"PE\0\0" {
        return false;
    }
    let num_sections = usize::from(u16::from_le_bytes([pe[6], pe[7]]));
    let opt_size = usize::from(u16::from_le_bytes([pe[20], pe[21]]));
    if !(1..=96).contains(&num_sections) || !(24..=4096).contains(&opt_size) {
        return false;
    }
    let mut opt = vec![0u8; opt_size];
    if file.read_exact(&mut opt).is_err() {
        return false;
    }
    let magic = u16::from_le_bytes([opt[0], opt[1]]);
    let dd_base = match magic {
        0x10b => 96usize,
        0x20b => 112usize,
        _ => return false,
    };
    let mut required_end = if opt.len() >= 64 {
        u64::from(u32::from_le_bytes([opt[60], opt[61], opt[62], opt[63]]))
    } else {
        0
    };
    if opt.len() >= dd_base + 5 * 8 {
        let num_dirs = u32::from_le_bytes([
            opt[dd_base - 4],
            opt[dd_base - 3],
            opt[dd_base - 2],
            opt[dd_base - 1],
        ]);
        if num_dirs > 4 {
            let sec = &opt[dd_base + 4 * 8..dd_base + 5 * 8];
            let offset = u64::from(u32::from_le_bytes([sec[0], sec[1], sec[2], sec[3]]));
            let size = u64::from(u32::from_le_bytes([sec[4], sec[5], sec[6], sec[7]]));
            if size > 0 {
                let Some(end) = offset.checked_add(size) else {
                    return false;
                };
                required_end = required_end.max(end);
            }
        }
    }
    let mut sections = vec![0u8; num_sections * 40];
    if file.read_exact(&mut sections).is_err() {
        return false;
    }
    for section in sections.as_chunks::<40>().0 {
        let raw_size = u64::from(u32::from_le_bytes([
            section[16],
            section[17],
            section[18],
            section[19],
        ]));
        let raw_ptr = u64::from(u32::from_le_bytes([
            section[20],
            section[21],
            section[22],
            section[23],
        ]));
        if raw_size > 0 {
            let Some(end) = raw_ptr.checked_add(raw_size) else {
                return false;
            };
            required_end = required_end.max(end);
        }
    }
    required_end > 0 && file_len >= required_end
}

#[cfg(not(any(unix, windows)))]
pub(super) fn link_shared_path_shim(_executable: &Path, _destination: &Path) -> Result<()> {
    jdx_err::bail!("PATH shims are not supported on this platform")
}

#[cfg(not(any(unix, windows)))]
pub(super) fn link_path_shim(_executable: &Path, _destination: &Path) -> Result<()> {
    jdx_err::bail!("PATH shims are not supported on this platform")
}

/// Find the real compiler `name` refers to, never a shim.
///
/// The shim directory is skipped by location, not by identity. Identity alone
/// is not enough: a nested `mbx exec` sees that directory first on `PATH`, and
/// a shim there may point at a *different* mbx binary -- an upgrade, or a build
/// from another checkout -- which no inode comparison against the running one
/// can recognize. Choosing it would pin a shim as the compiler and then relink
/// it to the running binary, leaving it its own compiler and recursing until
/// the process table fills. Nothing mbx puts in that directory is ever a real
/// compiler, so the directory itself is the honest thing to exclude.
///
/// The identity check stays for the rest of `PATH`, where a copy of mbx under a
/// compiler's name can still turn up outside any directory mbx owns.
fn resolve_on_path_excluding(name: &str, this_binary: &Path, shims: &Path) -> Option<PathBuf> {
    resolve_in_path(&std::env::var_os("PATH")?, name, this_binary, shims)
}

/// The search itself, over a `PATH` the caller supplies.
///
/// Separated from the environment so a test can hand it one: `PATH` is process
/// global, and cargo runs these tests on a thread pool, so setting it here
/// would race every other test that reads one -- `which` in the linker tests
/// among them.
pub(super) fn resolve_in_path(
    path: &OsStr,
    name: &str,
    this_binary: &Path,
    shims: &Path,
) -> Option<PathBuf> {
    let shims = std::cell::LazyCell::new(|| canonical(shims));
    std::env::split_paths(path).find_map(|directory| {
        let candidate = directory.join(name);
        (candidate.is_file()
            && !is_shim_directory(&directory)
            && canonical(&directory) != *shims
            && !is_same_binary(&candidate, Some(this_binary)))
        .then_some(candidate)
    })
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The shims a session installs for itself.
pub(super) struct SessionShims {
    /// The persistent `RUSTC_WRAPPER`, private to the running binary.
    pub(super) rustc: PathBuf,
    /// The session-local `RUSTDOC`.
    pub(super) rustdoc: PathBuf,
    /// Where the C, C++ and CMake shims build scripts are pointed at live.
    pub(super) native: NativeShims,
    /// Keeps the `RUSTC_WRAPPER` directory from being collected while this
    /// session can still hand it to a build.
    pub(super) lease: ShimLease,
}

pub(super) fn install_session_shims(
    session_dir: &Path,
    persistent_shims: &Path,
) -> Result<SessionShims> {
    let executable = std::env::current_exe().wrap_err("failed to locate the running mbx binary")?;
    let identity = binary_identity(&executable)?;
    // Windows shims are copies or hard links that are never replaced in
    // place, so an upgrade there needs a fresh directory to reach the new
    // binary. Unix symlinks already follow the path to whatever it holds.
    let installation = if cfg!(unix) {
        installation_identity(&executable)?
    } else {
        identity.clone()
    };
    let binary_shims = persistent_shims.join("rust").join(&identity);
    let native = persistent_shims.join("native").join(&installation);
    // Created and leased under the registrar, so a collector either removed
    // the directory before this or finds the lease and keeps it.
    let lease = {
        let _registrar = shims_registrar(persistent_shims)?;
        std::fs::create_dir_all(&binary_shims)?;
        ShimLease::take(&binary_shims)?
    };
    std::fs::create_dir_all(&native)?;
    // Every level: the root holds the `mbx exec` compiler shims, and each
    // per-binary directory holds the shims a session points its build at.
    mark_shim_directory(persistent_shims).wrap_err("failed to mark the shim directory")?;
    mark_shim_directory(&binary_shims).wrap_err("failed to mark the shim directory")?;
    mark_shim_directory(&native).wrap_err("failed to mark the shim directory")?;
    // Refreshed every session, so collection can tell a directory some
    // installation still uses from one nothing has used in a long time.
    touch_shim_directory(&binary_shims);
    touch_shim_directory(&native);
    remove_stranded_binary_shims(
        persistent_shims,
        &identity,
        &installation,
        STRANDED_SHIMS_AGE,
    );
    let rustc = binary_shims.join(shim_file_name(RUSTC_SHIM_STEM));
    link_path_shim(&executable, &rustc)?;
    let native = NativeShims::new(persistent_shims, native);
    let rustdoc = install_shim_named(
        &executable,
        session_dir,
        RUSTDOC_SHIM_STEM,
        ShimLink::Tracking,
    )?;
    Ok(SessionShims {
        rustc,
        rustdoc,
        native,
        lease,
    })
}

/// Directory in a per-binary shim directory where sessions record that they
/// are using it.
const SHIM_LEASES_DIR: &str = ".mbx-leases";

/// Lock serializing lease creation against collection of `rust/` directories.
const SHIM_REGISTRAR: &str = ".registrar";

static SHIM_LEASE_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn shims_registrar(persistent_shims: &Path) -> Result<fslock::LockFile> {
    let rust = persistent_shims.join("rust");
    std::fs::create_dir_all(&rust)?;
    let path = rust.join(SHIM_REGISTRAR);
    let mut lock = mbx_cache_core::open_shared_lock(&path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    lock.lock()?;
    Ok(lock)
}

/// A session's claim on a per-binary shim directory, held until it drops.
///
/// The session's `RUSTC_WRAPPER` points into that directory for as long as
/// the session runs, however long ago it started, and once the binary at its
/// path is upgraded no later session refreshes the directory's marker. The
/// lease is what tells collection the directory is still in use: a lock file
/// per session, so a lease that can be taken belongs to a session that is
/// gone.
pub(super) struct ShimLease {
    path: PathBuf,
    lock: Option<fslock::LockFile>,
}

impl ShimLease {
    pub(super) fn take(directory: &Path) -> Result<Self> {
        let leases = directory.join(SHIM_LEASES_DIR);
        std::fs::create_dir_all(&leases)?;
        // The pid alone is not unique: sessions in one process each hold
        // their own, and containers sharing the directory reuse pids.
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = leases.join(format!(
            "{}-{started}-{}.lease",
            std::process::id(),
            SHIM_LEASE_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut lock = mbx_cache_core::open_shared_lock(&path)?;
        if !lock.try_lock()? {
            jdx_err::bail!("the shim lease {} is already held", path.display());
        }
        Ok(Self {
            path,
            lock: Some(lock),
        })
    }
}

impl Drop for ShimLease {
    fn drop(&mut self) {
        // Unlocked first: Windows cannot delete a file that is still open.
        self.lock.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether a running session holds a lease on `directory`. Lease files left
/// by sessions that are gone are removed along the way.
#[cfg(unix)]
fn leased(directory: &Path) -> bool {
    let Ok(listing) = std::fs::read_dir(directory.join(SHIM_LEASES_DIR)) else {
        return false;
    };
    for entry in listing.flatten() {
        let Ok(mut lock) = fslock::LockFile::open(&entry.path()) else {
            // Unreadable is not the same as free.
            return true;
        };
        match lock.try_lock() {
            Ok(true) => {
                drop(lock);
                let _ = std::fs::remove_file(entry.path());
            }
            _ => return true,
        }
    }
    false
}

/// How long a per-binary shim directory must go unused before collection
/// may take it.
const STRANDED_SHIMS_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Record that a session of this binary is using `directory` now.
///
/// Best effort: a marker that cannot be refreshed only makes the directory
/// look older, and collection still requires every link in it to dangle.
fn touch_shim_directory(directory: &Path) {
    let refreshed = std::fs::File::options()
        .write(true)
        .open(directory.join(SHIM_DIR_MARKER))
        .and_then(|marker| marker.set_modified(std::time::SystemTime::now()));
    if let Err(error) = refreshed {
        debug!(
            "the shim directory {} was not refreshed: {error}",
            directory.display()
        );
    }
}

/// Remove the per-binary shim directories of mbx binaries that are gone.
///
/// Keying shims by binary means an installation that lives only as long as a
/// CI job leaves a directory behind for every job. Two things must hold before
/// one goes. Every symlink in it must dangle, since a directory with no link
/// yet may belong to a session still installing. And no session may have
/// used it for `unused_for`: a link that dangles here can still resolve for
/// another container sharing the cache, whose binary lives on a filesystem
/// this process cannot see, and that container refreshes the directory each
/// time it builds. Whatever it last used is recreated by its next session.
///
/// A `rust/` directory is also done with once the binary at its path has been
/// replaced, an upgrade in place: its links still resolve, but to a binary
/// whose sessions use a directory of their own. A session that started before
/// the upgrade can outlive `unused_for`, so these, and every other `rust/`
/// directory, also go only when no running session holds a lease on them.
/// Directories no session ever leased were installed by a binary older than
/// leases, whose running sessions cannot be seen; they are never judged
/// superseded.
///
/// Windows shims are hard links or copies, which say nothing about whether
/// their installation still exists, so they are left alone. Best effort: a
/// failure only leaves the directory for a later session.
#[cfg(unix)]
pub(super) fn remove_stranded_binary_shims(
    persistent_shims: &Path,
    own_binary: &str,
    own_installation: &str,
    unused_for: std::time::Duration,
) {
    for (kind, own) in [("rust", own_binary), ("native", own_installation)] {
        let Ok(listing) = std::fs::read_dir(persistent_shims.join(kind)) else {
            continue;
        };
        for entry in listing.flatten() {
            if entry.file_name() == own {
                continue;
            }
            let directory = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !unused_for_at_least(&directory, unused_for)
            {
                continue;
            }
            // Judged and removed under the registrar, so no session can lease
            // a directory between the check and the removal.
            let _registrar = if kind == "rust" {
                match shims_registrar(persistent_shims) {
                    Ok(registrar) => Some(registrar),
                    Err(_) => continue,
                }
            } else {
                None
            };
            // Only a directory some session has leased is judged superseded.
            // A binary from before leases leaves none, so its sessions, which
            // may still be running, cannot say they use the directory.
            let finished = every_link_dangles(&directory)
                || (kind == "rust"
                    && directory.join(SHIM_LEASES_DIR).is_dir()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| superseded_binary(&directory, name)));
            if !finished || (kind == "rust" && leased(&directory)) {
                continue;
            }
            if let Err(error) = std::fs::remove_dir_all(&directory) {
                debug!(
                    "the stranded shim directory {} was not removed: {error}",
                    directory.display()
                );
            }
        }
    }
}

#[cfg(not(unix))]
pub(super) fn remove_stranded_binary_shims(
    _persistent_shims: &Path,
    _own_binary: &str,
    _own_installation: &str,
    _unused_for: std::time::Duration,
) {
}

/// Whether no session has refreshed `directory` within `age`.
#[cfg(unix)]
fn unused_for_at_least(directory: &Path, age: std::time::Duration) -> bool {
    std::fs::metadata(directory.join(SHIM_DIR_MARKER))
        .and_then(|marker| marker.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed >= age)
}

/// Whether `directory` holds at least one symlink and none that resolves.
#[cfg(unix)]
fn every_link_dangles(directory: &Path) -> bool {
    let Ok(listing) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut links = 0;
    for entry in listing.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            continue;
        }
        if entry.path().exists() {
            return false;
        }
        links += 1;
    }
    links > 0
}

/// Whether the rustc shim in `directory` now reaches a binary other than the
/// one `identity` names.
#[cfg(unix)]
fn superseded_binary(directory: &Path, identity: &str) -> bool {
    std::fs::read_link(directory.join(shim_file_name(RUSTC_SHIM_STEM)))
        .ok()
        .and_then(|binary| binary_identity(&binary).ok())
        .is_some_and(|current| current != identity)
}

/// A stable name for one place mbx is installed.
///
/// The C, C++ and CMake shims are keyed by this. They are symlinks to the
/// binary that installed them, and a shim directory can be shared by
/// installations that come and go -- concurrent CI jobs each with their own
/// tool directory. Under one machine-wide name, whichever job started last
/// owned `HOST_CC` for everyone, and once its binary was cleaned up every
/// other build's C compiles failed on a dangling link. Keyed by installation,
/// a shim only ever points at the path whose sessions use it.
///
/// Unlike [`binary_identity`], an upgrade in place keeps the name. The links
/// already resolve to whatever binary the path holds, and a new directory per
/// release would be one that collection could never tell was finished with:
/// its links still resolve. Windows shims are copies, so there the binary
/// keys them instead.
///
/// Symlinks are resolved first, so a binary reached through a link and
/// through its real path is one installation. Otherwise the two spellings get
/// two `HOST_CC` values, and every build script that tracks it reruns when a
/// build switches between them.
pub(super) fn installation_identity(executable: &Path) -> Result<String> {
    let executable = match std::fs::canonicalize(executable) {
        Ok(resolved) => resolved,
        Err(_) => std::path::absolute(executable)?,
    };
    Ok(CacheDigest::blake3(executable.as_os_str().as_encoded_bytes()).hash)
}

/// A stable name for exactly one installed mbx executable.
///
/// Cargo keys its cached rustc probes by the wrapper path. A session-local
/// wrapper makes every invocation look like a different compiler, while a
/// single machine-wide name would conceal upgrades. The executable's path and
/// file identity give repeated runs of one binary the same name and a replaced
/// binary a new one without reading the whole executable at startup.
pub(super) fn binary_identity(executable: &Path) -> Result<String> {
    let executable = std::path::absolute(executable)?;
    let metadata = std::fs::metadata(&executable)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    let mut identity = executable.as_os_str().as_encoded_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(&metadata.len().to_le_bytes());
    identity.extend_from_slice(
        &modified
            .map_or(0, |duration| duration.as_secs())
            .to_le_bytes(),
    );
    identity.extend_from_slice(
        &modified
            .map_or(0, |duration| duration.subsec_nanos())
            .to_le_bytes(),
    );
    Ok(CacheDigest::blake3(&identity).hash)
}

/// How an installed shim refers to the mbx binary behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimLink {
    /// A symlink: the shim is whatever binary that path holds when it runs.
    Tracking,
    /// A hard link, or a copy where the filesystem cannot link: the bytes that
    /// were there on the day the shim was installed.
    Pinned,
}

/// File name a shim with this stem is installed under.
pub fn shim_file_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.into()
    }
}

/// Install a rustc shim into `directory` as a link to `executable`.
///
/// The shim must be the same binary as the agent -- the handshake requires an
/// exact version match -- so it is a link to the running binary rather than an
/// independently built copy.
///
/// Which kind of link matters more than it looks. On macOS, exec of a path that
/// `link(2)` created moments ago is intermittently killed outright: SIGKILL, no
/// output, no crash report, nothing in the system log. Measured on macOS 26.6
/// (Apple silicon) at about one exec in eight hundred under heavy parallel
/// load, against a binary nothing was writing, and far more readily for a large
/// image -- the 50 MB debug build of mbx died where a 500 KB one never did,
/// which is the shape a race in per-page signature validation would have. The
/// window closes about half a second after the link appears, and the same path
/// then runs fine forever. Exec of the original path never fails, and neither
/// does exec of a symlink to it -- the kernel resolves that to a file whose
/// signature it validated long ago. Reading the new link through first,
/// fsyncing it and its directory, and taking the first exec ourselves to spend
/// the race were all tried, and none of them helped.
///
/// [`ShimLink::Tracking`] is used for shims that should follow a replaced mbx
/// binary, including the session shim and the persistent Cargo shim on Unix.
/// [`ShimLink::Pinned`] remains available for callers that need the installed
/// bytes to survive deletion of the original path.
///
/// The one thing tracking gives up: replace the mbx binary underneath a running
/// build and the session shim follows it, so cargo either execs nothing (the
/// path is gone, and the build stops with a plain error) or execs a version the
/// agent will not shake hands with, which bypasses the cache for the rest of the
/// build. Both are loud and self-inflicted, unlike the kill they replace.
pub fn install_shim(executable: &Path, directory: &Path, link: ShimLink) -> Result<PathBuf> {
    install_shim_named(executable, directory, RUSTC_SHIM_STEM, link)
}

/// Install a shim for one compiler into `directory` as a link to `executable`.
///
/// Every shim is the same binary under a different name; the name is what tells
/// it which compiler it stands in for. Everything [`install_shim`] documents
/// about which kind of link is used applies here too.
pub fn install_shim_named(
    executable: &Path,
    directory: &Path,
    stem: &str,
    link: ShimLink,
) -> Result<PathBuf> {
    let shim = directory.join(shim_file_name(stem));
    let _ = std::fs::remove_file(&shim);
    if link == ShimLink::Tracking && symlink_shim(executable, &shim) {
        return Ok(shim);
    }
    if let Err(link_error) = std::fs::hard_link(executable, &shim) {
        std::fs::copy(executable, &shim).wrap_err_with(|| {
            format!("failed to install the {stem} shim by hard link ({link_error}) or copy")
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Some filesystems do not retain executable permissions when the
        // cross-device fallback copies the running binary. Cargo must be able
        // to invoke the installed wrapper directly.
        let mut permissions = std::fs::metadata(&shim)?.permissions();
        permissions.set_mode(permissions.mode() | 0o100);
        std::fs::set_permissions(&shim, permissions)?;
    }
    Ok(shim)
}

/// Point `shim` at `executable` by symlink, reporting whether that worked.
///
/// A failure is not an error: the hard link the caller falls back to is what
/// every shim was before, so the only thing lost is the race described on
/// [`install_shim`].
///
/// The target is absolutized first, because the two kinds of link do not read a
/// relative one the same way: `link(2)` and `copy` resolve it from the caller's
/// working directory, while a symlink resolves it from the shim's own directory
/// -- a temporary one that shares nothing with the caller's. Resolving it here
/// gives the argument one meaning. Absolutizing rather than declining, because a
/// relative target must still get a symlink: `current_exe()` has been absolute
/// on every platform mbx runs on, but nothing in its contract promises that, and
/// a shim that quietly stopped tracking would put the kill back.
///
/// A target that is not there gets no symlink at all. A hard link and a copy
/// both refuse one, and a symlink would instead name it and leave cargo to
/// discover the dangling wrapper mid-build.
#[cfg(unix)]
pub(super) fn symlink_shim(executable: &Path, shim: &Path) -> bool {
    let Ok(target) = std::path::absolute(executable) else {
        return false;
    };
    target.exists() && std::os::unix::fs::symlink(&target, shim).is_ok()
}

/// Windows has no shim symlinks: creating one needs a privilege ordinary
/// accounts lack, and the code-signature race they exist to avoid is a macOS
/// kernel behaviour with no Windows counterpart.
#[cfg(windows)]
pub(super) fn symlink_shim(_executable: &Path, _shim: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_shim_copies_atomically_and_repairs_an_incomplete_file() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("mbx.exe");
        let shim = directory.path().join("mbx-cc.exe");
        let payload = b"complete shim executable image";
        std::fs::write(&executable, payload).unwrap();

        // Cross-volume fallback: hard link fails, staged copy publishes the file.
        install_pinned_shim_with(&executable, &shim, false, |_, _| {
            Err(std::io::Error::other("cross-device link"))
        })
        .unwrap();
        assert_eq!(std::fs::read(&shim).unwrap(), payload);

        // Complete file is reused without linking or copying again.
        install_pinned_shim_with(&executable, &shim, false, |_, _| {
            panic!("complete existing shim should be reused")
        })
        .unwrap();

        // Partial file from an interrupted copy is repaired on the next run.
        std::fs::write(&shim, b"part").unwrap();
        install_pinned_shim_with(&executable, &shim, false, |_, _| {
            panic!("existing partial path skips hard_link and repairs by staged rename")
        })
        .unwrap();
        assert_eq!(std::fs::read(&shim).unwrap(), payload);

        let entries: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "no staging files left behind: {entries:?}"
        );
    }

    #[test]
    fn pe_completeness_distinguishes_intact_images_from_truncated_copies() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shim.exe");

        // Minimal synthetic PE32+ image: DOS header at 0, PE header at 0x40,
        // 112-byte optional header + 5 data directories (152 bytes), 1 section
        // header (40 bytes) whose raw data occupies 0x200..0x300.
        let mut image = vec![0u8; 0x300];
        image[0..2].copy_from_slice(b"MZ");
        image[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        image[0x40..0x44].copy_from_slice(b"PE\0\0");
        image[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
        image[0x54..0x56].copy_from_slice(&152u16.to_le_bytes()); // SizeOfOptionalHeader
        let opt = 0x58;
        image[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+
        image[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
        image[opt + 108..opt + 112].copy_from_slice(&5u32.to_le_bytes()); // NumberOfRvaAndSizes
        let sec = opt + 152;
        image[sec + 16..sec + 20].copy_from_slice(&0x100u32.to_le_bytes()); // SizeOfRawData
        image[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes()); // PointerToRawData

        std::fs::write(&path, &image).unwrap();
        assert!(is_complete_pe_executable(&path));

        // Truncated partway through the section (simulating an interrupted copy).
        std::fs::write(&path, &image[..0x280]).unwrap();
        assert!(!is_complete_pe_executable(&path));

        // Truncated Authenticode certificate table at 0x300..0x380.
        let mut signed = image;
        signed[opt + 112 + 32..opt + 112 + 36].copy_from_slice(&0x300u32.to_le_bytes());
        signed[opt + 112 + 36..opt + 112 + 40].copy_from_slice(&0x80u32.to_le_bytes());
        std::fs::write(&path, &signed).unwrap();
        assert!(!is_complete_pe_executable(&path));
        signed.resize(0x380, 0xaa);
        std::fs::write(&path, &signed).unwrap();
        assert!(is_complete_pe_executable(&path));
    }

    #[test]
    fn failed_path_shim_is_removed_or_disables_path_shims_when_stuck() {
        let directory = tempfile::tempdir().unwrap();
        let shims_dir = directory.path().join("shims");
        let executable = directory.path().join("mbx");
        std::fs::write(&executable, b"mbx").unwrap();

        let (first, _) = PATH_SHIM_NAMES[0];
        let (second, _) = PATH_SHIM_NAMES[1];
        let real_first = directory.path().join("real-first");
        let real_second = directory.path().join("real-second");
        std::fs::write(&real_first, b"c1").unwrap();
        std::fs::write(&real_second, b"c2").unwrap();

        let resolve = |name: &str| {
            if name == first {
                Some(real_first.clone())
            } else if name == second {
                Some(real_second.clone())
            } else {
                None
            }
        };

        // A working existing shim (such as another mbx installation's symlink)
        // is kept intact when replacing it fails.
        std::fs::create_dir_all(&shims_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let other_dir = directory.path().join("other-install");
            std::fs::create_dir_all(&other_dir).unwrap();
            let other_mbx = other_dir.join("mbx");
            std::fs::write(&other_mbx, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&other_mbx, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink(&other_mbx, shims_dir.join(first)).unwrap();
            let shims =
                install_path_shims_with(&shims_dir, &executable, resolve, |_, destination| {
                    if destination.file_name().and_then(|n| n.to_str()) == Some(first) {
                        jdx_err::bail!("simulated disk-full symlink update failure")
                    }
                    std::fs::write(destination, b"mbx")?;
                    Ok(())
                })
                .unwrap()
                .expect("working existing shim should stay enabled");
            assert_eq!(shims.compilers.get(first), Some(&real_first));
            assert_eq!(
                std::fs::read_link(shims_dir.join(first)).unwrap(),
                other_mbx
            );
            std::fs::remove_file(shims_dir.join(first)).unwrap();

            // An empty executable file is never accepted as a working shim.
            let empty_exec = shims_dir.join(first);
            std::fs::write(&empty_exec, b"").unwrap();
            std::fs::set_permissions(&empty_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
            let shims =
                install_path_shims_with(&shims_dir, &executable, resolve, |_, destination| {
                    if destination.file_name().and_then(|n| n.to_str()) == Some(first) {
                        jdx_err::bail!("simulated update failure")
                    }
                    std::fs::write(destination, b"mbx")?;
                    Ok(())
                })
                .unwrap()
                .expect("empty stub should be removed so remaining shims stay enabled");
            assert!(!shims.compilers.contains_key(first));
            assert!(!empty_exec.exists());

            // A non-empty regular executable (not a symlink to mbx) is neither
            // trusted as an mbx shim nor deleted, so `shims_dir` stays off `PATH`.
            std::fs::write(&empty_exec, b"#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&empty_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
            let shims =
                install_path_shims_with(&shims_dir, &executable, resolve, |_, destination| {
                    if destination.file_name().and_then(|n| n.to_str()) == Some(first) {
                        jdx_err::bail!("simulated update failure")
                    }
                    std::fs::write(destination, b"mbx")?;
                    Ok(())
                })
                .unwrap();
            assert!(shims.is_none());
            std::fs::remove_file(&empty_exec).unwrap();
        }

        // A failed repair whose confirmed-incomplete file can be removed omits
        // only that compiler so the remaining shims still cache.
        std::fs::write(shims_dir.join(first), b"partial").unwrap();
        let shims = install_path_shims_with(&shims_dir, &executable, resolve, |_, destination| {
            if destination.file_name().and_then(|n| n.to_str()) == Some(first) {
                jdx_err::bail!("simulated copy failure")
            }
            std::fs::write(destination, b"mbx")?;
            Ok(())
        })
        .unwrap()
        .expect("remaining compiler shim should stay enabled");
        assert!(!shims.compilers.contains_key(first));
        assert_eq!(shims.compilers.get(second), Some(&real_second));
        assert!(!shims_dir.join(first).exists());

        // If an entry at the failed shim path cannot be removed (such as a
        // locked partial file or directory), `shims_dir` is kept off `PATH`.
        std::fs::create_dir_all(shims_dir.join(first)).unwrap();
        let shims = install_path_shims_with(&shims_dir, &executable, resolve, |_, destination| {
            if destination.file_name().and_then(|n| n.to_str()) == Some(first) {
                jdx_err::bail!("simulated locked partial file")
            }
            std::fs::write(destination, b"mbx")?;
            Ok(())
        })
        .unwrap();
        assert!(shims.is_none());
    }
}
