//! Cache CMake's C and C++ compiles through `CMAKE_<LANG>_COMPILER_LAUNCHER`.
//!
//! Under `mbx build`, cmake-rs inherits mbx's CC shims, and CMake discards
//! configuration options when `CMAKE_<LANG>_COMPILER` changes. Translate our
//! compiler paths to their real drivers before configuration, and cache C/C++
//! through launchers instead. ASM keeps its real driver too, but CMake does not
//! support an ASM compiler launcher.
//!
//! `mbx exec cmake` adds the same launchers to the configure it runs, so
//! whichever compiler CMake settles on is cached: one an existing build
//! directory recorded without mbx, or one the build named itself.

use super::shims::{
    CcShims, NativeShims, is_target_triple, link_path_shim, link_shared_path_shim,
    native_shim_target, resolve_on_path,
};
use super::{
    pin_names_a_compiler, record_cc_bypass, reserve_stderr_for_compiler, run_transparent_cc,
    session_socket,
};
use jdx_err::Result;
use mbx_cache_cc::CcLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const PROGRAMS: &str = "MBX_CMAKE_PROGRAMS";
const COMPILERS: &str = "MBX_CMAKE_COMPILERS";
const SHIM: &str = "mbx-cmake";
const C_LAUNCHER: &str = "mbx-cmake-launch-c";
const CXX_LAUNCHER: &str = "mbx-cmake-launch-cxx";
const LAUNCHERS: [(&str, &str); 2] = [
    ("CMAKE_C_COMPILER_LAUNCHER", C_LAUNCHER),
    ("CMAKE_CXX_COMPILER_LAUNCHER", CXX_LAUNCHER),
];

