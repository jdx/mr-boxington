use super::*;

/// The probe has to describe the host it actually ran on, because a key that
/// cannot tell two hosts apart is what would let one restore the other's
/// binary.
#[test]
fn the_probe_describes_this_host() {
    let Ok(identity) = identity_without_agent() else {
        // No `cc` on this machine; there is nothing a native link could be
        // keyed on, which is the bypass the adapter already handles.
        return;
    };

    assert!(Path::new(&identity.driver).is_absolute());
    // Nothing in the key may be blank: every host whose probe answered with
    // nothing would otherwise agree on the same empty value.
    assert!(!identity.driver_version.is_empty());
    assert!(!identity.linker_version.is_empty());
    assert!(
        identity.crt_objects.values().all(|d| !d.key().is_empty()),
        "{identity:?}"
    );
    // One line, not the driver's whole banner: the rest lists emulations and
    // search paths that say nothing about which linker this is.
    assert!(!identity.driver_version.contains('\n') || identity.driver_version.lines().count() > 1);

    // Whatever the probes could not place is absent from the key, so the
    // inputs a link cannot be described without have to be present -- two
    // hosts failing the same probe would otherwise agree on a key without
    // either of them having pinned what it stood for. Written against whatever
    // this platform asks for rather than behind a `cfg`, so that the host this
    // does not run on still compiles it.
    for (required, what) in [
        (file_probes().startup, "what the link starts with"),
        (file_probes().libc, "the libc"),
    ] {
        assert!(
            required.is_empty()
                || required
                    .iter()
                    .any(|name| identity.crt_objects.contains_key(*name)),
            "a resolved identity must pin {what}: {identity:?}"
        );
    }
    if cfg!(target_os = "macos") {
        assert!(
            identity.sdk.is_some(),
            "a macOS host should identify its SDK: {identity:?}"
        );
    }
}

/// The identity is recorded as canonical JSON, and read back the same way.
#[test]
fn the_identity_round_trips_through_its_recorded_form() {
    let identity = LinkerIdentity {
        driver: "/usr/bin/cc".into(),
        driver_version: "cc version 14".into(),
        linker_version: "GNU ld 2.42".into(),
        crt_objects: BTreeMap::from([("crt1.o".into(), CacheDigest::blake3(b"crt"))]),
        sdk: None,
        deployment_target: Some("11.0".into()),
    };

    let recorded = canonical_json(&identity).unwrap();

    assert_eq!(
        serde_json::from_slice::<LinkerIdentity>(&recorded).unwrap(),
        identity
    );
}

/// Probe this host without the agent round-trip the real path memoizes through.
fn identity_without_agent() -> Result<LinkerIdentity> {
    let driver = which::which("cc")?;
    let search = search_dirs(&driver);
    probe(&driver, None, &[], search.as_ref()).map(|(identity, _)| identity)
}

#[test]
fn search_dirs_are_read_in_the_order_the_driver_looks() {
    // The driver separates its lists the way the host separates PATH.
    let separator = if cfg!(windows) { ';' } else { ':' };
    let text = format!(
        "install: /usr/lib/gcc/x86_64-linux-gnu/13/\nprograms: =/opt/x/{separator}/usr/libexec/gcc/x86_64-linux-gnu/13/\nlibraries: =/usr/lib/gcc/x86_64-linux-gnu/13/{separator}/lib/x86_64-linux-gnu/\n"
    );
    let dirs = parse_search_dirs(&text).expect("both lists are present");
    assert_eq!(
        dirs.programs,
        vec![
            PathBuf::from("/opt/x/"),
            PathBuf::from("/usr/libexec/gcc/x86_64-linux-gnu/13/")
        ]
    );
    assert_eq!(
        dirs.libraries,
        vec![
            PathBuf::from("/usr/lib/gcc/x86_64-linux-gnu/13/"),
            PathBuf::from("/lib/x86_64-linux-gnu/")
        ]
    );
    // An answer without both lists is no map, whichever language it is in.
    assert_eq!(parse_search_dirs("nothing here"), None);
    assert_eq!(
        parse_search_dirs("Programme: =/opt/x/\nBibliotheken: =/lib/\n"),
        None
    );
    assert_eq!(
        parse_search_dirs("programs: =/opt/x/\nlibraries: =\n"),
        None
    );
}

/// WSL sets `LIBRARY_PATH=/usr/lib/wsl/lib:`, and GCC searches the empty
/// element after the colon as the current directory, reporting it as `./`.
/// The driver searched relative to this process's working directory, so a
/// directory without a root comes back under it: a pin is checked later from
/// other working directories, where `./crt1.o` names some other file. A
/// directory with a root is left as the driver spelled it.
#[test]
fn rootless_search_dirs_are_placed_under_the_working_directory() {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let text = format!(
        "install: /usr/lib/gcc/x86_64-linux-gnu/15/\nprograms: =/usr/libexec/gcc/x86_64-linux-gnu/15/\nlibraries: =/usr/lib/wsl/lib/x86_64-linux-gnu/15/{separator}./x86_64-linux-gnu/15/{separator}./{separator}/usr/lib/gcc/x86_64-linux-gnu/15/\n"
    );
    let dirs = parse_search_dirs(&text).expect("both lists are present");
    let here = std::env::current_dir().unwrap();
    assert_eq!(
        dirs.libraries,
        vec![
            PathBuf::from("/usr/lib/wsl/lib/x86_64-linux-gnu/15/"),
            here.join("x86_64-linux-gnu").join("15"),
            here.clone(),
            PathBuf::from("/usr/lib/gcc/x86_64-linux-gnu/15/"),
        ]
    );
    assert!(dirs.libraries.iter().all(|directory| directory.has_root()));
    assert_eq!(
        dirs.programs,
        vec![PathBuf::from("/usr/libexec/gcc/x86_64-linux-gnu/15/")]
    );
}

/// An identity recorded under a search that reaches into the working
/// directory is keyed by that directory too, and one that does not is not:
/// a checkout must not answer for another's `./crt1.o`, while every checkout
/// shares an identity whose search never leaves the toolchain.
#[test]
fn a_search_through_the_working_directory_is_told_from_the_environment() {
    let environment = |library_path: Option<&str>| {
        BTreeMap::from([("LIBRARY_PATH".to_string(), library_path.map(str::to_owned))])
    };
    let search_depends_on_working_directory = |environment: &BTreeMap<String, Option<String>>| {
        super::search_depends_on_working_directory(|name| {
            environment
                .get(name)
                .and_then(|value| value.as_deref())
                .map(std::ffi::OsString::from)
        })
    };
    let separator = if cfg!(windows) { ";" } else { ":" };
    // WSL's default: the trailing separator is an empty element, which GCC
    // searches as the current directory.
    assert!(search_depends_on_working_directory(&environment(Some(
        &format!("/usr/lib/wsl/lib{separator}")
    ))));
    assert!(search_depends_on_working_directory(&environment(Some(
        &format!("/usr/lib/wsl/lib{separator}lib")
    ))));
    assert!(!search_depends_on_working_directory(&environment(Some(
        "/usr/lib/wsl/lib"
    ))));
    assert!(!search_depends_on_working_directory(&environment(None)));
    assert!(!search_depends_on_working_directory(&BTreeMap::new()));
    assert!(search_depends_on_working_directory(&BTreeMap::from([(
        "COMPILER_PATH".to_string(),
        Some("tools".to_string())
    )])));
    // A prefix is a single path, and one without a root moves the same way.
    let prefix =
        |value: &str| BTreeMap::from([("GCC_EXEC_PREFIX".to_string(), Some(value.to_string()))]);
    assert!(search_depends_on_working_directory(&prefix("gcc-")));
    assert!(!search_depends_on_working_directory(&prefix(
        "/usr/lib/gcc/"
    )));
}

/// A working directory keys the identity by its own bytes. Two directories a
/// lossy conversion would spell the same way must not share a key: their
/// drivers search different places.
#[test]
#[cfg(unix)]
fn working_directories_key_apart_even_when_not_utf8() {
    use std::os::unix::ffi::OsStrExt as _;
    assert_eq!(working_directory_key(Path::new("/work/app")), "/work/app");
    let first = PathBuf::from(OsStr::from_bytes(b"/work/\xff"));
    let second = PathBuf::from(OsStr::from_bytes(b"/work/\xfe"));
    assert_eq!(
        first.to_string_lossy(),
        second.to_string_lossy(),
        "the lossy spellings collide, which is the point"
    );
    assert_ne!(
        working_directory_key(&first),
        working_directory_key(&second)
    );
    assert!(working_directory_key(&first).starts_with("hex:"));
}

