//! A `cl.exe` that is not on `PATH`.
//!
//! Outside a Visual Studio developer prompt `cl.exe` is on no `PATH`, yet the
//! `cc` crate still builds with it: it locates the toolset itself and gives the
//! compiler it finds its own `INCLUDE`, `LIB` and `PATH`. It does not do that
//! for a compiler named in `HOST_CC`, which is how mbx's shim reaches one, so
//! the shim has to. This module finds the same compiler the `cc` crate would,
//! and carries what it needs to the shim.
//!
//! The directories are applied only by a shim that runs this compiler, and
//! never to the build script itself, whose environment stays what the user
//! gave it.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Carries an [`MsvcEnvironment`] from the session to the shims and launchers.
pub(crate) const ENV: &str = "MBX_MSVC_ENVIRONMENT";

/// The variables that hold lists of directories the compiler searches.
const LISTS: [&str; 4] = ["INCLUDE", "LIB", "LIBPATH", "PATH"];

/// What a `cl.exe` found off `PATH` needs to run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MsvcEnvironment {
    /// The compiler the environment belongs to.
    pub compiler: PathBuf,
    /// Directories to put in front of `INCLUDE`, `LIB`, `LIBPATH` and `PATH`.
    pub lists: BTreeMap<String, Vec<PathBuf>>,
    /// Single values: the roots a developer prompt sets, and `Platform`.
    pub values: BTreeMap<String, String>,
}

impl MsvcEnvironment {
    /// The environment variables to set for the compiler, given the ones it
    /// would otherwise inherit.
    pub(crate) fn variables(
        &self,
        inherited: impl Fn(&str) -> Option<OsString>,
    ) -> Vec<(String, OsString)> {
        self.variables_with(inherited, &mut Directories::new(canonicalize))
    }

    fn variables_with<R: Fn(&Path) -> io::Result<PathBuf>>(
        &self,
        inherited: impl Fn(&str) -> Option<OsString>,
        known: &mut Directories<R>,
    ) -> Vec<(String, OsString)> {
        let mut variables = Vec::new();
        for (name, directories) in &self.lists {
            let current = inherited(name).unwrap_or_default();
            let mut joined: Vec<PathBuf> = directories.clone();
            for existing in std::env::split_paths(&current) {
                if !existing.as_os_str().is_empty() && !known.contains(&joined, &existing) {
                    joined.push(existing);
                }
            }
            if let Ok(value) = std::env::join_paths(joined) {
                variables.push((name.clone(), value));
            }
        }
        for (name, value) in &self.values {
            // A root the caller set is theirs.
            if inherited(name).is_none_or(|existing| existing.is_empty()) {
                variables.push((name.clone(), value.into()));
            }
        }
        variables
    }

    /// Whether the compiler `candidate` is the one this environment is for.
    pub(crate) fn is_for(&self, candidate: &OsStr) -> bool {
        same_path(&self.compiler, Path::new(candidate))
    }

    /// Whether a compiler a build names -- a path, or a bare name that
    /// CMake would look for -- is this environment's compiler.
    pub(crate) fn names_compiler(&self, name: &OsStr) -> bool {
        if self.is_for(name) {
            return true;
        }
        let path = Path::new(name);
        let bare = path.components().count() == 1;
        let ours = self.compiler.file_name().map(OsStr::to_ascii_lowercase);
        bare && ours.is_some_and(|ours| {
            let given = name.to_ascii_lowercase();
            given == ours || Path::new(&given).file_stem() == Path::new(&ours).file_stem()
        })
    }

    /// Whether `include` already lists a toolset's or a Windows SDK's headers,
    /// as the environment of a cross build that set up its own MSVC does.
    pub(crate) fn include_has_headers(include: &OsStr) -> bool {
        std::env::split_paths(include).any(|directory| {
            let lowered = directory.to_string_lossy().to_ascii_lowercase();
            let lowered = lowered.replace('\\', "/");
            let lowered = lowered.trim_end_matches('/');
            lowered.contains("/vc/tools/msvc/")
                || lowered.contains("/include/")
                    && ["/ucrt", "/um", "/shared", "/winrt", "/cppwinrt"]
                        .iter()
                        .any(|leaf| lowered.ends_with(leaf))
        })
    }

