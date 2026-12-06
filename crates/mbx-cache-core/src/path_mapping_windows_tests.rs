//! What a path's key spelling is on Windows, for every way of naming a file
//! that reaches a compiler command line or a dep-info file.
//!
//! Each case is asked four ways and all four must agree: through the plain
//! `canonicalize` call, through a memo that has resolved other paths already,
//! through a memo that has resolved nothing, and through the call that
//! resolves the mapping roots and the path with one memo.

use super::*;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};

/// A workspace under a temporary directory, with its key mapping.
struct Fixture {
    _directory: tempfile::TempDir,
    /// The temporary directory spelled as it is on disk, but not verbatim:
    /// what a build passes when nothing about its checkout is unusual. The
    /// system's own name for it may go through a short alias, which is one
    /// of the cases below and not the start of every one.
    written: PathBuf,
    /// The same directory as `canonicalize` names it.
    root: PathBuf,
    /// The mapping roots as written, and as `canonicalize` names them.
    unresolved: Vec<PathMapping>,
    mappings: Vec<PathMapping>,
    aliases: PathAliases,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let written = unprefixed(&root);
        let physical = written.join("physical");
        std::fs::create_dir_all(physical.join("src")).unwrap();
        std::fs::write(physical.join("src").join("lib.rs"), "").unwrap();
        std::fs::write(physical.join("src").join("main.rs"), "").unwrap();
        std::fs::write(physical.join("real.rs"), "").unwrap();
        let unresolved = vec![
            PathMapping::new(physical, "workspace"),
            PathMapping::new(&written, "outside"),
        ];
        let mappings = resolve_path_mappings(&unresolved);
        // A memo that has been used: it holds the directories of the
        // workspace, as one does by the time a compilation's later inputs
        // are asked for.
        let aliases = PathAliases::default();
        for seen in ["physical\\src\\lib.rs", "physical\\real.rs"] {
            normalize_resolved_mapped_path_with(&aliases, &written.join(seen), &written, &mappings)
                .unwrap();
        }
        Self {
            _directory: directory,
            written,
            root,
            unresolved,
            mappings,
            aliases,
        }
    }

    /// The key spelling of `path`, which the plain call, this fixture's memo
    /// and a new memo must all give.
    fn key(&self, path: impl AsRef<Path>) -> String {
        let path = path.as_ref();
        let spell = |result: Result<String, PathNormalizationError>| {
            result.unwrap_or_else(|error| format!("error: {error}"))
        };
        let plain = spell(normalize_resolved_mapped_path(
            path,
            &self.written,
            &self.mappings,
        ));
        let remembered = spell(normalize_resolved_mapped_path_with(
            &self.aliases,
            path,
            &self.written,
            &self.mappings,
        ));
        let fresh = spell(normalize_resolved_mapped_path_with(
            &PathAliases::default(),
            path,
            &self.written,
            &self.mappings,
        ));
        let whole = spell(normalize_mapped_path(path, &self.written, &self.unresolved));
        assert_eq!(remembered, plain, "through a used memo: {}", path.display());
        assert_eq!(fresh, plain, "through a new memo: {}", path.display());
        assert_eq!(whole, plain, "roots and path at once: {}", path.display());
        plain
    }

    fn physical(&self) -> PathBuf {
        self.written.join("physical")
    }
}

fn junction(link: &Path, target: &Path) {
    let output = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Create a symbolic link, or report that this account may not.
fn symlink(target: &Path, link: &Path, directory: bool) -> bool {
    let created = if directory {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    };
    match created {
        Ok(()) => true,
        // ERROR_PRIVILEGE_NOT_HELD: neither an administrator nor Developer Mode.
        Err(error) if error.raw_os_error() == Some(1314) => {
            eprintln!("skipped: this account may not create symbolic links");
            false
        }
        Err(error) => panic!("symlink {}: {error}", link.display()),
    }
}

/// The 8.3 spelling of an existing path, when its volume keeps short names.
fn short_spelling(path: &Path) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut buffer = vec![0_u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `buffer` is writable for the
    // length passed.
    let length = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), 1024) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let short = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]));
    (short != path).then_some(short)
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

