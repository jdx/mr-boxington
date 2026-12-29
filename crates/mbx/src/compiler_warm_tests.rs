use super::*;

const PAGE: u64 = 4096;
const DRIVER: &str = "librustc_driver-0123456789abcdef.so";

fn file(relative: &str, size: u64) -> ToolchainFile {
    ToolchainFile {
        relative: relative.to_string(),
        path: PathBuf::from("/sysroot").join(relative),
        size,
    }
}

fn toolchain(files: Vec<ToolchainFile>) -> Toolchain {
    Toolchain {
        driver: DRIVER.to_string(),
        driver_size: 1,
        files,
    }
}

fn pages(resident: &[u64], count: u64) -> Vec<bool> {
    (0..count).map(|page| resident.contains(&page)).collect()
}

fn map(files: Vec<MapFile>) -> PageMap {
    PageMap {
        version: MAP_VERSION,
        driver: DRIVER.to_string(),
        files,
    }
}

fn map_file(path: &str, size: u64, ranges: Vec<(u64, u64)>) -> MapFile {
    MapFile {
        path: path.to_string(),
        size,
        ranges,
    }
}

#[test]
fn ranges_merge_runs_up_to_thirty_two_pages_apart() {
    let size = 200 * PAGE;
    // Pages 0-1, then a 32-page gap (2..=33) to page 34, which merges; then a
    // 33-page gap (35..=67) to page 68, which does not.
    let resident = pages(&[0, 1, 34, 68, 69], 200);
    assert_eq!(
        ranges_from_pages(&resident, PAGE, size),
        vec![(0, 35 * PAGE), (68 * PAGE, 2 * PAGE)]
    );
    assert!(ranges_from_pages(&pages(&[], 200), PAGE, size).is_empty());
}

#[test]
fn ranges_end_at_the_file_and_stay_page_aligned() {
    // A partial last page ends the range at the file's end.
    let size = 3 * PAGE + 100;
    let ranges = ranges_from_pages(&pages(&[0, 3], 4), PAGE, size);
    assert_eq!(ranges, vec![(0, size)]);
    for (offset, _) in ranges {
        assert_eq!(offset % PAGE, 0);
    }
    // Round trip through pages.
    let back = pages_from_ranges(&[(0, size)], PAGE, size);
    assert_eq!(back, vec![true; 4]);
}

#[test]
fn map_serializes_in_the_shared_format() {
    let map = map(vec![map_file(
        "lib/librustc_driver-62d0ff9ea62999cc.so",
        164_102_144,
        vec![(0, 1_048_576), (4_194_304, 65_536)],
    )]);
    let json = serde_json::to_string(&map).unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"version":1,"driver":"{DRIVER}","files":[{{"path":"lib/librustc_driver-62d0ff9ea62999cc.so","size":164102144,"ranges":[[0,1048576],[4194304,65536]]}}]}}"#
        )
    );
    assert_eq!(parse_map(json.as_bytes()), Some(map));
}