    pub(crate) fn encode(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }

    pub(crate) fn decode(encoded: &str) -> Option<Self> {
        serde_json::from_str(encoded).ok()
    }

    /// Read the one the session handed this process.
    pub(crate) fn from_process() -> Option<Self> {
        Self::decode(&std::env::var(ENV).ok()?)
    }

    /// Set the variables on this process, which is about to run the compiler.
    pub(crate) fn apply_to_process(&self) {
        for (name, value) in self.variables(|name| std::env::var_os(name)) {
            // SAFETY: the shim is single-threaded here; nothing else is
            // reading or writing the environment.
            unsafe { std::env::set_var(name, value) };
        }
    }

    /// Set only the roots on a command whose own `INCLUDE`, `LIB` and `PATH`
    /// are already a toolset's: the compile cache still needs them to tell
    /// system headers from the build's own.
    pub(crate) fn apply_roots_to_command(&self, command: &mut Command) {
        let roots = Self {
            lists: BTreeMap::new(),
            ..self.clone()
        };
        roots.apply_to_command(command);
    }

    /// Set the variables on a command that will run the compiler.
    pub(crate) fn apply_to_command(&self, command: &mut Command) {
        for (name, value) in self.variables(|name| std::env::var_os(name)) {
            command.env(name, value);
        }
    }
}

/// Compare two paths the way Windows does where that matters.
fn same_path(left: &Path, right: &Path) -> bool {
    Directories::new(canonicalize).contains(std::slice::from_ref(&left), right)
}

fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// Looks directories up in lists, resolving each spelling on the filesystem at
/// most once: every shimmed compile merges lists as long as `PATH`, and a
/// resolution per comparison grows with the square of that.
struct Directories<R> {
    resolve: R,
    /// What each spelling compares as, keyed by its exact text: paths that are
    /// equal as `Path`s can still resolve differently (`file` and `file/`).
    keys: HashMap<OsString, String>,
}

impl<R: Fn(&Path) -> io::Result<PathBuf>> Directories<R> {
    fn new(resolve: R) -> Self {
        Self {
            resolve,
            keys: HashMap::new(),
        }
    }

    /// Whether `list` names `path`, in this spelling or another.
    fn contains(&mut self, list: &[impl AsRef<Path>], path: &Path) -> bool {
        // Equal paths need no resolving.
        if list.iter().any(|entry| entry.as_ref() == path) {
            return true;
        }
        let key = self.key(path).to_owned();
        list.iter().any(|entry| self.key(entry.as_ref()) == key)
    }

    fn key(&mut self, path: &Path) -> &str {
        if !self.keys.contains_key(path.as_os_str()) {
            let resolved = (self.resolve)(path).unwrap_or_else(|_| path.to_path_buf());
            let mut key = resolved
                .to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_string();
            if cfg!(windows) {
                key.make_ascii_lowercase();
            }
            self.keys.insert(path.as_os_str().to_owned(), key);
        }
        &self.keys[path.as_os_str()]
    }
}

/// The architecture `find_msvc_tools` takes for a host triple, when that host
/// is MSVC and safe to pin to `cl.exe` via `HOST_CC`.
///
/// Windows ARM64 (`aarch64`, `arm64ec`) is excluded: crates with ARM64 `.S`
/// assembly (such as `aws-lc-sys`) cannot be compiled by `cl.exe` and rely on
/// `HOST_CC` and `CC` remaining unset so they can auto-select `clang-cl`.
/// Pinning `HOST_CC` to a `cl.exe` shim forces them onto `cl.exe`, which
/// ignores `.S` inputs and fails when archiving with `LNK1181`.
pub(crate) fn msvc_host_architecture(host: &str) -> Option<&str> {
    let (architecture, rest) = host.split_once('-')?;
    (rest.ends_with("-msvc") && !matches!(architecture, "aarch64" | "arm64ec"))
        .then_some(architecture)
}

