use super::*;

const UNIT_A: &str = "aaaaaaaaaaaaaaaa";
const UNIT_B: &str = "bbbbbbbbbbbbbbbb";
const CRATE: &str = "demo-0123abcd";
const SESSION: &str = "s-h1a2b3c4d-0abc123-9xyzsvh";
const STEM: &str = "s-h1a2b3c4d-0abc123";

struct Fixture {
    _temp: tempfile::TempDir,
    /// The checkout's units directory.
    units: PathBuf,
    workspace: PathBuf,
    packed: PathBuf,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    // The checkout's directory, which the build's lease creates.
    std::fs::create_dir_all(temp.path().join("incremental")).unwrap();
    Fixture {
        units: temp.path().join("incremental").join(UNITS_DIR),
        packed: temp.path().join("out").join("state.tar.zst"),
        workspace,
        _temp: temp,
    }
}

impl Fixture {
    fn unit(&self, unit: &str) -> PathBuf {
        self.units.join(unit)
    }

    /// Pack `unit`, returning the packed files' size.
    fn pack(&self, unit: &str) -> Option<u64> {
        std::fs::create_dir_all(self.packed.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(&self.packed).unwrap();
        pack_unit(&self.unit(unit), &self.workspace, false, &mut file).unwrap()
    }

    fn unpack(&self, unit: &str, packed: &Path) -> Result<Unpacked> {
        unpack_unit(&self.unit(unit), "demo", &self.workspace, false, packed)
    }
}

fn write(path: &Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// Give `unit` a finished session holding `content`.
fn finished_unit(units: &Path, unit: &str, session: &str, content: &[u8]) {
    let crate_dir = units.join(unit).join(CRATE);
    write(&crate_dir.join(session).join("dep-graph.bin"), content);
    write(
        &crate_dir.join(session).join("nested").join("work.o"),
        b"object",
    );
    let lock = session_lock_name(session.as_ref()).unwrap();
    write(&crate_dir.join(lock), b"");
}

fn read_tree(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in listing.flatten() {
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                let relative = entry.path().strip_prefix(directory).unwrap().to_path_buf();
                files.insert(
                    relative.to_string_lossy().replace('\\', "/"),
                    std::fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    files
}

/// The session as packing and unpacking leave it in a unit.
fn expected_unit(graph: &[u8]) -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        (format!("{CRATE}/{STEM}.lock"), Vec::new()),
        (format!("{CRATE}/{SESSION}/dep-graph.bin"), graph.to_vec()),
        (
            format!("{CRATE}/{SESSION}/nested/work.o"),
            b"object".to_vec(),
        ),
    ])
}

#[derive(Clone, Copy)]
enum Raw<'a> {
    File(&'a [u8]),
    Dir,
    Symlink(&'a str),
}

/// Write packed state entry by entry, with raw names the tar crate's own path
/// checks would refuse to write.
fn craft(packed: &Path, manifest: &[u8], entries: &[(&str, Raw<'_>)]) {
    std::fs::create_dir_all(packed.parent().unwrap()).unwrap();
    let file = std::fs::File::create(packed).unwrap();
    let encoder = zstd::stream::write::Encoder::new(file, 1).unwrap();
    let mut builder = tar::Builder::new(encoder);
    let units = entries
        .iter()
        .filter_map(|(name, _)| name.strip_prefix("blake3/")?.split('/').next())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let trailer = format!(r#"{{"units":{units}}}"#);
    let all = std::iter::once((MANIFEST, Raw::File(manifest)))
        .chain(entries.iter().copied())
        .chain(std::iter::once((TRAILER, Raw::File(trailer.as_bytes()))));
    for (name, raw) in all {
        let mut header = tar::Header::new_old();
        let field = &mut header.as_old_mut().name;
        field[..name.len()].copy_from_slice(name.as_bytes());
        header.set_mode(0o644);
        header.set_mtime(0);
        let data: &[u8] = match raw {
            Raw::File(data) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(data.len() as u64);
                data
            }
            Raw::Dir => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                &[]
            }
            Raw::Symlink(target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_link_name(target).unwrap();
                &[]
            }
        };
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

fn manifest_json(manifest: &Manifest) -> Vec<u8> {
    serde_json::to_vec(manifest).unwrap()
}

/// A well-formed session for `UNIT_A`, for crafted state to add to.
fn good_entries() -> Vec<(String, Raw<'static>)> {
    vec![
        (
            format!("blake3/{UNIT_A}/{CRATE}/{STEM}.lock"),
            Raw::File(b""),
        ),
        (format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/"), Raw::Dir),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/dep-graph.bin"),
            Raw::File(b"graph"),
        ),
    ]
}

fn borrowed<'a>(entries: &'a [(String, Raw<'static>)]) -> Vec<(&'a str, Raw<'static>)> {
    entries
        .iter()
        .map(|(name, raw)| (name.as_str(), *raw))
        .collect()
}

/// Every finished or unfinished session, every lock file, and every staging
/// directory under `root`.
fn leftovers(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in listing.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("s-") || is_import_staging(&entry.file_name()) {
                found.push(name);
            } else if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            }
        }
    }
    found
}

#[test]
#[allow(deprecated)]
fn round_trip_restores_only_the_newest_finished_session() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, "s-old-111-oldsvh", b"old");
    let older = source.unit(UNIT_A).join(CRATE).join("s-old-111-oldsvh");
    filetime::set_file_mtime(&older, filetime::FileTime::from_unix_time(1_000, 0)).unwrap();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph-a");
    // State a compiler was still writing, and another unit's.
    let crate_dir = source.unit(UNIT_A).join(CRATE);
    write(&crate_dir.join("s-new-222-working").join("x"), b"partial");
    write(&crate_dir.join("s-new-222.lock"), b"");
    finished_unit(&source.units, UNIT_B, SESSION, b"graph-b");