pub(super) fn environment(
    native: &NativeShims,
    compilers: &CcShims,
    build_environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let executable = native_shim_target()?;
    let mut environment = BTreeMap::new();
    let mut programs = BTreeMap::new();
    let mut choices: BTreeMap<_, _> = std::env::vars()
        .chain(
            build_environment
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
        .filter(|(name, _)| {
            matches!(name.as_str(), "CMAKE" | "HOST_CMAKE" | "TARGET_CMAKE")
                || name.strip_prefix("CMAKE_").is_some_and(is_target_triple)
        })
        .collect();
    if !choices.contains_key("CMAKE")
        && let Some(program) = resolve_on_path(&super::shim_file_name("cmake"))
    {
        choices.insert("CMAKE".into(), program.to_string_lossy().into_owned());
    }
    for (variable, program) in choices {
        let name = format!("{SHIM}-{}", variable.to_ascii_lowercase().replace('.', "_"));
        // Nested sessions must keep the outer shim's original program.
        let program = build_environment
            .get(PROGRAMS)
            .and_then(|encoded| serde_json::from_str::<BTreeMap<String, PathBuf>>(encoded).ok())
            .unwrap_or_else(|| read_map(PROGRAMS))
            .remove(
                Path::new(&program)
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .unwrap_or_default(),
            )
            .unwrap_or_else(|| PathBuf::from(program));
        let shim = native.install(&executable, &name)?;
        programs.insert(name, program);
        environment.insert(variable, shim.to_string_lossy().into_owned());
    }
    if programs.is_empty() {
        return Ok(environment);
    }
    let mut pins = BTreeMap::new();
    for (shim, real) in compilers.cc.iter().chain(compilers.cxx.iter()) {
        pins.insert(cmake_path(shim), real.clone());
    }
    for compiler in &compilers.targeted {
        pins.insert(cmake_path(&compiler.shim), compiler.real.clone());
    }
    install_launchers(&native.installation, &executable, false)?;
    environment.insert(PROGRAMS.into(), serde_json::to_string(&programs)?);
    environment.insert(COMPILERS.into(), serde_json::to_string(&pins)?);
    Ok(environment)
}

/// Point a configure that `mbx exec` runs itself at the compiler launchers.
///
/// The compiler shims on `PATH` reach only a build that finds its compiler by
/// one of their names, on a fresh configure. A launcher reaches the compiler
/// CMake already recorded, and one the build chose by path or by a versioned
/// name, without changing `CMAKE_<LANG>_COMPILER` and so without discarding the
/// build directory's configuration.
///
/// Only the command `mbx exec` was given, not a `cmake` on `PATH`: a version
/// manager's `cmake` shim may itself search `PATH` for the next `cmake`, and a
/// wrapper there would be handed back to itself indefinitely.
pub(super) fn exec_arguments(
    directory: &Path,
    program: &OsStr,
    arguments: &mut Vec<OsString>,
    environment: &mut BTreeMap<String, String>,
) -> Result<()> {
    if !is_cmake(program) || !configures(arguments) {
        return Ok(());
    }
    install_launchers(directory, &native_shim_target()?, true)?;
    environment.extend(add_launchers(arguments, directory, &LAUNCHERS));
    Ok(())
}

/// Whether `mbx exec` was handed CMake to run.
pub fn is_cmake(program: &OsStr) -> bool {
    Path::new(program)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cmake"))
}

/// Install the C and C++ launchers, and the scripts that point a cache at them.
fn install_launchers(directory: &Path, executable: &Path, shared: bool) -> Result<()> {
    for (variable, launcher) in LAUNCHERS {
        let installed = directory.join(super::shim_file_name(launcher));
        if shared {
            link_shared_path_shim(executable, &installed)?;
        } else {
            link_path_shim(executable, &installed)?;
        }
        write_launcher_script(directory, variable, launcher, &installed)?;
    }
    Ok(())
}

fn read_map(name: &str) -> BTreeMap<String, PathBuf> {
    std::env::var(name)
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

fn cmake_path(path: &Path) -> String {
    let path = path.to_string_lossy().into_owned();
    // cmake-rs writes forward slashes even when cc-rs returned a Windows path.
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// Dispatch before mbx's CLI: CMake launchers also survive outside a session.
pub fn dispatch() -> Option<ExitCode> {
    let invoked = PathBuf::from(std::env::args_os().next()?);
    let name = invoked.file_stem()?.to_str()?;
    if matches!(name, C_LAUNCHER | CXX_LAUNCHER) {
        let language = if name == C_LAUNCHER {
            CcLanguage::C
        } else {
            CcLanguage::Cxx
        };
        reserve_stderr_for_compiler();
        let mut arguments = std::env::args_os().skip(1);
        let Some(compiler) = arguments.next() else {
            eprintln!("mbx[error]: CMake launcher requires a compiler");
            return Some(ExitCode::FAILURE);
        };
        let arguments: Vec<_> = arguments.collect();
        // A build configured under `mbx exec` records the compiler shim it
        // found on `PATH`, and that shim caches the compile itself.
        let current = std::env::current_exe().ok();
        if !pin_names_a_compiler(Path::new(&compiler), current.as_deref()) {
            return Some(run_transparent_cc(compiler, arguments));
        }
        if session_socket().is_some() {
            match crate::cc::compile(&compiler, &arguments, language) {
                Ok(code) => return Some(code),
                Err(error) => record_cc_bypass(&error),
            }
        }
        return Some(run_transparent_cc(compiler, arguments));
    }
    if !name.starts_with(&format!("{SHIM}-")) {
        return None;
    }
    let program = read_map(PROGRAMS)
        .remove(name)
        .unwrap_or_else(|| "cmake".into());
    let mut arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let mut command = Command::new(program);
    let pins = read_map(COMPILERS);
    let configures = configures(&arguments);
    let launchers = if configures {
        rewrite_compilers(&mut arguments, &pins)
    } else {
        Vec::new()
    };
    let shim_directory = invoked.parent().unwrap();
    // CMake runs the compiler itself during configure and build steps, so the
    // directories `cl.exe` needs have to be in the environment it starts with
    // -- unless this invocation is a standalone script or utility command, the
    // build already put a toolset's or SDK's headers there, or it settled on
    // compilers other than the one these belong to.
    if compiles_or_configures(&arguments)
        && let Some(msvc) = super::msvc::MsvcEnvironment::from_process()
        && !names_only_other_compilers(
            &named_compilers(&arguments, Some(shim_directory), &pins, |variable| {
                std::env::var_os(variable)
            }),
            &msvc,
        )
    {
        if std::env::var_os("INCLUDE")
            .is_some_and(|include| super::msvc::MsvcEnvironment::include_has_headers(&include))
        {
            msvc.apply_roots_to_command(&mut command);
        } else {
            msvc.apply_to_command(&mut command);
        }
    }
    if configures {
        command.envs(add_launchers(&mut arguments, shim_directory, &launchers));
    }
    Some(run_cmake(command, arguments))
}

/// What an invocation chose, and whether a language is left to be detected.
struct Chosen {
    compilers: Vec<OsString>,
    /// A `-U`, a false `-D`, a caller `-C` script, or a preset leaves a
    /// compiler to be chosen or detected where this reader cannot see it.
    undecided: bool,
}

/// The C and C++ compilers this invocation chose, one per language.
///
/// What the build tree's cache recorded counts -- for `--build <dir>`, for
/// `-B <dir>`, for a positional build tree, or for a configure run from inside
/// the tree -- because a step that does not repeat them still compiles with
/// them. Definitions, unsets and caller initial-cache scripts on the command
/// line apply in the order CMake reads them, and `CC` / `CXX` seed any
/// remaining unset language during configure.
fn named_compilers(
    arguments: &[OsString],
    shim_directory: Option<&Path>,
    pins: &BTreeMap<String, PathBuf>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Chosen {
    let is_configure = configures(arguments);
    // What follows `--` belongs to the native build tool, not to CMake.
    let arguments = match arguments.iter().position(|argument| argument == "--") {
        Some(end) => &arguments[..end],
        None => arguments,
    };
    let mut chosen: BTreeMap<&'static str, OsString> = BTreeMap::new();
    let mut tree = None;
    let mut is_build_mode = false;
    let mut fresh = false;
    let mut undecided = false;
    // Languages left to detection by `CMakeCache.txt` `NOTFOUND`, `-U`, or a
    // false `-D` (which `$ENV{CC}` / `$ENV{CXX}` can still supply).
    let mut cache_unset: BTreeSet<&'static str> = BTreeSet::new();
    // Languages potentially chosen or cleared by a caller `-C` script (which
    // runs before CMake reads `$ENV{CC}` / `$ENV{CXX}` and is overridden only
    // by a later `-D`).
    let mut script_unset: BTreeSet<&'static str> = BTreeSet::new();
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        let text = argument.to_string_lossy();
        match text.as_ref() {
            "--build" => {
                is_build_mode = true;
                tree = remaining.next().map(PathBuf::from);
            }
            "-B" => {
                if let Some(directory) = remaining.next()
                    && !is_build_mode
                {
                    tree = Some(PathBuf::from(directory));
                }
            }
            "--fresh" => fresh = true,
            // A preset names its own build tree and compilers, in a file this
            // does not read.
            "--preset" | "--build-preset" | "--workflow" => {
                undecided = true;
                remaining.next();
            }
            // Options whose value is the next argument.
            "-S" | "-D" | "-U" | "-C" | "-G" | "-T" | "-A" | "-P" | "-W" | "--toolchain"
            | "--log-level" | "--graphviz" | "--trace-redirect" | "--profiling-output"
            | "--profiling-format" => {
                remaining.next();
            }
            other => {
                if other.starts_with("--preset=") || other.starts_with("--build-preset=") {
                    undecided = true;
                } else if let Some(directory) = other.strip_prefix("-B") {
                    if !is_build_mode && !directory.is_empty() {
                        tree = Some(PathBuf::from(directory));
                    }
                } else if !is_build_mode
                    && !other.starts_with('-')
                    && Path::new(other).join("CMakeCache.txt").is_file()
                {
                    // A path to an existing build tree, which CMake reconfigures
                    // in argument order alongside `-B`.
                    tree = Some(PathBuf::from(other));
                }
            }
        }
    }
    // `--fresh` makes CMake discard the cache, so what it recorded is not a
    // choice this configure keeps.
    let mut toolchain_file = false;
    let mut cli_toolchain_file = false;
    let tree = tree.or_else(|| std::env::current_dir().ok());
    if !fresh
        && let Some(tree) = tree
        && let Ok(cache) = std::fs::read_to_string(tree.join("CMakeCache.txt"))
    {
        for line in cache.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.split(':').next() == Some("CMAKE_TOOLCHAIN_FILE") {
                toolchain_file = !is_cmake_false(value);
            } else if let Some(language) = compiler_language(key) {
                match cmake_compiler(value) {
                    Some(compiler) => {
                        chosen.insert(language, compiler);
                        cache_unset.remove(language);
                    }
                    None => {
                        chosen.remove(language);
                        cache_unset.insert(language);
                    }
                }
            }
        }
    }
    let apply_define = |definition: &str,
                        chosen: &mut BTreeMap<&'static str, OsString>,
                        cache_unset: &mut BTreeSet<&'static str>,
                        script_unset: &mut BTreeSet<&'static str>,
                        toolchain_file: &mut bool,
                        cli_toolchain_file: &mut bool| {
        let Some((key, value)) = definition.split_once('=') else {
            return;
        };
        if key.split(':').next() == Some("CMAKE_TOOLCHAIN_FILE") {
            let active = !is_cmake_false(value);
            *toolchain_file = active;
            *cli_toolchain_file = active;
        } else if let Some(language) = compiler_language(key) {
            script_unset.remove(language);
            match cmake_compiler(value) {
                Some(compiler) => {
                    chosen.insert(language, compiler);
                    cache_unset.remove(language);
                }
                None => {
                    chosen.remove(language);
                    cache_unset.insert(language);
                }
            }
        }
    };
    let apply_unset = |pattern: &str,
                       chosen: &mut BTreeMap<&'static str, OsString>,
                       cache_unset: &mut BTreeSet<&'static str>,
                       script_unset: &mut BTreeSet<&'static str>,
                       toolchain_file: &mut bool,
                       cli_toolchain_file: &mut bool| {
        // `-U` removes cache entries by glob; a compiler it matches is
        // detected again (or seeded from `CC` / `CXX`).
        for (key, language) in [("CMAKE_C_COMPILER", "c"), ("CMAKE_CXX_COMPILER", "cxx")] {
            if glob_matches(pattern, key) {
                chosen.remove(language);
                script_unset.remove(language);
                cache_unset.insert(language);
            }
        }
        if glob_matches(pattern, "CMAKE_TOOLCHAIN_FILE") {
            *toolchain_file = false;
            *cli_toolchain_file = false;
        }
    };
    let apply_cache_script =
        |script: &Path,
         chosen: &mut BTreeMap<&'static str, OsString>,
         cache_unset: &mut BTreeSet<&'static str>,
         script_unset: &mut BTreeSet<&'static str>| {
            // A caller's initial-cache script runs at its position on the command
            // line and can set or unset either compiler in the cache; only later
            // `-D` definitions settle them. mbx's own launcher scripts touch only
            // `CMAKE_<LANG>_COMPILER_LAUNCHER`.
            if !is_launcher_script(script, shim_directory) {
                chosen.clear();
                cache_unset.clear();
                script_unset.extend(["c", "cxx"]);
            }
        };
    let mut remaining = arguments.iter();
    while let Some(argument) = remaining.next() {
        if argument == "-D" {
            if let Some(next) = remaining.next().and_then(|value| value.to_str()) {
                apply_define(
                    next,
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                    &mut toolchain_file,
                    &mut cli_toolchain_file,
                );
            }
        } else if argument == "-U" {
            if let Some(next) = remaining.next().and_then(|value| value.to_str()) {
                apply_unset(
                    next,
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                    &mut toolchain_file,
                    &mut cli_toolchain_file,
                );
            }
        } else if argument == "-C" {
            if let Some(next) = remaining.next() {
                apply_cache_script(
                    Path::new(next),
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                );
            }
        } else if argument == "--toolchain" {
            if let Some(next) = remaining.next() {
                let active = next
                    .to_str()
                    .map_or(!next.is_empty(), |v| !is_cmake_false(v));
                toolchain_file = active;
                cli_toolchain_file = active;
            }
        } else if let Some(text) = argument.to_str() {
            if matches!(
                text,
                "-S" | "-B"
                    | "--build"
                    | "--preset"
                    | "--build-preset"
                    | "--workflow"
                    | "-G"
                    | "-T"
                    | "-A"
                    | "-P"
                    | "-W"
                    | "--log-level"
                    | "--graphviz"
                    | "--trace-redirect"
                    | "--profiling-output"
                    | "--profiling-format"
            ) {
                remaining.next();
            } else if let Some(value) = text.strip_prefix("--toolchain=") {
                let active = !is_cmake_false(value);
                toolchain_file = active;
                cli_toolchain_file = active;
            } else if let Some(value) = text.strip_prefix("-D") {
                apply_define(
                    value,
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                    &mut toolchain_file,
                    &mut cli_toolchain_file,
                );
            } else if let Some(value) = text.strip_prefix("-U") {
                apply_unset(
                    value,
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                    &mut toolchain_file,
                    &mut cli_toolchain_file,
                );
            } else if let Some(value) = text.strip_prefix("-C") {
                apply_cache_script(
                    Path::new(value),
                    &mut chosen,
                    &mut cache_unset,
                    &mut script_unset,
                );
            }
        } else if argument.as_encoded_bytes().starts_with(b"-C") {
            chosen.clear();
            cache_unset.clear();
            script_unset.extend(["c", "cxx"]);
        } else if argument.as_encoded_bytes().starts_with(b"--toolchain=") {
            let active = argument.as_encoded_bytes().len() > b"--toolchain=".len();
            toolchain_file = active;
            cli_toolchain_file = active;
        }
    }
    if is_configure && !toolchain_file {
        for (language, variable) in [("c", "CC"), ("cxx", "CXX")] {
            if !chosen.contains_key(language)
                && !script_unset.contains(language)
                && let Some(value) = env(variable)
                && let Some(compiler) = environment_compiler(&value, pins)
            {
                chosen.insert(language, compiler);
                cache_unset.remove(language);
            }
        }
    }
    let open_cached_toolchain = toolchain_file && chosen.len() < 2;
    Chosen {
        compilers: chosen.into_values().collect(),
        undecided: undecided
            || (is_configure && (cli_toolchain_file || open_cached_toolchain))
            || !cache_unset.is_empty()
            || !script_unset.is_empty(),
    }
}

/// Extract the compiler program CMake reads from `CC` or `CXX`
/// (`get_filename_component(... PROGRAM PROGRAM_ARGS ...)`), mapping mbx's own
/// shims back to their underlying drivers.
fn environment_compiler(value: &OsStr, pins: &BTreeMap<String, PathBuf>) -> Option<OsString> {
    let Some(text) = value.to_str() else {
        return (!value.is_empty()).then(|| value.to_os_string());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let program = if Path::new(trimmed).is_file() {
        trimmed
    } else if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split_once('"').map(|(program, _)| program)?
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split_once('\'').map(|(program, _)| program)?
    } else {
        let mut file_prefix = None;
        for (index, ch) in trimmed.char_indices() {
            if ch.is_ascii_whitespace() && Path::new(&trimmed[..index]).is_file() {
                file_prefix = Some(&trimmed[..index]);
            }
        }
        match file_prefix {
            Some(prefix) => prefix,
            None => trimmed.split_ascii_whitespace().next()?,
        }
    };
    if program.is_empty() {
        return None;
    }
    if let Some(real) = pins.get(&cmake_path(Path::new(program))) {
        return Some(real.as_os_str().to_os_string());
    }
    Some(program.into())
}

/// Whether `script` is one of the launcher-only `-C` files mbx writes into a
/// shim directory.
fn is_launcher_script(script: &Path, shim_directory: Option<&Path>) -> bool {
    let is_launcher_name = script
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            LAUNCHERS
                .iter()
                .any(|&(_, launcher)| name == launcher_script_name(launcher))
        });
    is_launcher_name
        && script.parent().is_some_and(|parent| {
            shim_directory.is_some_and(|shims| shims == parent)
                || super::shims::is_shim_directory(parent)
        })
}