#[test]
fn maps_of_another_version_or_unparsable_or_oversized_are_ignored() {
    let mut other = map(vec![]);
    other.version = 2;
    assert_eq!(parse_map(&serde_json::to_vec(&other).unwrap()), None);
    assert_eq!(parse_map(b"{not json"), None);
    assert_eq!(parse_map(br#"{"version":1}"#), None);

    let mut big = serde_json::to_vec(&map(vec![])).unwrap();
    big.extend(std::iter::repeat_n(
        b' ',
        usize::try_from(MAX_MAP_BYTES).unwrap(),
    ));
    assert_eq!(parse_map(&big), None);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("big.json");
    std::fs::write(&path, &big).unwrap();
    assert_eq!(read_map(&path), None);
    std::fs::write(&path, serde_json::to_vec(&map(vec![])).unwrap()).unwrap();
    assert_eq!(read_map(&path), Some(map(vec![])));
}

#[test]
fn map_paths_must_be_relative_and_normal() {
    assert!(valid_relative("lib/librustc_driver.so"));
    assert!(!valid_relative(""));
    assert!(!valid_relative("/lib/librustc_driver.so"));
    assert!(!valid_relative("../lib/x.so"));
    assert!(!valid_relative("lib/../../etc/passwd"));
    assert!(!valid_relative("./lib/x.so"));
}

#[test]
fn plans_keep_only_valid_entries_and_clamp_ranges() {
    let toolchain = toolchain(vec![
        file("bin/rustc", 4 * PAGE),
        file(&format!("lib/{DRIVER}"), 10 * PAGE),
    ]);
    let map = map(vec![
        // Clamped at the end, an empty and an out-of-file range dropped,
        // overlapping ranges merged, unsorted input sorted.
        map_file(
            &format!("lib/{DRIVER}"),
            10 * PAGE,
            vec![
                (8 * PAGE, 4 * PAGE),
                (0, PAGE),
                (PAGE / 2, PAGE),
                (3 * PAGE, 0),
                (20 * PAGE, PAGE),
                (u64::MAX, 2),
            ],
        ),
        // Size mismatch: skipped.
        map_file("bin/rustc", 5 * PAGE, vec![(0, PAGE)]),
        // Climbing out, absolute, or not scanned: skipped.
        map_file("../bin/rustc", 4 * PAGE, vec![(0, PAGE)]),
        map_file("/sysroot/bin/rustc", 4 * PAGE, vec![(0, PAGE)]),
        map_file("bin/cargo", 4 * PAGE, vec![(0, PAGE)]),
    ]);
    assert_eq!(
        plan(&map, &toolchain),
        Some(vec![PlannedFile {
            file: 1,
            ranges: vec![(0, PAGE + PAGE / 2), (8 * PAGE, 2 * PAGE)],
        }])
    );

    let mut other_driver = map.clone();
    other_driver.driver = "librustc_driver-ffff.so".into();
    assert_eq!(plan(&other_driver, &toolchain), None);
    let mut other_version = map;
    other_version.version = 0;
    assert_eq!(plan(&other_version, &toolchain), None);

    // A map with nothing left to read is no map.
    assert_eq!(plan(&self::map(Vec::new()), &toolchain), None);
    let nothing_usable = self::map(vec![
        map_file("bin/rustc", 5 * PAGE, vec![(0, PAGE)]),
        map_file(&format!("lib/{DRIVER}"), 10 * PAGE, vec![(3 * PAGE, 0)]),
    ]);
    assert_eq!(plan(&nothing_usable, &toolchain), None);
}

#[test]
fn reads_follow_rustlib_then_driver_then_the_rest_with_llvm_last() {
    let toolchain = toolchain(vec![
        file("bin/cargo", PAGE),
        file("lib/libLLVM.so.23.1-rust-1.101.0-beta", PAGE),
        file(&format!("lib/{DRIVER}"), PAGE),
        file("lib/libstd-abc.so", PAGE),
        file(
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/libcore-abc.rmeta",
            PAGE,
        ),
        file("libexec/rust-analyzer-proc-macro-srv", PAGE),
    ]);
    let planned = (0..toolchain.files.len())
        .map(|file| PlannedFile {
            file,
            ranges: vec![(0, PAGE)],
        })
        .collect::<Vec<_>>();
    let order = read_order(&planned, &toolchain)
        .into_iter()
        .map(|entry| toolchain.files[planned[entry].file].relative.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        vec![
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/libcore-abc.rmeta",
            &format!("lib/{DRIVER}"),
            "bin/cargo",
            "lib/libstd-abc.so",
            "libexec/rust-analyzer-proc-macro-srv",
            "lib/libLLVM.so.23.1-rust-1.101.0-beta",
        ]
    );
}

#[test]
fn reading_skips_resident_ranges_and_stops_between_chunks() {
    let chunk = CHUNK_BYTES as u64;
    let toolchain = toolchain(vec![
        file("lib/a.so", 4 * chunk),
        file("lib/rustlib/b.rmeta", 4 * chunk),
    ]);
    let planned = vec![
        PlannedFile {
            file: 0,
            ranges: vec![(0, 3 * chunk)],
        },
        PlannedFile {
            file: 1,
            ranges: vec![(0, PAGE), (2 * chunk, PAGE)],
        },
    ];
    // b's first range is resident already.
    let before = Snapshot(vec![vec![], pages(&[0], (4 * chunk).div_ceil(PAGE))]);
    let stop = AtomicBool::new(false);
    let mut reads = Vec::new();
    let outcome = read_planned(
        &planned,
        &toolchain,
        &before,
        PAGE,
        &stop,
        |file, buffer, offset| {
            reads.push((file.relative.clone(), offset, buffer.len()));
            Some(buffer.len())
        },
    );
    assert_eq!(
        outcome,
        ReadOutcome {
            bytes: 3 * chunk + PAGE,
            complete: true
        }
    );
    assert_eq!(
        reads,
        vec![
            ("lib/rustlib/b.rmeta".to_string(), 2 * chunk, PAGE as usize),
            ("lib/a.so".to_string(), 0, CHUNK_BYTES),
            ("lib/a.so".to_string(), chunk, CHUNK_BYTES),
            ("lib/a.so".to_string(), 2 * chunk, CHUNK_BYTES),
        ]
    );

    // Stopped after the first chunk.
    let mut count = 0;
    let outcome = read_planned(
        &planned,
        &toolchain,
        &Snapshot::default(),
        PAGE,
        &stop,
        |_, buffer, _| {
            count += 1;
            if count == 2 {
                stop.store(true, Ordering::Relaxed);
            }
            Some(buffer.len())
        },
    );
    assert_eq!(count, 2);
    assert!(!outcome.complete);

    // A failing file gives up on that file only.
    let stop = AtomicBool::new(false);
    let outcome = read_planned(
        &planned,
        &toolchain,
        &Snapshot::default(),
        PAGE,
        &stop,
        |file, buffer, _| (file.relative != "lib/a.so").then_some(buffer.len()),
    );
    assert_eq!(
        outcome,
        ReadOutcome {
            bytes: 2 * PAGE,
            complete: true
        }
    );
}

#[test]
fn warming_is_skipped_when_mostly_resident_or_memory_is_short() {
    assert_eq!(decide_warm(0, 0, Some(0)), WarmDecision::AlreadyResident);
    assert_eq!(decide_warm(100, 90, Some(0)), WarmDecision::AlreadyResident);
    assert_eq!(decide_warm(100, 89, Some(22)), WarmDecision::Read);
    assert_eq!(decide_warm(100, 89, Some(21)), WarmDecision::LowMemory);
    assert_eq!(decide_warm(100, 0, None), WarmDecision::LowMemory);
}

/// A toolchain of one 256 MiB file.
fn big_toolchain() -> (Toolchain, u64) {
    let size = 256 * MIB;
    (
        toolchain(vec![file(&format!("lib/{DRIVER}"), size)]),
        size / PAGE,
    )
}

fn resident_mib(megabytes: u64, count: u64) -> Vec<bool> {
    (0..count)
        .map(|page| page < megabytes * MIB / PAGE)
        .collect()
}

#[test]
fn a_map_is_recorded_only_after_a_cold_start_and_a_real_compile() {
    let (toolchain, count) = big_toolchain();
    let cold = Snapshot(vec![resident_mib(10, count)]);
    let compiled = Snapshot(vec![resident_mib(100, count)]);
    match decide_record(&toolchain, None, WarmState::NoMap, &cold, &compiled, PAGE) {
        RecordDecision::Write { map, reason } => {
            assert_eq!(
                map.files,
                vec![map_file(
                    &format!("lib/{DRIVER}"),
                    256 * MIB,
                    vec![(0, 100 * MIB)]
                )]
            );
            assert_eq!(map.driver, DRIVER);
            assert!(reason.contains("recorded 90 MiB in 1 ranges"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    // Warm at the start: 64 of 256 MiB is 25 %.
    let warm = Snapshot(vec![resident_mib(64, count)]);
    let more = Snapshot(vec![resident_mib(200, count)]);
    assert!(matches!(
        decide_record(&toolchain, None, WarmState::NoMap, &warm, &more, PAGE),
        RecordDecision::Nothing(_)
    ));
    // Cold, but the build paged in less than 32 MiB.
    let little = Snapshot(vec![resident_mib(41, count)]);
    assert!(matches!(
        decide_record(&toolchain, None, WarmState::NoMap, &cold, &little, PAGE),
        RecordDecision::Nothing(_)
    ));
    let enough = Snapshot(vec![resident_mib(42, count)]);
    assert!(matches!(
        decide_record(&toolchain, None, WarmState::NoMap, &cold, &enough, PAGE),
        RecordDecision::Write { .. }
    ));
}

#[test]
fn a_map_grows_by_what_the_build_needed_outside_it() {
    let (toolchain, count) = big_toolchain();
    let planned = vec![PlannedFile {
        file: 0,
        ranges: vec![(0, 50 * MIB)],
    }];
    let before = Snapshot(vec![resident_mib(1, count)]);
    // The warm read the plan; the build also needed 50..58 MiB.
    let after = Snapshot(vec![resident_mib(58, count)]);
    for state in [WarmState::Finished, WarmState::AlreadyResident] {
        match decide_record(&toolchain, Some(&planned), state, &before, &after, PAGE) {
            RecordDecision::Write { map, reason } => {
                assert_eq!(map.files[0].ranges, vec![(0, 58 * MIB)]);
                assert!(reason.contains("grew by 8 MiB"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }
    // Less than 8 MiB outside the plan.
    let after = Snapshot(vec![resident_mib(57, count)]);
    assert!(matches!(
        decide_record(
            &toolchain,
            Some(&planned),
            WarmState::Finished,
            &before,
            &after,
            PAGE
        ),
        RecordDecision::Nothing(_)
    ));
    // Pages resident before the build are not growth.
    let before = Snapshot(vec![resident_mib(55, count)]);
    let after = Snapshot(vec![resident_mib(60, count)]);
    assert!(matches!(
        decide_record(
            &toolchain,
            Some(&planned),
            WarmState::Finished,
            &before,
            &after,
            PAGE
        ),
        RecordDecision::Nothing(_)
    ));
    // An interrupted or skipped warm writes nothing.
    let before = Snapshot(vec![resident_mib(1, count)]);
    let after = Snapshot(vec![resident_mib(200, count)]);
    for state in [WarmState::Interrupted, WarmState::LowMemory] {
        assert!(matches!(
            decide_record(&toolchain, Some(&planned), state, &before, &after, PAGE),
            RecordDecision::Nothing(_)
        ));
    }
}

#[test]
fn the_toolchain_is_named_by_its_one_driver() {
    let sysroot = tempfile::tempdir().unwrap();
    let lib = sysroot.path().join("lib");
    std::fs::create_dir_all(lib.join("rustlib/src/rust")).unwrap();
    std::fs::create_dir_all(lib.join("rustlib/x86_64-unknown-linux-gnu/lib")).unwrap();
    std::fs::create_dir_all(sysroot.path().join("bin")).unwrap();
    assert_eq!(driver(sysroot.path()), None);

    std::fs::write(lib.join(DRIVER), vec![0u8; 3 * PAGE as usize]).unwrap();
    std::fs::write(
        lib.join("rustlib/src/rust/big.rs"),
        vec![0u8; PAGE as usize],
    )
    .unwrap();
    std::fs::write(
        lib.join("rustlib/x86_64-unknown-linux-gnu/lib/libcore-abc.rmeta"),
        vec![0u8; PAGE as usize],
    )
    .unwrap();
    std::fs::write(sysroot.path().join("bin/rustc"), vec![0u8; 10]).unwrap();
    std::fs::write(sysroot.path().join("bin/cargo"), vec![0u8; PAGE as usize]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(lib.join(DRIVER), sysroot.path().join("bin/link")).unwrap();
    let toolchain = load_toolchain(sysroot.path(), PAGE).unwrap();
    assert_eq!(toolchain.driver, DRIVER);
    assert_eq!(toolchain.driver_size, 3 * PAGE);
    assert_eq!(toolchain.map_name(), format!("{DRIVER}-{}.json", 3 * PAGE));
    // Small files, sources and symlinks are not scanned.
    assert_eq!(
        toolchain
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<Vec<_>>(),
        vec![
            "bin/cargo",
            &format!("lib/{DRIVER}"),
            "lib/rustlib/x86_64-unknown-linux-gnu/lib/libcore-abc.rmeta",
        ]
    );

    std::fs::write(lib.join("librustc_driver-second.so"), b"x").unwrap();
    assert_eq!(driver(sysroot.path()), None);
    assert!(load_toolchain(sysroot.path(), PAGE).is_none());
}

#[test]
fn maps_are_written_whole_and_read_back() {
    let directory = tempfile::tempdir().unwrap();
    let map_dir = directory.path().join(MAP_DIR);
    let first = map(vec![map_file("bin/cargo", PAGE, vec![(0, PAGE)])]);
    write_map(&map_dir, "a.json", &first).unwrap();
    assert_eq!(read_map(&map_dir.join("a.json")), Some(first));
    let second = map(vec![]);
    write_map(&map_dir, "a.json", &second).unwrap();
    assert_eq!(read_map(&map_dir.join("a.json")), Some(second));
    assert_eq!(std::fs::read_dir(&map_dir).unwrap().count(), 1);
}

#[test]
fn the_first_wrapper_call_answers_and_later_ones_leave_it_alone() {
    let directory = tempfile::tempdir().unwrap();
    let request = directory.path().join(REQUEST_FILE);
    // Absolute on every platform, which a path starting with `/` is not on
    // Windows.
    let one = directory.path().join("one");
    let two = directory.path().join("two");
    assert_eq!(read_request(&request), None);

    // A compiler that cannot tell is asked once: its claim stays, empty, and
    // the session reads no answer from it.
    let unanswered = directory.path().join("unanswered");
    assert!(!answer_request_with(&unanswered, || None));
    assert_eq!(std::fs::read(&unanswered).unwrap(), b"");
    assert_eq!(read_request(&unanswered), None);
    let mut asked = false;
    assert!(!answer_request_with(&unanswered, || {
        asked = true;
        None
    }));
    assert!(
        !asked,
        "a compiler that could not tell must not be asked again"
    );

    assert!(answer_request_with(&request, || Some(one.clone())));
    assert_eq!(read_request(&request), Some(one.clone()));
    let mut asked = false;
    assert!(!answer_request_with(&request, || {
        asked = true;
        Some(two.clone())
    }));
    assert!(!asked, "a later call must not compute the sysroot");
    assert_eq!(read_request(&request), Some(one.clone()));

    // An answer still being written, or a relative one, is not an answer.
    std::fs::write(&request, path_bytes(&one)).unwrap();
    assert_eq!(read_request(&request), None);
    std::fs::write(&request, b"relative\n").unwrap();
    assert_eq!(read_request(&request), None);
}

#[test]
fn a_session_waits_for_the_answer_until_the_build_ends() {
    let directory = tempfile::tempdir().unwrap();
    let request = directory.path().join(REQUEST_FILE);
    let one = directory.path().join("one");
    let stop = AtomicBool::new(true);
    assert_eq!(wait_for_sysroot(&request, &stop), None);
    let mut answer = path_bytes(&one);
    answer.push(b'\n');
    std::fs::write(&request, answer).unwrap();
    assert_eq!(wait_for_sysroot(&request, &stop), Some(one));
}

#[test]
fn the_note_mentions_only_real_reads() {
    let report = Report {
        bytes: 251 * MIB + 5,
        elapsed: Duration::from_millis(4200),
        upload: None,
    };
    assert_eq!(
        report.note().as_deref(),
        Some("mbx[warm]: read 251 MiB of the compiler into memory in 4.2s")
    );
    let small = Report {
        bytes: MIB - 1,
        elapsed: Duration::from_secs(1),
        upload: None,
    };
    assert_eq!(small.note(), None);
}

#[cfg(target_os = "linux")]
#[test]
fn mincore_reports_one_entry_per_page() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data");
    let page = page_size();
    let size = 5 * page + 7;
    std::fs::write(&path, vec![1u8; usize::try_from(size).unwrap()]).unwrap();
    let pages = platform::Mincore.pages(&path, size, page).unwrap();
    assert_eq!(pages.len(), 6);
    // Whatever is resident, ranges built from it stay inside the file.
    for (offset, length) in ranges_from_pages(&pages, page, size) {
        assert_eq!(offset % page, 0);
        assert!(offset + length <= size);
    }
    // A file shorter than asked, or missing, cannot be queried.
    assert_eq!(platform::Mincore.pages(&path, size + page, page), None);
    assert_eq!(
        platform::Mincore.pages(&directory.path().join("missing"), page, page),
        None
    );
    // Reading through the platform reader returns the file's bytes.
    let file = ToolchainFile {
        relative: "data".into(),
        path: path.clone(),
        size,
    };
    let mut buffer = vec![0u8; 16];
    assert_eq!(platform::read_at(&file, &mut buffer, size - 7), Some(7));
    assert_eq!(&buffer[..7], &[1u8; 7]);
}

fn remote() -> RemoteKey {
    remote_key(DRIVER, 1).unwrap()
}

fn manifest_with(remote: &RemoteKey, adapter: &str, payload: &str) -> Vec<u8> {
    serde_json::to_vec(&TaskActionManifest {
        version: 1,
        task: remote.task.clone(),
        predictions: vec![mbx_cache_core::ActionPrediction {
            invocation: remote.key.clone(),
            action: remote.key.clone(),
            adapter: adapter.into(),
            payload: payload.into(),
        }],
    })
    .unwrap()
}

#[test]
fn the_remote_task_is_named_by_the_driver_and_its_size() {
    let key = remote();
    assert_eq!(key.task.len(), 64);
    assert!(
        key.task
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(remote_key(DRIVER, 1), Some(key.clone()));
    assert_ne!(remote_key(DRIVER, 2).unwrap().task, key.task);
    assert_ne!(
        remote_key("librustc_driver-ffffffffffffffff.so", 1)
            .unwrap()
            .task,
        key.task
    );
    assert_eq!(TaskActionManifest::selector(&key.task).unwrap().1, key.key);
}

#[test]
fn a_map_round_trips_through_a_valid_manifest() {
    let key = remote();
    let page_map = map(vec![map_file("lib/libstd.so", 3 * PAGE, vec![(0, PAGE)])]);
    let bytes = encode_manifest(&key, &page_map).unwrap();
    let manifest: TaskActionManifest = serde_json::from_slice(&bytes).unwrap();
    assert!(manifest.validate());
    // What the cache server checks before it stores a manifest.
    assert_eq!(manifest.selector_digest(), key.key);
    assert_eq!(manifest.predictions[0].adapter, REMOTE_ADAPTER);
    assert_eq!(decode_manifest(&key, &bytes), Some(page_map));
}

#[test]
fn only_a_valid_compiler_pages_prediction_yields_a_map() {
    let key = remote();
    let payload = serde_json::to_string(&map(vec![])).unwrap();
    assert!(decode_manifest(&key, &manifest_with(&key, "rustc", &payload)).is_none());
    assert!(decode_manifest(&key, &manifest_with(&key, REMOTE_ADAPTER, "[1,2]")).is_none());
    assert!(decode_manifest(&key, &manifest_with(&key, REMOTE_ADAPTER, "{")).is_none());
    let other_version = payload.replace("\"version\":1", "\"version\":2");
    assert!(decode_manifest(&key, &manifest_with(&key, REMOTE_ADAPTER, &other_version)).is_none());
    // Stored under another toolchain's task.
    let other = remote_key(DRIVER, 2).unwrap();
    assert!(decode_manifest(&key, &manifest_with(&other, REMOTE_ADAPTER, &payload)).is_none());
    assert!(decode_manifest(&key, b"not json").is_none());
    assert!(decode_manifest(&key, &manifest_with(&key, REMOTE_ADAPTER, &payload)).is_some());
}

#[test]
fn a_map_too_large_for_one_prediction_is_not_encoded() {
    let files = (0..4000)
        .map(|index| {
            map_file(
                &format!("lib/rustlib/lib{index:05}.rlib"),
                PAGE,
                vec![(0, PAGE)],
            )
        })
        .collect();
    let page_map = map(files);
    assert!(
        serde_json::to_string(&page_map).unwrap().len()
            > mbx_cache_core::MAX_ACTION_PREDICTION_PAYLOAD
    );
    assert_eq!(encode_manifest(&remote(), &page_map), None);
}

#[test]
fn merging_unions_ranges_of_the_same_files() {
    let ours = map(vec![
        map_file("lib/a.so", 10 * PAGE, vec![(0, PAGE), (4 * PAGE, PAGE)]),
        map_file("lib/c.so", 10 * PAGE, vec![(0, PAGE)]),
    ]);
    let theirs = map(vec![
        map_file(
            "lib/a.so",
            10 * PAGE,
            vec![(PAGE, PAGE), (8 * PAGE, 9 * PAGE)],
        ),
        map_file("lib/b.so", 4 * PAGE, vec![(0, 2 * PAGE)]),
        // Another size of the same file: ours wins.
        map_file("lib/c.so", 20 * PAGE, vec![(12 * PAGE, PAGE)]),
        map_file("../escape", 4 * PAGE, vec![(0, PAGE)]),
    ]);
    assert_eq!(
        merge_maps(&ours, &theirs),
        map(vec![
            map_file(
                "lib/a.so",
                10 * PAGE,
                vec![(0, 2 * PAGE), (4 * PAGE, PAGE), (8 * PAGE, 2 * PAGE)]
            ),
            map_file("lib/b.so", 4 * PAGE, vec![(0, 2 * PAGE)]),
            map_file("lib/c.so", 10 * PAGE, vec![(0, PAGE)]),
        ])
    );
    let mut foreign = theirs.clone();
    foreign.driver = "librustc_driver-ffffffffffffffff.so".into();
    assert_eq!(merge_maps(&ours, &foreign), ours);
}

#[test]
fn only_a_configured_remote_in_a_reading_or_writing_mode_is_used() {
    let url = Some("http://127.0.0.1:1");
    assert_eq!(
        remote_access(url, Some(RemoteCacheMode::ReadWrite)),
        (true, true)
    );
    assert_eq!(
        remote_access(url, Some(RemoteCacheMode::ReadOnly)),
        (true, false)
    );
    assert_eq!(
        remote_access(url, Some(RemoteCacheMode::WriteOnly)),
        (false, true)
    );
    assert_eq!(remote_access(url, None), (false, false));
    assert_eq!(
        remote_access(None, Some(RemoteCacheMode::ReadWrite)),
        (false, false)
    );
    assert_eq!(
        remote_access(Some(" "), Some(RemoteCacheMode::ReadWrite)),
        (false, false)
    );
}

/// An in-memory manifest store with a strong-ETag counter.
#[derive(Default)]
struct FakeStore {
    current: std::sync::Mutex<Option<(Vec<u8>, String)>>,
    /// Stored by another writer just before each conditional write.
    racer: Option<Vec<u8>>,
    /// Answer every conditional write with `ConditionsUnsupported`.
    unconditional: bool,
    fail: bool,
    /// Refuse reads only.
    unreadable: bool,
    /// How long each conditional write takes to answer.
    delay: Duration,
    puts: std::sync::Mutex<Vec<Option<String>>>,
    tags: std::sync::atomic::AtomicU32,
}

impl FakeStore {
    fn holding(bytes: Vec<u8>) -> Self {
        let store = Self::default();
        store.replace(bytes);
        store
    }

    fn replace(&self, bytes: Vec<u8>) -> String {
        let tag = format!("e{}", self.tags.fetch_add(1, Ordering::Relaxed));
        *self.current.lock().unwrap() = Some((bytes, tag.clone()));
        tag
    }

    fn stored_map(&self) -> Option<PageMap> {
        let current = self.current.lock().unwrap().clone()?;
        decode_manifest(&remote(), &current.0)
    }
}

/// Lets a test hand a store over and still look at it afterwards.
impl<S: ManifestStore> ManifestStore for &S {
    async fn get(&self, key: &CacheDigest) -> jdx_err::Result<Option<RemoteActionManifest>> {
        (**self).get(key).await
    }

    async fn put(
        &self,
        key: &CacheDigest,
        bytes: &[u8],
        etag: Option<&str>,
    ) -> jdx_err::Result<ManifestPutOutcome> {
        (**self).put(key, bytes, etag).await
    }

    async fn put_unconditionally(&self, key: &CacheDigest, bytes: &[u8]) -> jdx_err::Result<()> {
        (**self).put_unconditionally(key, bytes).await
    }
}

impl ManifestStore for FakeStore {
    async fn get(&self, _key: &CacheDigest) -> jdx_err::Result<Option<RemoteActionManifest>> {
        if self.fail || self.unreadable {
            jdx_err::bail!("refused");
        }
        Ok(self
            .current
            .lock()
            .unwrap()
            .clone()
            .map(|(bytes, etag)| RemoteActionManifest { bytes, etag }))
    }

    async fn put(
        &self,
        _key: &CacheDigest,
        bytes: &[u8],
        etag: Option<&str>,
    ) -> jdx_err::Result<ManifestPutOutcome> {
        if self.fail {
            jdx_err::bail!("refused");
        }
        self.puts.lock().unwrap().push(etag.map(str::to_string));
        tokio::time::sleep(self.delay).await;
        if self.unconditional {
            return Ok(ManifestPutOutcome::ConditionsUnsupported);
        }
        if let Some(racer) = &self.racer {
            self.replace(racer.clone());
        }
        let current = self
            .current
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, tag)| tag.clone());
        if current.as_deref() != etag {
            return Ok(ManifestPutOutcome::PreconditionFailed);
        }
        self.replace(bytes.to_vec());
        Ok(ManifestPutOutcome::Stored)
    }

    async fn put_unconditionally(&self, _key: &CacheDigest, bytes: &[u8]) -> jdx_err::Result<()> {
        self.replace(bytes.to_vec());
        Ok(())
    }
}

fn ours() -> PageMap {
    map(vec![map_file("lib/a.so", 10 * PAGE, vec![(0, PAGE)])])
}

fn theirs() -> PageMap {
    map(vec![map_file(
        "lib/a.so",
        10 * PAGE,
        vec![(5 * PAGE, PAGE)],
    )])
}

fn both() -> PageMap {
    map(vec![map_file(
        "lib/a.so",
        10 * PAGE,
        vec![(0, PAGE), (5 * PAGE, PAGE)],
    )])
}

#[tokio::test]
async fn fetching_reads_a_stored_map_and_its_tag() {
    let key = remote();
    let store = FakeStore::holding(encode_manifest(&key, &theirs()).unwrap());
    let fetched = fetch(&store, &key).await;
    assert_eq!(fetched.map, Some(theirs()));
    assert_eq!(fetched.etag.as_deref(), Some("e0"));

    let fetched = fetch(&FakeStore::default(), &key).await;
    assert!(fetched.map.is_none() && fetched.etag.is_none() && !fetched.unread);

    let failing = FakeStore {
        fail: true,
        ..FakeStore::holding(encode_manifest(&key, &theirs()).unwrap())
    };
    let fetched = fetch(&failing, &key).await;
    assert!(fetched.map.is_none() && fetched.etag.is_none());
    assert!(fetched.unread, "a failed read is not an empty cache");

    // An unusable manifest is no map, but its tag lets a new map replace it.
    let broken = FakeStore::holding(manifest_with(&key, REMOTE_ADAPTER, "{}"));
    let fetched = fetch(&broken, &key).await;
    assert!(fetched.map.is_none());
    assert_eq!(fetched.etag.as_deref(), Some("e0"));
}

#[tokio::test]
async fn a_recorded_map_is_stored_only_where_none_exists_or_unchanged() {
    let key = remote();
    let empty = FakeStore::default();
    assert_eq!(store(&empty, &key, ours(), None).await, Some(ours()));
    assert_eq!(*empty.puts.lock().unwrap(), vec![None]);
    assert_eq!(empty.stored_map(), Some(ours()));

    let read = FakeStore::holding(encode_manifest(&key, &theirs()).unwrap());
    assert_eq!(
        store(&read, &key, ours(), Some("e0".into())).await,
        Some(ours())
    );
    assert_eq!(read.stored_map(), Some(ours()));
}

#[tokio::test]
async fn a_lost_race_merges_the_winner_and_retries_once() {
    let key = remote();
    let raced = FakeStore::holding(encode_manifest(&key, &theirs()).unwrap());
    assert_eq!(store(&raced, &key, ours(), None).await, Some(both()));
    assert_eq!(*raced.puts.lock().unwrap(), vec![None, Some("e0".into())]);
    assert_eq!(raced.stored_map(), Some(both()));

    // Losing twice gives up after the one retry.
    let busy = FakeStore {
        racer: Some(encode_manifest(&key, &theirs()).unwrap()),
        ..FakeStore::default()
    };
    assert_eq!(store(&busy, &key, ours(), None).await, None);
    assert_eq!(busy.puts.lock().unwrap().len(), 2);
    assert_eq!(busy.stored_map(), Some(theirs()));

    // A store without conditional writes takes a merged unconditional one.
    let plain = FakeStore {
        unconditional: true,
        ..FakeStore::holding(encode_manifest(&key, &theirs()).unwrap())
    };
    assert_eq!(store(&plain, &key, ours(), None).await, Some(both()));
    assert_eq!(plain.stored_map(), Some(both()));
}

#[tokio::test]
async fn a_map_that_cannot_be_merged_is_not_written_over_the_stored_one() {
    let key = remote();
    for unconditional in [true, false] {
        let unreadable = FakeStore {
            unconditional,
            unreadable: true,
            ..FakeStore::holding(encode_manifest(&key, &theirs()).unwrap())
        };
        assert_eq!(store(&unreadable, &key, ours(), None).await, None);
        assert_eq!(unreadable.puts.lock().unwrap().len(), 1);
        assert_eq!(unreadable.stored_map(), Some(theirs()));
    }
}

#[tokio::test]
async fn store_errors_are_swallowed() {
    let failing = FakeStore {
        fail: true,
        ..FakeStore::default()
    };
    assert_eq!(store(&failing, &remote(), ours(), None).await, None);
}

fn upload(map_dir: &Path, etag: Option<&str>) -> Upload {
    Upload {
        remote: remote(),
        map: ours(),
        etag: etag.map(str::to_string),
        map_dir: map_dir.to_path_buf(),
        map_name: "map.json".into(),
    }
}

#[tokio::test]
async fn publishing_keeps_a_merged_map_stored_in_time() {
    let directory = tempfile::tempdir().unwrap();
    let raced = FakeStore::holding(encode_manifest(&remote(), &theirs()).unwrap());
    publish_within(
        Duration::from_secs(60),
        upload(directory.path(), None),
        async { Some(&raced) },
    )
    .await;
    assert_eq!(raced.stored_map(), Some(both()));
    assert_eq!(read_map(&directory.path().join("map.json")), Some(both()));
}

#[tokio::test]
async fn publishing_gives_up_after_one_limit_in_all() {
    let directory = tempfile::tempdir().unwrap();
    // Each write alone fits in the limit, but a lost race needs two.
    let slow = FakeStore {
        delay: Duration::from_millis(200),
        ..FakeStore::holding(encode_manifest(&remote(), &theirs()).unwrap())
    };
    let started = Instant::now();
    publish_within(
        Duration::from_millis(300),
        upload(directory.path(), None),
        async { Some(&slow) },
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(slow.puts.lock().unwrap().len(), 2, "the retry was started");
    assert_eq!(slow.stored_map(), Some(theirs()));
    assert!(!directory.path().join("map.json").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_fetched_map_is_kept_and_planned_and_a_local_one_needs_no_fetch() {
    let directory = tempfile::tempdir().unwrap();
    let sysroot = directory.path().join("sysroot");
    let map_dir = directory.path().join(MAP_DIR);
    let page = page_size();
    std::fs::create_dir_all(sysroot.join("lib/rustlib")).unwrap();
    let driver_size = 4 * page;
    std::fs::write(
        sysroot.join("lib").join(DRIVER),
        vec![0u8; usize::try_from(driver_size).unwrap()],
    )
    .unwrap();
    std::fs::write(
        sysroot.join("lib/rustlib/libstd.rlib"),
        vec![0u8; usize::try_from(2 * page).unwrap()],
    )
    .unwrap();
    let fetched_map = map(vec![map_file(
        "lib/rustlib/libstd.rlib",
        2 * page,
        vec![(0, page)],
    )]);
    let stop = AtomicBool::new(false);
    let mut asked = None;
    let prepared = warm(&sysroot, &map_dir, &stop, |remote| {
        asked = Some(remote.clone());
        Fetched {
            map: Some(fetched_map.clone()),
            etag: Some("e7".into()),
            unread: false,
        }
    })
    .unwrap();
    assert_eq!(asked, remote_key(DRIVER, driver_size));
    assert_eq!(prepared.etag.as_deref(), Some("e7"));
    assert!(prepared.planned.is_some());
    assert_ne!(prepared.state, WarmState::NoMap);
    let name = map_name(DRIVER, driver_size);
    assert_eq!(read_map(&map_dir.join(&name)), Some(fetched_map));

    // With the map now local, the remote is not asked again.
    let prepared = warm(&sysroot, &map_dir, &stop, |_| panic!("fetched again")).unwrap();
    assert!(prepared.planned.is_some() && prepared.etag.is_none());

    // No map anywhere: nothing is planned.
    std::fs::remove_file(map_dir.join(&name)).unwrap();
    let prepared = warm(&sysroot, &map_dir, &stop, |_| Fetched::default()).unwrap();
    assert!(prepared.planned.is_none());
    assert_eq!(prepared.state, WarmState::NoMap);

    // A local map with nothing to read counts as none: the remote is asked,
    // and an equally empty answer is not kept.
    let empty = map(Vec::new());
    write_map(&map_dir, &name, &empty).unwrap();
    let mut asked = false;
    let prepared = warm(&sysroot, &map_dir, &stop, |_| {
        asked = true;
        Fetched {
            map: Some(map(vec![map_file(
                "lib/rustlib/libstd.rlib",
                page,
                vec![(0, page)],
            )])),
            etag: None,
            unread: false,
        }
    })
    .unwrap();
    assert!(asked);
    assert!(prepared.planned.is_none());
    assert_eq!(prepared.state, WarmState::NoMap);
    assert_eq!(read_map(&map_dir.join(&name)), Some(empty));
}