    assert_eq!(source.pack(UNIT_A), Some(7 + 6));

    let target = fixture();
    let outcome = unpack_unit(
        &target.unit(UNIT_A),
        "demo",
        &source.workspace,
        false,
        &source.packed,
    )
    .unwrap();
    assert_eq!(outcome, Unpacked::Restored { bytes: 13 });
    assert_eq!(read_tree(&target.unit(UNIT_A)), expected_unit(b"graph-a"));
    assert!(use_stamp_path(&target.unit(UNIT_A)).is_file());
    assert!(!target.unit(UNIT_B).exists());
    assert_eq!(
        leftovers(&target.units).len(),
        2,
        "one session and its lock"
    );
}

#[test]
fn a_unit_without_a_finished_session_packs_nothing() {
    let source = fixture();
    let crate_dir = source.unit(UNIT_A).join(CRATE);
    write(&crate_dir.join("s-new-222-working").join("x"), b"partial");
    write(&crate_dir.join("s-new-222.lock"), b"");
    assert_eq!(source.pack(UNIT_A), None);
    assert_eq!(source.pack(UNIT_B), None, "a unit that does not exist");
}

/// Run `hook` with the session packing chose, before packing locks it.
fn before_lock(hook: impl FnMut(&Path) + 'static) {
    BEFORE_LOCK.with_borrow_mut(|slot| *slot = Some(Box::new(hook)));
}

#[test]
fn a_session_removed_before_it_is_locked_packs_nothing_and_leaves_no_lock() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    // As rustc's collection removes a session: the directory, then its lock.
    before_lock(|session| {
        std::fs::remove_dir_all(session).unwrap();
        std::fs::remove_file(session.with_file_name(format!("{STEM}.lock"))).unwrap();
    });
    assert_eq!(source.pack(UNIT_A), None);
    BEFORE_LOCK.with_borrow_mut(|slot| *slot = None);
    assert_eq!(leftovers(&source.units), Vec::<String>::new());

    // The directory gone and the lock file not yet.
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    before_lock(|session| std::fs::remove_dir_all(session).unwrap());
    assert_eq!(source.pack(UNIT_A), None);
    BEFORE_LOCK.with_borrow_mut(|slot| *slot = None);
    assert_eq!(leftovers(&source.units), vec![format!("{STEM}.lock")]);
}

