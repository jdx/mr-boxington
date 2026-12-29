//! Conservative parsing and action-key construction for C and C++ compiles.
//!
//! Cargo build scripts using the `cc` crate compile C and C++ through a
//! gcc-style driver. This adapter models the narrow shape those build scripts
//! produce -- one source, one object, `-c` -- plus named `-E` output. As
//! in the rustc adapter, callers should treat [`CcBypassReason`] as a safe
//! cache bypass: run the real compiler and publish nothing.
//!
//! Two properties separate this adapter from a traditional compiler cache.
//! Preprocessor inputs are discovered from a depfile the adapter injects
//! itself, so the key names the headers the compilation actually read; and the
//! directories those headers were searched from contribute a name manifest, so
//! a header that newly *shadows* one of them changes the key even though every
//! previously-read file is byte-identical.
//!
//! Path mappings are shared with the rustc adapter so both agree on which host
//! roots are checkout-specific.
#![deny(missing_docs)]

use mbx_cache_core::{
    CacheDigest, FileDigestCache, PathAliases, PathMapping, PathNormalizationError, canonical_json,
    normalize_resolved_mapped_path_with, resolve_path_mappings,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

mod depfile;

pub use depfile::{CcDepfile, CcDiscoveredInputs, INCLUDE_MANIFEST_PREFIX, manifest_snapshot};

/// Schema version embedded in canonical cc action descriptors.
pub const ACTION_SCHEMA_VERSION: u8 = 1;
/// Version of the cc argument and input model used to construct keys.
pub const ADAPTER_VERSION: u8 = 1;

/// Maximum discovered inputs, including include-manifest entries.
pub const MAX_PREDICTED_INPUTS: usize = 16 * 1024;
/// Maximum total bytes digested for one action.
pub const MAX_INPUT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Maximum file names summarized across all include manifests.
pub const MAX_MANIFEST_ENTRIES: usize = 16 * 1024;

/// Environment variables whose values enter every cc action key.
///
/// These change the compiler's own behavior without appearing in argv. They
/// are recorded even when unset, so setting one is distinguishable from
/// leaving it unset.
pub const KEYED_ENVIRONMENT: &[&str] = &[
    "IPHONEOS_DEPLOYMENT_TARGET",
    "LANG",
    "LC_ALL",
    "LC_MESSAGES",
    "MACOSX_DEPLOYMENT_TARGET",
    "SDKROOT",
    "SOURCE_DATE_EPOCH",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
];

/// Environment variables that force a bypass when set.
///
/// Each one either redirects sub-tool resolution beneath the identity probe or
/// makes the driver write an output the adapter does not model.
/// `CCC_OVERRIDE_OPTIONS` edits Clang's command line, so argv no longer
/// describes the compile.
pub const BYPASS_ENVIRONMENT: &[&str] = &[
    "CCC_OVERRIDE_OPTIONS",
    "COMPILER_PATH",
    "DEPENDENCIES_OUTPUT",
    "GCC_EXEC_PREFIX",
    "SUNPRO_DEPENDENCIES",
];

/// Environment variables that add header search directories.
///
/// GCC and Clang search every directory `CPATH` lists as if `-I` named it,
/// after the `-I` directories on the command line, and those of the other
/// three as if `-isystem` named them, each for its own language. A variable
/// that is set is modeled as the directories it names: they enter the key in
/// the order given, normalized like a search directory on the command line,
/// and [`environment_search_directories`] hands them to the caller so they
/// get the name manifests a command-line directory gets. Every variable
/// counts for every language, which can only separate two keys the driver
/// would have treated alike. An unset variable leaves the key as it was.
///
/// The driver also writes a directory's spelling into what it produces: the
/// `__FILE__` of a header found there, line markers, debug information. So
/// the key carries how each directory was spelled beside which directory it
/// is, with a mapped root replaced by its placeholder.
///
/// A directory reached through `..` is a bypass. The driver lets the
/// filesystem resolve it, and `link/../include` is not `include` when `link`
/// is a symlink, so neither the key nor the name manifest could say which
/// directory was searched.
pub const SEARCH_PATH_ENVIRONMENT: &[&str] = &[
    "CPATH",
    "CPLUS_INCLUDE_PATH",
    "C_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
];

/// Environment variables that force a bypass when set and the compiler is MSVC.
///
/// `cl.exe` prepends their contents to the command line, so argv no longer
/// describes the compile.
pub const MSVC_BYPASS_ENVIRONMENT: &[&str] = &["CL", "_CL_"];

/// Environment variables that list the header directories `cl.exe` searches
/// after those on the command line. `EXTERNAL_INCLUDE` holds the ones whose
/// headers count as external.
const MSVC_SEARCH_PATH_ENVIRONMENT: &[&str] = &["INCLUDE", "EXTERNAL_INCLUDE"];

/// Absolute roots whose contents are keyed verbatim rather than through a
/// placeholder.
///
/// Files beneath these roots are still digested; keying the path verbatim only
/// declares that the path itself is a machine property rather than a
/// checkout-specific one, which is what makes system headers shareable between
/// worktrees on one machine.
pub const SYSTEM_ROOTS: &[&str] = &[
    "/Applications/Xcode.app",
    "/Library/Developer",
    "/nix/store",
    "/usr/include",
    "/usr/lib",
    "/usr/local/include",
];

const SUPPORTED_F_FLAGS: &[&str] = &[
    "PIC",
    "PIE",
    "asynchronous-unwind-tables",
    "cf-protection",
    "color-diagnostics",
    "data-sections",
    "diagnostics-color",
    "exceptions",
    "fast-math",
    "finite-math-only",
    "fp-contract",
    "function-sections",
    "lto",
    "math-errno",
    "merge-all-constants",
    "no-asynchronous-unwind-tables",
    "no-builtin",
    "no-common",
    "no-exceptions",
    "no-fast-math",
    "no-finite-math-only",
    // GCC merges identical read-only variables and still registers each with
    // AddressSanitizer, which rustc's runtime reports as an ODR violation;
    // cc-rs turns the merge off when it adds `-fsanitize=address`.
    "no-ipa-icf-variables",
    "no-lto",
    "no-math-errno",
    "no-omit-frame-pointer",
    "no-plt",
    "no-reciprocal-math",
    "no-rtti",
    "no-sanitize",
    "no-semantic-interposition",
    "no-stack-protector",
    "no-strict-aliasing",
    "no-tree-vectorize",
    "no-unroll-loops",
    "no-unwind-tables",
    "omit-frame-pointer",
    "pic",
    "pie",
    "reciprocal-math",
    "rtti",
    // cc-rs adds `-fsanitize=address` when Cargo builds Rust with
    // `-Zsanitizer=address`. Sanitizer names are not paths, and the
    // ignorelists Clang reads by default come from its own resource
    // directory and are listed in the dependency file. Options that name
    // files, such as `-fsanitize-ignorelist=`, have names of their own and
    // stay unmodeled.
    "sanitize",
    "sanitize-undefined-strip-path-components",
    "short-enums",
    "signed-char",
    "stack-clash-protection",
    "stack-protector",
    "stack-protector-all",
    "stack-protector-strong",
    "strict-aliasing",
    "tls-model",
    "tree-vectorize",
    "unroll-loops",
    "unsigned-char",
    "unwind-tables",
    "visibility",
    "visibility-inlines-hidden",
    "wrapv",
];

const SUPPORTED_M_FLAGS: &[&str] = &[
    "32",
    "64",
    "adx",
    "aes",
    "arch",
    "arm",
    "avx",
    "avx2",
    "avx512bf16",
    "avx512bitalg",
    "avx512bw",
    "avx512cd",
    "avx512dq",
    "avx512f",
    "avx512fp16",
    "avx512ifma",
    "avx512vbmi",
    "avx512vbmi2",
    "avx512vl",
    "avx512vnni",
    "avx512vpopcntdq",
    "avxvnni",
    "bmi",
    "bmi2",
    "cpu",
    "crc",
    "crypto",
    "dotprod",
    "f16c",
    "float-abi",
    "fma",
    "fpu",
    "gfni",
    "iphoneos-version-min",
    "lse",
    "lzcnt",
    "macosx-version-min",
    "movbe",
    "no-avx",
    "no-avx2",
    "no-avx512f",
    "no-omit-leaf-frame-pointer",
    "no-outline-atomics",
    "no-red-zone",
    "no-sse",
    "no-sse2",
    "omit-leaf-frame-pointer",
    "outline-atomics",
    "pclmul",
    "popcnt",
    "rdrnd",
    "rdseed",
    "red-zone",
    "sha",
    "sha512",
    "soft-float",
    "sse",
    "sse2",
    "sse3",
    "sse4.1",
    "sse4.2",
    "sse4a",
    "ssse3",
    "sve",
    "sve2",
    "thumb",
    "tune",
    "vaes",
    "vpclmulqdq",
    "xsave",
    "xsavec",
    "xsaveopt",
    "xsaves",
];

const SUPPORTED_O_FLAGS: &[&str] = &[
    "-O", "-O0", "-O1", "-O2", "-O3", "-Ofast", "-Og", "-Os", "-Oz",
];

const SUPPORTED_G_FLAGS: &[&str] = &[
    "-g",
    "-g0",
    "-g1",
    "-g2",
    "-g3",
    "-gdwarf-2",
    "-gdwarf-3",
    "-gdwarf-4",
    "-gdwarf-5",
    "-gfull",
    "-ggdb",
    "-ggdb0",
    "-ggdb1",
    "-ggdb2",
    "-ggdb3",
];

const SUPPORTED_BARE_FLAGS: &[&str] = &[
    "-P", // Suppress preprocessor line markers; keyed even without -E.
    "-ansi",
    "-nostdinc",
    "-nostdinc++",
    "-pedantic",
    "-pedantic-errors",
    "-pipe",
    "-pthread",
    // openh264-sys2 passes this as one argument. GCC accepts it as
    // -u with an attached symbol, which has no effect on a compile-only job.
    "-undefined dynamic_lookup",
    "-w",
];

const SEPARATE_PATH_FLAGS: &[&str] = &[
    "-idirafter",
    "-imacros",
    "-include",
    "-iquote",
    "-isysroot",
    "-isystem",
];

const TOOL_PASSTHROUGH_FLAGS: &[&str] = &["-Xassembler", "-Xclang", "-Xlinker", "-Xpreprocessor"];

/// Assembler options whose effects are completely described by their text.
///
/// Other assembler options can name files that dependency discovery does not
/// report, so they remain conservative passthrough bypasses.
const SUPPORTED_ASSEMBLER_OPTIONS: &[&str] = &["--noexecstack"];

const COMPILER_QUERY_FLAGS: &[&str] = &[
    "--help",
    "--version",
    "-###",
    // The `cc` crate probes with `-?` to tell an MSVC-style driver from a
    // gcc-style one; neither answer is a compilation.
    "-?",
    "-dumpmachine",
    "-dumpversion",
    "-v",
];

/// Flags that rewrite a path prefix in the compiler's own output.
///
/// The left side is a real path and normalizes like any other; the right side
/// is the text it is replaced with and enters the key verbatim.
const PREFIX_MAP_FLAGS: &[&str] = &[
    "-fdebug-prefix-map",
    "-ffile-prefix-map",
    "-fmacro-prefix-map",
];

impl CcBypassReason {
    /// A stable, low-cardinality name for this reason.
    ///
    /// Many variants carry a path or a flag, so `Display` text cannot be
    /// aggregated; statistics group by this instead.
    pub fn kind(&self) -> &'static str {
        self.into()
    }

    /// A concrete change that can make this invocation cacheable, when one is
    /// available.
    ///
    /// Expected compiler probes and failures that require adapter support
    /// return `None`; callers can still explain those from
    /// [`CcBypassReason::kind`].
    pub fn remediation(&self) -> Option<&'static str> {
        match self {
            Self::UnsupportedEnvironment(_) => Some(
                "Unset the reported environment variable for this build so the compiler invocation describes all of its inputs. A header search variable such as CPATH only needs its directories listed without `..`.",
            ),
            Self::LocalCpuTarget(_) => Some(
                "Replace the reported local-CPU option with an explicit architecture or CPU name.",
            ),
            Self::EmbeddedTimestampMacro(_) => Some(
                "Remove the reported timestamp macro, or keep this compilation uncached if its changing value is intentional.",
            ),
            Self::SearchPathModifiedDuringCompilation(_) => Some(
                "Generate headers before compilation instead of changing an include directory while the compiler is running.",
            ),
            Self::SysrootRelativeDirectory(_) => Some(
                "Name the include directory by its full path instead of relative to the sysroot.",
            ),
            Self::UnknownFlag(_) | Self::ToolPassthrough(_) => Some(
                "Upgrade mbx or report the unmodeled compiler option. If you control the build script, removing the option can also make the compilation cacheable.",
            ),
            Self::UnmappedAbsolutePath(_) => Some(
                "Move the input under a mapped project or system root, or keep this compilation uncached.",
            ),
            _ => None,
        }
    }
}