/// Extract the compiler executable from a CMake cache or `-D` value.
///
/// CMake treats false values (`""`, `OFF`, `NOTFOUND`, `*-NOTFOUND`, and the
/// other CMake false constants) as leaving the compiler unselected so it is
/// detected again, and accepts `;`-separated lists whose first item is the
/// compiler executable and whose remaining items become initial compiler flags.
fn cmake_compiler(value: &str) -> Option<OsString> {
    if is_cmake_false(value) {
        return None;
    }
    let executable = first_cmake_list_item(value)?;
    (!is_cmake_false(&executable)).then(|| executable.into())
}

fn is_cmake_false(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "0" | "off" | "no" | "false" | "n" | "ignore" | "notfound"
    ) || lower.ends_with("-notfound")
}

/// The first non-empty element of a CMake `;`-separated compiler list.
///
/// Before popping the executable from `CMAKE_<LANG>_COMPILER`,
/// `CMakeDetermineCompiler.cmake` runs `cmake_path(CONVERT ... TO_CMAKE_PATH_LIST
/// ... NORMALIZE)`, which converts `\` to `/` first and then splits on `;`
/// (so `\;` is never a list escape here, and trailing separators normalize
/// away). Semicolons inside `[...]` or `[=[...]=]` brackets do not split.
fn first_cmake_list_item(value: &str) -> Option<String> {
    let mut current = String::new();
    let mut index = 0;
    let bytes = value.as_bytes();
    let mut long_bracket: Option<usize> = None;
    let mut square_nesting: usize = 0;
    while index < value.len() {
        let rest = &value[index..];
        if let Some(equals) = long_bracket {
            if rest.starts_with(']')
                && rest[1..].bytes().take(equals).all(|b| b == b'=')
                && rest.as_bytes().get(1 + equals) == Some(&b']')
            {
                let end = 2 + equals;
                current.push_str(&rest[..end]);
                index += end;
                long_bracket = None;
                continue;
            }
            let ch = rest.chars().next().unwrap();
            current.push(ch);
            index += ch.len_utf8();
            continue;
        }
        match bytes[index] {
            b'\\' => {
                current.push('\\');
                index += 1;
            }
            b'[' => {
                let equals = rest[1..].bytes().take_while(|&b| b == b'=').count();
                if square_nesting == 0 && rest.as_bytes().get(1 + equals) == Some(&b'[') {
                    let end = 2 + equals;
                    current.push_str(&rest[..end]);
                    index += end;
                    long_bracket = Some(equals);
                } else {
                    square_nesting += 1;
                    current.push('[');
                    index += 1;
                }
            }
            b']' => {
                square_nesting = square_nesting.saturating_sub(1);
                current.push(']');
                index += 1;
            }
            b';' if square_nesting == 0 => {
                if !current.is_empty() {
                    return Some(current);
                }
                index += 1;
            }
            _ => {
                let ch = rest.chars().next().unwrap();
                current.push(ch);
                index += ch.len_utf8();
            }
        }
    }
    (!current.is_empty()).then_some(current)
}