/// A verbatim path as it is usually written: `C:\dir` for `\\?\C:\dir`, and
/// `\\server\share\dir` for `\\?\UNC\server\share\dir`.
fn unprefixed(verbatim: &Path) -> PathBuf {
    let spelled = text(verbatim);
    if let Some(share) = spelled.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{share}"))
    } else if let Some(local) = spelled.strip_prefix(r"\\?\") {
        PathBuf::from(local)
    } else {
        verbatim.to_path_buf()
    }
}

#[test]
fn files_beside_each_other_and_files_not_there_yet() {
    let fixture = Fixture::new();
    let source = fixture.physical().join("src");
    assert_eq!(
        fixture.key(source.join("lib.rs")),
        "${workspace}/src/lib.rs"
    );
    assert_eq!(
        fixture.key(source.join("main.rs")),
        "${workspace}/src/main.rs"
    );
    assert_eq!(fixture.key(&source), "${workspace}/src");
    assert_eq!(fixture.key(fixture.physical()), "${workspace}");
    assert_eq!(
        fixture.key(Path::new("physical/real.rs")),
        "${workspace}/real.rs"
    );
    // A suffix that does not exist yet is kept as written.
    assert_eq!(
        fixture.key(source.join("missing.rs")),
        "${workspace}/src/missing.rs"
    );
    assert_eq!(
        fixture.key(
            fixture
                .physical()
                .join("target")
                .join("deps")
                .join("out.rlib")
        ),
        "${workspace}/target/deps/out.rlib"
    );
    // A file created after its directory was first resolved.
    std::fs::write(source.join("late.rs"), "").unwrap();
    assert_eq!(
        fixture.key(source.join("late.rs")),
        "${workspace}/src/late.rs"
    );
}

#[test]
fn junctions_in_the_middle_and_at_the_end_of_a_path() {
    let fixture = Fixture::new();
    let alias = fixture.written.join("alias");
    junction(&alias, &fixture.physical());
    let inner = fixture.physical().join("inner");
    junction(&inner, &fixture.physical().join("src"));

    assert_eq!(
        fixture.key(alias.join("src").join("lib.rs")),
        "${workspace}/src/lib.rs"
    );
    assert_eq!(fixture.key(&alias), "${workspace}");
    assert_eq!(
        fixture.key(alias.join("src").join("missing.rs")),
        "${workspace}/src/missing.rs"
    );
    assert_eq!(fixture.key(&inner), "${workspace}/src");
    assert_eq!(fixture.key(inner.join("lib.rs")), "${workspace}/src/lib.rs");
    assert_eq!(
        fixture.key(alias.join("inner").join("main.rs")),
        "${workspace}/src/main.rs"
    );
    // A junction whose target is gone resolves to nothing, so it stays as
    // written like any other name that cannot be opened.
    let dangling = fixture.physical().join("dangling");
    std::fs::create_dir(fixture.written.join("gone")).unwrap();
    junction(&dangling, &fixture.written.join("gone"));
    std::fs::remove_dir(fixture.written.join("gone")).unwrap();
    assert_eq!(
        fixture.key(dangling.join("lib.rs")),
        "${workspace}/dangling/lib.rs"
    );
}

#[test]
fn symbolic_links_to_files_and_directories() {
    let fixture = Fixture::new();
    let physical = fixture.physical();
    if !symlink(&physical.join("real.rs"), &physical.join("link.rs"), false) {
        return;
    }
    assert!(symlink(
        &physical.join("src"),
        &physical.join("sources"),
        true
    ));
    assert!(symlink(
        Path::new("real.rs"),
        &physical.join("relative.rs"),
        false
    ));
    assert!(symlink(
        Path::new("absent.rs"),
        &physical.join("dangling.rs"),
        false
    ));

    assert_eq!(
        fixture.key(physical.join("link.rs")),
        "${workspace}/real.rs"
    );
    assert_eq!(
        fixture.key(physical.join("relative.rs")),
        "${workspace}/real.rs"
    );
    assert_eq!(fixture.key(physical.join("sources")), "${workspace}/src");
    assert_eq!(
        fixture.key(physical.join("sources").join("lib.rs")),
        "${workspace}/src/lib.rs"
    );
    assert_eq!(
        fixture.key(physical.join("dangling.rs")),
        "${workspace}/dangling.rs"
    );
}