#[test]
fn a_session_a_compiler_holds_packs_nothing() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    let mut held =
        fslock::LockFile::open(&source.unit(UNIT_A).join(CRATE).join(format!("{STEM}.lock")))
            .unwrap();
    assert!(held.try_lock().unwrap());
    assert_eq!(source.pack(UNIT_A), None);
    drop(held);
    assert_eq!(source.pack(UNIT_A), Some(5 + 6));
}

#[test]
fn packing_refuses_a_directory_that_is_not_a_unit() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    std::fs::create_dir_all(source.packed.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(&source.packed).unwrap();
    for directory in [
        source.units.clone(),
        source.unit(UNIT_A).join(CRATE),
        source.workspace.join(UNIT_A),
    ] {
        let _ = pack_unit(&directory, &source.workspace, false, &mut file)
            .expect_err(&format!("{} was packed", directory.display()));
    }
}

#[test]
fn unpacking_leaves_a_unit_with_finished_state_alone() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"packed");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    finished_unit(&target.units, UNIT_A, "s-9-9-ownsvh", b"own");
    let before = read_tree(&target.unit(UNIT_A));
    let outcome = unpack_unit(
        &target.unit(UNIT_A),
        "demo",
        &source.workspace,
        false,
        &source.packed,
    )
    .unwrap();
    assert_eq!(outcome, Unpacked::Kept);
    assert_eq!(read_tree(&target.unit(UNIT_A)), before);
    assert!(
        !leftovers(&target.units)
            .iter()
            .any(|name| is_import_staging(name.as_ref())),
        "staging was removed"
    );
}

#[test]
fn state_from_another_checkout_path_writes_nothing() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    let outcome = target.unpack(UNIT_A, &source.packed).unwrap();
    assert_eq!(
        outcome,
        Unpacked::Unfit(Fit::OtherWorkspace {
            packed_at: source.workspace.clone()
        })
    );
    assert!(!target.units.exists());
}

#[test]
fn remapped_state_fits_any_checkout_and_only_a_remapping_build() {
    let source = fixture();
    let target = fixture();
    let record = describe(&source.workspace, true, None).unwrap();
    let fit = |root: &Path, remapped| check_description(&record, root, remapped).unwrap().fit;
    assert_eq!(fit(&source.workspace, true), Fit::Usable);
    assert_eq!(fit(&target.workspace, true), Fit::Usable);
    assert_eq!(fit(&source.workspace, false), Fit::OtherRemap);
    assert_eq!(fit(&target.workspace, false), Fit::OtherRemap);

    // What an mbx that knows nothing of the remap compares.
    let generation = |remapped| Manifest::current(&source.workspace, remapped).state_generation;
    assert_ne!(generation(true), generation(false));

    let record = describe(&source.workspace, false, None).unwrap();
    let fit = check_description(&record, &target.workspace, true)
        .unwrap()
        .fit;
    assert_eq!(fit, Fit::OtherRemap);
}

#[test]
fn state_of_another_generation_writes_nothing() {
    let target = fixture();
    for change in [
        |manifest: &mut Manifest| manifest.state_generation = "mbx-incremental-state-v0".into(),
        |manifest: &mut Manifest| manifest.state_epoch += 1,
        |manifest: &mut Manifest| manifest.action_schema = manifest.action_schema.wrapping_add(1),
        |manifest: &mut Manifest| manifest.rustc_adapter = manifest.rustc_adapter.wrapping_add(1),
    ] {
        let mut manifest = Manifest::current(&target.workspace, false);
        manifest.mbx_version = "0.0.1".into();
        change(&mut manifest);
        craft(
            &target.packed,
            &manifest_json(&manifest),
            &borrowed(&good_entries()),
        );
        let outcome = target.unpack(UNIT_A, &target.packed).unwrap();
        assert_eq!(
            outcome,
            Unpacked::Unfit(Fit::OtherStateFormat {
                mbx_version: "0.0.1".into()
            })
        );
        assert!(!target.units.exists());
    }
}