/// Reason a C or C++ invocation cannot safely use the action cache.
///
/// A bypass is an expected conservative outcome, not a compiler error. Match on
/// [`CcBypassReason::kind`] for aggregation rather than on the variants.
#[derive(Debug, Clone, PartialEq, Eq, Error, strum::IntoStaticStr)]
#[strum(serialize_all = "kebab-case")]
#[non_exhaustive]
pub enum CcBypassReason {
    /// An argument cannot be represented in the canonical UTF-8 key.
    #[error("compiler argument {index} is not valid UTF-8")]
    NonUtf8Argument {
        /// Zero-based index in the argument slice.
        index: usize,
    },
    /// The driver was handed an argument file.
    #[error("compiler response file is not modeled by the cache adapter: {0}")]
    ResponseFile(String),
    /// A compiler flag is not modeled by this adapter version.
    #[error("compiler flag is not modeled by the cache adapter: {0}")]
    UnknownFlag(String),
    /// A recognized flag was given without its value.
    #[error("compiler flag {0} is missing its value")]
    MissingValue(String),
    /// The invocation asks the driver about itself rather than compiling.
    #[error("compiler invocation queries the driver instead of compiling")]
    CompilerQuery,
    /// The invocation is not a single-object compile.
    #[error("compiler invocation does not compile with -c")]
    NotACompile,
    /// The invocation emits preprocessed source or assembly.
    #[error("compiler invocation emits a non-object output: {0}")]
    NonObjectOutput(String),
    /// The source arrives on standard input and cannot be rediscovered.
    #[error("compiler invocation reads its source from standard input")]
    StandardInput,
    /// No source file was given.
    #[error("compiler invocation names no source file")]
    MissingInput,
    /// More than one source file was given.
    #[error("compiler invocation names more than one source file")]
    MultipleInputs,
    /// No `-o` was given, so the object name follows driver defaults.
    #[error("compiler invocation names no output file")]
    MissingOutput,
    /// The source language is outside the modeled set.
    #[error("compiler input language is not modeled by the cache adapter: {0}")]
    UnsupportedLanguage(String),
    /// The caller asked for its own dependency output.
    #[error("compiler invocation requests its own dependency output: {0}")]
    CallerDependencyFlags(String),
    /// Precompiled headers are not byte-hermetic key material.
    #[error("precompiled headers are not modeled by the cache adapter: {0}")]
    PrecompiledHeader(String),
    /// Coverage instrumentation writes outputs beside the object.
    #[error("coverage instrumentation is not modeled by the cache adapter: {0}")]
    CoverageInstrumentation(String),
    /// Split debug info writes a `.dwo` beside the object.
    #[error("split debug output is not modeled by the cache adapter: {0}")]
    SplitDebugOutput(String),
    /// Temporary files are preserved beside the object.
    #[error("preserved temporaries are not modeled by the cache adapter: {0}")]
    SaveTemps(String),
    /// An option is smuggled to a sub-tool the adapter cannot model.
    #[error("compiler flag forwards options to another tool: {0}")]
    ToolPassthrough(String),
    /// A compiler plugin makes the output depend on unmodeled code.
    #[error("compiler plugins are not modeled by the cache adapter: {0}")]
    Plugin(String),
    /// An include search directory gained or lost a header while the compiler
    /// ran, so the manifest recorded after it is not what the compilation saw.
    #[error("include search directory changed during the compilation: {0}")]
    SearchPathModifiedDuringCompilation(PathBuf),
    /// An include directory starts with `=` or `$SYSROOT`, which the driver
    /// replaces with a sysroot the adapter does not work out.
    #[error("include directory is relative to the sysroot: {0}")]
    SysrootRelativeDirectory(PathBuf),

    /// The object kept a path the key normalized away.
    ///
    /// Remapping covers what the compiler records itself; a path the source
    /// keeps as a string survives it, and publishing such an object would
    /// share this checkout's directory under a key that says it does not
    /// matter.
    #[error("compilation output records a path its key normalized away: {0}")]
    UnportableOutput(PathBuf),
    /// The caller chose not to store objects bound to this checkout's paths.
    #[error("storing path-specific C objects is disabled by MBX_CC_STORE_PATH_SPECIFIC")]
    PathSpecificStorageDisabled,
    /// The object depends on the machine's own CPU rather than on named inputs.
    #[error("compiler flag tunes for the local CPU: {0}")]
    LocalCpuTarget(String),
    /// The driver is not a gcc-style or clang-style compiler.
    #[error("compiler driver is not modeled by the cache adapter: {0}")]
    UnsupportedCompilerDriver(String),
    /// The identity probe could not be run or parsed.
    #[error("could not establish compiler identity: {0}")]
    CompilerIdentityUnavailable(String),
    /// An environment variable outside the modeled set is set.
    #[error("environment variable {0} changes the compilation in an unmodeled way")]
    UnsupportedEnvironment(String),
    /// The shim could not be told which real compiler to run.
    #[error("no real compiler was pinned for the cc shim")]
    RealCompilerUnpinned,
    /// A read file expands a timestamp macro, so the object is not a function
    /// of its inputs.
    #[error("input expands a timestamp macro: {0}")]
    EmbeddedTimestampMacro(PathBuf),
    /// Assembly, in its own source or inline in C or C++, names an input that
    /// compiler dependency output does not report.
    #[error("an assembler directive reads a file the compiler does not report, in {0}")]
    AssemblerInputDirective(PathBuf),
    /// The injected depfile could not be parsed exactly.
    #[error("could not model the compiler depfile: {0}")]
    MalformedDepfile(String),
    /// The injected depfile could not be read.
    #[error("could not read the compiler depfile {path}: {message}")]
    DepfileRead {
        /// Depfile that could not be read.
        path: PathBuf,
        /// Underlying error text.
        message: String,
    },
    /// The action exceeds an input, byte, or manifest bound.
    #[error("compilation reads more inputs than the cache adapter models")]
    TooManyInputs,
    /// An absolute path lies outside every mapped and system root.
    #[error("path is outside every modeled root: {0}")]
    UnmappedAbsolutePath(PathBuf),
    /// A path cannot be represented in the canonical UTF-8 key.
    #[error("path is not valid UTF-8: {0}")]
    NonUtf8Path(PathBuf),
    /// The compiler working directory is not absolute.
    #[error("compiler working directory is not absolute: {0}")]
    RelativeWorkingDirectory(PathBuf),
    /// A configured path mapping root is not absolute.
    #[error("path mapping root is not absolute: {0}")]
    RelativePathMapping(PathBuf),
    /// A configured placeholder is empty, duplicated, or not a bare name.
    #[error("invalid path mapping placeholder: {0}")]
    InvalidPathPlaceholder(String),
    /// A required input never appeared among the discovered inputs.
    #[error("required input is missing from the discovered inputs: {0}")]
    MissingRequiredInput(String),
    /// An input digest is malformed.
    #[error("invalid digest for input: {0}")]
    InvalidInputDigest(String),
    /// One normalized path carries two different digests.
    #[error("conflicting digests for input: {0}")]
    ConflictingInput(String),
    /// An input could not be read.
    #[error("could not read input {path}: {message}")]
    InputRead {
        /// Input that could not be read.
        path: PathBuf,
        /// Underlying error text.
        message: String,
    },
    /// An input changed between discovery and publication.
    #[error("input changed during the compilation: {0}")]
    InputChanged(PathBuf),
    /// An input was written while the compiler ran.
    #[error("input was modified during the compilation: {0}")]
    InputModifiedDuringCompilation(PathBuf),
    /// Discovery and the action disagree about the working directory.
    #[error("discovered inputs use a different working directory")]
    DiscoveryWorkingDirectory,
    /// A prediction uses a schema this adapter version does not model.
    #[error("action prediction is not modeled by this adapter version")]
    UnsupportedPrediction,
    /// A predicted input name cannot be resolved back to a host path.
    #[error("invalid predicted input: {0}")]
    InvalidPredictedInput(String),
    /// Canonical serialization failed.
    #[error("could not serialize the action descriptor: {0}")]
    Serialization(String),
}

impl From<PathNormalizationError> for CcBypassReason {
    fn from(reason: PathNormalizationError) -> Self {
        match reason {
            PathNormalizationError::UnmappedAbsolutePath(path) => Self::UnmappedAbsolutePath(path),
            PathNormalizationError::NonUtf8Path(path) => Self::NonUtf8Path(path),
        }
    }
}

/// Source language a driver invocation compiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcLanguage {
    /// C, driven through `CC`.
    C,
    /// C++, driven through `CXX`.
    Cxx,
}

impl CcLanguage {
    /// Shim file stem that selects this language.
    ///
    /// Neither stem ends in `-cc` or `-gcc`. Build tooling reads those
    /// suffixes off `CC` as a cross-compiler prefix -- the `autotools` crate
    /// strips one and hands the remainder to `configure` as `--host` -- so a
    /// shim named `mbx-cc` made an absolute shim path look like a machine
    /// triple.
    pub fn shim_stem(self) -> &'static str {
        match self {
            Self::C => "mbx-c",
            Self::Cxx => "mbx-cxx",
        }
    }

    /// Default driver name to fall back to when no real compiler is pinned.
    pub fn default_driver(self) -> &'static str {
        if cfg!(windows) {
            return "cl.exe";
        }
        match self {
            Self::C => "cc",
            Self::Cxx => "c++",
        }
    }
}

/// Compiler family, which decides how the identity is assembled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcCompilerFamily {
    /// GCC, which compiles objects through an external assembler.
    Gcc,
    /// Upstream LLVM clang.
    Clang,
    /// Apple's clang distribution.
    AppleClang,
    /// Microsoft's `cl.exe` driver.
    #[cfg(windows)]
    Msvc,
}

/// Source preprocessed to ask `cl.exe` who it is.
///
/// The macros survive unexpanded in any compiler that does not define them, so
/// the answer does not depend on banner wording or the console locale.
pub const MSVC_IDENTITY_SOURCE: &str = "mbx_msc_ver _MSC_VER\nmbx_msc_full_ver _MSC_FULL_VER\nmbx_msc_build _MSC_BUILD\nmbx_clang __clang__\nmbx_x64 _M_X64\nmbx_x86 _M_IX86\nmbx_arm64 _M_ARM64\nmbx_arm64ec _M_ARM64EC\nmbx_arm _M_ARM\n";

/// Leading text of an identity built by [`msvc_identity`].
pub const MSVC_IDENTITY_PREFIX: &str = "mbx-msvc-identity";

/// Build the identity text for `cl.exe` from its preprocessed
/// [`MSVC_IDENTITY_SOURCE`], or `None` when the compiler is not MSVC.
///
/// `clang-cl` defines `_MSC_VER` too, so `__clang__` rejects it: it is a
/// different compiler with its own version line.
pub fn msvc_identity(preprocessed: &str) -> Option<String> {
    let value = |name: &str| {
        preprocessed.lines().find_map(|line| {
            let (key, rest) = line.trim().split_once(' ')?;
            (key == name).then(|| rest.trim().to_string())
        })
    };
    let defined = |text: &str, macro_name: &str| {
        !text.is_empty() && text != macro_name && text.bytes().all(|b| b.is_ascii_digit())
    };
    let ver = value("mbx_msc_ver").filter(|v| defined(v, "_MSC_VER"))?;
    let full = value("mbx_msc_full_ver").filter(|v| defined(v, "_MSC_FULL_VER"))?;
    let build = value("mbx_msc_build")
        .filter(|v| defined(v, "_MSC_BUILD"))
        .unwrap_or_default();
    if value("mbx_clang").is_some_and(|v| v != "__clang__") {
        return None;
    }
    // The version macros match across the x86, x64 and ARM64 toolset binaries,
    // so the architecture the compiler targets has to be keyed separately.
    let architecture = [
        ("mbx_x64", "_M_X64"),
        ("mbx_x86", "_M_IX86"),
        ("mbx_arm64", "_M_ARM64"),
        ("mbx_arm64ec", "_M_ARM64EC"),
        ("mbx_arm", "_M_ARM"),
    ]
    .iter()
    .filter(|(key, macro_name)| value(key).is_some_and(|v| v != *macro_name))
    .map(|(_, macro_name)| *macro_name)
    .collect::<Vec<_>>()
    .join(",");
    Some(format!(
        "{MSVC_IDENTITY_PREFIX} _MSC_VER={ver} _MSC_FULL_VER={full} _MSC_BUILD={build} ARCH={architecture}\n"
    ))
}

impl CcCompilerFamily {
    /// Stable name recorded in the action key.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gcc => "gcc",
            Self::Clang => "clang",
            Self::AppleClang => "apple-clang",
            #[cfg(windows)]
            Self::Msvc => "msvc",
        }
    }

    /// Whether objects are produced through a separate assembler binary whose
    /// version therefore belongs in the identity.
    pub fn uses_external_assembler(self) -> bool {
        matches!(self, Self::Gcc)
    }

    /// Whether this is Microsoft's `cl.exe` driver.
    pub fn is_msvc(self) -> bool {
        #[cfg(windows)]
        {
            matches!(self, Self::Msvc)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Classify a driver from its verbose probe output.
    pub fn classify(probe: &str) -> Result<Self, CcBypassReason> {
        #[cfg(windows)]
        if probe.starts_with(MSVC_IDENTITY_PREFIX) {
            return Ok(Self::Msvc);
        }
        if probe.contains("Apple clang version") {
            Ok(Self::AppleClang)
        } else if probe.contains("clang version") {
            Ok(Self::Clang)
        } else if probe.contains("gcc version") {
            Ok(Self::Gcc)
        } else {
            Err(CcBypassReason::UnsupportedCompilerDriver(
                probe.lines().next().unwrap_or_default().into(),
            ))
        }
    }
}

/// Compiler properties that distinguish incompatible objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcCompilerIdentity {
    /// Driver family.
    pub family: CcCompilerFamily,
    /// Complete verbose probe output, verbatim.
    pub version_text: String,
    /// Target triple the driver reports.
    pub target: String,
    /// Resolved assembler and its version, for families that use one.
    ///
    /// GCC assembles through binutils, whose version changes object bytes
    /// without changing anything `gcc -v` prints. Clang assembles internally,
    /// so this is empty there.
    pub assembler: String,
}

/// One file input paired with the digest used in the action key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcActionInput {
    /// Absolute host path used to read and verify the input, or an
    /// include-manifest pseudo-path.
    pub path: PathBuf,
    /// Digest of the input contents, or of the directory's name manifest.
    pub digest: CacheDigest,
}