/// CMake's `-U` globbing: `*` matches any run and `?` one character.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut p = 0;
    let mut t = 0;
    let mut star_pattern = None;
    let mut star_text = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star_pattern = Some(p);
            star_text = t;
            p += 1;
        } else if let Some(star) = star_pattern {
            p = star + 1;
            star_text += 1;
            t = star_text;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Which language a cache or definition key chooses a compiler for.
fn compiler_language(key: &str) -> Option<&'static str> {
    match key.split(':').next()? {
        "CMAKE_C_COMPILER" => Some("c"),
        "CMAKE_CXX_COMPILER" => Some("cxx"),
        _ => None,
    }
}

/// Whether the choices are settled, not empty, and none of them is `msvc`'s, so that the
/// directories found for `msvc` are not what the build compiles against. One
/// language on `msvc` and another on a different compiler still needs them.
fn names_only_other_compilers(chosen: &Chosen, msvc: &super::msvc::MsvcEnvironment) -> bool {
    !chosen.undecided
        && !chosen.compilers.is_empty()
        && !chosen
            .compilers
            .iter()
            .any(|compiler| msvc.names_compiler(compiler))
}

/// Whether a CMake command line configures or builds a tree (as opposed to `-E`
/// utility commands, `-P` scripts, `--install`, or informational flags, which
/// run no compiler and need no MSVC environment).
fn compiles_or_configures(arguments: &[OsString]) -> bool {
    let arguments = match arguments.iter().position(|argument| argument == "--") {
        Some(end) => &arguments[..end],
        None => arguments,
    };
    configures(arguments)
        || arguments
            .iter()
            .any(|argument| matches!(argument.to_str(), Some("--build" | "--workflow")))
}

/// Whether a CMake command line configures a build tree.
///
/// Building, installing, scripting, and informational modes must pass through
/// verbatim: several of them reject `-C`.
fn configures(arguments: &[OsString]) -> bool {
    !arguments.iter().any(|argument| {
        let argument = argument.to_str().unwrap_or_default();
        matches!(
            argument,
            "--build"
                | "--install"
                | "--open"
                | "--workflow"
                | "--list-presets"
                | "--find-package"
                | "--system-information"
                | "-E"
                | "-P"
                | "-N"
                | "--version"
                | "-version"
                | "--help"
                | "-help"
                | "-h"
                | "/?"
        ) || argument.starts_with("--help-")
            || argument.starts_with("--list-presets=")
    })
}

/// Point a configure at the launchers in `directory`, returning any
/// environment CMake needs for it.
fn add_launchers(
    arguments: &mut Vec<OsString>,
    directory: &Path,
    launchers: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut scripts = Vec::new();
    let mut environment = Vec::new();
    for &(variable, launcher) in launchers {
        // A launcher chosen on the command line is left to the caller.
        // One exported in the environment still runs the script, which
        // installs it in place of a stale mbx launcher: CMake itself would
        // only have read it into a fresh cache.
        if defines(arguments, variable) {
            continue;
        }
        let script = directory.join(launcher_script_name(launcher));
        if script.is_file() {
            scripts.extend([OsString::from("-C"), script.into_os_string()]);
        } else if std::env::var_os(variable).is_none() {
            let launcher = directory.join(super::shim_file_name(launcher));
            environment.push((variable.into(), launcher.to_string_lossy().into_owned()));
        }
    }
    // After the caller's own initial-cache scripts: one that seeds a
    // launcher without FORCE must find the entry still empty.
    let position = after_initial_cache_scripts(arguments);
    arguments.splice(position..position, scripts);
    environment
}

fn run_cmake(mut command: Command, arguments: Vec<OsString>) -> ExitCode {
    match command.args(arguments).status() {
        Ok(status) => crate::materialize::exit_code(status),
        Err(error) => {
            eprintln!("mbx[error]: failed to execute CMake: {error}");
            ExitCode::FAILURE
        }
    }
}

/// File name of the initial-cache script that installs `launcher`.
fn launcher_script_name(launcher: &str) -> String {
    format!("{launcher}.cmake")
}