/// The driver receives `LIBRARY_PATH` as bytes, and searches a rootless
/// element in it whether or not the rest of the value is UTF-8. The check
/// reads it the same way, so such a value is not mistaken for an unset one.
#[test]
#[cfg(unix)]
fn a_rootless_element_is_found_in_a_search_variable_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt as _;
    let value = |bytes: &[u8]| {
        let value = std::ffi::OsString::from(OsStr::from_bytes(bytes));
        move |name: &str| (name == "LIBRARY_PATH").then(|| value.clone())
    };
    assert!(search_depends_on_working_directory(value(
        b"/usr/lib/\xff:"
    )));
    assert!(search_depends_on_working_directory(value(
        b"/usr/lib/\xff:lib"
    )));
    assert!(!search_depends_on_working_directory(value(
        b"/usr/lib/\xff:/usr/lib"
    )));
}

/// A candidate the search passed over because it could not run is pinned
/// with its permissions, so `chmod +x` is a change.
#[test]
#[cfg(unix)]
fn a_candidate_made_executable_breaks_its_pin() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let candidate = directory.path().join("ld");
    std::fs::write(&candidate, "not yet a linker").unwrap();
    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o644)).unwrap();
    let pin = PinnedFile::describe(&candidate).unwrap();
    assert!(pin.holds());
    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!pin.holds());
}

/// A program the driver found in one of its own directories is pinned with
/// every directory the driver looked in first, so a same-named file
/// appearing in one of them is noticed, and not with the ones after.
#[test]
#[cfg(unix)]
fn a_driver_named_program_pins_the_directories_searched_before_it() {
    let directory = tempfile::tempdir().unwrap();
    let (first, second, third) = (
        directory.path().join("first"),
        directory.path().join("second"),
        directory.path().join("third"),
    );
    for dir in [&first, &second, &third] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(second.join("ld"), "linker").unwrap();
    let search = SearchDirs {
        programs: vec![first.clone(), second.clone(), third.clone()],
        libraries: Vec::new(),
    };

    let located = Located::program(OsStr::new("ld"), &second.join("ld"), Some(&search)).unwrap();
    let pins = located.pins.clone().into_vec();
    assert_eq!(
        pins.iter().map(|pin| pin.path.clone()).collect::<Vec<_>>(),
        vec![first.join("ld"), second.join("ld")]
    );
    assert!(pins[0].state.is_none() && pins[1].state.is_some());

    // A shadow appearing where the search looked first breaks the pins.
    std::fs::write(first.join("ld"), "another linker").unwrap();
    assert!(!pins[0].holds() && pins[1].holds());

    // Without the map the program resolves as before and pins nothing.
    let unmapped = Located::program(OsStr::new("ld"), &second.join("ld"), None).unwrap();
    assert_eq!(unmapped.path, second.join("ld"));
    assert!(unmapped.pins.into_vec().is_empty());
}

/// A bare answer means the driver searched its own directories, found
/// nothing, and would leave it to PATH: those directories are pinned along
/// with the PATH candidates before the program.
#[test]
#[cfg(unix)]
fn a_bare_program_name_pins_the_driver_directories_and_the_path_search() {
    let directory = tempfile::tempdir().unwrap();
    let search = SearchDirs {
        programs: vec![directory.path().to_path_buf()],
        libraries: Vec::new(),
    };
    let shell = which::which("sh").unwrap();
    let located = Located::program(OsStr::new("sh"), Path::new("sh"), Some(&search)).unwrap();
    assert_eq!(located.path, shell);
    let pins = located.pins.into_vec();
    assert_eq!(
        pins.first().map(|pin| pin.path.clone()),
        Some(directory.path().join("sh"))
    );
    assert!(pins.first().is_some_and(|pin| pin.state.is_none()));
    assert_eq!(pins.last().map(|pin| pin.path.clone()), Some(shell));
}

/// A startup object is pinned with every library directory the driver
/// looked in before the one that held it.
#[test]
fn a_found_object_pins_the_library_directories_searched_before_it() {
    let directory = tempfile::tempdir().unwrap();
    let (early, late) = (
        directory.path().join("early"),
        directory.path().join("late"),
    );
    std::fs::create_dir_all(&late).unwrap();
    std::fs::create_dir_all(&early).unwrap();
    std::fs::write(late.join("crt1.o"), "startup").unwrap();
    let mut pins = Pins::default();
    pin_search(
        &mut pins,
        OsStr::new("crt1.o"),
        &late.join("crt1.o"),
        &[early.clone(), late.clone(), directory.path().join("never")],
    );
    assert_eq!(
        pins.into_vec()
            .iter()
            .map(|pin| (pin.path.clone(), pin.state.is_some()))
            .collect::<Vec<_>>(),
        vec![(early.join("crt1.o"), false), (late.join("crt1.o"), true)]
    );
}

#[cfg(unix)]
#[test]
fn a_search_stops_at_the_first_alias_of_the_found_object() {
    let directory = tempfile::tempdir().unwrap();
    let found = directory.path().join("crt1.o");
    std::fs::write(&found, "startup").unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(directory.path(), &alias).unwrap();
    let mut pins = Pins::default();
    pin_search(
        &mut pins,
        OsStr::new("crt1.o"),
        &found,
        &[alias.clone(), directory.path().to_owned()],
    );
    let files = pins.into_vec();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, alias.join("crt1.o"));
}

/// A file the filesystem will not describe leaves the identity unpinned
/// rather than unprobed: the link is as cacheable as it was, for this
/// session.
#[test]
#[cfg(unix)]
fn an_undescribable_file_unpins_without_failing() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let closed = directory.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let inside = closed.join("ld");
    let describable = std::fs::metadata(&inside)
        .map(|_| true)
        .unwrap_or_else(|error| error.kind() == std::io::ErrorKind::NotFound);
    let mut pins = Pins::default();
    pins.add(directory.path());
    pins.add(&inside);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Running as root sees through the mode; anyone else cannot describe it.
    if describable {
        assert_eq!(pins.into_vec().len(), 2);
    } else {
        assert!(pins.clone().into_vec().is_empty(), "{pins:?}");
        let mut more = Pins::default();
        more.add(directory.path());
        more.extend(pins);
        assert!(more.into_vec().is_empty());
    }
}

/// The files a probe pins are the ones it read, so that a session which
/// finds them unchanged can trust what an earlier one recorded.
#[test]
#[cfg(target_os = "linux")]
fn a_probe_pins_the_files_it_read() {
    let driver = which::which("cc").unwrap();
    let search = search_dirs(&driver).expect("the driver reports its search directories");
    let (identity, pins) = probe(&driver, None, &[], Some(&search)).unwrap();
    assert!(pins.iter().all(|pin| pin.path.is_absolute()), "{pins:?}");
    assert!(pins.iter().all(PinnedFile::holds), "{pins:?}");
    let present = pins.iter().filter(|pin| pin.state.is_some()).count();
    // The driver, the linker, and every object the identity hashed; the
    // directories searched before each of them are pinned absent.
    assert!(present >= 2 + identity.crt_objects.len(), "{pins:?}");
    assert_eq!(pins[0].path, driver);
    // Every program directory the driver would try before PATH is covered.
    let first_program_dir = search.programs.first().expect("a program directory");
    assert!(
        pins.iter()
            .any(|pin| pin.path == first_program_dir.join("ld")),
        "{pins:?}"
    );
}