/// External information needed to construct a canonical cc action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcActionContext {
    /// Identity of the compiler that produces the object.
    pub compiler: CcCompilerIdentity,
    /// Absolute directory in which the compiler runs.
    pub working_dir: PathBuf,
    /// Host roots replaced with stable placeholders in the key.
    pub path_mappings: Vec<PathMapping>,
    /// Environment inputs and their observed values.
    pub environment: BTreeMap<String, Option<String>>,
    /// Complete set of direct and discovered file inputs.
    pub inputs: Vec<CcActionInput>,
    /// Whether a header reads the include search order, when a prediction
    /// already recorded it; `None` makes the key scan the headers itself.
    pub search_order_dependent: Option<bool>,
    /// The include operands that answer was read with, sorted; `Some` exactly
    /// when `search_order_dependent` is `Some(false)`.
    pub search_order_operands: Option<Vec<String>>,
}

/// Canonical action descriptor and its content digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcAction {
    /// Digest of `bytes`, used as the action-cache key.
    pub digest: CacheDigest,
    /// Canonical serialized action descriptor.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct CcCompilerDescriptor {
    assembler: String,
    family: String,
    target: String,
    version_text: String,
}

#[derive(Debug, Serialize)]
struct CcInputDescriptor {
    digest: CacheDigest,
    path: String,
}

#[derive(Debug, Serialize)]
struct CcActionDescriptor {
    #[serde(skip_serializing_if = "Option::is_none")]
    path_binding: Option<CcPathBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bound_paths: Option<CcBoundPaths>,
    version: u8,
    kind: &'static str,
    adapter_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    assembly_input_model: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preprocessing: Option<PreprocessingContext>,
    /// The `-I` order was proven irrelevant and left out of `arguments`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    order_independent_includes: bool,
    compiler: CcCompilerDescriptor,
    arguments: Vec<String>,
    environment: BTreeMap<String, Option<String>>,
    /// The directories each set [`SEARCH_PATH_ENVIRONMENT`] variable names.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    search_path_environment: BTreeMap<String, Vec<SearchPathEntry>>,
    inputs: Vec<CcInputDescriptor>,
}

/// One directory a [`SEARCH_PATH_ENVIRONMENT`] variable names.
#[derive(Debug, Serialize)]
struct SearchPathEntry {
    /// Which directory it is, normalized like a `-I` operand.
    directory: String,
    /// How the variable spelled it, when that is not `directory` itself: the
    /// text as given, with a leading mapped root replaced by its placeholder.
    /// `include`, `./include` and `include/` are one directory and three
    /// different `__FILE__` strings.
    #[serde(skip_serializing_if = "Option::is_none")]
    spelling: Option<String>,
}

#[derive(Debug, Serialize)]
struct CcInvocationDescriptor {
    version: u8,
    kind: &'static str,
    adapter_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    assembly_input_model: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preprocessing: Option<PreprocessingContext>,
    compiler: CcCompilerDescriptor,
    arguments: Vec<String>,
    /// The directories each set [`SEARCH_PATH_ENVIRONMENT`] variable names.
    /// A prediction lists the directories whose names were read, so one
    /// recorded under another search path would name the wrong ones.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    search_path_environment: BTreeMap<String, Vec<SearchPathEntry>>,
    required_inputs: Vec<String>,
}

/// Preprocessor text embeds literal paths in line markers and macros. Keep
/// its invocation tied to those spellings instead of rewriting user output.
#[derive(Debug, Serialize)]
struct PreprocessingContext {
    working_dir: PathBuf,
    arguments: Vec<String>,
    roots: BTreeMap<String, PathBuf>,
}

/// Literal path spellings retained by an object, unlike portable debug paths.
///
/// This is the binding of an object whose retained roots are not known: every
/// root, the working directory and every argument as spelled.
#[derive(Debug, Serialize)]
struct CcPathBinding {
    working_dir: PathBuf,
    arguments: Vec<Argument>,
    roots: BTreeMap<String, PathBuf>,
}

/// The literal paths behind the roots an object is known to retain.
///
/// An object that keeps `__FILE__` of a registry source names Cargo's home and
/// nothing of the checkout that built it. Binding only the roots it names lets
/// every checkout with the same Cargo home share it, where [`CcPathBinding`]
/// ties it to one checkout and one target directory.
#[derive(Debug, Serialize)]
struct CcBoundPaths {
    /// Where each retained placeholder points. `None` is a placeholder this
    /// compilation has no root for, which no stored object can match.
    roots: BTreeMap<String, Option<PathBuf>>,
    /// The working directory as spelled, when it lies under a retained root.
    #[serde(skip_serializing_if = "Option::is_none")]
    working_dir: Option<PathBuf>,
    /// The arguments as spelled that name a path under a retained root, and
    /// every relative one: `src/a.c` and `./src/a.c` are different `__FILE__`
    /// strings, and neither depends on where the checkout is.
    arguments: Vec<Argument>,
}

/// How much of a compilation's literal path spelling its action is tied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcPathBindingScope<'a> {
    /// The output retained no mapped path, so equivalent checkouts share it.
    Portable,
    /// The output retained a path and nothing says under which root, so the
    /// action is tied to every root and to the command line as spelled.
    EveryRoot,
    /// The output retained paths under the roots with these placeholders only.
    Roots(&'a [String]),
}

/// Normalized input names from the last successful execution of one modeled
/// compile.
///
/// Version 1 wrote `inputs` and `search_order_operands` as plain paths.
/// Version 2 front-codes both on the wire (see
/// [`mbx_cache_core::prefix_coding`]), because a C file's header list repeats
/// the same few directories a hundred times and made these the largest records
/// in a task manifest. The two versions mean the same thing, so either
/// reads as [`PREDICTION_VERSION`], and a prediction re-recorded after a hit is
/// written in the compact form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcInputPrediction {
    /// The output retained literal paths and requires a path-specific action key.
    pub path_specific: bool,
    /// Placeholders of the mapped roots whose paths the output retained, when
    /// `path_specific`. `None` is a record that does not say, and binds the
    /// action to every root.
    pub bound_roots: Option<Vec<String>>,
    /// Prediction schema version.
    pub version: u8,
    /// Normalized input paths, including include-manifest entries.
    pub inputs: Vec<String>,
    /// Names of environment variables that entered the key.
    pub environment: Vec<String>,
    /// Compiler wall time from the successful invocation that produced this
    /// prediction. Zero means no timing hint was recorded.
    pub compiler_duration_ns: u64,
    /// Source file name associated with the timing hint.
    pub source_name: String,
    /// Whether any input reads the include search order (`#include_next`,
    /// `..` operands). Recorded when two or more `-I` directories exist, so
    /// later key builds need not reread the headers.
    pub search_order_dependent: Option<bool>,
    /// Digest of the file contents that answer was read from. The answer is
    /// used only while the files still hash to this.
    pub search_order_scanned: Option<String>,
    /// The sorted include operands looked up through the search path, recorded
    /// when `search_order_dependent` is `false`. A name that exists in two
    /// directories matters only if one of these asks for it.
    pub search_order_operands: Option<Vec<String>>,
    /// Digest of the file contents last found to hold no assembler directive
    /// that reads a file. `None` is a record from a release that did not look
    /// for one in C and C++, whose object may be missing an input. See
    /// [`CcInputPrediction::confirm_assembler_inputs`].
    pub assembler_scanned: Option<String>,
}

/// Current [`CcInputPrediction`] schema version.
pub const PREDICTION_VERSION: u8 = 2;
/// Version 1 predictions wrote their paths uncompressed.
const PLAIN_INPUTS_VERSION: u8 = 1;
/// Bound on a decoded input list, so a hostile chain of shared prefixes cannot
/// turn a small payload into an unreasonable allocation.
const MAX_DECODED_PREDICTION_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CcInputPredictionWire {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    path_specific: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_roots: Option<Vec<String>>,
    version: u8,
    inputs: Vec<String>,
    environment: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    compiler_duration_ns: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_order_dependent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_order_scanned: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    search_order_operands: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assembler_scanned: Option<String>,
}

impl Serialize for CcInputPrediction {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        CcInputPredictionWire {
            path_specific: self.path_specific,
            bound_roots: self.bound_roots.clone(),
            version: self.version,
            inputs: if self.version == PREDICTION_VERSION {
                mbx_cache_core::prefix_coding::compact_paths(&self.inputs)
            } else {
                self.inputs.clone()
            },
            environment: self.environment.clone(),
            compiler_duration_ns: self.compiler_duration_ns,
            source_name: self.source_name.clone(),
            search_order_dependent: self.search_order_dependent,
            search_order_scanned: self.search_order_scanned.clone(),
            search_order_operands: match &self.search_order_operands {
                Some(operands) if self.version == PREDICTION_VERSION => {
                    Some(mbx_cache_core::prefix_coding::compact_paths(operands))
                }
                operands => operands.clone(),
            },
            assembler_scanned: self.assembler_scanned.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CcInputPrediction {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = CcInputPredictionWire::deserialize(deserializer)?;
        let expand = |paths: &[String]| {
            mbx_cache_core::prefix_coding::expand_paths(paths, MAX_DECODED_PREDICTION_BYTES)
                .map_err(serde::de::Error::custom)
        };
        let (version, inputs, search_order_operands) = match wire.version {
            PLAIN_INPUTS_VERSION => (PREDICTION_VERSION, wire.inputs, wire.search_order_operands),
            PREDICTION_VERSION => (
                PREDICTION_VERSION,
                expand(&wire.inputs)?,
                wire.search_order_operands
                    .as_deref()
                    .map(expand)
                    .transpose()?,
            ),
            // A future schema is kept as it was written, for `discover` to
            // refuse.
            other => (other, wire.inputs, wire.search_order_operands),
        };
        Ok(Self {
            path_specific: wire.path_specific,
            bound_roots: wire.bound_roots,
            version,
            inputs,
            environment: wire.environment,
            compiler_duration_ns: wire.compiler_duration_ns,
            source_name: wire.source_name,
            search_order_dependent: wire.search_order_dependent,
            search_order_scanned: wire.search_order_scanned,
            search_order_operands,
            assembler_scanned: wire.assembler_scanned,
        })
    }
}

/// One digest over the contents of every file input, in a stable order.
fn scanned_contents(inputs: &[CcActionInput]) -> String {
    let mut digests = inputs
        .iter()
        .filter(|input| {
            !input
                .path
                .to_str()
                .is_some_and(|path| path.starts_with(INCLUDE_MANIFEST_PREFIX))
        })
        .map(|input| input.digest.hash.clone())
        .collect::<Vec<_>>();
    digests.sort();
    CacheDigest::blake3(digests.join("\n").as_bytes()).hash
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// One parsed and admitted argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
enum Argument {
    /// Keyed verbatim.
    Plain(String),
    /// Keyed with its path normalized.
    Path { flag: String, path: PathBuf },
    /// A prefix rewrite: the source path normalizes, the replacement does not.
    PrefixMap {
        flag: String,
        from: PathBuf,
        to: String,
    },
    /// The source file.
    Source(PathBuf),
}

/// A parsed, admitted C or C++ compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcInvocation {
    arguments: Vec<Argument>,
    source: PathBuf,
    output: PathBuf,
    include_dirs: Vec<PathBuf>,
    required_inputs: Vec<PathBuf>,
    language: CcLanguage,
    preprocessed_assembly: bool,
    /// Whether this compiles C or C++ whose inline assembly can read a file.
    inline_assembly: bool,
    preprocessing_arguments: Option<Vec<String>>,
    target_options: Vec<String>,
    sysroot: Option<PathBuf>,
    caller_depfile: Option<CallerDepfile>,
    /// Positions in the parsed command line of the dependency-list flags the
    /// caller passed, which the shim leaves out when it runs the driver.
    dependency_argument_indices: Vec<usize>,
}

/// A dependency list the caller asked the driver to write beside the object.
///
/// Build systems driving the compiler through a build script -- OpenSSL's
/// makefiles under `openssl-src`, CMake under many `-sys` crates -- ask for one
/// with `-MD` or `-MMD` so their own rebuild logic has something to read. The
/// flags do not change the object, so they are not key material, and the file
/// names paths on this machine, so it is never stored. The shim writes it
/// itself from the dependency list it already collects, whether the object
/// was compiled or restored.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallerDepfile {
    /// Where the list goes: `-MF`, or the object's path with a `.d` extension.
    pub path: PathBuf,
    /// The rule's targets, from `-MT` and `-MQ`, or the object as `-o` named it.
    pub targets: Vec<DepfileTarget>,
    /// Whether system headers are left out, as `-MMD` does.
    pub user_headers_only: bool,
    /// Whether every header also gets an empty rule of its own, as `-MP` does.
    pub phony_targets: bool,
}

/// One target of a caller's dependency rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepfileTarget {
    /// The target text as the caller gave it.
    pub name: String,
    /// Whether characters special to make are quoted on output, as `-MQ`
    /// asks; `-MT` writes the name literally.
    pub quoted: bool,
}

impl CcInvocation {
    /// The object's path made absolute against the compiler's working
    /// directory, for reading and storing it. `-o` is often relative --
    /// OpenSSL's makefiles name every object that way -- and a path handed to
    /// the cache agent has to mean the same file from the agent's own
    /// directory. Key material still normalizes the spelling as given.
    pub fn output_in(&self, working_dir: &Path) -> PathBuf {
        if self.output.is_absolute() {
            normalize_components(&self.output)
        } else {
            normalize_components(&working_dir.join(&self.output))
        }
    }

    /// The dependency list the caller asked for, if any.
    pub fn caller_depfile(&self) -> Option<&CallerDepfile> {
        self.caller_depfile.as_ref()
    }