/// Write the `-C` script that points a CMake cache at this binary's launcher.
///
/// The launcher cannot simply be offered through the environment: CMake reads
/// `CMAKE_<LANG>_COMPILER_LAUNCHER` from there only for a fresh cache. Shims
/// live per mbx binary, so a build tree configured before an upgrade would
/// otherwise keep the previous binary's launcher, and fail every compile once
/// that binary was removed. The script runs against whichever cache CMake
/// loads -- `-B`, the working directory, or a preset's `binaryDir` alike --
/// and replaces only an empty entry or another mbx launcher, never one the
/// build chose for itself. A launcher the caller exports takes the place of
/// ours, just as CMake would have seeded a fresh cache with it.
fn write_launcher_script(
    directory: &Path,
    variable: &str,
    launcher: &str,
    installed: &Path,
) -> Result<()> {
    let quoted = cmake_path(installed)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$");
    // Either separator: a launcher CMake seeded from the environment, or one
    // an older mbx recorded, keeps Windows backslashes.
    let separator = "[/\\\\]";
    let suffix = if cfg!(windows) {
        "\\\\.[Ee][Xx][Ee]"
    } else {
        ""
    };
    let script = format!(
        "# Written by mbx: point this build at the running mbx's compiler launcher.\n\
         get_property(mbx_launcher CACHE {variable} PROPERTY VALUE)\n\
         if(NOT mbx_launcher OR mbx_launcher MATCHES \"{separator}{launcher}{suffix}$\")\n  \
         if(NOT \"$ENV{{{variable}}}\" STREQUAL \"\")\n    \
         set({variable} \"$ENV{{{variable}}}\" CACHE STRING \"Compiler launcher\" FORCE)\n  \
         else()\n    \
         set({variable} \"{quoted}\" CACHE STRING \"Compiler launcher installed by mbx\" FORCE)\n  \
         endif()\n\
         endif()\n\
         unset(mbx_launcher)\n"
    );
    let destination = directory.join(launcher_script_name(launcher));
    if std::fs::read_to_string(&destination).is_ok_and(|existing| existing == script) {
        return Ok(());
    }
    // Staged and renamed: a concurrent CMake run may be reading it.
    let staging = directory.join(format!(
        ".{}.{}",
        launcher_script_name(launcher),
        std::process::id()
    ));
    std::fs::write(&staging, script)?;
    std::fs::rename(&staging, &destination)?;
    Ok(())
}

/// Where a `-C` script goes so it runs after every one the caller passed.
fn after_initial_cache_scripts(arguments: &[OsString]) -> usize {
    let mut position = 0;
    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].to_str().unwrap_or_default();
        if argument == "--" {
            break;
        }
        if argument == "-C" {
            index += 2;
            position = index.min(arguments.len());
            continue;
        }
        index += 1;
        if argument.starts_with("-C") {
            position = index;
        }
    }
    position
}

/// Whether the command line sets `variable` itself.
fn defines(arguments: &[OsString], variable: &str) -> bool {
    let mut after_define = false;
    arguments.iter().any(|argument| {
        let text = argument.to_str().unwrap_or_default();
        let definition = text.strip_prefix("-D").or(after_define.then_some(text));
        after_define = text == "-D";
        definition.is_some_and(|definition| {
            definition
                .split(['=', ':'])
                .next()
                .is_some_and(|name| name == variable)
        })
    })
}