/// A `-fuse-ld` selection is resolved through the driver first, and a
/// selection naming nothing the driver or PATH can find is an error rather
/// than a key pointing at a linker nobody pinned.
#[test]
fn a_fuse_ld_selection_resolves_or_is_refused() {
    let Ok(driver) = which::which("cc") else {
        return;
    };

    let bogus = resolve_fuse_ld(
        &driver,
        "definitely-not-a-real-linker",
        search_dirs(&driver).as_ref(),
    );
    assert!(
        bogus.is_err(),
        "a nonexistent linker must not resolve: {bogus:?}"
    );

    // An absolute selection names the linker directly, no resolution needed.
    let direct = Path::new(if cfg!(windows) { "C:/ld" } else { "/opt/ld" });
    assert_eq!(
        resolve_fuse_ld(
            &driver,
            direct.to_str().unwrap(),
            search_dirs(&driver).as_ref()
        )
        .unwrap()
        .path,
        direct
    );

    // Whatever the host does provide resolves to an absolute path that
    // exists: anything less could alias two linkers in one memoization key.
    for name in ["mold", "lld", "bfd", "gold"] {
        if let Ok(located) = resolve_fuse_ld(&driver, name, search_dirs(&driver).as_ref()) {
            let program = &located.path;
            assert!(
                program.is_absolute() && program.exists(),
                "{name} resolved to {program:?}"
            );
            // Found on PATH or named by the driver, it pins itself last.
            let pins = located.pins.clone().into_vec();
            assert_eq!(pins.last().map(|pin| &pin.path), Some(program));
        }
    }
}

/// A `-B` directory is described by every linker in it, so replacing one or
/// adding one changes the identity, and the identity pins each of them.
#[cfg(unix)]
#[test]
fn a_driver_prefix_is_described_by_all_its_linkers() {
    let directory = tempfile::tempdir().unwrap();
    let prefix = directory.path();
    write_program(&prefix.join("wild"), b"\x7fELF one");
    std::os::unix::fs::symlink("wild", prefix.join("ld")).unwrap();

    let describe = || {
        let read = DriverPrefix::read(prefix).unwrap();
        let mut pins = Pins::default();
        let contents = read.contents(&mut pins).unwrap();
        (read.listing(), contents, pins.into_vec())
    };
    let (listing, contents, pins) = describe();
    assert_eq!(
        pins.iter().map(|pin| pin.path.clone()).collect::<Vec<_>>(),
        [prefix.join("ld"), prefix.join("wild")]
    );
    assert_eq!(describe().0, listing);
    assert_eq!(describe().1, contents);

    // Same name and length. The lookup has to change along with the content,
    // or the agent would answer with the identity it remembers.
    write_program(&prefix.join("new"), b"\x7fELF two");
    std::fs::rename(prefix.join("new"), prefix.join("wild")).unwrap();
    let (replaced_listing, replaced, _) = describe();
    assert_ne!(replaced_listing, listing);
    assert_ne!(replaced, contents);

    write_program(&prefix.join("ld.lld"), b"\x7fELF lld");
    assert_ne!(describe().0, replaced_listing);
}

/// GCC and Clang take more than linkers from a `-B` directory, so anything
/// else in one is an input the key would miss.
#[cfg(unix)]
#[test]
fn a_driver_prefix_holding_anything_else_is_refused() {
    for name in ["crt1.o", "libc.so", "specs", "collect2", "real-ld", "as"] {
        let directory = tempfile::tempdir().unwrap();
        write_program(&directory.path().join("ld"), b"\x7fELF");
        assert!(DriverPrefix::read(directory.path()).is_ok());
        write_program(&directory.path().join(name), b"\x7fELF");
        let error = DriverPrefix::read(directory.path()).unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
    }

    let directory = tempfile::tempdir().unwrap();
    let ld = directory.path().join("ld");
    std::fs::create_dir(&ld).unwrap();
    assert!(DriverPrefix::read(directory.path()).is_err(), "a directory");
    std::fs::remove_dir(&ld).unwrap();
    write_program(&ld, b"#!/bin/sh\nexec mold \"$@\"\n");
    assert!(DriverPrefix::read(directory.path()).is_err(), "a script");
    std::fs::write(&ld, b"\x7fELF").unwrap();
    std::fs::set_permissions(&ld, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    assert!(
        DriverPrefix::read(directory.path()).is_err(),
        "a file the driver would pass over"
    );
    assert!(
        DriverPrefix::read(&directory.path().join("x86-")).is_err(),
        "a text prefix"
    );
}

/// Swapping a linker out and back leaves the same files in place, and two
/// unreadable directories look alike. Neither says which linker ran.
#[cfg(unix)]
#[test]
fn a_watched_prefix_notices_a_linker_that_was_put_back() {
    let root = tempfile::tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    // Coarse filesystem clocks would give two quick changes one timestamp.
    let tick = || std::thread::sleep(std::time::Duration::from_millis(20));
    for name in ["one", "two"] {
        std::fs::create_dir(path(name)).unwrap();
        write_program(&path(name).join("ld"), b"\x7fELF");
    }
    let link = |target: &str| {
        tick();
        std::os::unix::fs::symlink(path(target), path("new")).unwrap();
        std::fs::rename(path("new"), path("current")).unwrap();
    };
    link("one");
    let current = path("current");
    // With a trailing slash the filesystem follows the symlink by itself.
    let slashed = path("current/");
    let start = || PrefixWatch::start(vec![&current]);

    assert!(start().require_unchanged().is_ok());
    assert!(PrefixWatch::start(Vec::new()).require_unchanged().is_ok());

    for spelling in [&current, &slashed] {
        let watch = PrefixWatch::start(vec![spelling]);
        assert!(watch.require_unchanged().is_ok());
        link("two");
        link("one");
        assert!(watch.require_unchanged().is_err(), "{spelling:?}");
    }

    let watch = start();
    tick();
    std::fs::rename(path("one/ld"), path("aside")).unwrap();
    tick();
    std::fs::rename(path("aside"), path("one/ld")).unwrap();
    assert!(watch.require_unchanged().is_err(), "a linker in it");

    std::fs::write(path("one/libextra.a"), b"").unwrap();
    assert!(
        start().require_unchanged().is_err(),
        "unreadable throughout"
    );
}

/// A linker replaced between being described and being hashed must not be
/// remembered under the state of the one before it.
#[cfg(unix)]
#[test]
fn a_linker_replaced_before_it_is_hashed_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    write_program(&directory.path().join("ld"), b"\x7fELF one");
    let prefix = DriverPrefix::read(directory.path()).unwrap();
    assert!(prefix.contents(&mut Pins::default()).is_ok());
    write_program(&directory.path().join("ld"), b"\x7fELF other");
    assert!(prefix.contents(&mut Pins::default()).is_err());
}

/// The driver takes the first `-B` directory that has the name it wants, and
/// does not search for an absolute `-fuse-ld`.
#[cfg(unix)]
#[test]
fn a_driver_prefix_supplies_the_linker_it_holds() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    write_program(&first.path().join("ld.mold"), b"\x7fELF");
    write_program(&second.path().join("ld.mold"), b"\x7fELF");
    write_program(&second.path().join("ld"), b"\x7fELF");
    let prefixes = [first.path(), second.path()].map(|path| DriverPrefix::read(path).unwrap());
    let found = |fuse_ld| prefixed_linker(&prefixes, fuse_ld).map(|located| located.path);

    assert_eq!(found(Some("mold")), Some(first.path().join("ld.mold")));
    assert_eq!(found(None), Some(second.path().join("ld")));
    assert_eq!(found(Some("lld")), None);
    assert_eq!(found(Some("/opt/mold")), None);
}