    /// The command line to run the driver with: `arguments` as parsed, less
    /// the caller's dependency-list flags. The shim asks the driver for its
    /// own list, the driver honors only one `-MF`, and the caller's list is
    /// written by the shim afterwards.
    pub fn compiler_arguments(&self, arguments: &[OsString]) -> Vec<OsString> {
        arguments
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.dependency_argument_indices.contains(index))
            .map(|(_, argument)| argument.clone())
            .collect()
    }

    /// Parse a driver command line, admitting modeled single-source compiles
    /// and preprocessing to a named output.
    pub fn parse(arguments: &[OsString]) -> Result<Self, CcBypassReason> {
        Parser::new(arguments).parse()
    }

    /// Parse a command line using the syntax of `family`.
    pub fn parse_for(
        arguments: &[OsString],
        family: CcCompilerFamily,
    ) -> Result<Self, CcBypassReason> {
        if family.is_msvc() {
            MsvcParser::new(arguments).parse()
        } else {
            let mut parser = Parser::new(arguments);
            parser.family = family;
            parser.parse()
        }
    }

    /// Parse a command line using Microsoft `cl.exe` syntax.
    pub fn parse_msvc(arguments: &[OsString]) -> Result<Self, CcBypassReason> {
        MsvcParser::new(arguments).parse()
    }

    /// Refuse options a Clang configuration file adds to every compile when they
    /// make the object depend on something no key names, or write a file beside
    /// it, as the same options are refused on a command line.
    ///
    /// The text of the file is part of the key, so a flag this adapter does not
    /// model is let through here, and so are the linker options distributions
    /// put in these files.
    ///
    /// Every position is checked as the start of an option, because the value of
    /// a flag that is not modeled could otherwise pass for one that takes the
    /// next option as its own value. A value that spells a refused option is
    /// refused with it, which costs only the caching.
    pub fn check_configuration(options: &[String]) -> Result<(), CcBypassReason> {
        let options = options.iter().map(OsString::from).collect::<Vec<_>>();
        let mut parser = Parser::new(&options);
        let mut start = 0;
        while start < options.len() {
            parser.index = start;
            let option = parser.current()?.to_string();
            parser.index += 1;
            // The linker gets the option after this one, and nothing else does.
            start += if option == "-Xlinker" { 2 } else { 1 };
            if !option.starts_with('-') || option.starts_with("-Wl,") || option == "-Xlinker" {
                continue;
            }
            if let Err(
                reason @ (CcBypassReason::Plugin(_)
                | CcBypassReason::ToolPassthrough(_)
                | CcBypassReason::PrecompiledHeader(_)
                | CcBypassReason::CoverageInstrumentation(_)
                | CcBypassReason::SplitDebugOutput(_)
                | CcBypassReason::SaveTemps(_)
                | CcBypassReason::LocalCpuTarget(_)
                | CcBypassReason::EmbeddedTimestampMacro(_)),
            ) = parser.parse_flag(&option)
            {
                return Err(reason);
            }
        }
        match parser.assembler_input_definition {
            Some(definition) => Err(CcBypassReason::AssemblerInputDirective(definition)),
            None => Ok(()),
        }
    }

    /// Directories the options in a Clang configuration file have it search for
    /// headers, in order.
    ///
    /// Like [`Self::check_configuration`], this looks at each option by itself,
    /// so an option it does not know hides no directory named beside it.
    pub fn configuration_include_dirs(options: &[String]) -> Vec<PathBuf> {
        // `-iwithprefix` and the like name a directory only together with
        // another option, and Clang's own headers are elsewhere.
        const FLAGS: &[&str] = &[
            "--include-directory-after",
            "--include-directory",
            "-cxx-isystem",
            "-isystem-after",
            "-isystem",
            "-iquote",
            "-idirafter",
            "-I",
        ];
        let mut directories = Vec::new();
        let mut options = options.iter();
        while let Some(option) = options.next() {
            // The linker gets the option after this one.
            if option == "-Xlinker" {
                options.next();
                continue;
            }
            let Some(rest) = FLAGS.iter().find_map(|flag| option.strip_prefix(flag)) else {
                continue;
            };
            let directory = if rest.is_empty() {
                options.next().map(String::as_str)
            } else if option.starts_with("--") {
                rest.strip_prefix('=')
            } else {
                Some(rest)
            };
            // `-I-` is an option of its own, which Clang refuses.
            directories.extend(
                directory
                    .filter(|directory| !directory.is_empty() && *directory != "-")
                    .map(PathBuf::from),
            );
        }
        directories
    }

    /// Source file this invocation compiles.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// Whether this invocation writes named preprocessor text.
    pub fn is_preprocessing(&self) -> bool {
        self.preprocessing_arguments.is_some()
    }

    /// The options that decide the target this compiles for, in order and
    /// spelled for the driver.
    ///
    /// Options besides the one that names the target can change it, such as
    /// `-arch`, so every machine option is among them. Empty for `cl.exe`.
    pub fn target_options(&self) -> &[String] {
        &self.target_options
    }

    /// Output file this invocation produces.
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Include search directories named on the command line, in order.
    pub fn include_dirs(&self) -> &[PathBuf] {
        &self.include_dirs
    }

    /// An include directory the driver looks for beneath the sysroot, if any.
    ///
    /// Which headers it holds is unknown, so a result cannot be stored or
    /// restored. GCC and Clang replace a leading `=`, and GCC `$SYSROOT`, in
    /// `-I`, `-isystem`, `-iquote`, and `-idirafter`, but not alike: for
    /// `=dir` Clang inserts a separator and GCC does not, and Clang before 19
    /// does it for `-I` alone. Clang replaces `=` in `CPATH` too, which GCC
    /// takes literally, and neither does it in the variables for one language.
    /// The sysroot itself can come from `-isysroot`, `--sysroot`, a Clang
    /// configuration file, the compiler's own build, or, for Apple targets,
    /// `SDKROOT`, which there wins over `--sysroot`.
    pub fn sysroot_relative_dir(
        &self,
        family: CcCompilerFamily,
        environment: &BTreeMap<String, Option<String>>,
    ) -> Option<PathBuf> {
        let starts_with = |directory: &Path, prefix: &[u8]| {
            directory.as_os_str().as_encoded_bytes().starts_with(prefix)
        };
        let mut named = self.include_dirs.iter();
        match family {
            CcCompilerFamily::Gcc => named
                .find(|directory| {
                    starts_with(directory, b"=") || starts_with(directory, b"$SYSROOT")
                })
                .cloned(),
            CcCompilerFamily::Clang | CcCompilerFamily::AppleClang => {
                let listed = environment.get("CPATH").and_then(Option::as_deref);
                named
                    .cloned()
                    .chain(std::env::split_paths(listed.unwrap_or_default()))
                    .find(|directory| starts_with(directory, b"="))
            }
            // Takes every directory literally, and reads no `CPATH`.
            #[cfg(windows)]
            CcCompilerFamily::Msvc => None,
        }
    }

    /// Files that must appear among the discovered inputs.
    pub fn required_inputs(&self) -> &[PathBuf] {
        &self.required_inputs
    }

    /// Language the driver compiles.
    pub fn language(&self) -> CcLanguage {
        self.language
    }

    /// Reject assembler-time file directives that the preprocessor's
    /// dependency list cannot report.
    ///
    /// Every input is scanned as text, headers included, because any of them
    /// can supply the assembly. In preprocessed assembly any mention of a
    /// directive counts. In C and C++ a mention that can only be ordinary code,
    /// such as a call to a method named `include`, does not. A directive whose
    /// name is put together from pieces (`"." "incbin"`) is not seen.
    ///
    /// The contents read here must be the ones `discovered` was digested from:
    /// a pass is recorded against those digests, so it may not come from a
    /// file that was swapped in between.
    pub fn validate_discovered_inputs(
        &self,
        discovered: &CcDiscoveredInputs,
    ) -> Result<(), CcBypassReason> {
        let search: depfile::DirectiveSearch = if self.preprocessed_assembly {
            depfile::mentions_assembler_input
        } else if self.inline_assembly {
            depfile::names_assembler_input
        } else {
            return Ok(());
        };
        for input in discovered.files() {
            let searched =
                depfile::digest_without_directive(&input.path, search).map_err(|error| {
                    CcBypassReason::InputRead {
                        path: input.path.clone(),
                        message: error.to_string(),
                    }
                })?;
            let Some(digest) = searched else {
                return Err(CcBypassReason::AssemblerInputDirective(input.path.clone()));
            };
            if digest != input.digest {
                return Err(CcBypassReason::InputChanged(input.path.clone()));
            }
        }
        Ok(())
    }

    /// Sysroot named on the command line, if any.
    pub fn sysroot(&self) -> Option<&Path> {
        self.sysroot.as_deref()
    }

    /// Short label used for timing statistics.
    pub fn source_name(&self) -> String {
        self.source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Arguments to append so the driver writes a dependency list beside the
    /// object.
    ///
    /// `-MD` rather than `-MMD`: system headers are exactly the inputs most
    /// likely to change without any other key component noticing, because the
    /// compiler identity does not cover the C library or the platform SDK.
    pub fn dependency_arguments(&self, depfile: &Path) -> Vec<OsString> {
        vec!["-MD".into(), "-MF".into(), depfile.into()]
    }

    /// Arguments to append so a driver from `family` writes its dependency
    /// list beside the object.
    pub fn dependency_arguments_for(
        &self,
        depfile: &Path,
        family: CcCompilerFamily,
    ) -> Vec<OsString> {
        if family.is_msvc() {
            vec!["/sourceDependencies".into(), depfile.into()]
        } else {
            self.dependency_arguments(depfile)
        }
    }

    /// Arguments to append so `cl.exe` writes `/sourceDependencies` JSON.
    pub fn msvc_dependency_arguments(&self, depfile: &Path) -> Vec<OsString> {
        vec!["/sourceDependencies".into(), depfile.into()]
    }

    /// Digest of the pre-input fingerprint, used to look up a prediction.
    pub fn invocation_digest(
        &self,
        context: &CcActionContext,
    ) -> Result<CacheDigest, CcBypassReason> {
        let builder = ActionBuilder::new(self, context.clone());
        // A prediction only names inputs to look at; the action key built from
        // them is what decides a hit. So its identity can ignore the order of
        // `-I` directories, which some generators emit differently every run.
        let descriptor = builder.invocation_descriptor(true)?;
        let bytes = canonical_json(&descriptor)
            .map_err(|error| CcBypassReason::Serialization(error.to_string()))?;
        Ok(CacheDigest::blake3(&bytes))
    }

    /// Build the canonical action for this invocation and its discovered
    /// inputs.
    pub fn action(&self, context: CcActionContext) -> Result<CcAction, CcBypassReason> {
        self.action_with_path_binding(context, false)
    }

    /// Build an action tied to literal path spellings when the output retained them.
    /// Portable actions keep their existing keys.
    pub fn action_with_path_binding(
        &self,
        context: CcActionContext,
        path_specific: bool,
    ) -> Result<CcAction, CcBypassReason> {
        self.action_bound_to(
            context,
            if path_specific {
                CcPathBindingScope::EveryRoot
            } else {
                CcPathBindingScope::Portable
            },
        )
    }

    /// Build an action tied to as much of the literal path spelling as the
    /// output is known to retain. Portable actions keep their existing keys,
    /// and so do actions tied to every root.
    pub fn action_bound_to(
        &self,
        context: CcActionContext,
        scope: CcPathBindingScope<'_>,
    ) -> Result<CcAction, CcBypassReason> {
        ActionBuilder::new(self, context).build(scope)
    }

    /// Record the normalized inputs of a successful compile so the next cold
    /// invocation can rebuild the same key before compiling.
    ///
    /// The record says these inputs passed
    /// [`CcInvocation::validate_discovered_inputs`], so they must have.
    pub fn prediction(
        &self,
        context: &CcActionContext,
        compiler_duration_ns: u64,
    ) -> Result<CcInputPrediction, CcBypassReason> {
        let builder = ActionBuilder::new(self, context.clone());
        let mut inputs = context
            .inputs
            .iter()
            .map(|input| builder.normalize_input_path(&input.path))
            .collect::<Result<Vec<_>, _>>()?;
        inputs.sort();
        inputs.dedup();
        let scan = builder.search_order_scan();
        Ok(CcInputPrediction {
            path_specific: false,
            bound_roots: None,
            version: PREDICTION_VERSION,
            inputs,
            environment: context.environment.keys().cloned().collect(),
            compiler_duration_ns,
            source_name: self.source_name(),
            search_order_dependent: scan.as_ref().map(|scan| scan.dependent),
            search_order_scanned: scan.as_ref().map(|_| scanned_contents(&context.inputs)),
            search_order_operands: scan
                .filter(|scan| !scan.dependent)
                .map(|scan| scan.operands.into_iter().collect()),
            assembler_scanned: Some(scanned_contents(&context.inputs)),
        })
    }
}

impl CcInputPrediction {
    /// Give `context` the search-order answer this prediction read, so the
    /// action built from it next does not scan every header again for the
    /// same answer. Only for a prediction just made from `context`: its
    /// answer describes the contents of exactly those inputs.
    pub fn lend_search_order_to(&self, context: &mut CcActionContext) {
        context.search_order_dependent = self.search_order_dependent;
        context.search_order_operands = self.search_order_operands.clone();
    }

    /// Refuse inputs whose assembly reads a file the compiler does not report.
    ///
    /// An object published without this check is keyed as if that file did not
    /// exist, so it would be reused after the file changed. Releases that
    /// checked only assembly sources left such objects behind, and an edit can
    /// bring a tree back to contents one of them was made from. The inputs are
    /// therefore read again unless this record says these same contents
    /// passed, and the record is updated so the next build reads nothing.
    pub fn confirm_assembler_inputs(
        &mut self,
        invocation: &CcInvocation,
        discovered: &CcDiscoveredInputs,
    ) -> Result<(), CcBypassReason> {
        let contents = scanned_contents(&discovered.inputs);
        if self.assembler_scanned.as_ref() != Some(&contents) {
            invocation.validate_discovered_inputs(discovered)?;
            self.assembler_scanned = Some(contents);
        }
        Ok(())
    }