fn rewrite_compilers(
    arguments: &mut [OsString],
    pins: &BTreeMap<String, PathBuf>,
) -> Vec<(&'static str, &'static str)> {
    let mut launchers = Vec::new();
    // Both -DNAME[:TYPE]=value and -D NAME[:TYPE]=value are accepted by CMake.
    // Only exact paths installed by this session are ours to replace.
    let mut after_define = false;
    for argument in arguments {
        let Some(text) = argument.to_str() else {
            after_define = false;
            continue;
        };
        let definition = if let Some(value) = text.strip_prefix("-D") {
            value
        } else if after_define {
            text
        } else {
            continue;
        };
        after_define = text == "-D";
        let Some((key, value)) = definition.split_once('=') else {
            continue;
        };
        let variable = key.split(':').next().unwrap();
        if !matches!(
            variable,
            "CMAKE_C_COMPILER" | "CMAKE_CXX_COMPILER" | "CMAKE_ASM_COMPILER"
        ) {
            continue;
        }
        let Some(real) = pins.get(&cmake_path(Path::new(value))) else {
            continue;
        };
        match variable {
            "CMAKE_C_COMPILER" => launchers.push(("CMAKE_C_COMPILER_LAUNCHER", C_LAUNCHER)),
            "CMAKE_CXX_COMPILER" => launchers.push(("CMAKE_CXX_COMPILER_LAUNCHER", CXX_LAUNCHER)),
            _ => {}
        }
        let prefix = if text.starts_with("-D") { "-D" } else { "" };
        *argument = format!("{prefix}{key}={}", cmake_path(real)).into();
    }
    launchers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keeps_environment(values: &[&str]) -> bool {
        keeps_environment_with("/vs/cl.exe", None, values)
    }

    fn keeps_environment_with(compiler: &str, shims: Option<&Path>, values: &[&str]) -> bool {
        keeps_environment_full(compiler, shims, &BTreeMap::new(), &[], values)
    }

    fn keeps_environment_full(
        compiler: &str,
        shims: Option<&Path>,
        pins: &BTreeMap<String, PathBuf>,
        env_vars: &[(&str, &str)],
        values: &[&str],
    ) -> bool {
        let msvc = super::super::msvc::MsvcEnvironment {
            compiler: compiler.into(),
            ..Default::default()
        };
        let arguments: Vec<OsString> = values.iter().map(OsString::from).collect();
        let chosen = named_compilers(&arguments, shims, pins, |name| {
            env_vars
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        });
        !names_only_other_compilers(&chosen, &msvc)
    }

    #[test]
    fn cc_and_cxx_environment_selections_are_respected() {
        // An alternate compiler in CC or CXX omits the discovered MSVC environment.
        assert!(!keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &["-S", "src", "-B", "build"],
        ));
        assert!(!keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CXX", "\"/other/clang++\" -m64")],
            &["-S", "src", "-B", "build"],
        ));
        // Selecting cl.exe (directly or through a pinned mbx shim) keeps it.
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "cl.exe -nologo")],
            &["-S", "src", "-B", "build"],
        ));
        let pins = BTreeMap::from([("/shims/mbx-c".into(), "/vs/cl.exe".into())]);
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &pins,
            &[("CC", "/shims/mbx-c")],
            &["-S", "src", "-B", "build"],
        ));
        // Explicit `-D`, cached compilers, and caller `-C` scripts take precedence over `CC`.
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &["-S", "src", "-B", "build", "-DCMAKE_C_COMPILER=cl"],
        ));
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &["-C", "toolchain.cmake", "-S", "src", "-B", "build"],
        ));
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/vs/cl.exe\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &["-S", "src", "-B", &build],
        ));
        assert!(!keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &["--fresh", "-S", "src", "-B", &build],
        ));
        // Uninspected toolchain files (`--toolchain` or `-DCMAKE_TOOLCHAIN_FILE`)
        // run before `CC`/`CXX` detection and can select `cl.exe`, so keep the
        // choice undecided unless `-U` or a false `-D` removes the toolchain.
        for toolchain_args in [
            &["--toolchain", "msvc.cmake", "-S", "src", "-B", "build"][..],
            &["--toolchain=msvc.cmake", "-S", "src", "-B", "build"],
            &[
                "-DCMAKE_TOOLCHAIN_FILE=msvc.cmake",
                "-S",
                "src",
                "-B",
                "build",
            ],
            &[
                "-DCMAKE_TOOLCHAIN_FILE:FILEPATH=msvc.cmake",
                "-S",
                "src",
                "-B",
                "build",
            ],
        ] {
            assert!(
                keeps_environment_full(
                    "/vs/cl.exe",
                    None,
                    &BTreeMap::new(),
                    &[("CC", "/other/clang")],
                    toolchain_args,
                ),
                "{toolchain_args:?}"
            );
        }
        assert!(!keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CC", "/other/clang")],
            &[
                "-DCMAKE_TOOLCHAIN_FILE=msvc.cmake",
                "-UCMAKE_TOOLCHAIN_FILE",
                "-S",
                "src",
                "-B",
                "build",
            ],
        ));
        // A cached `CMAKE_TOOLCHAIN_FILE` also governs any language not yet in
        // `CMakeCache.txt`, so `CXX` cannot settle C++ when only C is cached.
        let cached_toolchain = tempfile::tempdir().unwrap();
        std::fs::write(
            cached_toolchain.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\nCMAKE_TOOLCHAIN_FILE:FILEPATH=msvc.cmake\n",
        )
        .unwrap();
        let cached_build = cached_toolchain.path().display().to_string();
        assert!(keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[("CXX", "/other/clang++")],
            &["-S", "src", "-B", &cached_build],
        ));
        // Once both languages are cached to non-MSVC compilers, reconfiguring
        // without replacing the toolchain preserves the caller's environment.
        std::fs::write(
            cached_toolchain.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n\
             CMAKE_CXX_COMPILER:FILEPATH=/other/g++\n\
             CMAKE_TOOLCHAIN_FILE:FILEPATH=other.cmake\n",
        )
        .unwrap();
        assert!(!keeps_environment_full(
            "/vs/cl.exe",
            None,
            &BTreeMap::new(),
            &[],
            &["-S", "src", "-B", &cached_build],
        ));
    }

    #[test]
    fn utility_and_script_modes_are_not_compile_invocations() {
        let check = |items: &[&str]| {
            let arguments: Vec<OsString> = items.iter().map(OsString::from).collect();
            compiles_or_configures(&arguments)
        };
        assert!(check(&["-S", "src", "-B", "build"]));
        assert!(check(&["--build", "build"]));
        assert!(check(&["--workflow", "--preset", "ci"]));
        for non_compile in [
            &["-E", "copy", "a", "b"][..],
            &["-P", "script.cmake"],
            &["--install", "build"],
            &["--version"],
            &["--help"],
        ] {
            assert!(!check(non_compile), "{non_compile:?}");
        }
    }

    #[test]
    fn compiler_lists_extract_the_executable_before_matching() {
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=/vs/cl.exe;/nologo"
        ]));
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=;/vs/cl.exe;/nologo"
        ]));
        assert!(!keeps_environment(&["-DCMAKE_C_COMPILER=/other/gcc;-w"]));
        assert!(keeps_environment(&[r"-DCMAKE_C_COMPILER=/vs/cl.exe\;-w"]));
        assert!(!glob_matches(
            "************************************X",
            "CMAKE_CXX_COMPILER"
        ));
    }

    #[test]
    fn false_compiler_definitions_keep_detection_open() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\nCMAKE_CXX_COMPILER:FILEPATH=/other/g++\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        for false_value in [
            "",
            "0",
            "OFF",
            "off",
            "NO",
            "FALSE",
            "N",
            "IGNORE",
            "NOTFOUND",
            "CMAKE_C_COMPILER-NOTFOUND",
            ";;",
        ] {
            let define = format!("-DCMAKE_C_COMPILER={false_value}");
            assert!(
                keeps_environment(&["-UCMAKE_C_COMPILER", &define, &build]),
                "false value {false_value:?} after -U should leave C undecided"
            );
            assert!(
                keeps_environment(&[&define, &build]),
                "false value {false_value:?} should override a cached compiler as undecided"
            );
        }
    }

    #[test]
    fn caller_cache_scripts_preserve_uncertainty_unlike_launcher_scripts() {
        // `-C` after `-D` can override the `-D` compiler choice with `FORCE`.
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=/other/gcc",
            "-C",
            "toolchain.cmake",
        ]));
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=/other/gcc",
            "-Ctoolchain.cmake",
        ]));
        // Only one language settled after `-C` leaves the other open to the script.
        assert!(keeps_environment(&[
            "-C",
            "toolchain.cmake",
            "-DCMAKE_C_COMPILER=/other/gcc",
        ]));
        // Both languages explicitly settled after `-C` override what the script seeded.
        assert!(!keeps_environment(&[
            "-C",
            "toolchain.cmake",
            "-DCMAKE_C_COMPILER=/other/gcc",
            "-DCMAKE_CXX_COMPILER=/other/g++",
        ]));

        // mbx's own launcher `-C` scripts inserted by `add_launchers` touch only
        // `CMAKE_<LANG>_COMPILER_LAUNCHER`, so an explicit non-MSVC configure
        // still leaves the caller environment alone.
        let shims = tempfile::tempdir().unwrap();
        super::super::shims::mark_shim_directory(shims.path()).unwrap();
        for (variable, launcher) in LAUNCHERS {
            let installed = shims.path().join(super::super::shim_file_name(launcher));
            write_launcher_script(shims.path(), variable, launcher, &installed).unwrap();
        }
        let mut arguments = vec![OsString::from("-DCMAKE_C_COMPILER=/other/gcc")];
        add_launchers(&mut arguments, shims.path(), &LAUNCHERS);
        let values: Vec<String> = arguments
            .iter()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        let refs: Vec<&str> = values.iter().map(String::as_str).collect();
        assert!(!keeps_environment_with(
            "/vs/cl.exe",
            Some(shims.path()),
            &refs
        ));
        assert!(!keeps_environment(&refs));
    }

    #[test]
    fn build_tree_arguments_resolve_in_cmake_order() {
        let msvc_tree = tempfile::tempdir().unwrap();
        std::fs::write(
            msvc_tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/vs/cl.exe\n",
        )
        .unwrap();
        let gcc_tree = tempfile::tempdir().unwrap();
        std::fs::write(
            gcc_tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        let msvc_dir = msvc_tree.path().display().to_string();
        let gcc_dir = gcc_tree.path().display().to_string();

        // `-B gcc msvc` configures `msvc`; `msvc -B gcc` configures `gcc`.
        assert!(keeps_environment(&["-B", &gcc_dir, &msvc_dir]));
        assert!(!keeps_environment(&[&msvc_dir, "-B", &gcc_dir]));
        assert!(keeps_environment(&[&format!("-B{gcc_dir}"), &msvc_dir]));
        assert!(!keeps_environment(&[&msvc_dir, &format!("-B{gcc_dir}")]));
    }

    #[test]
    fn a_compiler_of_its_own_keeps_the_caller_environment() {
        assert!(keeps_environment(&["-S", "src"]));
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER:FILEPATH=/vs/cl.exe"
        ]));
        assert!(keeps_environment(&["-DCMAKE_C_COMPILER=cl"]));
        assert!(keeps_environment(&["-D", "CMAKE_CXX_COMPILER=CL.EXE"]));
        assert!(!keeps_environment(&["-D", "CMAKE_CXX_COMPILER=/other/g++"]));
        // One language on cl.exe still needs its environment.
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=/vs/cl.exe",
            "-DCMAKE_CXX_COMPILER=/other/clang-cl.exe"
        ]));
    }

    #[test]
    fn the_last_definition_for_a_language_wins() {
        assert!(!keeps_environment(&[
            "-DCMAKE_C_COMPILER=cl",
            "-DCMAKE_C_COMPILER=/other/clang"
        ]));
        assert!(keeps_environment(&[
            "-DCMAKE_C_COMPILER=/other/clang",
            "-DCMAKE_C_COMPILER=cl"
        ]));
    }

    #[test]
    fn a_configure_reads_the_cache_of_the_tree_it_names() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        assert!(!keeps_environment(&["-S", "src", "-B", &build]));
        // A definition on the command line overrides what the cache says.
        assert!(keeps_environment(&[
            "-S",
            "src",
            "-B",
            &build,
            "-DCMAKE_C_COMPILER=/vs/cl.exe"
        ]));
    }

    #[test]
    fn arguments_for_the_native_tool_are_not_cmake_options() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        assert!(!keeps_environment(&[
            "--build",
            &build,
            "--",
            "-DCMAKE_C_COMPILER=/vs/cl.exe",
            "--fresh"
        ]));
    }

    #[test]
    fn a_partial_unset_or_a_preset_leaves_the_choice_open() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\nCMAKE_CXX_COMPILER:FILEPATH=/other/g++\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        // C is detected again, and may be cl.exe.
        assert!(keeps_environment(&["-UCMAKE_C_COMPILER", &build]));
        // Named again after the unset, the choice is settled.
        assert!(!keeps_environment(&[
            "-UCMAKE_C_COMPILER",
            "-DCMAKE_C_COMPILER=/other/clang",
            &build
        ]));
        // A preset's tree and compilers are not read; its name is not a path.
        assert!(keeps_environment(&["--preset", &build]));
        assert!(keeps_environment(&["--preset=ci"]));
    }

    #[test]
    fn a_positional_build_tree_and_an_unset_are_honoured() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        assert!(!keeps_environment(&[&build]));
        assert!(keeps_environment(&["-U", "CMAKE_*_COMPILER", &build]));
        assert!(keeps_environment(&["-UCMAKE_C_COMPILER", &build]));
        assert!(keeps_environment(&["-UCMAKE_CXX_COMPILER", &build]));
    }

    #[test]
    fn a_fresh_configure_ignores_the_cache_it_discards() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        let build = tree.path().display().to_string();
        assert!(keeps_environment(&["--fresh", "-S", "src", "-B", &build]));
    }

    #[test]
    fn a_build_step_reads_the_compilers_its_tree_recorded() {
        let tree = tempfile::tempdir().unwrap();
        let build = tree.path().display().to_string();
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_CXX_COMPILER:FILEPATH=/other/g++\nCMAKE_C_COMPILER:FILEPATH=/other/gcc\n",
        )
        .unwrap();
        assert!(!keeps_environment(&["--build", &build]));
        std::fs::write(
            tree.path().join("CMakeCache.txt"),
            "CMAKE_C_COMPILER:FILEPATH=/vs/cl.exe\n",
        )
        .unwrap();
        assert!(keeps_environment(&["--build", &build]));
        // No cache to read: the environment is supplied.
        assert!(keeps_environment(&["--build", "/no/such/tree"]));
    }

    #[test]
    fn compiler_definitions_keep_types_spaces_and_unrelated_options() {
        let mut arguments: Vec<OsString> = [
            "-S",
            "source tree",
            "-D",
            "CMAKE_C_COMPILER:FILEPATH=/cache dir/mbx-c",
            "-DCMAKE_CXX_COMPILER=/cache dir/mbx-cxx",
            "-DCMAKE_ASM_COMPILER=/cache dir/mbx-c",
            "-DCMAKE_C_COMPILER_LAUNCHER=user-launcher",
            "-DBUILD_TESTING=OFF",
            "-DSOME_COMPILER=/cache dir/mbx-c",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        let pins = BTreeMap::from([
            ("/cache dir/mbx-c".into(), "/tool chain/cc".into()),
            ("/cache dir/mbx-cxx".into(), "/tool chain/c++".into()),
        ]);
        let launchers = rewrite_compilers(&mut arguments, &pins);
        assert_eq!(
            arguments,
            [
                "-S",
                "source tree",
                "-D",
                "CMAKE_C_COMPILER:FILEPATH=/tool chain/cc",
                "-DCMAKE_CXX_COMPILER=/tool chain/c++",
                "-DCMAKE_ASM_COMPILER=/tool chain/cc",
                "-DCMAKE_C_COMPILER_LAUNCHER=user-launcher",
                "-DBUILD_TESTING=OFF",
                "-DSOME_COMPILER=/cache dir/mbx-c",
            ]
            .map(OsString::from)
        );
        assert_eq!(
            launchers,
            vec![
                ("CMAKE_C_COMPILER_LAUNCHER", C_LAUNCHER),
                ("CMAKE_CXX_COMPILER_LAUNCHER", CXX_LAUNCHER),
            ]
        );
    }

    /// Run the generated script against a real cache holding `cached`, and
    /// return what the cache holds afterwards.
    fn launcher_after_script(cached: &str) -> Option<String> {
        launcher_after_configure(Some(cached), &[])
    }

    /// Configure a real cache, seeded with `cached` when given, through the
    /// arguments dispatch would hand CMake along with `caller` scripts, and
    /// return the launcher it records.
    fn launcher_after_configure(cached: Option<&str>, caller: &[&str]) -> Option<String> {
        let cmake = resolve_on_path(&super::super::shim_file_name("cmake"))?;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let build = directory.path().join("build");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.10)\nproject(probe NONE)\n",
        )
        .unwrap();
        let installed = directory
            .path()
            .join(super::super::shim_file_name(C_LAUNCHER));
        write_launcher_script(
            directory.path(),
            "CMAKE_C_COMPILER_LAUNCHER",
            C_LAUNCHER,
            &installed,
        )
        .unwrap();
        let configure = |arguments: &[OsString]| {
            let status = Command::new(&cmake)
                .args(arguments)
                .arg("-S")
                .arg(&source)
                .arg("-B")
                .arg(&build)
                .env_remove("CMAKE_C_COMPILER_LAUNCHER")
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        };
        if let Some(cached) = cached {
            configure(&[format!("-DCMAKE_C_COMPILER_LAUNCHER:STRING={cached}").into()]);
        }
        let mut arguments = Vec::new();
        for (index, script) in caller.iter().enumerate() {
            let path = directory.path().join(format!("caller-{index}.cmake"));
            std::fs::write(&path, script).unwrap();
            arguments.extend([OsString::from("-C"), path.into_os_string()]);
        }
        let position = after_initial_cache_scripts(&arguments);
        arguments.splice(
            position..position,
            [
                OsString::from("-C"),
                directory
                    .path()
                    .join(launcher_script_name(C_LAUNCHER))
                    .into_os_string(),
            ],
        );
        configure(&arguments);
        let cache = std::fs::read_to_string(build.join("CMakeCache.txt")).unwrap();
        let value = cache
            .lines()
            .find_map(|line| line.strip_prefix("CMAKE_C_COMPILER_LAUNCHER:STRING="))
            .map(ToOwned::to_owned);
        assert!(value.is_some(), "{cache}");
        let ours = cmake_path(&installed);
        value.map(|value| if value == ours { "ours".into() } else { value })
    }

    #[test]
    fn a_stale_mbx_launcher_is_replaced_whichever_separator_it_uses() {
        let name = super::super::shim_file_name(C_LAUNCHER);
        for cached in [
            format!("/old/shims/native/id/{name}"),
            format!("C:\\old\\shims\\native\\id\\{name}"),
        ] {
            let Some(after) = launcher_after_script(&cached) else {
                return;
            };
            assert_eq!(after, "ours", "{cached} should be replaced");
        }
        let Some(after) = launcher_after_script("/usr/bin/ccache") else {
            return;
        };
        assert_eq!(after, "/usr/bin/ccache", "a user's launcher must stay");
    }

    #[test]
    fn a_callers_initial_cache_script_chooses_the_launcher_first() {
        let Some(after) = launcher_after_configure(
            None,
            &["set(CMAKE_C_COMPILER_LAUNCHER \"/usr/bin/ccache\" CACHE STRING \"\")\n"],
        ) else {
            return;
        };
        assert_eq!(after, "/usr/bin/ccache");
        let Some(after) = launcher_after_configure(None, &[]) else {
            return;
        };
        assert_eq!(after, "ours", "a fresh cache gets this binary's launcher");
    }

    #[test]
    fn mbx_scripts_follow_the_callers_and_precede_a_separator() {
        let arguments =
            |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        assert_eq!(after_initial_cache_scripts(&arguments(&["-S", "src"])), 0);
        assert_eq!(
            after_initial_cache_scripts(&arguments(&["-C", "a.cmake", "-S", "src", "-Cb.cmake"])),
            5
        );
        assert_eq!(
            after_initial_cache_scripts(&arguments(&["-C", "a.cmake", "--", "-C", "x"])),
            2
        );
        assert_eq!(after_initial_cache_scripts(&arguments(&["-C"])), 1);
    }

    #[test]
    fn launchers_set_on_the_command_line_are_recognized() {
        let arguments: Vec<OsString> = [
            "-D",
            "CMAKE_C_COMPILER_LAUNCHER=user",
            "-DCMAKE_CXX_COMPILER_LAUNCHER:STRING=user",
            "-DCMAKE_C_COMPILER_LAUNCHER_EXTRA=unrelated",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        assert!(defines(&arguments, "CMAKE_C_COMPILER_LAUNCHER"));
        assert!(defines(&arguments, "CMAKE_CXX_COMPILER_LAUNCHER"));
        assert!(!defines(&arguments[3..], "CMAKE_C_COMPILER_LAUNCHER"));
    }

    #[test]
    fn only_configures_receive_launcher_scripts() {
        let configures =
            |items: &[&str]| configures(&items.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(configures(&["-S", ".", "-B", "build"]));
        assert!(configures(&["--preset", "default"]));
        assert!(configures(&["."]));
        for passthrough in [
            &["--build", "build"][..],
            &["--install", "build"],
            &["--workflow", "--preset", "default"],
            &["--list-presets=all"],
            &["--help-command", "project"],
            &["-E", "echo", "hi"],
            &["-P", "script.cmake"],
            &["--version"],
            &["--find-package", "-DNAME=ZLIB", "-DMODE=EXIST"],
            &["--system-information", "info.txt"],
        ] {
            assert!(!configures(passthrough), "{passthrough:?}");
        }
    }

    #[test]
    fn exec_adds_launchers_only_to_a_cmake_configure() {
        let directory = tempfile::tempdir().unwrap();
        let run = |program: &str, items: &[&str]| {
            let mut arguments: Vec<OsString> = items.iter().map(OsString::from).collect();
            let mut environment = BTreeMap::new();
            exec_arguments(
                directory.path(),
                OsStr::new(program),
                &mut arguments,
                &mut environment,
            )
            .unwrap();
            arguments
        };
        let script = |launcher| {
            directory
                .path()
                .join(launcher_script_name(launcher))
                .into_os_string()
        };
        assert_eq!(
            run("/opt/bin/cmake", &["-C", "mine.cmake", "-S", "."]),
            [
                "-C".into(),
                "mine.cmake".into(),
                "-C".into(),
                script(C_LAUNCHER),
                "-C".into(),
                script(CXX_LAUNCHER),
                "-S".into(),
                ".".into(),
            ]
        );
        assert!(
            directory
                .path()
                .join(launcher_script_name(C_LAUNCHER))
                .is_file()
        );
        assert_eq!(run("cmake", &["--build", "build"]), ["--build", "build"]);
        assert_eq!(run("make", &["-C", "build"]), ["-C", "build"]);
        assert_eq!(
            run("cmake", &["-S", ".", "-DCMAKE_C_COMPILER_LAUNCHER=ccache"]),
            [
                "-C".into(),
                script(CXX_LAUNCHER),
                "-S".into(),
                ".".into(),
                "-DCMAKE_C_COMPILER_LAUNCHER=ccache".into(),
            ]
        );
    }

    #[test]
    fn compiler_overrides_are_not_rewritten_or_wrapped() {
        let mut arguments = [OsString::from("-DCMAKE_C_COMPILER=/custom/mbx-c")];
        let original = arguments.clone();
        let pins = BTreeMap::from([("/cache/mbx-c".into(), "/usr/bin/cc".into())]);
        assert!(rewrite_compilers(&mut arguments, &pins).is_empty());
        assert_eq!(arguments, original);
    }
}