#[cfg(unix)]
fn write_program(path: &Path, content: &[u8]) {
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// The probe names are platform knowledge, but the rule about them is not:
/// what a key cannot describe a link without has to be present, whatever host
/// this test runs on.
#[test]
fn a_link_is_only_identified_once_its_essentials_resolve() {
    let directory = tempfile::tempdir().unwrap();
    let placed = |name: &str| {
        let path = directory.path().join(name);
        std::fs::write(&path, name).unwrap();
        path
    };
    let probes = FileProbes {
        startup: &["Scrt1.o", "crt1.o"],
        libc: &["libc.so.6", "libc.a"],
        rest: &["crti.o"],
    };

    // One of each essential is enough, and the optional one is not required.
    let resolved = probe_files(&probes, |name| {
        matches!(name, "crt1.o" | "libc.a").then(|| placed(name))
    })
    .unwrap();
    assert_eq!(
        resolved.keys().collect::<Vec<_>>(),
        ["crt1.o", "libc.a"],
        "only what resolved belongs in the key"
    );

    // A host whose libc the driver cannot place is a host whose links cannot
    // be told apart from another's.
    assert!(
        probe_files(&probes, |name| (name == "crt1.o").then(|| placed(name))).is_err(),
        "no libc should refuse"
    );
    assert!(
        probe_files(&probes, |name| (name == "libc.a").then(|| placed(name))).is_err(),
        "no startup object should refuse"
    );
    assert!(
        probe_files(&probes, |_| None).is_err(),
        "nothing should refuse"
    );

    // Two hosts placing different libcs cannot agree on a key.
    let glibc = probe_files(&probes, |name| {
        matches!(name, "crt1.o" | "libc.so.6").then(|| placed(name))
    })
    .unwrap();
    assert_ne!(glibc, resolved);
}

/// A platform with no loose objects to place -- macOS, whose SDK identity
/// covers what they would have pinned -- is not thereby unidentifiable.
#[test]
fn a_platform_that_places_nothing_is_still_identified() {
    let probes = FileProbes {
        startup: &[],
        libc: &[],
        rest: &[],
    };

    assert!(probe_files(&probes, |_| None).unwrap().is_empty());
}

#[test]
fn a_windows_identity_requires_toolset_sdk_and_both_crts() {
    let version = windows_sdk_identity_for(|name| match name {
        "VCToolsVersion" => Some("14.40".into()),
        "WindowsSDKVersion" => Some("10.0.26100.0".into()),
        _ => None,
    })
    .unwrap();
    assert!(version.contains("VCToolsVersion=14.40"));
    assert!(windows_sdk_identity_for(|_| None).is_err());

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("vcruntime.lib"), b"vc runtime").unwrap();
    std::fs::write(directory.path().join("ucrt.lib"), b"universal crt").unwrap();
    let identity = windows_crt_objects_in(&[directory.path().to_path_buf()]).unwrap();
    assert_eq!(identity.len(), 2);
    std::fs::remove_file(directory.path().join("ucrt.lib")).unwrap();
    assert!(windows_crt_objects_in(&[directory.path().to_path_buf()]).is_err());
}

/// `SDKROOT` names the SDK a link is made against, so it has to be the SDK
/// every part of the identity describes. Reporting the default SDK's version
/// beside another SDK's path would put an SDK nothing was built against in the
/// key.
#[cfg(target_os = "macos")]
#[test]
fn the_sdk_identity_follows_sdkroot() {
    let Ok(Some(_)) = sdk_identity_for(None) else {
        // No usable SDK on this machine; there is nothing to describe.
        return;
    };

    // An SDK that is not there cannot be described, so it is refused rather
    // than quietly reported as the default one.
    let overridden = sdk_identity_for(Some("/nonexistent.sdk".into()));

    assert!(
        overridden.is_err(),
        "an unusable SDKROOT must not report the default SDK: {overridden:?}"
    );
}

/// Lay out the parts of an SDK the store fallback reads, the way nixpkgs'
/// `apple-sdk` does, under `<store>/<entry>/…/MacOSX.sdk`.
fn store_sdk(store: &Path, entry: &str, plist: Option<&str>) -> PathBuf {
    let sdk = store
        .join(entry)
        .join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk");
    std::fs::create_dir_all(sdk.join("System/Library/CoreServices")).unwrap();
    std::fs::write(
        sdk.join("SDKSettings.json"),
        r#"{"Version":"14.4","CanonicalName":"macosx14.4"}"#,
    )
    .unwrap();
    if let Some(plist) = plist {
        std::fs::write(
            sdk.join("System/Library/CoreServices/SystemVersion.plist"),
            plist,
        )
        .unwrap();
    }
    sdk
}

const SYSTEM_VERSION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>ProductBuildVersion</key>
	<string>23E208</string>
	<key>ProductVersion</key>
	<string>14.4</string>
</dict>
</plist>"#;

/// nixpkgs' `apple-sdk` is an SDK `xcrun` cannot describe, so it is
/// identified by its store entry, with the version and build its own files
/// report.
#[test]
fn an_sdk_in_the_nix_store_is_identified_by_its_store_path() {
    let store = tempfile::tempdir().unwrap();
    let sdk = store_sdk(store.path(), "abc123-apple-sdk-14.4", Some(SYSTEM_VERSION));

    let identity = store_sdk_identity(&sdk, store.path()).unwrap();

    let canonical = sdk.canonicalize().unwrap();
    assert_eq!(identity, format!("{} 14.4 (23E208)", canonical.display()));
}

/// Two store entries are two SDKs even when they report the same version.
#[test]
fn store_sdks_with_the_same_version_get_different_identities() {
    let store = tempfile::tempdir().unwrap();
    let one = store_sdk(store.path(), "abc123-apple-sdk-14.4", Some(SYSTEM_VERSION));
    let other = store_sdk(store.path(), "def456-apple-sdk-14.4", Some(SYSTEM_VERSION));

    let one = store_sdk_identity(&one, store.path()).unwrap();
    let other = store_sdk_identity(&other, store.path()).unwrap();

    assert_ne!(one, other);
}

/// The store path already pins the SDK, so a build the SDK does not report
/// is said to be missing rather than refused.
#[test]
fn a_store_sdk_without_a_build_is_still_identified() {
    let store = tempfile::tempdir().unwrap();
    let sdk = store_sdk(store.path(), "abc123-apple-sdk-14.4", None);

    let identity = store_sdk_identity(&sdk, store.path()).unwrap();

    assert!(identity.ends_with("14.4 (build unreported)"), "{identity}");
}