#[test]
fn a_state_record_names_its_packed_state_and_checkout() {
    let target = fixture();
    let packed = mbx_cache_core::CacheDigest::blake3(b"packed state");
    let record = describe(&target.workspace, false, Some(&packed)).unwrap();
    assert_eq!(
        check_description(&record, &target.workspace, false).unwrap(),
        Description {
            fit: Fit::Usable,
            packed_state: Some(packed.clone()),
        }
    );
    assert_eq!(
        check_description(&record, &target.workspace.join("other"), false).unwrap(),
        Description {
            fit: Fit::OtherWorkspace {
                packed_at: target.workspace.clone()
            },
            packed_state: Some(packed),
        }
    );
    let record = describe(&target.workspace, false, None).unwrap();
    assert_eq!(
        check_description(&record, &target.workspace, false)
            .unwrap()
            .packed_state,
        None
    );
}

/// State of another format version, older or newer, is state this mbx
/// cannot use, not damage: runners on mixed mbx versions share a cache.
#[test]
fn state_of_an_older_or_newer_format_does_not_fit() {
    let target = fixture();
    for version in [FORMAT_VERSION - 1, FORMAT_VERSION + 1] {
        let mut other = Manifest::current(&target.workspace, false);
        other.version = version;
        other.mbx_version = "0.0.1".into();
        other.packed_state = Some(mbx_cache_core::CacheDigest::blake3(b"packed state"));
        assert_eq!(
            check_description(&manifest_json(&other), &target.workspace, false).unwrap(),
            Description {
                fit: Fit::OtherStateFormat {
                    mbx_version: "0.0.1".into()
                },
                packed_state: None,
            },
            "format {version}"
        );
        other.packed_state = None;
        craft(
            &target.packed,
            &manifest_json(&other),
            &borrowed(&good_entries()),
        );
        assert_eq!(
            target.unpack(UNIT_A, &target.packed).unwrap(),
            Unpacked::Unfit(Fit::OtherStateFormat {
                mbx_version: "0.0.1".into()
            }),
            "format {version}"
        );
        assert!(!target.units.exists());
    }
}

#[test]
fn a_state_record_of_a_foreign_format_is_refused() {
    let target = fixture();
    let mut foreign = Manifest::current(&target.workspace, false);
    foreign.format = "something-else".into();
    let _ = check_description(&manifest_json(&foreign), &target.workspace, false).unwrap_err();
    let _ = check_description(b"not json", &target.workspace, false).unwrap_err();
}

#[test]
fn state_for_another_unit_is_refused() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    let error = unpack_unit(
        &target.unit(UNIT_B),
        "demo",
        &source.workspace,
        false,
        &source.packed,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("nothing was unpacked"),
        "{error}"
    );
    assert_eq!(leftovers(&target.units), Vec::<String>::new());
    assert!(!target.units.exists());
}

#[test]
fn unpacking_rejects_entries_outside_the_unit() {
    let hostile: Vec<(String, Raw<'static>)> = vec![
        (format!("blake3/{UNIT_A}/../../escape"), Raw::File(b"x")),
        ("/tmp/escape".into(), Raw::File(b"x")),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/./x"),
            Raw::File(b"x"),
        ),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}\\..\\x"),
            Raw::File(b"x"),
        ),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/link"),
            Raw::Symlink("/etc/passwd"),
        ),
        ("checkout.json".to_string(), Raw::File(b"{}")),
        (format!("blake3/{UNIT_A}.use"), Raw::File(b"")),
        (
            format!("blake3/{UNIT_B}/{CRATE}/{SESSION}/x"),
            Raw::File(b"x"),
        ),
        (format!("blake3/{UNIT_A}/{CRATE}/other/x"), Raw::File(b"x")),
        (
            format!("blake3/{UNIT_A}/{CRATE}/s-1-2-working/x"),
            Raw::File(b"x"),
        ),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}"),
            Raw::File(b"x"),
        ),
        (
            format!("blake3/{UNIT_A}/{CRATE}/s-9-9-othersvh/x"),
            Raw::File(b"x"),
        ),
        (
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/con"),
            Raw::File(b"x"),
        ),
    ];
    for (name, raw) in hostile {
        let target = fixture();
        let mut entries = good_entries();
        entries.push((name.clone(), raw));
        craft(
            &target.packed,
            &manifest_json(&Manifest::current(&target.workspace, false)),
            &borrowed(&entries),
        );
        let error = target
            .unpack(UNIT_A, &target.packed)
            .expect_err(&format!("{name} was accepted"));
        assert!(
            error.to_string().contains("nothing was unpacked"),
            "{name}: {error}"
        );
        assert_eq!(
            leftovers(&target.units),
            Vec::<String>::new(),
            "{name} left state behind"
        );
        assert!(!target.unit(UNIT_A).exists(), "{name} left a unit behind");
        assert!(!target.units.parent().unwrap().join("escape").exists());
    }
}