    /// What the action of this compilation is tied to.
    pub fn path_binding(&self) -> CcPathBindingScope<'_> {
        match (&self.bound_roots, self.path_specific) {
            (_, false) => CcPathBindingScope::Portable,
            (Some(roots), true) => CcPathBindingScope::Roots(roots),
            (None, true) => CcPathBindingScope::EveryRoot,
        }
    }

    /// Rehash the predicted paths and recompute include manifests. The caller
    /// still recomputes the full action digest, so changed inputs are misses.
    pub fn discover(
        &self,
        working_dir: &Path,
        path_mappings: &[PathMapping],
        digests: &dyn FileDigestCache,
    ) -> Result<CcDiscoveredInputs, CcBypassReason> {
        if self.version != PREDICTION_VERSION {
            return Err(CcBypassReason::UnsupportedPrediction);
        }
        if self.inputs.len() > MAX_PREDICTED_INPUTS || self.environment.len() > 4 * 1024 {
            return Err(CcBypassReason::UnsupportedPrediction);
        }
        let mappings = PathMapping::ordered(path_mappings);
        let mut files = BTreeSet::new();
        let mut directories = BTreeSet::new();
        for entry in &self.inputs {
            match entry.strip_prefix(INCLUDE_MANIFEST_PREFIX) {
                Some(directory) => {
                    directories.insert(denormalize_path(directory, &mappings)?);
                }
                None => {
                    files.insert(denormalize_path(entry, &mappings)?);
                }
            }
        }
        let mut discovered = CcDiscoveredInputs::collect(working_dir, files, directories, digests)?;
        // The answer describes the contents it scanned: a header edited since
        // then may read the order now, so it is scanned again.
        let current = self.search_order_scanned.as_deref()
            == Some(scanned_contents(&discovered.inputs).as_str());
        discovered.search_order_dependent = self.search_order_dependent.filter(|_| current);
        discovered.search_order_operands = self
            .search_order_operands
            .clone()
            .filter(|_| current && self.search_order_dependent == Some(false));
        Ok(discovered)
    }
}

/// Resolve a normalized key path back to a host path.
///
/// Placeholder entries expand through their mapping; a verbatim entry is
/// accepted only when it still lies beneath an admitted system root, so a
/// prediction cannot name an arbitrary absolute path.
fn denormalize_path(value: &str, mappings: &[PathMapping]) -> Result<PathBuf, CcBypassReason> {
    for mapping in mappings {
        let prefix = format!("${{{}}}", mapping.placeholder);
        let suffix = if value == prefix {
            ""
        } else if let Some(suffix) = value.strip_prefix(&format!("{prefix}/")) {
            suffix
        } else {
            continue;
        };
        if !mapping.root.is_absolute() || !safe_suffix(suffix) {
            return Err(CcBypassReason::InvalidPredictedInput(value.into()));
        }
        let mut path = normalize_components(&mapping.root);
        path.extend(suffix.split('/').filter(|component| !component.is_empty()));
        return Ok(path);
    }
    // A verbatim entry names a machine path rather than a placeholder. It is
    // admitted only beneath a system root, and only spelled literally: a
    // traversal component would let a prediction reach outside that root.
    let path = PathBuf::from(value);
    if path.is_absolute() && is_system_path(&path) && normalize_components(&path) == path {
        return Ok(path);
    }
    Err(CcBypassReason::InvalidPredictedInput(value.into()))
}

fn safe_suffix(suffix: &str) -> bool {
    suffix.is_empty()
        || !suffix.split('/').any(|component| {
            component.is_empty() || matches!(component, "." | "..") || component.contains('\\')
        })
}

/// Whether a path lies beneath a root whose location is a machine property.
pub fn is_system_path(path: &Path) -> bool {
    SYSTEM_ROOTS
        .iter()
        .any(|root| path.starts_with(Path::new(root)))
        || developer_roots().iter().any(|root| path.starts_with(root))
}

// Xcode may be renamed or installed outside /Applications. Match the active
// developer directory rather than assuming the application bundle's name.
// Keep both spellings because compiler depfiles may resolve SDK symlinks.
#[cfg(target_os = "macos")]
fn developer_roots() -> &'static [PathBuf] {
    static ROOTS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        let selected = std::env::var_os("DEVELOPER_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let output = std::process::Command::new("/usr/bin/xcode-select")
                    .arg("--print-path")
                    .output()
                    .ok()?;
                if !output.status.success() {
                    return None;
                }
                Some(PathBuf::from(
                    std::str::from_utf8(&output.stdout).ok()?.trim(),
                ))
            });
        selected.map(developer_directory_roots).unwrap_or_default()
    })
}

#[cfg(not(target_os = "macos"))]
fn developer_roots() -> &'static [PathBuf] {
    &[]
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn developer_directory_roots(mut root: PathBuf) -> Vec<PathBuf> {
    if !root.is_absolute() || root == Path::new("/") {
        return Vec::new();
    }
    // xcrun also accepts DEVELOPER_DIR pointing at the application bundle.
    if root.extension().is_some_and(|extension| extension == "app") {
        root = root.join("Contents/Developer");
    }
    root = normalize_components(&root);
    if root == Path::new("/") {
        return Vec::new();
    }
    let mut roots = vec![root.clone()];
    if let Ok(canonical) = std::fs::canonicalize(&root)
        && canonical != root
    {
        roots.push(canonical);
    }
    roots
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

/// Read the modeled environment, rejecting variables that change the compile in
/// a way the argv model cannot see.
pub fn environment_inputs<F>(
    lookup: F,
    sysroot: Option<&Path>,
) -> Result<BTreeMap<String, Option<String>>, CcBypassReason>
where
    F: Fn(&str) -> Option<String>,
{
    environment_inputs_for(lookup, sysroot, CcCompilerFamily::Clang)
}

/// Read the modeled environment for a particular compiler family.
pub fn environment_inputs_for<F>(
    lookup: F,
    sysroot: Option<&Path>,
    family: CcCompilerFamily,
) -> Result<BTreeMap<String, Option<String>>, CcBypassReason>
where
    F: Fn(&str) -> Option<String>,
{
    for name in BYPASS_ENVIRONMENT {
        if lookup(name).is_some() {
            return Err(CcBypassReason::UnsupportedEnvironment((*name).into()));
        }
    }
    let mut environment = BTreeMap::new();
    for name in KEYED_ENVIRONMENT {
        // An explicit `-isysroot` on the command line already pins the SDK, and
        // it is what the driver honors, so the variable stops being an input.
        if *name == "SDKROOT" && sysroot.is_some() {
            continue;
        }
        environment.insert((*name).to_string(), lookup(name));
    }
    // Recorded only when set, so a build that sets none keeps the key it had.
    for name in SEARCH_PATH_ENVIRONMENT {
        if let Some(value) = lookup(name) {
            modeled_search_path(name, &value)?;
            environment.insert((*name).to_string(), Some(value));
        }
    }
    if family.is_msvc() {
        // INCLUDE changes header resolution without appearing in argv. The
        // toolset and SDK versions make the otherwise machine-local paths
        // meaningful when action records move between hosts.
        for name in [
            "INCLUDE",
            "VCToolsVersion",
            "WindowsSDKVersion",
            "UCRTVersion",
        ] {
            environment.insert(name.into(), lookup(name));
        }
        // Recorded only when set, so a build without it keeps the key it had.
        if let Some(value) = lookup("EXTERNAL_INCLUDE") {
            environment.insert("EXTERNAL_INCLUDE".into(), Some(value));
        }
        for name in MSVC_BYPASS_ENVIRONMENT {
            if lookup(name).is_some() {
                return Err(CcBypassReason::UnsupportedEnvironment((*name).into()));
            }
        }
    }
    Ok(environment)
}

/// The directories a [`SEARCH_PATH_ENVIRONMENT`] value names, as the driver
/// splits it.
///
/// GCC and Clang agree: an empty value adds nothing, and an empty element --
/// a leading, trailing or doubled separator -- is the working directory.
fn search_path_entries(value: &str) -> impl Iterator<Item = &str> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    value
        .split(separator)
        .filter(move |_| !value.is_empty())
        .map(|entry| if entry.is_empty() { "." } else { entry })
}

fn has_parent_component(entry: &str) -> bool {
    Path::new(entry)
        .components()
        .any(|component| component == Component::ParentDir)
}

/// The directories `value` names, or a bypass when one is reached through
/// `..`; see [`SEARCH_PATH_ENVIRONMENT`].
fn modeled_search_path<'a>(name: &str, value: &'a str) -> Result<Vec<&'a str>, CcBypassReason> {
    let entries = search_path_entries(value).collect::<Vec<_>>();
    if entries.iter().any(|entry| has_parent_component(entry)) {
        return Err(CcBypassReason::UnsupportedEnvironment(name.into()));
    }
    Ok(entries)
}

/// Whether a [`SEARCH_PATH_ENVIRONMENT`] value is one that bypasses: it is
/// not UTF-8, or it names a directory through `..`.
pub fn unmodeled_search_path(value: &std::ffi::OsStr) -> bool {
    value
        .to_str()
        .is_none_or(|value| search_path_entries(value).any(has_parent_component))
}

/// The directories the [`SEARCH_PATH_ENVIRONMENT`] variables in `environment`
/// add to the header search, made absolute against the compiler's working
/// directory.
///
/// A header appearing in one of these can shadow one that was read, exactly
/// as in a directory named with `-I`, so the caller manifests both alike.
/// The paths are joined and nothing more, as a `-I` directory is, so that
/// listing one opens the directory the driver opens.
pub fn environment_search_directories(
    environment: &BTreeMap<String, Option<String>>,
    working_dir: &Path,
) -> Vec<PathBuf> {
    SEARCH_PATH_ENVIRONMENT
        .iter()
        .filter_map(|name| environment.get(*name)?.as_deref())
        .flat_map(search_path_entries)
        .map(|directory| working_dir.join(directory))
        .collect()
}

/// The directories `INCLUDE` and `EXTERNAL_INCLUDE` name for `cl.exe`, made
/// absolute against the compiler's working directory. An empty entry names
/// none.
///
/// [`environment_inputs_for`] keys both values as text, because the toolset
/// and SDK directories they list are often outside every mapped root. The text
/// does not show a header that appears in one of the directories, so the
/// caller keys their file names as well.
pub fn msvc_search_directories(
    environment: &BTreeMap<String, Option<String>>,
    working_dir: &Path,
) -> Vec<PathBuf> {
    MSVC_SEARCH_PATH_ENVIRONMENT
        .iter()
        .filter_map(|name| environment.get(*name)?.as_deref())
        .flat_map(|value| value.split(';'))
        .filter(|entry| !entry.is_empty())
        .map(|directory| working_dir.join(directory))
        .collect()
}

struct ActionBuilder<'a> {
    invocation: &'a CcInvocation,
    context: CcActionContext,
    mappings: Vec<PathMapping>,
    /// Reuse parent resolution across the inputs of this action only.
    aliases: PathAliases,
}

impl<'a> ActionBuilder<'a> {
    fn new(invocation: &'a CcInvocation, mut context: CcActionContext) -> Self {
        context.path_mappings = PathMapping::ordered(&context.path_mappings);
        let mappings = resolve_path_mappings(&context.path_mappings);
        Self {
            invocation,
            context,
            mappings,
            aliases: PathAliases::default(),
        }
    }