/// The fallback trusts the store's immutability and nothing else, so an SDK
/// outside the store, a path that only looks like it is in the store, or a
/// directory that is not an SDK is still refused.
#[test]
fn the_store_fallback_refuses_what_it_cannot_vouch_for() {
    let store = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = store_sdk(
        elsewhere.path(),
        "abc123-apple-sdk-14.4",
        Some(SYSTEM_VERSION),
    );
    assert_eq!(store_sdk_identity(&outside, store.path()), None);

    let escaping = store.path().join("..").join(
        outside
            .strip_prefix(elsewhere.path().parent().unwrap())
            .unwrap(),
    );
    assert_eq!(store_sdk_identity(&escaping, store.path()), None);

    assert_eq!(
        store_sdk_identity(&store.path().join("missing-apple-sdk"), store.path()),
        None
    );
    assert_eq!(store_sdk_identity(store.path(), store.path()), None);

    let not_an_sdk = store.path().join("abc123-hello");
    std::fs::create_dir_all(&not_an_sdk).unwrap();
    assert_eq!(store_sdk_identity(&not_an_sdk, store.path()), None);

    let blank = store_sdk(store.path(), "abc123-apple-sdk-blank", None);
    std::fs::write(blank.join("SDKSettings.json"), r#"{"Version":" "}"#).unwrap();
    assert_eq!(store_sdk_identity(&blank, store.path()), None);
}

/// The store fallback reads the same version and build `xcrun` reports, when
/// it is given the files of the SDK `xcrun` describes.
#[cfg(target_os = "macos")]
#[test]
fn the_store_fallback_agrees_with_xcrun() {
    let (Some(path), Some(version), Some(build)) = (
        xcrun(&["--sdk", "macosx", "--show-sdk-path"]),
        xcrun(&["--sdk", "macosx", "--show-sdk-version"]),
        xcrun(&["--sdk", "macosx", "--show-sdk-build-version"]),
    ) else {
        // No usable SDK on this machine; there is nothing to compare with.
        return;
    };
    let store = tempfile::tempdir().unwrap();
    let sdk = store_sdk(store.path(), "abc123-apple-sdk", None);
    let real = Path::new(&path);
    std::fs::copy(real.join("SDKSettings.json"), sdk.join("SDKSettings.json")).unwrap();
    let plist = "System/Library/CoreServices/SystemVersion.plist";
    std::fs::copy(real.join(plist), sdk.join(plist)).unwrap();

    let identity = store_sdk_identity(&sdk, store.path()).unwrap();

    assert!(
        identity.ends_with(&format!(" {version} ({build})")),
        "{identity}"
    );
}

#[test]
fn a_plist_string_is_read_by_its_key() {
    assert_eq!(
        plist_string(SYSTEM_VERSION, "ProductVersion").as_deref(),
        Some("14.4")
    );
    assert_eq!(plist_string(SYSTEM_VERSION, "ProductName"), None);
    assert_eq!(plist_string("bplist00", "ProductBuildVersion"), None);
}

/// A shim installed by `mbx setup` is driven by plain cargo, with no session
/// to have applied the platform gate, so the shim applies it itself rather
/// than trusting the variable it was handed.
#[test]
fn a_dry_run_shows_the_link_command() {
    let words = |words: &[&str]| Some(words.iter().map(|word| word.to_string()).collect());

    // Clang quotes every word.
    assert_eq!(
        parse_link_command(
            "clang version 21.1.8\nInstalledDir: /usr/lib/llvm-21/bin\n \
             \"/opt/my tools/ld.bfd\" \"-z\" \"relro\" \"-L/a\\\"b\"\n"
        ),
        words(&["/opt/my tools/ld.bfd", "-z", "relro", "-L/a\"b"])
    );
    // GCC quotes some, prints more after the command, and names a temporary
    // file that must not reach the key.
    assert_eq!(
        parse_link_command(
            "Using built-in specs.\nCOLLECT_GCC=gcc\nCOLLECT_GCC_OPTIONS='-dumpdir' 'a.'\n \
             /usr/libexec/gcc/15/collect2 \"-plugin-opt=-fresolution=/tmp/ccA.res\" \
             -fuse-ld=gold -lc\nCOLLECT_GCC_OPTIONS='-dumpdir' 'a.'\n"
        ),
        words(&["/usr/libexec/gcc/15/collect2", "-fuse-ld=gold", "-lc"])
    );
    for unreadable in [
        "",
        "clang version 21.1.8\n",
        " \"\" \"-lc\"\n",
        " \"/bin/ld\n",
    ] {
        assert_eq!(parse_link_command(unreadable), None, "{unreadable:?}");
    }
}

/// An object a configuration file adds is keyed by content. Anything that can
/// lead the linker to files the key does not hold refuses the link.
#[cfg(unix)]
#[test]
fn a_link_command_is_described_whole_or_refused() {
    let directory = tempfile::tempdir().unwrap();
    let linker = directory.path().join("ld");
    let object = directory.path().join("extra.o");
    std::fs::write(&linker, "one").unwrap();
    let script = directory.path().join("link.ld");
    let shared = directory.path().join("libextra.so");
    let elf = |kind: u8, rest: &str| {
        let mut content = b"\x7fELF\x02\x01\x01".to_vec();
        content.resize(16, 0);
        content.extend([kind, 0]);
        content.extend(rest.as_bytes());
        content
    };
    std::fs::write(&object, elf(1, "one")).unwrap();
    std::fs::write(&shared, elf(3, "one")).unwrap();
    std::fs::write(&script, "SECTIONS {}").unwrap();
    let (object, script) = (object.to_str().unwrap(), script.to_str().unwrap());
    let shared = shared.to_str().unwrap();
    let (known, added) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let known_directory = format!("-L{}/.", known.path().display());
    let added_directory = format!("-L{}", added.path().display());
    let directories = BTreeSet::from([known.path().canonicalize().unwrap()]);
    let digest = |added: &[&str]| {
        let mut command = vec![
            "/bin/ld",
            "-z",
            "relro",
            "-m",
            "elf_x86_64",
            &known_directory,
            "-lc",
        ];
        command.extend_from_slice(added);
        let command = command.into_iter().map(str::to_owned).collect::<Vec<_>>();
        link_digest(&command, &link_files(&linker, &command, &directories)?)
    };

    let plain = digest(&[]).unwrap();
    assert_eq!(digest(&[]).unwrap(), plain);
    assert_ne!(digest(&["-z", "now"]).unwrap(), plain);
    // GCC's spelling on riscv64, where every default link carries it.
    digest(&["-hash-style=gnu"]).unwrap();
    std::fs::write(&linker, "two").unwrap();
    assert_ne!(digest(&[]).unwrap(), plain, "a linker replaced in place");
    let with_object = digest(&[object]).unwrap();
    std::fs::write(object, elf(1, "two")).unwrap();
    assert_ne!(digest(&[object]).unwrap(), with_object);

    // glibc's `libc.so` names it, so `-lc` reads it.
    let before = digest(&[]).unwrap();
    std::fs::write(known.path().join("libc_nonshared.a"), "one").unwrap();
    assert_ne!(digest(&[]).unwrap(), before);

    // GCC loads its plugin, and the plugin runs the wrapper it is told of.
    let wrapper = directory.path().join("lto-wrapper");
    write_program(&wrapper, &elf(3, "one"));
    let wrapper = wrapper.to_str().unwrap();
    let wrapper_option = format!("-plugin-opt={wrapper}");
    for (file, plugin) in [
        (shared, &["-plugin", shared][..]),
        (wrapper, &[&wrapper_option]),
    ] {
        let before = digest(plugin).unwrap();
        std::fs::write(file, elf(3, "two")).unwrap();
        assert_ne!(digest(plugin).unwrap(), before, "{plugin:?}");
    }

    let version_script = format!("--version-script={script}");
    let response = format!("@{script}");
    for refused in [
        &["-T", script][..],
        &["-Tlink.ld"],
        &[script],
        &[&version_script],
        &["--dynamic-list", script],
        &[&response],
        &["extra.o"],
        &["-lextra"],
        &["-latomic"],
        // It can name other libraries, which the linker reads as well.
        &[shared],
        &[&added_directory],
        &["-L"],
        // This package's own manifest, found from the working directory.
        &["-plugin", "Cargo.toml"],
        &["-plugin"],
        &["-plugin-opt=dwo_dir=/opt/dwo"],
        &["-plugin-opt=-pass-through=-lextra"],
        &["--other=-fresolution=/tmp/a.res"],
        &["-rpath", "/opt/lib"],
        &["/nonexistent/extra.o"],
    ] {
        assert!(digest(refused).is_err(), "{refused:?}");
    }
}

/// Write an executable script from a child process. A test that forks while
/// this one holds the file open for writing would keep it open, and running
/// the script would then fail with "Text file busy".
#[cfg(target_os = "linux")]
fn write_script(path: PathBuf, body: &str) -> PathBuf {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n%s\n' "$2" >"$1" && chmod 755 "$1""#,
            "sh",
        ])
        .arg(&path)
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