#[test]
fn another_case_of_the_drive_letter_and_of_names() {
    let fixture = Fixture::new();
    let lib = fixture.physical().join("src").join("lib.rs");
    let upper = text(&lib).to_uppercase();
    let lower = text(&lib).to_lowercase();
    assert_eq!(fixture.key(&upper), "${workspace}/src/lib.rs");
    assert_eq!(fixture.key(&lower), "${workspace}/src/lib.rs");
    // Only the last name in another case, and only the directories.
    assert_eq!(
        fixture.key(fixture.physical().join("src").join("LIB.RS")),
        "${workspace}/src/lib.rs"
    );
    assert_eq!(
        fixture.key(fixture.physical().join("SRC").join("lib.rs")),
        "${workspace}/src/lib.rs"
    );
    // A name that is not there keeps the case it was written in, beneath a
    // directory that takes the case it has on disk.
    assert_eq!(
        fixture.key(fixture.physical().join("SRC").join("Missing.RS")),
        "${workspace}/src/Missing.RS"
    );
    assert_eq!(
        fixture.key(text(&lib).replace('\\', "/")),
        "${workspace}/src/lib.rs"
    );
}

#[test]
fn verbatim_spellings() {
    let fixture = Fixture::new();
    let verbatim = fixture.root.join("physical").join("src").join("lib.rs");
    assert!(text(&verbatim).starts_with(r"\\?\"));
    assert_eq!(fixture.key(&verbatim), "${workspace}/src/lib.rs");
    assert_eq!(
        fixture.key(text(&verbatim).to_uppercase()),
        "${workspace}/src/lib.rs"
    );
    assert_eq!(
        fixture.key(fixture.root.join("physical").join("src").join("missing.rs")),
        "${workspace}/src/missing.rs"
    );
    assert_eq!(fixture.key(fixture.root.join("physical")), "${workspace}");
}

#[test]
fn short_names() {
    let fixture = Fixture::new();
    let directory = fixture.physical().join("a rather long directory name");
    std::fs::create_dir(&directory).unwrap();
    let file = directory.join("a rather long file name.rs");
    std::fs::write(&file, "").unwrap();
    let Some(short) = short_spelling(&file) else {
        eprintln!("skipped: this volume keeps no short names");
        return;
    };
    let expected = "${workspace}/a rather long directory name/a rather long file name.rs";
    assert_eq!(fixture.key(&short), expected);
    // The short name of the file beneath the long name of its directory, and
    // the other way around.
    assert_eq!(
        fixture.key(directory.join(short.file_name().unwrap())),
        expected
    );
    assert_eq!(
        fixture.key(short.parent().unwrap().join("a rather long file name.rs")),
        expected
    );
    assert_eq!(
        fixture.key(short.parent().unwrap().join("missing file name.rs")),
        "${workspace}/a rather long directory name/missing file name.rs"
    );
}

#[test]
fn names_win32_rewrites_before_opening_them() {
    let fixture = Fixture::new();
    let source = fixture.physical().join("src");
    let spelled = |name: &str| PathBuf::from(format!("{}\\{name}", text(&source)));
    // Trailing dots and spaces are dropped, so these open `lib.rs`.
    assert_eq!(fixture.key(spelled("lib.rs.")), "${workspace}/src/lib.rs");
    assert_eq!(fixture.key(spelled("lib.rs ")), "${workspace}/src/lib.rs");
    // Whatever a device name, a wildcard or a stream resolves to on this
    // version of Windows, the memo gives the same.
    for name in [
        "NUL",
        "nul.txt",
        "CON",
        "COM1",
        "lpt9.log",
        "aux",
        "li*.rs",
        "lib.r?",
        "lib.rs::$DATA",
        "lib.rs:stream",
        "<",
        "lib\"rs",
    ] {
        fixture.key(spelled(name));
    }

    // A verbatim path can create an entry whose name ends in a dot. The path
    // without the prefix does not open it: it opens the name without the dot.
    let dotted = fixture.root.join("physical").join("src").join("odd.");
    if std::fs::write(&dotted, "").is_err() {
        eprintln!("skipped: this volume refuses a name ending in a dot");
        return;
    }
    assert_eq!(fixture.key(&dotted), "${workspace}/src/odd.");
    assert_eq!(fixture.key(spelled("odd.")), "${workspace}/src/odd.");
    std::fs::write(source.join("odd"), "").unwrap();
    assert_eq!(fixture.key(spelled("odd.")), "${workspace}/src/odd");
    assert_eq!(fixture.key(&dotted), "${workspace}/src/odd.");
}

#[test]
fn hard_links_keep_the_name_they_were_asked_by() {
    let fixture = Fixture::new();
    let physical = fixture.physical();
    let linked = physical.join("src").join("linked.rs");
    if let Err(error) = std::fs::hard_link(physical.join("real.rs"), &linked) {
        eprintln!("skipped: this volume refuses hard links: {error}");
        return;
    }
    assert_eq!(fixture.key(&linked), "${workspace}/src/linked.rs");
    assert_eq!(
        fixture.key(physical.join("real.rs")),
        "${workspace}/real.rs"
    );
}

#[test]
fn an_entry_replaced_while_one_memo_is_in_use() {
    let fixture = Fixture::new();
    let physical = fixture.physical();
    let generated = physical.join("generated");
    std::fs::create_dir(&generated).unwrap();
    std::fs::write(generated.join("out.rs"), "").unwrap();
    assert_eq!(fixture.key(&generated), "${workspace}/generated");
    assert_eq!(
        fixture.key(generated.join("out.rs")),
        "${workspace}/generated/out.rs"
    );

    // A file removed after it was resolved is a name that is not there.
    std::fs::remove_file(generated.join("out.rs")).unwrap();
    assert_eq!(
        fixture.key(generated.join("out.rs")),
        "${workspace}/generated/out.rs"
    );

    // The directory removed and made again in the same place: what it holds
    // now is what is found.
    std::fs::remove_dir_all(&generated).unwrap();
    std::fs::create_dir(&generated).unwrap();
    std::fs::write(generated.join("New.rs"), "").unwrap();
    assert_eq!(
        fixture.key(generated.join("new.rs")),
        "${workspace}/generated/New.rs"
    );
    assert_eq!(
        fixture.key(generated.join("out.rs")),
        "${workspace}/generated/out.rs"
    );

    // The directory replaced by a junction to another one: asked for by its
    // own name it is the other directory at once.
    std::fs::remove_dir_all(&generated).unwrap();
    junction(&generated, &physical.join("src"));
    assert_eq!(fixture.key(&generated), "${workspace}/src");

    // A file replaced by a link to another file.
    let replaced = physical.join("src").join("main.rs");
    assert_eq!(fixture.key(&replaced), "${workspace}/src/main.rs");
    std::fs::remove_file(&replaced).unwrap();
    if symlink(&physical.join("real.rs"), &replaced, false) {
        assert_eq!(fixture.key(&replaced), "${workspace}/real.rs");
    }
}

#[test]
fn a_retargeted_junction_is_seen_by_the_next_caller() {
    let fixture = Fixture::new();
    for name in ["one", "two"] {
        std::fs::create_dir_all(fixture.written.join(name).join("src")).unwrap();
        std::fs::write(fixture.written.join(name).join("src").join("lib.rs"), "").unwrap();
    }
    let alias = fixture.written.join("alias");
    junction(&alias, &fixture.written.join("one"));
    let input = alias.join("src").join("lib.rs");
    let normalize = |aliases: &PathAliases| {
        normalize_resolved_mapped_path_with(aliases, &input, &fixture.written, &fixture.mappings)
            .unwrap()
    };

    let first = PathAliases::default();
    assert_eq!(normalize(&first), "${outside}/one/src/lib.rs");
    std::fs::remove_dir(&alias).unwrap();
    junction(&alias, &fixture.written.join("two"));
    // The memo that resolved it is the caller's, and a new caller starts
    // from the filesystem.
    assert_eq!(
        normalize(&PathAliases::default()),
        "${outside}/two/src/lib.rs"
    );
    assert_eq!(fixture.key(&input), "${outside}/two/src/lib.rs");
}

#[test]
fn a_share_names_the_same_files() {
    let fixture = Fixture::new();
    // `\\?\C:\rest` as `\\localhost\C$\rest`, which only an administrator can
    // open.
    let Some(rest) = text(&fixture.root).strip_prefix(r"\\?\").map(str::to_owned) else {
        return;
    };
    let (Some(drive), Some(tail)) = (rest.get(..1), rest.get(3..)) else {
        return;
    };
    if rest.get(1..3) != Some(r":\") {
        return;
    }
    let share = PathBuf::from(format!(r"\\localhost\{drive}$\{tail}"));
    if std::fs::metadata(&share).is_err() {
        eprintln!("skipped: the administrative share cannot be opened");
        return;
    }
    let mappings = resolve_path_mappings(&[PathMapping::new(share.join("physical"), "share")]);
    let key = |path: &Path| {
        let plain = normalize_resolved_mapped_path(path, &share, &mappings);
        let remembered =
            normalize_resolved_mapped_path_with(&fixture.aliases, path, &share, &mappings);
        assert_eq!(remembered, plain, "{}", path.display());
        plain.unwrap()
    };
    let source = share.join("physical").join("src");
    assert_eq!(key(&source.join("lib.rs")), "${share}/src/lib.rs");
    assert_eq!(key(&source.join("MAIN.RS")), "${share}/src/main.rs");
    assert_eq!(key(&source.join("missing.rs")), "${share}/src/missing.rs");
}

#[test]
fn a_directory_that_tells_case_apart() {
    let fixture = Fixture::new();
    let sensitive = fixture.physical().join("sensitive");
    std::fs::create_dir(&sensitive).unwrap();
    let enabled = std::process::Command::new("fsutil.exe")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&sensitive)
        .arg("enable")
        .output()
        .is_ok_and(|output| output.status.success());
    if !enabled {
        eprintln!("skipped: this system cannot make a directory case-sensitive");
        return;
    }
    std::fs::write(sensitive.join("Name.rs"), "upper").unwrap();
    std::fs::write(sensitive.join("name.rs"), "lower").unwrap();
    assert_eq!(
        fixture.key(sensitive.join("Name.rs")),
        "${workspace}/sensitive/Name.rs"
    );
    assert_eq!(
        fixture.key(sensitive.join("name.rs")),
        "${workspace}/sensitive/name.rs"
    );
    // Neither file: whatever the plain call makes of it, the memo agrees.
    fixture.key(sensitive.join("NAME.RS"));
}

#[test]
fn a_path_with_thousands_of_components() {
    let fixture = Fixture::new();
    let mut deep = fixture.physical().join("src");
    let mut expected = String::from("${workspace}/src");
    for _ in 0..4000 {
        deep.push("d");
        expected.push_str("/d");
    }
    assert_eq!(fixture.key(&deep), expected);
}

/// Run `icacls` on `path`, and say whether it did what was asked.
fn icacls(path: &Path, arguments: &[&str]) -> bool {
    std::process::Command::new("icacls.exe")
        .arg(path)
        .args(arguments)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Gives back the directories a test closed, so that they can be removed.
/// The outer one comes first: until it may be listed again, nothing can be
/// asked of the one inside it.
struct Reopen(Vec<PathBuf>);

impl Drop for Reopen {
    fn drop(&mut self) {
        for directory in &self.0 {
            icacls(directory, &["/remove:d", "*S-1-1-0"]);
        }
    }
}

#[test]
fn directories_that_may_not_be_listed_or_opened() {
    let fixture = Fixture::new();
    let closed = fixture.physical().join("closed");
    let inner = closed.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("lib.rs"), "").unwrap();
    // Everyone, by its well-known identifier, may list neither directory, and
    // may not ask what `inner` is. A file inside can still be opened by name.
    let reopen = Reopen(vec![closed.clone(), inner.clone()]);
    if !icacls(&closed, &["/deny", "*S-1-1-0:(RD)"])
        || !icacls(&inner, &["/deny", "*S-1-1-0:(RD,RA,REA)"])
    {
        eprintln!("skipped: this account may not change who reads a directory");
        return;
    }
    eprintln!(
        "closed directories: listing {}, the directory {}, a file in it {}",
        std::fs::read_dir(&closed)
            .map(|_| "allowed")
            .unwrap_or("denied"),
        std::fs::canonicalize(&inner)
            .map(|_| "opens")
            .unwrap_or("does not open"),
        std::fs::canonicalize(inner.join("lib.rs"))
            .map(|_| "opens")
            .unwrap_or("does not open"),
    );
    // Whatever this account is still allowed, the memo answers as the plain
    // call does: for the file, for a file that is not there, and for each
    // directory.
    assert_eq!(
        fixture.key(inner.join("lib.rs")),
        "${workspace}/closed/inner/lib.rs"
    );
    assert_eq!(
        fixture.key(inner.join("missing.rs")),
        "${workspace}/closed/inner/missing.rs"
    );
    assert_eq!(fixture.key(&inner), "${workspace}/closed/inner");
    assert_eq!(fixture.key(&closed), "${workspace}/closed");
    // And by another case, which only the plain call can settle.
    fixture.key(closed.join("INNER").join("LIB.RS"));
    // Nothing stays behind that the fixture could not remove.
    drop(reopen);
    std::fs::remove_dir_all(&closed).unwrap();
}

#[test]
fn a_junction_to_a_directory_at_another_depth() {
    let fixture = Fixture::new();
    // `shortcut` leads two directories down, and a `real.rs` is at both ends
    // of the directory above it.
    let shortcut = fixture.written.join("shortcut");
    junction(&shortcut, &fixture.physical().join("src"));
    std::fs::write(fixture.written.join("real.rs"), "").unwrap();
    assert_eq!(
        fixture.key(shortcut.join("lib.rs")),
        "${workspace}/src/lib.rs"
    );
    // What the junction resolved to says nothing about the directories
    // above it.
    assert_eq!(
        fixture.key(fixture.written.join("real.rs")),
        "${outside}/real.rs"
    );
    assert_eq!(
        fixture.key(fixture.physical().join("real.rs")),
        "${workspace}/real.rs"
    );
}

#[test]
fn only_directories_spelled_as_they_resolve_are_remembered() {
    let fixture = Fixture::new();
    let alias = fixture.written.join("alias");
    junction(&alias, &fixture.physical());
    let remembered = |path: PathBuf| {
        let aliases = PathAliases::default();
        normalize_resolved_mapped_path_with(&aliases, &path, &fixture.written, &fixture.mappings)
            .unwrap();
        let mut directories = aliases
            .directories
            .borrow()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        directories.sort();
        directories
    };
    let source = fixture.physical().join("src");
    let mut above = source
        .ancestors()
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    above.sort();
    // A file spelled as it is on disk: its directory and each one above.
    assert_eq!(remembered(source.join("lib.rs")), above);
    // A file that is not there: what is above the directory that is.
    above.retain(|directory| *directory != source);
    assert_eq!(remembered(source.join("missing.rs")), above);
    // Through a junction, or in another case: nothing.
    assert!(remembered(alias.join("src").join("lib.rs")).is_empty());
    assert!(remembered(PathBuf::from(text(&source.join("lib.rs")).to_uppercase())).is_empty());
}