#[test]
fn an_incomplete_session_is_refused() {
    let target = fixture();
    // No lock file.
    let entries = good_entries().into_iter().skip(1).collect::<Vec<_>>();
    craft(
        &target.packed,
        &manifest_json(&Manifest::current(&target.workspace, false)),
        &borrowed(&entries),
    );
    let error = target.unpack(UNIT_A, &target.packed).unwrap_err();
    assert!(error.to_string().contains("incomplete session"), "{error}");
    assert!(!target.units.exists());
}

#[test]
fn damaged_or_cut_state_writes_nothing() {
    let source = fixture();
    // Data zstd cannot shrink, so that every byte changed is in a file.
    let mut state = 7_u64;
    let noise = (0..64 * 1024)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect::<Vec<_>>();
    finished_unit(&source.units, UNIT_A, SESSION, &noise);
    source.pack(UNIT_A).unwrap();
    let packed = std::fs::read(&source.packed).unwrap();

    let mut flipped = packed.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0x40;
    let cut_short = packed[..packed.len() - 3].to_vec();
    let cut_in_half = packed[..packed.len() / 2].to_vec();
    for (label, bytes) in [
        ("flipped", flipped),
        ("cut short", cut_short),
        ("cut in half", cut_in_half),
    ] {
        let target = fixture();
        write(&target.packed, &bytes);
        let _ = unpack_unit(
            &target.unit(UNIT_A),
            "demo",
            &source.workspace,
            false,
            &target.packed,
        )
        .expect_err(&format!("{label} state was unpacked"));
        assert_eq!(leftovers(&target.units), Vec::<String>::new(), "{label}");
        assert!(!target.unit(UNIT_A).exists(), "{label}");
    }
}

#[test]
fn unpacking_removes_what_a_killed_unpack_left() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    let dead = target.units.join(format!("{IMPORT_STAGING_PREFIX}1-dead"));
    write(&dead.join(UNIT_A).join(CRATE).join(SESSION).join("x"), b"x");
    write(&dead.join(IMPORT_STAGING_LOCK), b"");
    // Older than the grace an import that is just starting gets.
    crate::filetime_compat::set_file_mtime(&dead, filetime::FileTime::from_unix_time(1_000, 0))
        .unwrap();
    let outcome = unpack_unit(
        &target.unit(UNIT_A),
        "demo",
        &source.workspace,
        false,
        &source.packed,
    )
    .unwrap();
    assert_eq!(outcome, Unpacked::Restored { bytes: 11 });
    assert!(!dead.exists());
    assert_eq!(read_tree(&target.unit(UNIT_A)), expected_unit(b"graph"));
}

#[test]
fn unpacking_leaves_a_staging_directory_another_import_just_made() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    // Another crate's import between creating its directory and locking it:
    // first with no lock file yet, then with one nobody holds yet.
    let starting = target
        .units
        .join(format!("{IMPORT_STAGING_PREFIX}1-starting"));
    std::fs::create_dir_all(&starting).unwrap();
    let unlocked = target
        .units
        .join(format!("{IMPORT_STAGING_PREFIX}2-unlocked"));
    write(&unlocked.join(IMPORT_STAGING_LOCK), b"");
    let outcome = unpack_unit(
        &target.unit(UNIT_A),
        "demo",
        &source.workspace,
        false,
        &source.packed,
    )
    .unwrap();
    assert_eq!(outcome, Unpacked::Restored { bytes: 11 });
    assert!(starting.is_dir());
    assert!(unlocked.join(IMPORT_STAGING_LOCK).is_file());
}