/// The one script accepted as a linker is nixpkgs' wrapper, by the linker it
/// runs and the options it takes from the environment.
#[cfg(target_os = "linux")]
#[test]
fn a_nix_linker_wrapper_is_described_by_what_it_runs() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().canonicalize().unwrap().join("store");
    let program = store.join("binutils/bin/ld");
    let support = store.join("wrapper/nix-support");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::create_dir_all(store.join("wrapper/bin")).unwrap();
    std::fs::create_dir_all(&support).unwrap();
    write_program(&program, b"\x7fELF one");
    let package = store.join("binutils");
    std::fs::write(support.join("orig-bintools"), package.to_str().unwrap()).unwrap();
    let run = format!("{} \"$@\"", program.display());
    let wrapper = write_script(store.join("wrapper/bin/ld"), &run);
    let link = |script: &Path, environment: &[(&str, &str)]| {
        let environment = environment
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        nix_wrapper_link(script, &store, environment)
    };

    let plain = link(&wrapper, &[]).unwrap();
    assert_eq!(plain, (program.clone(), BTreeMap::new()));
    // A profile reaches the wrapper through a symlink.
    let profile = directory.path().join("ld");
    std::os::unix::fs::symlink(&wrapper, &profile).unwrap();
    assert_eq!(link(&profile, &[]).unwrap(), plain);
    assert_eq!(
        link(&wrapper, &[("NIX_BUILD_TOP", "/tmp/a")]).unwrap(),
        plain
    );
    let library = store.join("openssl/lib");
    std::fs::create_dir_all(&library).unwrap();
    let outside = directory.path().canonicalize().unwrap().join("lib");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, store.join("escape")).unwrap();
    let (store_path, library) = (store.display(), library.display());
    let outside = outside.display();
    for option in [
        (
            "NIX_LDFLAGS",
            format!("-rpath {outside}/absent  -L{library}"),
        ),
        ("NIX_LDFLAGS", format!("-rpath {library}:{outside}/absent")),
        ("NIX_LDFLAGS_x86_64_unknown_linux_gnu", "-z now -O1".into()),
        ("NIX_HARDENING_ENABLE", "relro bindnow".into()),
        ("NIX_DYNAMIC_LINKER", "/lib/ld.so".into()),
    ] {
        let option = (option.0, option.1.as_str());
        assert_ne!(link(&wrapper, &[option]).unwrap(), plain, "{option:?}");
    }
    for refused in [
        format!("-L{outside}"),
        format!("-L{store_path}/../lib"),
        format!("-L{store_path}/escape"),
        format!("-L{library},-L{outside}"),
        format!("-Wl,-L{library},-L{outside}"),
        format!("-L{store_path}/*/lib"),
        format!("-L {library}"),
        "-Llib".into(),
        format!("-rpath {library}:{outside}"),
        "-rpath lib".into(),
        "-rpath".into(),
        format!("-rpath-link={library}:{outside}"),
        "-lextra".into(),
        "@options".into(),
        format!("@{library}/options"),
        "--version-script=link.ld".into(),
        "--version-script link.ld".into(),
        "--script=link.ld".into(),
        "-T link.ld".into(),
        format!("--sysroot={outside}"),
        "extra.o".into(),
    ] {
        for name in ["NIX_LDFLAGS", "NIX_LDFLAGS_BEFORE"] {
            assert!(link(&wrapper, &[(name, &refused)]).is_err(), "{refused}");
        }
    }
    link(&wrapper, &[("NIX_CFLAGS_LINK", " ")]).unwrap();
    for refused in [
        ("NIX_CFLAGS_LINK", "-fuse-ld=mold"),
        ("NIX_CFLAGS_LINK_FOR_TARGET", "-Wl,-z,now"),
        ("NIX_CXXSTDLIB_LINK", "-stdlib=libc++"),
        ("NIX_ENFORCE_PURITY", "1"),
    ] {
        assert!(link(&wrapper, &[refused]).is_err(), "{refused:?}");
    }

    // Scripts that do not run the linker their package names, or that are not
    // in the store, or that run a hook.
    write_script(wrapper.clone(), "exec ld.bfd \"$@\"");
    assert!(link(&wrapper, &[]).is_err(), "a linker found on PATH");
    let loose = write_script(store.join("ld"), &run);
    assert!(link(&loose, &[]).is_err(), "no wrapper package");
    let copy = write_script(directory.path().join("copy"), &run);
    assert!(link(&copy, &[]).is_err(), "outside the store");
    write_script(wrapper.clone(), &run);
    link(&wrapper, &[]).unwrap();
    std::fs::write(support.join("post-link-hook"), "").unwrap();
    assert!(link(&wrapper, &[]).is_err(), "a hook");
}

/// The identity follows the link the driver would run: its linker, by path
/// and content, and its options, even where `-print-prog-name=ld` and the
/// version line stay the same.
#[cfg(target_os = "linux")]
#[test]
fn the_drivers_own_link_is_resolved_from_a_dry_run() {
    let directory = tempfile::tempdir().unwrap();
    let script = |name: &str, body: &str| write_script(directory.path().join(name), body);
    let ld = directory.path().join("ld");
    let selected = directory.path().join("ld.bfd");
    let wrapped = script("ld.wrapped", "exec ld.bfd \"$@\"");
    write_program(&ld, b"\x7fELF");
    write_program(&selected, b"\x7fELF");
    let collect2 = directory.path().join("collect2");
    write_program(&collect2, b"\x7fELF one");
    let through_collect2 = |options: &str| format!("{} {options}", collect2.display());
    // Answers a dry run with `command`, and names `ld.*` as asked or `ld`.
    let driver = |command: &str| {
        script(
            "driver",
            &format!(
                "case $1 in -###) echo ' {command}' >&2;; \
                 -print-prog-name=ld.bfd) echo '{}';; *) echo '{}';; esac",
                selected.display(),
                ld.display()
            ),
        )
    };
    let resolve = |command: &str| resolve_driver_link(&driver(command), &[], &[], None);

    let clang = resolve(&format!("\"{}\" \"-z\" \"relro\"", selected.display())).unwrap();
    assert_eq!(clang.linker.path, selected);
    let hardened = resolve(&format!("\"{}\" \"-z\" \"norelro\"", selected.display())).unwrap();
    assert_ne!(clang.content, hardened.content, "options are part of it");

    let gcc = resolve(&through_collect2("-lc")).unwrap();
    assert_eq!(gcc.linker.path, ld);
    write_program(&collect2, b"\x7fELF two");
    let replaced = resolve(&through_collect2("-lc")).unwrap();
    assert_ne!(replaced.content, gcc.content, "collect2 runs the linker");
    assert_ne!(replaced.state, gcc.state);
    std::fs::create_dir(directory.path().join("scripted")).unwrap();
    let script_collect2 = script("scripted/collect2", "exec ld \"$@\"");
    assert!(resolve(&format!("{} -lc", script_collect2.display())).is_err());
    assert!(resolve("collect2 -lc").is_err(), "left to PATH");

    // A linker or a configuration that was replaced and put back reads the
    // same, but does not look untouched.
    let configuration = directory.path().join("cc.cfg");
    std::fs::write(&configuration, "").unwrap();
    let configured = format!(
        "Configuration file: {}\n {} -lc",
        configuration.display(),
        ld.display()
    );
    let driver = script("configured", &format!("cat >&2 <<'END'\n{configured}\nEND"));
    let describe = || resolve_driver_link(&driver, &[], &[], None).unwrap();
    for file in [&ld, &configuration] {
        let before = describe();
        assert_eq!(describe().state, before.state);
        let aside = file.with_extension("aside");
        std::fs::rename(file, &aside).unwrap();
        std::fs::copy(&aside, file).unwrap();
        std::fs::rename(&aside, file).unwrap();
        let after = describe();
        assert_eq!(after.content, before.content);
        assert_ne!(after.state, before.state, "{}", file.display());
    }
    assert_eq!(
        resolve(&through_collect2("-fuse-ld=bfd -lc"))
            .unwrap()
            .linker
            .path,
        selected,
        "a specs file adds the option to the collect2 command alone"
    );

    assert!(resolve("tools/ld -lc").is_err(), "a relative linker");
    let wrapped = resolve(&format!("{} -lc", wrapped.display()));
    assert!(wrapped.is_err(), "a script runs a linker it does not name");
    assert!(resolve_driver_link(&script("silent", "exit 0"), &[], &[], None).is_err());

    // The host's own driver, whichever it is, answers the same way twice.
    if let Ok(driver) = which::which("cc") {
        let search = search_dirs(&driver);
        let resolve_in = |mode: &str, prefixes: &[DriverPrefix]| {
            resolve_driver_link(
                &driver,
                &[mode, "-nodefaultlibs"],
                prefixes,
                search.as_ref(),
            )
            .unwrap()
        };
        let resolve = |mode: &str| resolve_in(mode, &[]);
        let program = resolve("-pie");
        assert!(program.linker.path.is_absolute() && program.linker.path.exists());
        assert_eq!(program.content, resolve("-pie").content);
        assert_ne!(program.content, resolve("-shared").content);

        // A `-B` directory comes before the driver's own.
        let linkers = tempfile::tempdir().unwrap();
        std::fs::copy(&program.linker.path, linkers.path().join("ld")).unwrap();
        if let Ok(prefix) = DriverPrefix::read(linkers.path())
            && program.linker.path.file_name() == Some(OsStr::new("ld"))
        {
            let prefixed = resolve_in("-pie", &[prefix]);
            assert_eq!(prefixed.linker.path, linkers.path().join("ld"));
            assert_ne!(prefixed.content, program.content);
        }
    }
}

/// GCC runs these instead of the `ld` it reports, so finding one means the
/// linker in the key is not the one that runs.
#[cfg(unix)]
#[test]
fn a_linker_only_collect2_knows_is_refused() {
    let [empty, overriding] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let search = SearchDirs {
        programs: vec![empty.path().into(), overriding.path().into()],
        libraries: Vec::new(),
    };
    assert!(require_no_collect2_override(None).is_ok());
    assert!(require_no_collect2_override(Some(&search)).is_ok());
    for name in ["real-ld", "collect-ld"] {
        let path = overriding.path().join(name);
        write_program(&path, b"\x7fELF");
        assert!(
            require_no_collect2_override(Some(&search)).is_err(),
            "{name}"
        );
        std::fs::remove_file(path).unwrap();
    }
}