/// Find the host `cl.exe` the way the `cc` crate does, for a build whose
/// selected compiler reports `host`.
pub(crate) fn find(host: &str) -> Option<MsvcEnvironment> {
    let architecture = msvc_host_architecture(host)?;
    let tool = find_msvc_tools::find_tool(architecture, "cl.exe")?;
    if tool.is_clang_cl() {
        return None;
    }
    let inherited = |name: &str| std::env::var_os(name);
    let env = tool
        .env()
        .into_iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<Vec<_>>();
    from_tool(tool.path(), &env, inherited)
}

/// Build the environment from what `find_msvc_tools` reported.
///
/// Its list variables already hold the inherited entries after its own, which
/// is right to hand a child directly but not to record: only the entries it
/// added are kept, so the shim puts them in front of whatever it inherits
/// when it runs.
fn from_tool(
    compiler: &Path,
    env: &[(OsString, OsString)],
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Option<MsvcEnvironment> {
    from_tool_with(
        compiler,
        env,
        inherited,
        &mut Directories::new(canonicalize),
    )
}

fn from_tool_with<R: Fn(&Path) -> io::Result<PathBuf>>(
    compiler: &Path,
    env: &[(OsString, OsString)],
    inherited: impl Fn(&str) -> Option<OsString>,
    known: &mut Directories<R>,
) -> Option<MsvcEnvironment> {
    let mut found = MsvcEnvironment {
        compiler: compiler.to_path_buf(),
        ..MsvcEnvironment::default()
    };
    for (name, value) in env {
        let name = name.to_string_lossy().into_owned();
        if LISTS.contains(&name.as_str()) {
            let before = inherited(&name).unwrap_or_default();
            let before = std::env::split_paths(&before).collect::<Vec<_>>();
            let added = std::env::split_paths(value)
                .filter(|entry| !entry.as_os_str().is_empty() && !known.contains(&before, entry))
                .collect::<Vec<_>>();
            if !added.is_empty() {
                found.lists.insert(name, added);
            }
        } else if name == "Platform" {
            found
                .values
                .insert(name, value.to_string_lossy().into_owned());
        }
    }
    // Every header directory the finder lists, not only the ones it added: a
    // toolset or SDK already in the inherited `INCLUDE` still names its roots.
    let include = env
        .iter()
        .find(|(name, _)| name == "INCLUDE")
        .map(|(_, value)| std::env::split_paths(value).collect::<Vec<_>>())
        .unwrap_or_default();
    for (variable, root) in roots(compiler, &include) {
        found.values.insert(variable.into(), root);
    }
    Some(found)
}

/// The roots `vcvars` would export for this compiler and these header
/// directories.
fn roots(compiler: &Path, include: &[PathBuf]) -> Vec<(&'static str, String)> {
    let mut roots = Vec::new();
    // `...\VC\Tools\MSVC\<version>\bin\Hostx64\x64\cl.exe` and the headers
    // under it both sit below `VC`.
    let in_vc = std::iter::once(compiler).chain(include.iter().map(PathBuf::as_path));
    for path in in_vc {
        if let Some(vc) = ancestor_named(path, "VC") {
            roots.push(("VCINSTALLDIR", with_separator(&vc)));
            break;
        }
    }
    // `...\Windows Kits\10\Include\<version>\{ucrt,um,shared,winrt}`.
    for directory in include {
        let Some(kit) =
            ancestor_named(directory, "Include").and_then(|d| d.parent().map(Path::to_path_buf))
        else {
            continue;
        };
        let leaf = directory
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let variable = if leaf == "ucrt" {
            "UniversalCRTSdkDir"
        } else if matches!(leaf.as_str(), "um" | "shared" | "winrt" | "cppwinrt") {
            "WindowsSdkDir"
        } else {
            continue;
        };
        if !roots.iter().any(|(existing, _)| *existing == variable) {
            roots.push((variable, with_separator(&kit)));
        }
    }
    roots
}

/// The nearest ancestor of `path`, or `path` itself, whose name is `name`
/// (ignoring case), as a path ending at that component.
fn ancestor_named(path: &Path, name: &str) -> Option<PathBuf> {
    path.ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|file| file.to_string_lossy().eq_ignore_ascii_case(name))
        })
        .map(Path::to_path_buf)
}