#[test]
fn unpacking_writes_nothing_through_a_linked_unit_directory() {
    #[cfg(unix)]
    {
        let source = fixture();
        finished_unit(&source.units, UNIT_A, SESSION, b"graph");
        source.pack(UNIT_A).unwrap();
        let target = fixture();
        let elsewhere = target.workspace.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&target.units).unwrap();
        std::os::unix::fs::symlink(&elsewhere, target.unit(UNIT_A)).unwrap();
        let outcome = unpack_unit(
            &target.unit(UNIT_A),
            "demo",
            &source.workspace,
            false,
            &source.packed,
        )
        .unwrap();
        assert_eq!(outcome, Unpacked::Kept);
        assert_eq!(read_tree(&elsewhere), BTreeMap::new());
    }
}

/// Packed state for `UNIT_A` holding `files` files of `size` bytes each.
fn many_files(fixture: &Fixture, files: usize, size: usize) {
    let mut entries = good_entries();
    let data: &'static [u8] = Box::leak(vec![7_u8; size].into_boxed_slice());
    for index in 0..files {
        entries.push((
            format!("blake3/{UNIT_A}/{CRATE}/{SESSION}/file{index}"),
            Raw::File(data),
        ));
    }
    craft(
        &fixture.packed,
        &manifest_json(&Manifest::current(&fixture.workspace, false)),
        &borrowed(&entries),
    );
}

fn unpack_within(fixture: &Fixture, limits: Limits) -> Result<Unpacked> {
    unpack_unit_within(
        &fixture.unit(UNIT_A),
        "demo",
        &fixture.workspace,
        false,
        &fixture.packed,
        limits,
    )
}

#[test]
fn unpacking_stops_at_its_byte_and_entry_limits() {
    // The good entries are a lock, a directory and 5 bytes of graph.
    let target = fixture();
    many_files(&target, 4, 100);
    let fits = Limits {
        bytes: 405,
        entries: 7,
        ..UNPACK_LIMITS
    };
    assert_eq!(
        unpack_within(&target, fits).unwrap(),
        Unpacked::Restored { bytes: 405 }
    );

    for (label, limits) in [
        (
            "bytes",
            Limits {
                bytes: 404,
                ..UNPACK_LIMITS
            },
        ),
        (
            "entries",
            Limits {
                entries: 6,
                ..UNPACK_LIMITS
            },
        ),
    ] {
        let target = fixture();
        many_files(&target, 4, 100);
        let error = unpack_within(&target, limits).expect_err(label);
        assert!(error.to_string().contains("damaged"), "{label}: {error}");
        assert!(error.to_string().contains("more than"), "{label}: {error}");
        assert_eq!(leftovers(&target.units), Vec::<String>::new(), "{label}");
        assert!(!target.unit(UNIT_A).exists(), "{label}");
    }
}

#[test]
fn unpacking_stops_at_its_limit_on_zeros_after_the_end() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    // The tar stream as packed, with 64 KiB more zeros after its end.
    let mut tar = Vec::new();
    zstd::stream::copy_decode(std::fs::File::open(&source.packed).unwrap(), &mut tar).unwrap();
    tar.extend(std::iter::repeat_n(0_u8, 64 * 1024));
    let padded = zstd::stream::encode_all(tar.as_slice(), 1).unwrap();
    let target = fixture();
    write(&target.packed, &padded);
    let unpack = |trailing_bytes| {
        unpack_unit_within(
            &target.unit(UNIT_A),
            "demo",
            &source.workspace,
            false,
            &target.packed,
            Limits {
                trailing_bytes,
                ..UNPACK_LIMITS
            },
        )
    };
    let error = unpack(32 * 1024).unwrap_err();
    assert!(error.to_string().contains("after its end"), "{error}");
    assert!(!target.unit(UNIT_A).exists());
    assert_eq!(
        unpack(UNPACK_LIMITS.trailing_bytes).unwrap(),
        Unpacked::Restored { bytes: 11 }
    );
}