/// Only a name GCC did not find means that there is no `collect2`.
#[cfg(target_os = "linux")]
#[test]
fn a_named_gcc_is_identified_with_its_collect2() {
    let directory = tempfile::tempdir().unwrap();
    let collect2 = directory.path().join("collect2");
    write_program(&collect2, b"\x7fELF");
    let describe = |printed: &str| {
        let driver = write_script(directory.path().join("gcc"), &format!("echo '{printed}'"));
        named_gcc_collect2(&driver, None).map(|found| found.is_some())
    };
    assert!(describe(collect2.to_str().unwrap()).unwrap());
    assert!(!describe("collect2").unwrap(), "Clang repeats the name");
    // Relative, but there: it must be refused for being relative.
    let relative = Path::new("..").join(
        std::env::current_dir()
            .unwrap()
            .components()
            .skip(2)
            .map(|_| "..")
            .collect::<PathBuf>()
            .join(collect2.strip_prefix("/").unwrap()),
    );
    assert!(relative.exists());
    assert!(describe(relative.to_str().unwrap()).is_err());
}

/// Selecting another linker changes the identity where rustc leaves the choice
/// to the driver, even when only a Clang configuration file changed and both
/// linkers report the same version.
#[cfg(target_os = "linux")]
#[test]
fn switching_the_drivers_linker_changes_the_identity() {
    // Places the startup objects and libc for the driver below.
    let Ok(cc) = which::which("cc") else {
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let script = |name: &str, body: &str| {
        let path = directory.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_script(path, body)
    };
    // Two copies of the host's linker. A child process makes them, for the
    // reason `write_script` gives.
    let Some(ld) = which::which("ld").ok().filter(|ld| is_linker_program(ld)) else {
        return;
    };
    let copy = |name: &str| {
        let path = directory.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let status = Command::new("cp").arg("-L").arg(&ld).arg(&path).status();
        assert!(status.unwrap().success());
        path
    };
    let first = copy("a/ld");
    let second = copy("b/ld");
    let configuration = directory.path().join("clang.cfg");
    let driver = script(
        "clang",
        &format!(
            "case $1 in\n\
             -###) echo \" \\\"$(cat '{}')\\\" \\\"-lc\\\"\" >&2;;\n\
             -print-prog-name=ld) echo '{}';;\n\
             *) exec '{}' \"$@\";;\nesac",
            configuration.display(),
            first.display(),
            cc.display()
        ),
    );
    let identity = |linker: &Path| {
        std::fs::write(&configuration, linker.to_str().unwrap()).unwrap();
        let located = resolve_driver_link(&driver, &[], &[], None).unwrap().linker;
        assert_eq!(located.path, linker);
        probe(&driver, Some(&located), &[], None).unwrap().0
    };

    let before = identity(&first);
    let after = identity(&second);
    assert_ne!(before, after);
    assert_eq!(before, identity(&first));

    // Only the linker tells the two apart. Asking for `ld` by name, which is
    // enough when rustc selects its own LLD, does not.
    assert_eq!(
        LinkerIdentity {
            linker_version: before.linker_version.clone(),
            ..after
        },
        before
    );
    let by_name = |linker: &Path| {
        std::fs::write(&configuration, linker.to_str().unwrap()).unwrap();
        probe(&driver, None, &[], None).unwrap().0
    };
    assert_eq!(by_name(&first), by_name(&second));
}

/// rustc decides from the name alone whether to select its bundled LLD, so a
/// name in the wrong group would describe a linker that does not run.
#[cfg(unix)]
#[test]
fn a_named_driver_is_grouped_as_rustc_groups_it() {
    let driver = |name: &str| unix_driver(Path::new(name));
    for name in ["cc", "/usr/bin/cc"] {
        assert_eq!(driver(name), Some(UnixDriver::Default), "{name}");
    }
    for name in ["gcc", "/usr/bin/gcc", "clang", "clang++"] {
        assert_eq!(driver(name), Some(UnixDriver::Compiler), "{name}");
    }
    for name in ["ld", "GCC", "gcc-15", "aarch64-linux-gnu-gcc", "cc.sh", ""] {
        assert_eq!(driver(name), None, "{name}");
    }
}

#[test]
fn the_platform_gate_does_not_depend_on_who_set_the_variable() {
    assert_eq!(
        crate::session::cache_links_supported(),
        cfg!(any(target_os = "linux", target_os = "macos", windows))
    );
    // Whatever the environment says, an unsupported host never admits links.
    if !crate::session::cache_links_supported() {
        assert!(!crate::session::cache_links_requested());
    }
}

#[cfg(unix)]
#[test]
fn relative_linker_searches_key_the_identity_by_working_directory() {
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::net::UnixListener;

    const CHILD: &str = "MBX_TEST_LINKER_DIRECTORY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert!(identity_for(None, None, None, &[], OsStr::new("rustc"), None).is_err());
        return;
    }
    if which::which("cc").is_err() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let agent = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(30),
                        "the child did not connect to the identity agent"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(error) => panic!("accepting the identity request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        let mut stream = std::io::BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        let hello: AgentRequest = serde_json::from_str(&line).unwrap();
        assert!(matches!(hello, AgentRequest::Hello { .. }));
        let response = AgentResponse::Hello {
            protocol: mbx_cache_core::AGENT_PROTOCOL_VERSION,
            agent_version: env!("CARGO_PKG_VERSION").into(),
        };
        writeln!(
            stream.get_mut(),
            "{}",
            serde_json::to_string(&response).unwrap()
        )
        .unwrap();
        line.clear();
        stream.read_line(&mut line).unwrap();
        let request: AgentRequest = serde_json::from_str(&line).unwrap();
        let response = AgentResponse::Error {
            message: "identity captured".into(),
        };
        writeln!(
            stream.get_mut(),
            "{}",
            serde_json::to_string(&response).unwrap()
        )
        .unwrap();
        request
    });
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "linker::tests::relative_linker_searches_key_the_identity_by_working_directory",
            "--nocapture",
        ])
        .current_dir(directory.path())
        .env(CHILD, "1")
        .env("MBX_SOCKET", &socket)
        .env("LIBRARY_PATH", "/usr/lib/wsl/lib:")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let AgentRequest::FindExecutableIdentity { environment, .. } = agent.join().unwrap() else {
        panic!("expected an executable identity lookup");
    };
    assert_eq!(
        environment.get("MBX_WORKING_DIRECTORY"),
        Some(&Some(working_directory_key(
            &directory.path().canonicalize().unwrap()
        )))
    );
}

/// Finding the MSVC toolset costs a `vswhere.exe` process, and every wrapper
/// that links needs the answer. Once one process of a build has it, no other
/// may start the installer again.
#[test]
fn a_recorded_tools_directory_is_not_asked_for_again() {
    let recorded = absolute_tools_dir();

    let tools = tools_dir_asked_once(
        || Some(recorded.clone()),
        || panic!("the installer was asked although the build knew the answer"),
        |_| panic!("an answer the build already holds was recorded again"),
    );

    assert_eq!(tools, Some(recorded));
}

#[test]
fn the_installers_answer_is_left_for_the_next_process() {
    let found = absolute_tools_dir();
    let asked = std::cell::Cell::new(0);
    let left = std::cell::RefCell::new(None);

    let tools = tools_dir_asked_once(
        || None,
        || {
            asked.set(asked.get() + 1);
            Some(found.clone())
        },
        |tools| *left.borrow_mut() = Some(tools.to_path_buf()),
    );

    assert_eq!(tools.as_ref(), Some(&found));
    assert_eq!(asked.get(), 1);
    assert_eq!(left.into_inner(), Some(found));
}

/// A machine without the installer, or one whose answer could not be read,
/// must not leave anything behind for other processes to trust.
#[test]
fn a_failed_installer_lookup_records_nothing() {
    let tools = tools_dir_asked_once(
        || None,
        || None,
        |_| panic!("a lookup that found nothing was recorded"),
    );

    assert_eq!(tools, None);
}