/// vcvars ends each root with a separator, and the `cc` crate's own variables
/// do too.
fn with_separator(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if text.ends_with(['\\', '/']) {
        text
    } else {
        format!("{text}{}", std::path::MAIN_SEPARATOR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(value: &str) -> OsString {
        value.into()
    }

    #[test]
    fn only_msvc_hosts_get_a_lookup() {
        assert_eq!(
            msvc_host_architecture("x86_64-pc-windows-msvc"),
            Some("x86_64")
        );
        assert_eq!(msvc_host_architecture("i686-pc-windows-msvc"), Some("i686"));
        assert_eq!(msvc_host_architecture("aarch64-pc-windows-msvc"), None);
        assert_eq!(msvc_host_architecture("arm64ec-pc-windows-msvc"), None);
        assert_eq!(msvc_host_architecture("x86_64-pc-windows-gnu"), None);
        assert_eq!(msvc_host_architecture("x86_64-unknown-linux-gnu"), None);
        assert_eq!(msvc_host_architecture("x86_64-apple-darwin"), None);
    }

    #[test]
    fn a_windows_gnu_host_finds_nothing() {
        assert!(find("x86_64-pc-windows-gnu").is_none());
    }

    #[test]
    fn a_windows_arm64_msvc_host_finds_nothing() {
        assert!(find("aarch64-pc-windows-msvc").is_none());
        assert!(find("arm64ec-pc-windows-msvc").is_none());
    }

    #[test]
    fn derives_the_roots_vcvars_exports() {
        let compiler = Path::new("/vs/2022/Community/VC/Tools/MSVC/14.40/bin/Hostx64/x64/cl.exe");
        let include = [
            PathBuf::from("/vs/2022/Community/VC/Tools/MSVC/14.40/include"),
            PathBuf::from("/kits/Windows Kits/10/Include/10.0.22621.0/ucrt"),
            PathBuf::from("/kits/Windows Kits/10/Include/10.0.22621.0/um"),
        ];
        let roots = roots(compiler, &include);
        let get = |name: &str| roots.iter().find(|(key, _)| *key == name).map(|(_, v)| v);
        let separator = std::path::MAIN_SEPARATOR;
        assert_eq!(
            get("VCINSTALLDIR"),
            Some(&format!("/vs/2022/Community/VC{separator}"))
        );
        assert_eq!(
            get("WindowsSdkDir"),
            Some(&format!("/kits/Windows Kits/10{separator}"))
        );
        assert_eq!(
            get("UniversalCRTSdkDir"),
            Some(&format!("/kits/Windows Kits/10{separator}"))
        );
    }

    #[test]
    fn keeps_only_the_entries_the_finder_added() {
        let inherited = |name: &str| (name == "PATH").then(|| os("/usr/bin"));
        let path = std::env::join_paths(["/vs/bin", "/usr/bin"]).unwrap();
        let include = std::env::join_paths(["/vs/VC/Tools/MSVC/1/include"]).unwrap();
        let found = from_tool(
            Path::new("/vs/VC/Tools/MSVC/1/bin/Hostx64/x64/cl.exe"),
            &[
                (os("PATH"), path),
                (os("INCLUDE"), include),
                (os("Platform"), os("X64")),
            ],
            inherited,
        )
        .unwrap();
        assert_eq!(found.lists["PATH"], [PathBuf::from("/vs/bin")]);
        assert_eq!(
            found.lists["INCLUDE"],
            [PathBuf::from("/vs/VC/Tools/MSVC/1/include")]
        );
        assert_eq!(found.values["Platform"], "X64");
        assert!(found.values.contains_key("VCINSTALLDIR"));
    }

    #[test]
    fn puts_its_directories_in_front_and_leaves_a_caller_root_alone() {
        let environment = MsvcEnvironment {
            compiler: "/vs/cl.exe".into(),
            lists: BTreeMap::from([("PATH".into(), vec![PathBuf::from("/vs/bin")])]),
            values: BTreeMap::from([
                ("VCINSTALLDIR".into(), "/vs/VC/".into()),
                ("WindowsSdkDir".into(), "/kit/".into()),
            ]),
        };
        let inherited = |name: &str| match name {
            "PATH" => Some(os("/usr/bin")),
            "WindowsSdkDir" => Some(os("/theirs/")),
            _ => None,
        };
        let variables = environment.variables(inherited);
        let get = |name: &str| variables.iter().find(|(key, _)| key == name);
        assert_eq!(
            get("PATH").unwrap().1,
            std::env::join_paths(["/vs/bin", "/usr/bin"]).unwrap()
        );
        assert_eq!(get("VCINSTALLDIR").unwrap().1, os("/vs/VC/"));
        assert!(get("WindowsSdkDir").is_none());
    }

    /// The list `variables` builds from a toolset's `PATH` and an inherited one.
    fn merged(toolset: &[PathBuf], inherited: &[PathBuf]) -> Vec<PathBuf> {
        let environment = MsvcEnvironment {
            lists: BTreeMap::from([("PATH".into(), toolset.to_vec())]),
            ..MsvcEnvironment::default()
        };
        let inherited = std::env::join_paths(inherited).unwrap();
        let variables = environment.variables(|_| Some(inherited.clone()));
        std::env::split_paths(&variables[0].1).collect()
    }

    #[test]
    fn drops_other_spellings_of_a_directory() {
        let temp = tempfile::tempdir().unwrap();
        // Not canonicalized: Windows' verbatim form would not resolve `..`.
        let root = temp.path().to_path_buf();
        let tool = root.join("tool");
        let other = root.join("Other");
        std::fs::create_dir_all(&tool).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let spelled = |text: &str| PathBuf::from(text);

        let toolset = [tool.clone(), spelled("/no/such/bin")];
        let inherited = [
            // Spellings of the toolset's directories.
            tool.join(""),
            tool.join("..").join("tool"),
            spelled("/no/such/bin/"),
            spelled("/no//such/./bin"),
            spelled("\\no\\such\\bin"),
            spelled(""),
            // New directories, each followed by another spelling of it.
            other.clone(),
            other.join(""),
            spelled("/missing/dir"),
            spelled("/missing/dir"),
            spelled("/missing/dir\\"),
        ];
        assert_eq!(
            merged(&toolset, &inherited),
            [
                tool.clone(),
                spelled("/no/such/bin"),
                other.clone(),
                spelled("/missing/dir"),
            ]
        );

        // Case is ignored only on Windows, whether or not the path exists.
        // macOS has its own say about the case of one that does.
        let mut shouted = vec![spelled("/NO/SUCH/BIN")];
        if !cfg!(target_os = "macos") {
            shouted.push(root.join("TOOL"));
        }
        let mut expected = toolset.to_vec();
        if !cfg!(windows) {
            expected.extend(shouted.clone());
        }
        assert_eq!(merged(&toolset, &shouted), expected);
    }

    #[cfg(unix)]
    #[test]
    fn drops_a_link_to_a_directory_already_listed() {
        let temp = tempfile::tempdir().unwrap();
        let tool = temp.path().join("tool");
        let link = temp.path().join("link");
        std::fs::create_dir(&tool).unwrap();
        std::os::unix::fs::symlink(&tool, &link).unwrap();
        let toolset = std::slice::from_ref(&tool);
        assert_eq!(merged(toolset, std::slice::from_ref(&link)), toolset);
        assert!(same_path(&link, &tool));
    }

    #[test]
    fn resolves_each_directory_once() {
        let resolved = std::cell::RefCell::new(Vec::new());
        let resolve = |path: &Path| {
            resolved.borrow_mut().push(path.as_os_str().to_owned());
            Err(io::ErrorKind::NotFound.into())
        };
        let paths = ["/vs/bin", "/a", "/b", "/a/", "/c", "/a/", "/b", "/vs/bin/"];
        let joined = std::env::join_paths(paths).unwrap();
        let assert_once = || {
            let mut seen = resolved.take();
            let total = seen.len();
            seen.sort();
            seen.dedup();
            assert_eq!(seen.len(), total, "{seen:?}");
            assert!(total > 0);
        };

        let environment = MsvcEnvironment {
            lists: BTreeMap::from([
                ("LIB".into(), vec![PathBuf::from("/vs/bin")]),
                ("PATH".into(), vec![PathBuf::from("/vs/bin")]),
            ]),
            ..MsvcEnvironment::default()
        };
        environment.variables_with(|_| Some(joined.clone()), &mut Directories::new(resolve));
        assert_once();

        from_tool_with(
            Path::new("/vs/cl.exe"),
            &[(os("PATH"), joined.clone())],
            |_| Some(std::env::join_paths(["/x", "/y", "/z"]).unwrap()),
            &mut Directories::new(resolve),
        );
        assert_once();
    }

    #[test]
    fn roots_come_from_headers_the_environment_already_lists() {
        let include = std::env::join_paths([
            "/vs/VC/Tools/MSVC/1/include",
            "/kits/Windows Kits/10/Include/10.0.1/ucrt",
        ])
        .unwrap();
        let inherited = |name: &str| (name == "INCLUDE").then(|| include.clone());
        let found = from_tool(
            Path::new("/vs/VC/Tools/MSVC/1/bin/Hostx64/x64/cl.exe"),
            &[(os("INCLUDE"), include.clone())],
            inherited,
        )
        .unwrap();
        assert!(!found.lists.contains_key("INCLUDE"));
        assert!(found.values.contains_key("VCINSTALLDIR"));
        assert!(found.values.contains_key("UniversalCRTSdkDir"));
    }

    #[test]
    fn a_bare_name_can_be_this_compiler() {
        let environment = MsvcEnvironment {
            compiler: "/vs/VC/bin/cl.exe".into(),
            ..MsvcEnvironment::default()
        };
        assert!(environment.names_compiler(OsStr::new("cl")));
        assert!(environment.names_compiler(OsStr::new("CL.EXE")));
        assert!(environment.names_compiler(OsStr::new("/vs/VC/bin/cl.exe")));
        assert!(!environment.names_compiler(OsStr::new("clang-cl")));
        assert!(!environment.names_compiler(OsStr::new("/other/cl.exe")));
    }

    #[test]
    fn applies_only_to_its_own_compiler() {
        let environment = MsvcEnvironment {
            compiler: "/vs/cl.exe".into(),
            ..MsvcEnvironment::default()
        };
        assert!(environment.is_for(OsStr::new("/vs/cl.exe")));
        assert!(!environment.is_for(OsStr::new("/other/cl.exe")));
    }

    #[test]
    fn round_trips_through_the_environment() {
        let environment = MsvcEnvironment {
            compiler: "/vs/cl.exe".into(),
            lists: BTreeMap::from([("INCLUDE".into(), vec![PathBuf::from("/vs/include")])]),
            values: BTreeMap::from([("Platform".into(), "X64".into())]),
        };
        let encoded = environment.encode().unwrap();
        assert_eq!(MsvcEnvironment::decode(&encoded), Some(environment));
    }

    #[test]
    fn recognizes_headers_a_cross_build_already_lists() {
        let sdk = std::env::join_paths(["/kits/Windows Kits/10/Include/10.0.1/ucrt"]).unwrap();
        let toolset = std::env::join_paths(["/x/VC/Tools/MSVC/14.4/include"]).unwrap();
        let other = std::env::join_paths(["/usr/include"]).unwrap();
        assert!(MsvcEnvironment::include_has_headers(&sdk));
        assert!(MsvcEnvironment::include_has_headers(&toolset));
        for directory in [
            "/kits/Windows Kits/10/Include/10.0.1/um/",
            "/kits/Windows Kits/10/Include/10.0.1/winrt",
            "/kits/Windows Kits/10/Include/10.0.1/cppwinrt",
        ] {
            let include = std::env::join_paths([directory]).unwrap();
            assert!(
                MsvcEnvironment::include_has_headers(&include),
                "{directory}"
            );
        }
        assert!(!MsvcEnvironment::include_has_headers(&other));
        assert!(!MsvcEnvironment::include_has_headers(OsStr::new("")));
    }
}