#[test]
fn state_for_another_crate_in_the_same_unit_is_refused() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    for crate_name in ["other", "dem", "demo-0123abcd", "demo_extra"] {
        let target = fixture();
        let error = unpack_unit(
            &target.unit(UNIT_A),
            crate_name,
            &source.workspace,
            false,
            &source.packed,
        )
        .expect_err(crate_name);
        assert!(error.to_string().contains("crate directory"), "{error}");
        assert!(!target.units.exists(), "{crate_name}");
    }
}

#[test]
fn unpacking_stops_at_its_limit_on_the_whole_stream() {
    let source = fixture();
    finished_unit(&source.units, UNIT_A, SESSION, b"graph");
    source.pack(UNIT_A).unwrap();
    let target = fixture();
    let error = unpack_unit_within(
        &target.unit(UNIT_A),
        "demo",
        &source.workspace,
        false,
        &source.packed,
        Limits {
            stream_bytes: 2048,
            ..UNPACK_LIMITS
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("more than"), "{error}");
    assert!(!target.unit(UNIT_A).exists());
}

#[test]
fn a_crate_directory_is_the_crate_and_its_id_with_or_without_a_name_after_it() {
    assert!(crate_directory_of("base-1g3z3h6fauhf6", "base"));
    // A recent nightly names the target after the id.
    assert!(crate_directory_of("base-2bcu16303jk4e-main", "base"));
    assert!(!crate_directory_of("base-2bcu16303jk4e-main-x", "base"));
    assert!(!crate_directory_of("base-", "base"));
    assert!(!crate_directory_of("base-2bcu16303jk4e-", "base"));
    assert!(!crate_directory_of("other-2bcu16303jk4e", "base"));
    assert!(!crate_directory_of("base", "base"));
}

/// Seed `UNIT_A` of the fixture's checkout from a sibling checkout.
fn seed(fixture: &Fixture) -> Option<u64> {
    seed_unit(&fixture.unit(UNIT_A)).unwrap()
}

fn sibling_units(fixture: &Fixture, checkout: &str) -> PathBuf {
    fixture._temp.path().join(checkout).join(UNITS_DIR)
}

#[test]
fn a_unit_is_seeded_from_another_checkouts_remapped_session() {
    let target = fixture();
    let donor = sibling_units(&target, "other");
    finished_unit(&donor, UNIT_A, SESSION, b"graph");
    mark_remapped(&donor.join(UNIT_A), true);

    assert_eq!(seed(&target), Some(11));
    assert_eq!(read_tree(&target.unit(UNIT_A)), expected_unit(b"graph"));
    // A unit that holds state keeps it.
    assert_eq!(seed(&target), None);
}

#[test]
fn a_session_that_was_not_remapped_is_not_copied() {
    let target = fixture();
    let donor = sibling_units(&target, "other");
    finished_unit(&donor, UNIT_A, SESSION, b"graph");
    assert_eq!(seed(&target), None);
    mark_remapped(&donor.join(UNIT_A), true);
    mark_remapped(&donor.join(UNIT_A), false);
    assert_eq!(seed(&target), None);
    assert!(!target.unit(UNIT_A).exists());
}

#[test]
fn a_locked_or_unfinished_donor_session_is_not_copied() {
    let target = fixture();
    let donor = sibling_units(&target, "other");
    finished_unit(&donor, UNIT_A, SESSION, b"graph");
    mark_remapped(&donor.join(UNIT_A), true);
    let lock =
        std::fs::File::open(donor.join(UNIT_A).join(CRATE).join(format!("{STEM}.lock"))).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(seed(&target), None);
    drop(lock);

    let crate_dir = donor.join(UNIT_A).join(CRATE);
    std::fs::rename(
        crate_dir.join(SESSION),
        crate_dir.join(format!("{STEM}-working")),
    )
    .unwrap();
    assert_eq!(seed(&target), None);
    assert!(!target.unit(UNIT_A).exists());
}