    fn build(self, scope: CcPathBindingScope<'_>) -> Result<CcAction, CcBypassReason> {
        self.validate_mappings()?;
        let canonical_includes = self.include_order_is_irrelevant();
        let invocation = self.invocation_descriptor(canonical_includes)?;

        let mut inputs = BTreeMap::<String, CacheDigest>::new();
        for input in &self.context.inputs {
            input.digest.validate().map_err(|_| {
                CcBypassReason::InvalidInputDigest(input.path.display().to_string())
            })?;
            let path = self.normalize_input_path(&input.path)?;
            if inputs
                .insert(path.clone(), input.digest.clone())
                .is_some_and(|existing| existing != input.digest)
            {
                return Err(CcBypassReason::ConflictingInput(path));
            }
        }
        let required = self
            .invocation
            .required_inputs
            .iter()
            .map(|path| self.normalize_path(path))
            .collect::<Result<BTreeSet<_>, _>>()?;
        if let Some(missing) = required.iter().find(|path| !inputs.contains_key(*path)) {
            return Err(CcBypassReason::MissingRequiredInput(missing.clone()));
        }
        let inputs = inputs
            .into_iter()
            .map(|(path, digest)| CcInputDescriptor { path, digest })
            .collect();
        let binding_arguments = if canonical_includes {
            // Order by the normalized text, as the invocation does, so a
            // mapped root cannot make two spellings sort differently.
            let mut pairs = self
                .invocation
                .arguments
                .iter()
                .map(|argument| {
                    self.normalize_argument(argument)
                        .map(|text| (argument.clone(), text))
                })
                .collect::<Result<Vec<_>, _>>()?;
            sort_runs(
                &mut pairs,
                |(argument, _)| matches!(argument, Argument::Path { flag, .. } if flag == "-I"),
                |(_, text)| text.clone(),
            );
            pairs
                .into_iter()
                .map(|(argument, _)| argument)
                .collect::<Vec<_>>()
        } else {
            self.invocation.arguments.clone()
        };
        let (path_binding, bound_paths) = match scope {
            CcPathBindingScope::Portable => (None, None),
            CcPathBindingScope::EveryRoot => (
                Some(CcPathBinding {
                    working_dir: self.context.working_dir.clone(),
                    arguments: binding_arguments,
                    roots: self
                        .context
                        .path_mappings
                        .iter()
                        .map(|mapping| (mapping.placeholder.clone(), mapping.root.clone()))
                        .collect(),
                }),
                None,
            ),
            CcPathBindingScope::Roots(placeholders) => (
                None,
                Some(self.bound_paths(placeholders, binding_arguments)),
            ),
        };
        let descriptor = CcActionDescriptor {
            path_binding,
            bound_paths,
            version: ACTION_SCHEMA_VERSION,
            kind: "cc",
            adapter_version: ADAPTER_VERSION,
            assembly_input_model: invocation.assembly_input_model,
            preprocessing: invocation.preprocessing,
            order_independent_includes: canonical_includes,
            compiler: invocation.compiler,
            arguments: invocation.arguments,
            // The search-path variables are keyed as the directories they
            // name, which two checkouts can agree on; their text is not.
            environment: self
                .context
                .environment
                .iter()
                .filter(|(name, _)| !SEARCH_PATH_ENVIRONMENT.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            search_path_environment: invocation.search_path_environment,
            inputs,
        };
        let bytes = canonical_json(&descriptor)
            .map_err(|error| CcBypassReason::Serialization(error.to_string()))?;
        let digest = CacheDigest::blake3(&bytes);
        Ok(CcAction { digest, bytes })
    }

    /// Whether this action may be keyed without the order of its `-I`
    /// directories.
    ///
    /// Only when no file name can be found in two of the directories, so every
    /// order resolves every include identically. This is decided even when the
    /// order is already the sorted one: the key then carries a marker, so it
    /// is never confused with the same arguments kept because the proof failed
    /// -- a prediction recorded under another order supplies the same inputs to
    /// both, and only the proof says they are right for this tree. Headers that read the order
    /// themselves (`#include_next`, `..` operands) keep it in the key.
    fn include_order_is_irrelevant(&self) -> bool {
        let directories = self.include_directories();
        if directories.len() < 2 {
            return false;
        }
        let Some(shadowable) = depfile::shadowable_include_names(&directories) else {
            return false;
        };
        // A recorded `true` already keeps the order. A recorded `false` needs
        // its operands too; one without them is read again, not trusted.
        match (
            self.context.search_order_dependent,
            self.context.search_order_operands.as_ref(),
        ) {
            (Some(true), _) => false,
            (Some(false), Some(operands)) => {
                !operands.iter().any(|operand| shadowable.contains(operand))
            }
            _ => {
                let scan = self.scan_search_order();
                !scan.dependent
                    && !scan
                        .operands
                        .iter()
                        .any(|operand| shadowable.contains(operand))
            }
        }
    }

    /// The directories each set search-path variable names, in the order the
    /// driver searches them.
    ///
    /// Normalized like a `-I` operand, with the same consequence: a directory
    /// outside every mapped and system root is a bypass. The `-I` directories
    /// on the command line may still be keyed without their order, because
    /// the driver searches all of these after all of those.
    fn search_path_environment(
        &self,
    ) -> Result<BTreeMap<String, Vec<SearchPathEntry>>, CcBypassReason> {
        let mut variables = BTreeMap::new();
        for name in SEARCH_PATH_ENVIRONMENT {
            let Some(Some(value)) = self.context.environment.get(*name) else {
                continue;
            };
            let directories = modeled_search_path(name, value)?
                .into_iter()
                .map(|entry| {
                    let directory = self.normalize_path(Path::new(entry))?;
                    let spelling = Some(self.search_path_spelling(entry))
                        .filter(|spelling| *spelling != directory);
                    Ok(SearchPathEntry {
                        directory,
                        spelling,
                    })
                })
                .collect::<Result<Vec<_>, CcBypassReason>>()?;
            variables.insert((*name).to_string(), directories);
        }
        Ok(variables)
    }

    /// The text of one search-path entry, with a leading mapped root replaced
    /// by its placeholder so two checkouts spell their own directory alike.
    ///
    /// Only a root the text itself begins with is replaced, and the rest is
    /// kept as written, so the placeholder and the root together give back
    /// exactly what the driver was told. Output that keeps the absolute
    /// spelling keeps the root, which binds its action to the literal roots.
    /// An absolute entry that reaches a root some other way, through a
    /// symlink for one, stays as written.
    fn search_path_spelling(&self, entry: &str) -> String {
        if Path::new(entry).is_absolute() {
            for mapping in &self.context.path_mappings {
                if let Some(root) = mapping.root.to_str()
                    && let Some(rest) = entry.strip_prefix(root)
                    && rest.chars().next().is_none_or(std::path::is_separator)
                {
                    return format!("${{{}}}{rest}", mapping.placeholder);
                }
            }
        }
        entry.to_string()
    }

    fn include_directories(&self) -> Vec<PathBuf> {
        self.invocation
            .arguments
            .iter()
            .filter_map(|argument| match argument {
                Argument::Path { flag, path } if flag == "-I" => {
                    Some(absolute_path(path, &self.context.working_dir))
                }
                _ => None,
            })
            .collect()
    }

    /// What the inputs say about the search order; `None` with fewer than two
    /// `-I` directories, where there is no order to read.
    fn search_order_scan(&self) -> Option<depfile::SearchOrderScan> {
        (self.include_directories().len() >= 2).then(|| self.scan_search_order())
    }

    fn scan_search_order(&self) -> depfile::SearchOrderScan {
        let mut scan = depfile::scan_search_order(
            self.context
                .inputs
                .iter()
                .map(|input| input.path.as_path())
                .filter(|path| {
                    !path
                        .to_str()
                        .is_some_and(|path| path.starts_with(INCLUDE_MANIFEST_PREFIX))
                }),
        );
        // `-include` and `-imacros` name a header the driver looks up as if
        // the source began with `#include "name"`, which no scanned file says.
        for argument in &self.invocation.arguments {
            let Argument::Path { flag, path } = argument else {
                continue;
            };
            if !matches!(flag.as_str(), "-include" | "-imacros") {
                continue;
            }
            match path.to_str() {
                // A `..` operand can reach a file no listed directory shows,
                // so only the order itself can say which one is found.
                Some(_)
                    if path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir) =>
                {
                    scan.dependent = true;
                }
                Some(name) => {
                    scan.operands
                        .insert(depfile::normalize_include_operand(name));
                }
                None => scan.dependent = true,
            }
        }
        scan
    }

    /// The literal spellings an object that retains `placeholders` depends on.
    fn bound_paths(&self, placeholders: &[String], arguments: Vec<Argument>) -> CcBoundPaths {
        let bound = placeholders
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        // The root a spelling lies under, taking roots as mapped and as their
        // links resolve: the deepest one, as normalization does. A checkout in
        // the home directory is under its own root, not under home's.
        let spelled_under = |path: &Path| {
            self.context
                .path_mappings
                .iter()
                .chain(&self.mappings)
                .filter(|mapping| path.starts_with(&mapping.root))
                .max_by_key(|mapping| mapping.root.components().count())
                .map(|mapping| mapping.placeholder.as_str())
        };
        // An object names a path as it was spelled, and the spelling can lie
        // under a bound root while the file it resolves to lies under another:
        // a link in the home directory to a registry source. Either one keeps
        // the spelling in the key. So does a spelling under no root at all, a
        // link from elsewhere into a checkout: the scan has no root to find
        // it by, so it cannot say the object left that spelling out. A path
        // that does not normalize is kept for the same reason.
        let retained = |path: &Path| {
            spelled_under(path).is_none_or(|name| bound.contains(name))
                || self.normalize_path(path).map_or(true, |normalized| {
                    placeholder_of(&normalized).is_some_and(|name| bound.contains(name))
                })
        };
        CcBoundPaths {
            roots: bound
                .iter()
                .map(|name| {
                    let root = self
                        .context
                        .path_mappings
                        .iter()
                        .find(|mapping| mapping.placeholder == *name)
                        .map(|mapping| mapping.root.clone());
                    ((*name).to_owned(), root)
                })
                .collect(),
            working_dir: retained(&self.context.working_dir)
                .then(|| self.context.working_dir.clone()),
            arguments: arguments
                .into_iter()
                .filter(|argument| match argument {
                    Argument::Plain(_) => false,
                    Argument::Path { path, .. }
                    | Argument::PrefixMap { from: path, .. }
                    | Argument::Source(path) => path.is_relative() || retained(path),
                })
                .collect(),
        }
    }