/// The recorded answer is searched for `link.exe`, so only an absolute
/// directory is accepted back from the agent.
#[test]
fn only_an_absolute_recorded_tools_directory_is_used() {
    let absolute = absolute_tools_dir();
    assert_eq!(
        recorded_tools_dir(absolute.to_str().unwrap().as_bytes()),
        Some(absolute)
    );
    assert_eq!(recorded_tools_dir(b"VC/Tools/MSVC/14.44.35207"), None);
    assert_eq!(recorded_tools_dir(b""), None);
    assert_eq!(recorded_tools_dir(&[0xff, 0xfe]), None);
}

fn absolute_tools_dir() -> PathBuf {
    PathBuf::from(if cfg!(windows) {
        r"C:\VS\VC\Tools\MSVC\14.44.35207"
    } else {
        "/vs/VC/Tools/MSVC/14.44.35207"
    })
}

#[test]
fn rust_lld_is_recognized_by_its_file_stem() {
    assert!(is_rust_lld(Path::new("rust-lld.exe")));
    assert!(is_rust_lld(Path::new("RUST-LLD.EXE")));
    assert!(is_rust_lld(Path::new("rust-lld")));
    assert!(!is_rust_lld(Path::new("lld-link.exe")));
    assert!(!is_rust_lld(Path::new("rust-lld-wrapper.exe")));
}

#[test]
fn a_linker_is_bare_only_without_a_directory() {
    assert!(is_bare_name(Path::new("rust-lld.exe")));
    assert!(is_bare_name(Path::new("rust-lld")));
    assert!(!is_bare_name(Path::new("tools/rust-lld.exe")));
}

/// Visual-Studio-free Windows hosts linking via `lld-link`/`rust-lld` + `xwin`
/// lack `cl.exe` and VS SDK variables while still pinning the hashed CRT and
/// core Windows SDK import libraries.
#[test]
fn lld_link_without_visual_studio_falls_back_when_kernel32_is_hashed() {
    let (driver, sdk) = resolve_windows_driver_and_sdk(
        true,
        "LLD 20.1.0",
        true,
        || Err(jdx_err::err!("cl.exe not found")),
        || Err(jdx_err::err!("SDK vars unset")),
    )
    .expect("lld-link without Visual Studio should succeed when kernel32.lib is hashed");
    assert_eq!(driver, "LLD 20.1.0");
    assert_eq!(sdk, "crt-sdk-digests");
}

#[test]
fn lld_link_without_visual_studio_fails_when_kernel32_is_missing() {
    let err = resolve_windows_driver_and_sdk(
        true,
        "LLD 20.1.0",
        false,
        || Err(jdx_err::err!("cl.exe not found")),
        || Err(jdx_err::err!("SDK vars unset")),
    );
    assert!(
        err.is_err(),
        "VS-free lld-link fallback must fail when neither SDK identity nor kernel32.lib is available"
    );
}

#[test]
fn msvc_link_exe_still_requires_cl_and_sdk_identity() {
    let missing_cl = resolve_windows_driver_and_sdk(
        false,
        "Microsoft (R) Incremental Linker",
        true,
        || Err(jdx_err::err!("cl.exe not found")),
        || Ok("VCToolsVersion=14.39; WindowsSDKVersion=10.0".into()),
    );
    assert!(
        missing_cl.is_err(),
        "link.exe must still fail when cl.exe is absent"
    );

    let missing_sdk = resolve_windows_driver_and_sdk(
        false,
        "Microsoft (R) Incremental Linker",
        true,
        || Ok("Microsoft (R) C/C++ Optimizing Compiler".into()),
        || Err(jdx_err::err!("SDK vars unset")),
    );
    assert!(
        missing_sdk.is_err(),
        "link.exe must still fail when SDK identity is absent"
    );
}

/// Core Windows SDK import libraries (`kernel32.lib`, `ws2_32.lib`, etc.) join
/// the Windows library identity when present (matched case-insensitively so
/// mixed-case names from the Windows SDK are also hashed), ensuring SDK-only
/// updates invalidate the cache key even without Visual Studio env vars.
#[test]
fn windows_crt_objects_hashes_core_sdk_import_libs_when_present() {
    let crt_dir = tempfile::tempdir().unwrap();
    let um_dir = tempfile::tempdir().unwrap();
    std::fs::write(crt_dir.path().join("vcruntime.lib"), b"vc runtime").unwrap();
    std::fs::write(crt_dir.path().join("ucrt.lib"), b"universal crt").unwrap();
    let kernel32 = um_dir.path().join("Kernel32.Lib");
    let ws2_32 = um_dir.path().join("WS2_32.Lib");
    std::fs::write(&kernel32, b"kernel32 v1").unwrap();
    std::fs::write(&ws2_32, b"ws2_32 v1").unwrap();

    let dirs = vec![crt_dir.path().to_path_buf(), um_dir.path().to_path_buf()];
    let v1 = windows_crt_objects_in(&dirs).unwrap();
    assert!(v1.contains_key("kernel32.lib"));
    assert!(v1.contains_key("ws2_32.lib"));
    assert_eq!(v1.len(), 4);

    std::fs::write(&kernel32, b"kernel32 v2").unwrap();
    let v2 = windows_crt_objects_in(&dirs).unwrap();
    assert_ne!(
        v1.get("kernel32.lib"),
        v2.get("kernel32.lib"),
        "changing kernel32.lib must change the Windows identity digest"
    );
    assert_ne!(v1, v2);

    std::fs::write(&ws2_32, b"ws2_32 v2").unwrap();
    let v3 = windows_crt_objects_in(&dirs).unwrap();
    assert_ne!(
        v2.get("ws2_32.lib"),
        v3.get("ws2_32.lib"),
        "changing ws2_32.lib must change the Windows identity digest"
    );
    assert_ne!(v2, v3);
}

#[test]
fn windows_crt_objects_still_fails_when_crt_libs_are_missing() {
    let um_dir = tempfile::tempdir().unwrap();
    std::fs::write(um_dir.path().join("kernel32.lib"), b"windows sdk").unwrap();
    assert!(
        windows_crt_objects_in(&[um_dir.path().to_path_buf()]).is_err(),
        "kernel32.lib alone must not satisfy the required vcruntime/ucrt check"
    );
}

/// A `cl.exe /Bv` report in the given words, as bytes of the given encoding.
fn bv_report(banner: &[u8], word: &[u8], language: &str, version: &str) -> String {
    let bin = r"C:\VS\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64";
    let mut report = banner.to_vec();
    for name in ["cl.exe", "c2.dll", &format!(r"{language}\clui.dll")] {
        report.extend(format!("\r\n {bin}\\{name}:        ").into_bytes());
        report.extend(word);
        report.extend(format!(" {version}").into_bytes());
    }
    String::from_utf8_lossy(&report).into_owned()
}

#[test]
fn the_msvc_toolset_identity_ignores_language_and_code_page() {
    let english = bv_report(
        b"Microsoft (R) C/C++ Optimizing Compiler Version 19.44.35229 for x64",
        b"Version",
        "1033",
        "19.44.35229.0",
    );
    let identity = msvc_toolset_identity(&english).unwrap();
    assert_eq!(
        identity,
        "hostx64/x64/cl.exe 19.44.35229.0\nhostx64/x64/c2.dll 19.44.35229.0\n"
    );

    // "Version" in Chinese, encoded as GBK (code page 936) and as UTF-8.
    for word in [&b"\xb0\xe6\xb1\xbe"[..], "版本".as_bytes()] {
        let chinese = bv_report(word, word, "2052", "19.44.35229.0");
        assert_eq!(msvc_toolset_identity(&chinese).unwrap(), identity);
    }

    let updated = bv_report(b"", b"Version", "1033", "19.44.35230.0");
    assert_ne!(msvc_toolset_identity(&updated).unwrap(), identity);
}

#[test]
fn a_report_without_compiler_passes_has_no_toolset_identity() {
    assert!(
        msvc_toolset_identity("cl : Command line error D8003 : missing source filename").is_none()
    );
}

#[test]
fn a_directory_named_like_a_binary_is_not_the_compiler_pass() {
    let report = r" C:\VS.exe (old.dll)\bin\Hostx64\x64\cl.exe:  Version 19.44.35229.0";
    assert_eq!(
        msvc_toolset_identity(report).unwrap(),
        "hostx64/x64/cl.exe 19.44.35229.0\n"
    );
}