    fn invocation_descriptor(
        &self,
        canonical_includes: bool,
    ) -> Result<CcInvocationDescriptor, CcBypassReason> {
        self.validate_mappings()?;
        let mut arguments = self
            .invocation
            .arguments
            .iter()
            .map(|argument| {
                self.normalize_argument(argument).map(|normalized| {
                    let include = matches!(argument, Argument::Path { flag, .. } if flag == "-I");
                    (include, normalized)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if canonical_includes {
            sort_runs(
                &mut arguments,
                |(include, _)| *include,
                |(_, text)| text.clone(),
            );
        }
        let arguments = arguments
            .into_iter()
            .map(|(_, normalized)| normalized)
            .collect::<Vec<_>>();
        let required_inputs = self
            .invocation
            .required_inputs
            .iter()
            .map(|path| self.normalize_path(path))
            .collect::<Result<BTreeSet<_>, _>>()?
            .into_iter()
            .collect();
        Ok(CcInvocationDescriptor {
            version: ACTION_SCHEMA_VERSION,
            kind: "cc",
            adapter_version: ADAPTER_VERSION,
            // Version the assembly-only safety model independently so adding
            // support does not invalidate every existing C and C++ entry.
            assembly_input_model: self.invocation.preprocessed_assembly.then_some(1),
            preprocessing: self
                .invocation
                .preprocessing_arguments
                .as_ref()
                .map(|arguments| PreprocessingContext {
                    working_dir: self.context.working_dir.clone(),
                    arguments: arguments.clone(),
                    roots: self
                        .mappings
                        .iter()
                        .map(|mapping| (mapping.placeholder.clone(), mapping.root.clone()))
                        .collect(),
                }),
            compiler: self.compiler_descriptor(),
            arguments,
            search_path_environment: self.search_path_environment()?,
            required_inputs,
        })
    }

    fn compiler_descriptor(&self) -> CcCompilerDescriptor {
        CcCompilerDescriptor {
            assembler: self.context.compiler.assembler.clone(),
            family: self.context.compiler.family.as_str().into(),
            target: self.context.compiler.target.clone(),
            version_text: self.context.compiler.version_text.clone(),
        }
    }

    fn validate_mappings(&self) -> Result<(), CcBypassReason> {
        if !self.context.working_dir.is_absolute() {
            return Err(CcBypassReason::RelativeWorkingDirectory(
                self.context.working_dir.clone(),
            ));
        }
        let mut roots = BTreeSet::new();
        let mut placeholders = BTreeSet::new();
        for mapping in &self.context.path_mappings {
            if !mapping.root.is_absolute() {
                return Err(CcBypassReason::RelativePathMapping(mapping.root.clone()));
            }
            if mapping.placeholder.is_empty()
                || !mapping
                    .placeholder
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || !roots.insert(normalize_components(&mapping.root))
                || !placeholders.insert(&mapping.placeholder)
            {
                return Err(CcBypassReason::InvalidPathPlaceholder(
                    mapping.placeholder.clone(),
                ));
            }
        }
        Ok(())
    }

    fn normalize_argument(&self, argument: &Argument) -> Result<String, CcBypassReason> {
        match argument {
            Argument::Plain(value) => Ok(value.clone()),
            Argument::Path { flag, path } => Ok(format!("{flag}={}", self.normalize_path(path)?)),
            Argument::PrefixMap { flag, from, to } => {
                Ok(format!("{flag}={}={to}", self.normalize_path(from)?))
            }
            Argument::Source(path) => Ok(self.normalize_path(path)?),
        }
    }

    /// Normalize a path that names a compilation input or search root.
    ///
    /// A path beneath a mapped root becomes a placeholder so equivalent
    /// checkouts agree. A path beneath a system root stays verbatim: its
    /// location is a property of the machine, and its contents are digested
    /// like any other input.
    fn normalize_path(&self, path: &Path) -> Result<String, CcBypassReason> {
        match normalize_resolved_mapped_path_with(
            &self.aliases,
            path,
            &self.context.working_dir,
            &self.mappings,
        ) {
            Ok(normalized) => Ok(normalized),
            Err(reason) => {
                let absolute = absolute_path(path, &self.context.working_dir);
                if is_system_path(&absolute) {
                    return absolute
                        .to_str()
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| CcBypassReason::NonUtf8Path(absolute.clone()));
                }
                Err(reason.into())
            }
        }
    }

    fn normalize_input_path(&self, path: &Path) -> Result<String, CcBypassReason> {
        match path.to_str().and_then(|path| {
            path.strip_prefix(INCLUDE_MANIFEST_PREFIX)
                .map(ToOwned::to_owned)
        }) {
            Some(directory) => Ok(format!(
                "{INCLUDE_MANIFEST_PREFIX}{}",
                self.normalize_path(Path::new(&directory))?
            )),
            None => self.normalize_path(path),
        }
    }
}

/// The placeholder a normalized path begins with, if it lies under a mapped
/// root.
fn placeholder_of(normalized: &str) -> Option<&str> {
    let (name, _) = normalized.strip_prefix("${")?.split_once('}')?;
    Some(name)
}

/// Sort each maximal run of consecutive items that `key` selects, leaving
/// everything else where it is.
///
/// Only a run of `-I` flags is a set: the search order *between* different
/// kinds of directory (`-iquote`, `-isystem`, `-idirafter`) and relative to the
/// other flags is not something to reorder.
fn sort_runs<T>(items: &mut [T], in_run: impl Fn(&T) -> bool, key: impl Fn(&T) -> String) {
    let mut start = 0;
    while start < items.len() {
        if !in_run(&items[start]) {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < items.len() && in_run(&items[end]) {
            end += 1;
        }
        items[start..end].sort_by_cached_key(&key);
        start = end;
    }
}

fn absolute_path(path: &Path, working_dir: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_components(path)
    } else {
        normalize_components(&working_dir.join(path))
    }
}

struct Parser<'a> {
    family: CcCompilerFamily,
    arguments: &'a [OsString],
    index: usize,
    parsed: Vec<Argument>,
    source: Option<PathBuf>,
    output: Option<PathBuf>,
    include_dirs: Vec<PathBuf>,
    required_inputs: Vec<PathBuf>,
    sysroot: Option<PathBuf>,
    explicit_language: Option<CcLanguage>,
    preprocessed_assembly: bool,
    compiling: bool,
    preprocessing: bool,
    /// The first `-D` whose value names a directive that reads a file. Only
    /// refused once every flag is known, since `-E` assembles nothing.
    assembler_input_definition: Option<PathBuf>,
    target_options: Vec<String>,
    dependency: DependencyRequest,
}

/// What the caller's `-M` flags asked for, gathered while parsing.
#[derive(Debug, Default)]
struct DependencyRequest {
    /// `Some(false)` for `-MD`, `Some(true)` for `-MMD`.
    user_headers_only: Option<bool>,
    file: Option<PathBuf>,
    targets: Vec<DepfileTarget>,
    phony_targets: bool,
    /// The last `-MF`, `-MT`, `-MQ`, or `-MP` seen, for the bypass a request
    /// without `-MD` or `-MMD` reports.
    modifier: Option<String>,
    indices: Vec<usize>,
}

impl<'a> Parser<'a> {
    fn new(arguments: &'a [OsString]) -> Self {
        Self {
            family: CcCompilerFamily::Gcc,
            arguments,
            index: 0,
            parsed: Vec::new(),
            source: None,
            output: None,
            include_dirs: Vec::new(),
            required_inputs: Vec::new(),
            sysroot: None,
            explicit_language: None,
            preprocessed_assembly: false,
            compiling: false,
            preprocessing: false,
            assembler_input_definition: None,
            target_options: Vec::new(),
            dependency: DependencyRequest::default(),
        }
    }

    fn parse(mut self) -> Result<CcInvocation, CcBypassReason> {
        while self.index < self.arguments.len() {
            let value = self.current()?.to_string();
            self.index += 1;
            if value == "-" {
                return Err(CcBypassReason::StandardInput);
            }
            if let Some(argfile) = value.strip_prefix('@') {
                return Err(CcBypassReason::ResponseFile(argfile.into()));
            }
            if value.starts_with('-') {
                self.parse_flag(&value)?;
            } else {
                self.parse_input(&value)?;
            }
        }

        if !self.compiling && !self.preprocessing {
            return Err(CcBypassReason::NotACompile);
        }
        let source = self.source.clone().ok_or(CcBypassReason::MissingInput)?;
        let output = self.output.clone().ok_or(CcBypassReason::MissingOutput)?;
        if self.preprocessing && output == Path::new("-") {
            return Err(CcBypassReason::NonObjectOutput("-E -o -".into()));
        }
        if !self.preprocessing
            && let Some(definition) = self.assembler_input_definition
        {
            return Err(CcBypassReason::AssemblerInputDirective(definition));
        }
        // GCC interprets -o as the dependency output with -E -MD unless -MF
        // is explicit. Do not turn that command into a different operation.
        if self.preprocessing
            && self.dependency.user_headers_only.is_some()
            && self.dependency.file.is_none()
        {
            return Err(CcBypassReason::CallerDependencyFlags(
                "-E -MD/-MMD without -MF".into(),
            ));
        }
        if self.preprocessing && self.dependency.file.as_deref() == Some(Path::new("-")) {
            return Err(CcBypassReason::CallerDependencyFlags("-E -MF -".into()));
        }
        let language = self.language(&source)?;
        let preprocessed_assembly = self.preprocessed_assembly
            || (self.explicit_language.is_none()
                && source.extension().and_then(|value| value.to_str()) == Some("S"));
        self.required_inputs.push(source.clone());
        let caller_depfile = match self.dependency.user_headers_only {
            Some(user_headers_only) => Some(CallerDepfile {
                path: self
                    .dependency
                    .file
                    .unwrap_or_else(|| output.with_extension("d")),
                targets: if self.dependency.targets.is_empty() {
                    vec![DepfileTarget {
                        // GCC -E ignores -o when choosing the dependency
                        // target; Clang retains it. Neither uses the depfile.
                        name: if self.preprocessing && self.family == CcCompilerFamily::Gcc {
                            Path::new(source.file_name().ok_or(CcBypassReason::MissingInput)?)
                                .with_extension("o")
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            output.to_string_lossy().into_owned()
                        },
                        quoted: true,
                    }]
                } else {
                    self.dependency.targets
                },
                user_headers_only,
                phony_targets: self.dependency.phony_targets,
            }),
            // `-MF` or `-MT` without `-MD` or `-MMD` writes nothing, but it is
            // not a shape the cc crate or a makefile produces, so it is not
            // one to guess at.
            None => match self.dependency.modifier {
                Some(modifier) => return Err(CcBypassReason::CallerDependencyFlags(modifier)),
                None => None,
            },
        };
        Ok(CcInvocation {
            arguments: self.parsed,
            source,
            output,
            include_dirs: self.include_dirs,
            required_inputs: self.required_inputs,
            language,
            preprocessed_assembly,
            // `-E` writes the directives out as text and assembles nothing.
            inline_assembly: !preprocessed_assembly && !self.preprocessing,
            target_options: self.target_options,
            preprocessing_arguments: self.preprocessing.then(|| {
                self.arguments
                    .iter()
                    .map(|arg| arg.to_str().expect("arguments were validated").to_owned())
                    .collect()
            }),
            sysroot: self.sysroot,
            caller_depfile,
            dependency_argument_indices: self.dependency.indices,
        })
    }

    /// A `-M` flag: the caller wants a dependency list beside the object.
    ///
    /// `-MD` and `-MMD` compile as well as listing, so they are taken, with
    /// the `-MF`, `-MT`, `-MQ`, and `-MP` that shape the list. None of them
    /// enters the key: the object is the same with or without them. `-M` and
    /// `-MM` stop after preprocessing, and `-MG` changes what a missing header
    /// means, so those still bypass.
    fn parse_dependency_flag(&mut self, value: &str, option: &str) -> Result<(), CcBypassReason> {
        let start = self.index - 1;
        match option {
            "D" => self.dependency.user_headers_only = Some(false),
            "MD" => self.dependency.user_headers_only = Some(true),
            "P" => {
                self.dependency.phony_targets = true;
                self.dependency.modifier = Some(value.into());
            }
            _ if option.starts_with('F') => {
                let file = self.take_value("-MF", Some(&option[1..]))?;
                self.dependency.file = Some(PathBuf::from(file));
                self.dependency.modifier = Some("-MF".into());
            }
            _ if option.starts_with('T') || option.starts_with('Q') => {
                let flag = &value[..3];
                let name = self.take_value(flag, Some(&option[1..]))?;
                self.dependency.targets.push(DepfileTarget {
                    name,
                    quoted: option.starts_with('Q'),
                });
                self.dependency.modifier = Some(flag.into());
            }
            _ => return Err(CcBypassReason::CallerDependencyFlags(value.into())),
        }
        self.dependency.indices.extend(start..self.index);
        Ok(())
    }

    fn language(&self, source: &Path) -> Result<CcLanguage, CcBypassReason> {
        if let Some(language) = self.explicit_language {
            return Ok(language);
        }
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        match extension {
            // Preprocessed assembly goes through the C driver: the preprocessor
            // resolves its includes, which is what dependency discovery reads,
            // and the assembler that then produces the object is already part
            // of a GCC identity. Plain `.s` is not preprocessed and reports no
            // dependencies, so it stays out.
            "c" | "S" => Ok(CcLanguage::C),
            "cc" | "cpp" | "cxx" | "c++" => Ok(CcLanguage::Cxx),
            _ => Err(CcBypassReason::UnsupportedLanguage(
                source.display().to_string(),
            )),
        }
    }

    fn current(&self) -> Result<&str, CcBypassReason> {
        self.arguments[self.index]
            .to_str()
            .ok_or(CcBypassReason::NonUtf8Argument { index: self.index })
    }

    fn take_value(&mut self, flag: &str, inline: Option<&str>) -> Result<String, CcBypassReason> {
        if let Some(value) = inline
            && !value.is_empty()
        {
            return Ok(value.into());
        }
        if self.index >= self.arguments.len() {
            return Err(CcBypassReason::MissingValue(flag.into()));
        }
        let value = self.current()?.to_string();
        self.index += 1;
        Ok(value)
    }

    fn parse_input(&mut self, value: &str) -> Result<(), CcBypassReason> {
        if self.source.is_some() {
            return Err(CcBypassReason::MultipleInputs);
        }
        let path = PathBuf::from(value);
        // With an explicit `-x`, the driver ignores the extension entirely;
        // without one, the extension is the only thing that decides the
        // language, so an unmodeled extension has to bypass here.
        if self.explicit_language.is_none() {
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or_default();
            if !matches!(extension, "c" | "S" | "cc" | "cpp" | "cxx" | "c++") {
                return Err(CcBypassReason::UnsupportedLanguage(value.into()));
            }
        }
        self.source = Some(path.clone());
        self.parsed.push(Argument::Source(path));
        Ok(())
    }

    fn parse_flag(&mut self, value: &str) -> Result<(), CcBypassReason> {
        if COMPILER_QUERY_FLAGS.contains(&value) || value.starts_with("-print") {
            return Err(CcBypassReason::CompilerQuery);
        }
        if value == "-E" {
            self.preprocessing = true;
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        if value == "-S" {
            return Err(CcBypassReason::NonObjectOutput(value.into()));
        }
        if let Some(option) = value.strip_prefix("-M") {
            return self.parse_dependency_flag(value, option);
        }
        if value.starts_with("-save-temps") {
            return Err(CcBypassReason::SaveTemps(value.into()));
        }
        if value == "--coverage" {
            return Err(CcBypassReason::CoverageInstrumentation(value.into()));
        }
        if let Some(options) = value.strip_prefix("-Wa,")
            && !options.is_empty()
            && options
                .split(',')
                .all(|option| SUPPORTED_ASSEMBLER_OPTIONS.contains(&option))
        {
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        if TOOL_PASSTHROUGH_FLAGS.contains(&value)
            || value.starts_with("-Wp,")
            || value.starts_with("-Wa,")
            || value.starts_with("-Wl,")
        {
            // The forwarded options are the compilation's real inputs and they
            // are not modeled, so consuming the value would not make this safe.
            return Err(CcBypassReason::ToolPassthrough(value.into()));
        }
        if value.starts_with("-include-pch") || value == "-emit-pch" {
            return Err(CcBypassReason::PrecompiledHeader(value.into()));
        }

        if value == "-c" {
            self.compiling = true;
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        if SUPPORTED_BARE_FLAGS.contains(&value)
            || SUPPORTED_O_FLAGS.contains(&value)
            || SUPPORTED_G_FLAGS.contains(&value)
            || value.starts_with("-std=")
        {
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        if let Some(rest) = value.strip_prefix("-o") {
            let path = self.take_value("-o", Some(rest))?;
            // A repeated `-o` follows the driver: the last one names the file
            // that is produced. Every occurrence still enters the key.
            self.output = Some(PathBuf::from(&path));
            self.parsed.push(Argument::Path {
                flag: "-o".into(),
                path: PathBuf::from(path),
            });
            return Ok(());
        }
        if let Some(rest) = value.strip_prefix("-I") {
            let path = PathBuf::from(self.take_value("-I", Some(rest))?);
            self.include_dirs.push(path.clone());
            self.parsed.push(Argument::Path {
                flag: "-I".into(),
                path,
            });
            return Ok(());
        }
        if SEPARATE_PATH_FLAGS.contains(&value) {
            let path = PathBuf::from(self.take_value(value, None)?);
            match value {
                "-isystem" | "-iquote" | "-idirafter" => self.include_dirs.push(path.clone()),
                "-isysroot" => self.sysroot = Some(path.clone()),
                // `-include` and `-imacros` are deliberately not required
                // inputs. The driver resolves the name through the include
                // chain, so the file need not exist relative to the working
                // directory, and the dependency list names it at whatever path
                // it was actually found at.
                _ => {}
            }
            self.parsed.push(Argument::Path {
                flag: value.into(),
                path,
            });
            return Ok(());
        }
        // `--include=<file>` is the long spelling of `-include <file>`; the
        // `cc` crate emits it for prefixed headers.
        if let Some(rest) = value.strip_prefix("--include=") {
            let path = PathBuf::from(rest);
            self.parsed.push(Argument::Path {
                flag: "-include".into(),
                path,
            });
            return Ok(());
        }
        if let Some((flag, rest)) = PREFIX_MAP_FLAGS.iter().find_map(|flag| {
            value
                .strip_prefix(&format!("{flag}="))
                .map(|rest| (*flag, rest))
        }) {
            let (from, to) = rest.split_once('=').unwrap_or((rest, ""));
            self.parsed.push(Argument::PrefixMap {
                flag: flag.into(),
                from: PathBuf::from(from),
                to: to.into(),
            });
            return Ok(());
        }
        // `--param name=value` tunes the optimizer; its text fully describes it.
        if value == "--param" {
            let parameter = self.take_value("--param", None)?;
            self.parsed
                .push(Argument::Plain(format!("--param={parameter}")));
            return Ok(());
        }
        if let Some(parameter) = value.strip_prefix("--param=") {
            self.parsed
                .push(Argument::Plain(format!("--param={parameter}")));
            return Ok(());
        }
        if let Some(rest) = value.strip_prefix("--sysroot=") {
            let path = PathBuf::from(rest);
            self.sysroot = Some(path.clone());
            self.parsed.push(Argument::Path {
                flag: "--sysroot".into(),
                path,
            });
            return Ok(());
        }
        if let Some(rest) = value
            .strip_prefix("-D")
            .or_else(|| value.strip_prefix("-U"))
        {
            let flag = &value[..2];
            let definition = self.take_value(flag, Some(rest))?;
            if flag == "-D" {
                reject_hidden_timestamp(&definition)?;
                // A definition is not a file, so the scan of the inputs would
                // not see a directive in it.
                if self.assembler_input_definition.is_none()
                    && depfile::names_assembler_input(definition.as_bytes(), definition.len())
                {
                    self.assembler_input_definition = Some(described_definition(&definition));
                }
            }
            self.parsed
                .push(Argument::Plain(format!("{flag}{definition}")));
            return Ok(());
        }
        if let Some(rest) = value.strip_prefix("-x") {
            let language = self.take_value("-x", Some(rest))?;
            self.explicit_language = Some(match language.as_str() {
                "c" => CcLanguage::C,
                "assembler-with-cpp" => {
                    self.preprocessed_assembly = true;
                    CcLanguage::C
                }
                "c++" => CcLanguage::Cxx,
                other => return Err(CcBypassReason::UnsupportedLanguage(other.into())),
            });
            self.parsed.push(Argument::Plain(format!("-x{language}")));
            return Ok(());
        }
        if let Some(target) = value.strip_prefix("--target=") {
            self.target_options.push(value.into());
            self.parsed
                .push(Argument::Plain(format!("--target={target}")));
            return Ok(());
        }
        if value == "-target" {
            let target = self.take_value("-target", None)?;
            self.target_options.push(format!("--target={target}"));
            self.parsed
                .push(Argument::Plain(format!("--target={target}")));
            return Ok(());
        }
        if value == "-arch" {
            let arch = self.take_value("-arch", None)?;
            self.target_options.extend([value.into(), arch.clone()]);
            self.parsed.push(Argument::Plain(format!("-arch={arch}")));
            return Ok(());
        }
        if let Some(option) = value.strip_prefix("-f") {
            return self.parse_f_flag(value, option);
        }
        if let Some(option) = value.strip_prefix("-m") {
            return self.parse_m_flag(value, option);
        }
        if value.starts_with("-g") {
            // `-gsplit-dwarf` writes a `.dwo` beside the object; every other
            // unlisted `-g` spelling is simply unmodeled.
            return Err(if value.starts_with("-gsplit-dwarf") {
                CcBypassReason::SplitDebugOutput(value.into())
            } else {
                CcBypassReason::UnknownFlag(value.into())
            });
        }
        if value.starts_with("-W") {
            // Warning selection changes only diagnostics, which are replayed
            // from the cache, and the exit status, and only successful
            // compiles are ever published.
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        Err(CcBypassReason::UnknownFlag(value.into()))
    }

    fn parse_f_flag(&mut self, value: &str, option: &str) -> Result<(), CcBypassReason> {
        if option.starts_with("plugin") || option.starts_with("pass-plugin") {
            return Err(CcBypassReason::Plugin(value.into()));
        }
        if option.starts_with("profile-") || option == "test-coverage" {
            return Err(CcBypassReason::CoverageInstrumentation(value.into()));
        }
        let name = option.split_once('=').map_or(option, |(name, _)| name);
        if SUPPORTED_F_FLAGS.binary_search(&name).is_err() {
            return Err(CcBypassReason::UnknownFlag(value.into()));
        }
        self.parsed.push(Argument::Plain(value.into()));
        Ok(())
    }

    fn parse_m_flag(&mut self, value: &str, option: &str) -> Result<(), CcBypassReason> {
        if option == "llvm" {
            return Err(CcBypassReason::ToolPassthrough(value.into()));
        }
        // `-march=native` and its relatives resolve against whatever CPU this
        // machine has. The resulting object is not a function of the key, so
        // another machine could otherwise restore code its processor cannot
        // run. Extensions can follow the name, as in `-mcpu=native+crc`, and
        // Clang ignores its letter case.
        if let Some((name, selection)) = option.split_once('=')
            && matches!(name, "arch" | "cpu" | "tune")
            && let cpu = selection.split('+').next().unwrap_or(selection)
            && (cpu.eq_ignore_ascii_case("native") || cpu.eq_ignore_ascii_case("host"))
        {
            return Err(CcBypassReason::LocalCpuTarget(value.into()));
        }
        let name = option.split_once('=').map_or(option, |(name, _)| name);
        if SUPPORTED_M_FLAGS.binary_search(&name).is_err() {
            return Err(CcBypassReason::UnknownFlag(value.into()));
        }
        self.target_options.push(value.into());
        self.parsed.push(Argument::Plain(value.into()));
        Ok(())
    }
}

/// Conservative parser for the command lines emitted by the `cc` crate for
/// Microsoft's compiler. It intentionally admits only flags whose effects are
/// either present in argv or covered by dependency discovery.
struct MsvcParser<'a> {
    arguments: &'a [OsString],
    index: usize,
    parsed: Vec<Argument>,
    source: Option<PathBuf>,
    output: Option<PathBuf>,
    include_dirs: Vec<PathBuf>,
    required_inputs: Vec<PathBuf>,
    explicit_language: Option<CcLanguage>,
    compiling: bool,
}

impl<'a> MsvcParser<'a> {
    fn new(arguments: &'a [OsString]) -> Self {
        Self {
            arguments,
            index: 0,
            parsed: Vec::new(),
            source: None,
            output: None,
            include_dirs: Vec::new(),
            required_inputs: Vec::new(),
            explicit_language: None,
            compiling: false,
        }
    }

    fn parse(mut self) -> Result<CcInvocation, CcBypassReason> {
        while self.index < self.arguments.len() {
            let value = self.current()?.to_owned();
            self.index += 1;
            if let Some(file) = value.strip_prefix('@') {
                return Err(CcBypassReason::ResponseFile(file.into()));
            }
            if value.starts_with('/') || value.starts_with('-') {
                self.parse_flag(&value)?;
            } else {
                self.add_source(&value)?;
            }
        }
        if !self.compiling {
            return Err(CcBypassReason::NotACompile);
        }
        let source = self.source.clone().ok_or(CcBypassReason::MissingInput)?;
        let output = self.output.clone().ok_or(CcBypassReason::MissingOutput)?;
        let language = self.explicit_language.unwrap_or_else(|| {
            if source
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("c"))
            {
                CcLanguage::C
            } else {
                CcLanguage::Cxx
            }
        });
        self.required_inputs.push(source.clone());
        Ok(CcInvocation {
            arguments: self.parsed,
            source,
            output,
            include_dirs: self.include_dirs,
            required_inputs: self.required_inputs,
            language,
            preprocessed_assembly: false,
            // `cl.exe` has no directive that reads a file from `__asm`.
            inline_assembly: false,
            preprocessing_arguments: None,
            target_options: Vec::new(),
            sysroot: None,
            caller_depfile: None,
            dependency_argument_indices: Vec::new(),
        })
    }

    fn current(&self) -> Result<&str, CcBypassReason> {
        self.arguments[self.index]
            .to_str()
            .ok_or(CcBypassReason::NonUtf8Argument { index: self.index })
    }

    fn value(&mut self, flag: &str, attached: &str) -> Result<String, CcBypassReason> {
        if !attached.is_empty() {
            return Ok(attached.into());
        }
        if self.index == self.arguments.len() {
            return Err(CcBypassReason::MissingValue(flag.into()));
        }
        let value = self.current()?.to_owned();
        self.index += 1;
        Ok(value)
    }

    fn add_source(&mut self, value: &str) -> Result<(), CcBypassReason> {
        if self.source.is_some() {
            return Err(CcBypassReason::MultipleInputs);
        }
        let path = PathBuf::from(value);
        if self.explicit_language.is_none()
            && !path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| {
                    matches!(
                        value.to_ascii_lowercase().as_str(),
                        "c" | "cc" | "cpp" | "cxx"
                    )
                })
        {
            return Err(CcBypassReason::UnsupportedLanguage(value.into()));
        }
        self.source = Some(path.clone());
        self.parsed.push(Argument::Source(path));
        Ok(())
    }

    fn parse_flag(&mut self, value: &str) -> Result<(), CcBypassReason> {
        let option = value.trim_start_matches(['/', '-']);
        let lower = option.to_ascii_lowercase();
        if matches!(lower.as_str(), "?" | "help") {
            return Err(CcBypassReason::CompilerQuery);
        }
        if lower == "showincludes" || lower.starts_with("sourcedependencies") {
            return Err(CcBypassReason::CallerDependencyFlags(value.into()));
        }
        if matches!(lower.as_str(), "e" | "ep" | "p") {
            return Err(CcBypassReason::NonObjectOutput(value.into()));
        }
        if (lower.starts_with("fa") && !lower.starts_with("favor:"))
            || lower.starts_with("fd")
            || lower.starts_with("zi")
        {
            return Err(CcBypassReason::SplitDebugOutput(value.into()));
        }
        if lower.starts_with("yc")
            || lower.starts_with("yu")
            || (lower.starts_with("fp") && !lower.starts_with("fp:"))
        {
            return Err(CcBypassReason::PrecompiledHeader(value.into()));
        }
        if lower == "link" || lower.starts_with("bt+") || lower.starts_with("analyze") {
            return Err(CcBypassReason::ToolPassthrough(value.into()));
        }
        if matches!(lower.as_str(), "ld" | "ldd") {
            return Err(CcBypassReason::NotACompile);
        }
        if lower == "c" {
            self.compiling = true;
            self.parsed.push(Argument::Plain("/c".into()));
            return Ok(());
        }
        for (prefix, canonical) in [("Fo", "/Fo"), ("I", "/I"), ("FI", "/FI")] {
            if let Some(attached) = option.strip_prefix(prefix) {
                let path = PathBuf::from(self.value(canonical, attached)?);
                if prefix == "Fo" {
                    self.output = Some(path.clone());
                } else if prefix == "I" {
                    self.include_dirs.push(path.clone());
                }
                self.parsed.push(Argument::Path {
                    flag: canonical.into(),
                    path,
                });
                return Ok(());
            }
        }
        if lower.starts_with("external:i") {
            let path = PathBuf::from(self.value("/external:I", &option[10..])?);
            self.include_dirs.push(path.clone());
            self.parsed.push(Argument::Path {
                flag: "/external:I".into(),
                path,
            });
            return Ok(());
        }
        if option.starts_with("Tc") || option.starts_with("Tp") {
            let c = option.starts_with("Tc");
            let path = self.value(if c { "/Tc" } else { "/Tp" }, &option[2..])?;
            self.explicit_language = Some(if c { CcLanguage::C } else { CcLanguage::Cxx });
            return self.add_source(&path);
        }
        if lower.starts_with("pathmap:") {
            let rest = &option[8..];
            let (from, to) = rest.split_once('=').unwrap_or((rest, ""));
            self.parsed.push(Argument::PrefixMap {
                flag: "/pathmap".into(),
                from: PathBuf::from(from),
                to: to.into(),
            });
            return Ok(());
        }
        if matches!(option, "D" | "U") {
            let definition = self.value(value, "")?;
            if option == "D" {
                reject_hidden_timestamp(&definition)?;
            }
            self.parsed
                .push(Argument::Plain(format!("/{option}{definition}")));
            return Ok(());
        }
        // Definitions and the ordinary code-generation/diagnostic switches
        // produced by cc-rs are self-contained text and can be keyed verbatim.
        let definition = option.starts_with('D') || option.starts_with('U');
        if let Some(definition) = option.strip_prefix('D') {
            reject_hidden_timestamp(definition)?;
        }
        let warning = matches!(lower.as_str(), "wall" | "wx" | "wx-")
            || lower
                .strip_prefix('w')
                .is_some_and(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            || ["wd", "we", "wo"].iter().any(|prefix| {
                lower
                    .strip_prefix(prefix)
                    .is_some_and(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            });
        let admitted = definition
            || warning
            || lower.starts_with("std:")
            || lower.starts_with("arch:")
            || lower.starts_with("favor:")
            || lower.starts_with("volatile:")
            || lower.starts_with("fp:")
            || lower.starts_with("eh")
            || lower.starts_with('o')
            || lower.starts_with("ob")
            || lower.starts_with("oi")
            || lower.starts_with("ot")
            || lower.starts_with("oy")
            || lower.starts_with("gs")
            || lower.starts_with("gr")
            || lower.starts_with("gy")
            || lower.starts_with("gw")
            || lower.starts_with("gl")
            || lower.starts_with("zc:")
            || lower.starts_with("diagnostics:")
            || matches!(
                lower.as_str(),
                "nologo"
                    | "brepro"
                    | "experimental:deterministic"
                    | "bigobj"
                    | "utf-8"
                    | "permissive-"
                    | "z7"
                    | "md"
                    | "mdd"
                    | "mt"
                    | "mtd"
            );
        if admitted {
            self.parsed.push(Argument::Plain(value.into()));
            return Ok(());
        }
        Err(CcBypassReason::UnknownFlag(value.into()))
    }
}

/// Refuse a command-line definition that can expand to the compile time.
///
/// Input files are scanned for `__DATE__`, `__TIME__` and `__TIMESTAMP__`, but
/// a definition on the command line is not a file, so `-DBUILT=__DATE__`
/// would otherwise put the time of the compilation into an object that is
/// then served to every later build. Token pasting (`##`, or `%:%:`) can
/// spell one of those names without writing it, so a definition that pastes
/// is refused as well. The bypass names the macro being defined and leaves its
/// value out, since a definition can carry text that should not reach logs.
fn reject_hidden_timestamp(definition: &str) -> Result<(), CcBypassReason> {
    const SPELLINGS: [&str; 5] = ["__DATE__", "__TIME__", "__TIMESTAMP__", "##", "%:%:"];
    if SPELLINGS
        .iter()
        .any(|spelling| definition.contains(spelling))
    {
        return Err(CcBypassReason::EmbeddedTimestampMacro(
            described_definition(definition),
        ));
    }
    Ok(())
}

/// The macro a command-line definition defines, without its value.
fn described_definition(definition: &str) -> PathBuf {
    // Only the leading identifier: `=`, `(` and MSVC's `#` all end the name,
    // and whatever follows is the value.
    let end = definition
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(definition.len());
    PathBuf::from(format!("definition of {}", &definition[..end]))
}

#[cfg(test)]
#[path = "cc_cache_tests.rs"]
mod tests;
