use super::*;
use crate::build_server::inputs as build_server;
use crate::config::{MinFree, SweepTriggers};
use crate::store;
use mbx_cache_core::{CacheDigest, LocalCas};
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn combined_budget_respects_component_caps_and_occupied_reserves() {
    let retention = RetentionSettings {
        target_max_bytes: Some(80),
        target_max_age: None,
        target_max_executable_builds: None,
        target_prune_outdated_dependencies: true,
        incremental_max_bytes: Some(20),
        incremental_max_age: None,
        build_server_max_bytes: None,
        events_max_age: Some(Duration::from_secs(7 * 86_400)),
        events_max_sessions: Some(256),
        rustc_max_age: None,
        max_total_bytes: Some(100),
        target_precedence: Default::default(),
        min_free: None,
        max_growth_bytes: None,
    };

    assert_eq!(target_budget(&retention, 70, 10), Some(20));
    assert_eq!(target_budget(&retention, 120, 10), Some(0));
    assert_eq!(incremental_budget(&retention, 70), Some(20));
    assert_eq!(incremental_budget(&retention, 90), Some(10));
    assert_eq!(incremental_budget(&retention, 120), Some(0));
    assert_eq!(store_budget(&retention, 70, Some(30)), 70);
    assert_eq!(store_budget(&retention, 70, Some(60)), 40);
}

#[test]
fn the_sweep_report_is_said_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    crate::util::write_atomic(
        &store.join(SWEEP_REPORT),
        b"removed 2 target directories\n\nevicted 3 objects\n",
    )
    .unwrap();

    assert_eq!(
        take_sweep_report(store),
        vec![
            "an earlier background collection: removed 2 target directories".to_string(),
            "an earlier background collection: evicted 3 objects".to_string()
        ]
    );
    assert!(
        take_sweep_report(store).is_empty(),
        "the second reader finds nothing"
    );
    let left = std::fs::read_dir(store.join("gc/v1"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("last-sweep-report")
        })
        .count();
    assert_eq!(
        left, 0,
        "neither the report nor its claimed copy is left behind"
    );
}

#[test]
fn no_report_means_nothing_to_say() {
    let directory = tempfile::tempdir().unwrap();

    assert!(take_sweep_report(directory.path()).is_empty());
}

#[test]
fn an_automatic_sweep_that_is_not_due_leaves_no_report() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.auto = true;
    config.gc.interval = std::time::Duration::from_secs(3600);
    assert!(crate::store::claim_sweep(&config.store_dir(), config.gc.interval).unwrap());

    run_automatic(&config, &RetentionSettings::default()).unwrap();

    assert!(!config.store_dir().join(SWEEP_REPORT).exists());
}

#[test]
fn an_automatic_sweep_stands_down_while_another_collector_holds_the_store() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.auto = true;
    config.gc.interval = std::time::Duration::ZERO;
    let store = config.store_dir();
    let mut other = collector_lock(&store).unwrap();
    assert!(other.try_lock().unwrap());

    run_automatic(&config, &RetentionSettings::default()).unwrap();

    assert!(
        !store.join("gc/v1/last-sweep").exists(),
        "the sweep was neither claimed nor run"
    );
}

#[test]
fn sweep_reports_accumulate_until_a_build_says_them() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    for report in [
        "# finished 2026-11-19 07:12 UTC\nfirst\n# end\n",
        "older\n",
        "# finished 2026-11-19 07:40 UTC\nsecond\n# end\n",
    ] {
        std::fs::create_dir_all(store.join("gc/v1")).unwrap();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(store.join(SWEEP_REPORT))
            .and_then(|mut file| std::io::Write::write_all(&mut file, report.as_bytes()))
            .unwrap();
    }

    assert_eq!(
        take_sweep_report(store),
        [
            "an earlier background collection (finished 2026-11-19 07:12 UTC): first",
            "an earlier background collection: older",
            "an earlier background collection (finished 2026-11-19 07:40 UTC): second",
        ]
    );
}

#[test]
fn a_build_leaves_the_report_alone_while_a_collector_writes_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    crate::util::write_atomic(&store.join(SWEEP_REPORT), b"evicted 3 objects\n").unwrap();
    let mut collector = collector_lock(store).unwrap();
    assert!(collector.try_lock().unwrap());

    assert!(
        take_sweep_report(store).is_empty(),
        "not while the collector holds it"
    );

    collector.unlock().unwrap();
    // A report written by an older version has no finish time.
    assert_eq!(
        take_sweep_report(store),
        ["an earlier background collection: evicted 3 objects"]
    );
}

#[test]
fn leftovers_of_an_interrupted_collection_are_reported() {
    let units = crate::target::CollectionOutcome {
        removed_units: 3,
        removed_unit_bytes: 2048,
        released_bytes: 2048,
        ..Default::default()
    };
    let leftovers = crate::target::CollectionOutcome {
        removed_unit_bytes: 2048,
        released_bytes: 2048,
        ..Default::default()
    };

    assert_eq!(
        target_removals(&units, false),
        ["removed 3 unused build units from live target directories (2.0 KiB logical)"]
    );
    assert_eq!(
        target_removals(&leftovers, true),
        [
            "would remove build units an interrupted collection left in live target directories (2.0 KiB logical)"
        ]
    );
    assert!(target_removals(&crate::target::CollectionOutcome::default(), false).is_empty());
}

#[test]
fn relief_lowers_a_budget_by_the_shortfall_and_never_raises_it() {
    assert_eq!(
        relieve(Some(50), 80, 0),
        Some(50),
        "no shortfall, no change"
    );
    assert_eq!(
        relieve(Some(50), 80, 10),
        Some(50),
        "the budget already frees more"
    );
    assert_eq!(relieve(Some(50), 80, 40), Some(40));
    assert_eq!(
        relieve(None, 80, 40),
        Some(40),
        "an unlimited budget is limited"
    );
    assert_eq!(
        relieve(Some(50), 30, 40),
        Some(0),
        "everything collectable goes"
    );
}

/// A minimum no disk can meet, so every probe finds the disk short.
fn always_short() -> RetentionSettings {
    RetentionSettings {
        target_max_bytes: None,
        target_max_executable_builds: None,
        target_prune_outdated_dependencies: true,
        target_max_age: None,
        incremental_max_bytes: None,
        incremental_max_age: None,
        build_server_max_bytes: None,
        events_max_age: Some(Duration::from_secs(7 * 86_400)),
        events_max_sessions: Some(256),
        rustc_max_age: None,
        max_total_bytes: None,
        min_free: Some(crate::config::MinFree::Bytes(u64::MAX / 2)),
        max_growth_bytes: None,
        target_precedence: Default::default(),
    }
}

#[test]
fn a_short_disk_is_found_only_when_a_minimum_is_set() {
    let directory = tempfile::tempdir().unwrap();
    let disk = low_disk(&always_short(), directory.path()).expect("the disk is short");
    assert!(disk.shortfall() > 0);
    assert!(
        disk.describe(false).contains("under the"),
        "{}",
        disk.describe(false)
    );

    let off = RetentionSettings {
        min_free: None,
        ..always_short()
    };
    assert_eq!(low_disk(&off, directory.path()), None);
    let met = RetentionSettings {
        min_free: Some(crate::config::MinFree::Bytes(0)),
        ..always_short()
    };
    assert_eq!(low_disk(&met, directory.path()), None);
}

#[test]
fn a_short_disk_brings_the_next_sweep_forward() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.interval = Duration::from_secs(3600);

    assert_eq!(sweep_interval(&config, &always_short()), LOW_DISK_INTERVAL);
    let off = RetentionSettings {
        min_free: None,
        ..always_short()
    };
    assert_eq!(sweep_interval(&config, &off), config.gc.interval);
    config.gc.interval = Duration::ZERO;
    assert_eq!(
        sweep_interval(&config, &always_short()),
        Duration::ZERO,
        "a shorter configured interval stands"
    );
}

/// Only the free-space minimum: growth is not measured.
fn short_under(min_free: MinFree) -> SweepTriggers {
    SweepTriggers {
        min_free: Some(min_free),
        max_growth_bytes: None,
    }
}

#[test]
fn a_short_disk_claims_a_detached_collector_without_running_one_here() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 100,
            available: 10,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, short_under(MinFree::Bytes(90)), &disk, &spawn);

    assert_eq!(spawned.get(), 1);
}

#[test]
fn a_disk_with_room_does_not_start_a_collector() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 100,
            available: 100,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, short_under(MinFree::Bytes(90)), &disk, &spawn);

    assert_eq!(spawned.get(), 0);
}

/// A 4 GiB cache volume can never have the 5 GiB the default minimum asks of
/// a larger disk. Counting it as short would start a collector after every
/// compilation and evict the results a CI job is about to export.
#[test]
fn a_disk_smaller_than_the_default_minimum_is_short_only_when_it_fills() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    let spawned = std::cell::Cell::new(0);
    let available = std::cell::Cell::new(4 * GIB - 64 * 1024 * 1024);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 4 * GIB,
            available: available.get(),
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, short_under(MinFree::ShareOfDisk), &disk, &spawn);
    assert_eq!(
        spawned.get(),
        0,
        "a nearly empty small disk is not short of space"
    );

    available.set(GIB / 2);
    schedule_sweep_after_compile(&config, short_under(MinFree::ShareOfDisk), &disk, &spawn);
    assert_eq!(
        spawned.get(),
        1,
        "a small disk that fills is still relieved"
    );
}

#[test]
fn low_disk_collection_respects_auto_off_and_the_sweep_stamp() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 100,
            available: 10,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    config.gc.auto = false;
    schedule_sweep_after_compile(&config, short_under(MinFree::Bytes(90)), &disk, &spawn);
    assert_eq!(
        spawned.get(),
        0,
        "auto=false must avoid even the disk probe"
    );

    config.gc.auto = true;
    assert!(crate::store::claim_sweep(&config.store_dir(), config.gc.interval).unwrap());
    schedule_sweep_after_compile(&config, short_under(MinFree::Bytes(90)), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "a fresh sweep stamp is not due");
}

/// Only the growth limit: no disk is ever short.
fn grown_past_limit(max_growth_bytes: u64) -> SweepTriggers {
    SweepTriggers {
        min_free: None,
        max_growth_bytes: Some(max_growth_bytes),
    }
}

/// Leave the store as a sweep that finished `ago` would have, with `free` on
/// the cache disk at the time.
fn swept(store: &Path, ago: Duration, free: u64) {
    store::record_sweep(store).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(store.join("gc/v1/last-sweep"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - ago)
        .unwrap();
    // No target disk was measured, so the record names no target root.
    FreeSpace {
        cache: Some(free),
        targets: None,
    }
    .record(store, Path::new("targets"))
    .unwrap();
}

#[test]
fn free_space_lost_is_summed_over_the_disks_measured_both_times() {
    let before = FreeSpace {
        cache: Some(100),
        targets: Some(50),
    };
    let now = |cache, targets| FreeSpace { cache, targets };

    assert_eq!(before.lost(now(Some(70), Some(40))), 40);
    assert_eq!(
        before.lost(now(Some(70), Some(90))),
        30,
        "space freed on one disk does not hide what the other lost"
    );
    assert_eq!(before.lost(now(Some(130), Some(50))), 0);
    assert_eq!(
        before.lost(now(None, Some(40))),
        10,
        "a disk that cannot be measured has lost nothing"
    );
    assert_eq!(
        now(Some(100), None).lost(now(Some(70), Some(0))),
        30,
        "a target disk nothing recorded has nothing to compare with"
    );
}

#[test]
fn the_free_space_record_is_replaced_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let root = Path::new("/elsewhere/targets");
    assert_eq!(
        FreeSpace::recorded(store, root),
        None,
        "nothing has swept yet"
    );

    let first = FreeSpace {
        cache: Some(u64::MAX),
        targets: Some(u64::MAX - 1),
    };
    first.record(store, root).unwrap();
    assert_eq!(FreeSpace::recorded(store, root), Some(first));
    let length = std::fs::metadata(store.join(SWEEP_FREE_SPACE))
        .unwrap()
        .len();

    // Shorter numbers, and one disk fewer: nothing of the longer record may
    // show through the one written over it.
    let second = FreeSpace {
        cache: Some(7),
        targets: None,
    };
    second.record(store, root).unwrap();
    assert_eq!(FreeSpace::recorded(store, root), Some(second));
    assert_eq!(
        std::fs::metadata(store.join(SWEEP_FREE_SPACE))
            .unwrap()
            .len(),
        length,
        "every record is the same size"
    );

    std::fs::write(store.join(SWEEP_FREE_SPACE), b"not a record").unwrap();
    assert_eq!(
        FreeSpace::recorded(store, root),
        Some(FreeSpace::default()),
        "a record that cannot be read measures no growth"
    );
}

#[test]
fn a_target_disk_is_compared_only_with_a_record_of_the_same_target_root() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let recorded = FreeSpace {
        cache: Some(500),
        targets: Some(900),
    };
    recorded.record(store, Path::new("/big/targets")).unwrap();

    assert_eq!(
        FreeSpace::recorded(store, Path::new("/big/targets")),
        Some(recorded)
    );
    // A build whose targets are on another disk, with 100 free: the 800
    // between the two disks is not space anything lost.
    let other = FreeSpace::recorded(store, Path::new("/small/targets")).unwrap();
    assert_eq!(
        other,
        FreeSpace {
            cache: Some(500),
            targets: None,
        },
        "every target root shares the cache disk"
    );
    let now = FreeSpace {
        cache: Some(490),
        targets: Some(100),
    };
    assert_eq!(other.lost(now), 10);
}

#[test]
fn a_target_root_is_the_same_root_however_a_process_spells_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let recorded = FreeSpace {
        cache: Some(500),
        targets: Some(900),
    };
    // As `mbx gc` or the end of a build holds it under a relative cache
    // directory, and as a compiler shim and the detached collector do.
    let relative = Path::new("mbx-test-cache/targets");
    let absolute = std::path::absolute(relative).unwrap();
    assert_ne!(relative, absolute);

    recorded.record(store, relative).unwrap();
    assert_eq!(FreeSpace::recorded(store, &absolute), Some(recorded));

    recorded.record(store, &absolute).unwrap();
    assert_eq!(FreeSpace::recorded(store, relative), Some(recorded));
}

#[test]
fn a_target_root_that_cannot_be_compared_is_not_measured_as_a_second_disk() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.auto = true;
    config.gc.interval = Duration::from_secs(3600);
    // Relative, and nothing of it exists: there is no ancestor to examine.
    config.target.root = PathBuf::from("mbx-test-no-such-target-root/targets");
    assert_eq!(
        crate::util::same_disk_if_known(&config.cache_dir, &config.target.root),
        None
    );
    // One disk, whichever path asks, that has lost 30 since the sweep.
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 1000,
            available: 70,
        })
    };
    assert_eq!(
        FreeSpace::measure(&config, &disk),
        FreeSpace {
            cache: Some(70),
            targets: None,
        }
    );

    let store = config.store_dir();
    store::record_sweep(&store).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(store.join("gc/v1/last-sweep"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    // As a collector that could not compare them either would have left it
    // before this fix: the same disk recorded twice.
    FreeSpace {
        cache: Some(100),
        targets: Some(100),
    }
    .record(&store, &config.target.root)
    .unwrap();
    let spawned = std::cell::Cell::new(0);
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, grown_past_limit(50), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "30 lost once is within the limit");

    schedule_sweep_after_compile(&config, grown_past_limit(29), &disk, &spawn);
    assert_eq!(spawned.get(), 1);
}

#[test]
fn growth_within_the_limit_waits_for_the_interval() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    // Past the floor and inside the interval: only growth can make it due.
    swept(&config.store_dir(), Duration::from_secs(600), 100);
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 1000,
            available: 60,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, grown_past_limit(40), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "the disk has lost the limit and no more");

    schedule_sweep_after_compile(&config, grown_past_limit(39), &disk, &spawn);
    assert_eq!(spawned.get(), 1, "one byte past the limit is due");
}

#[test]
fn growth_is_not_measured_without_a_limit_or_a_record() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    let store = config.store_dir();
    swept(&store, Duration::from_secs(600), 100);
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 1000,
            available: 10,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    schedule_sweep_after_compile(&config, SweepTriggers::default(), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "gc.max_growth_size = none");

    // A store last swept by an mbx that recorded no free space.
    std::fs::remove_file(store.join(SWEEP_FREE_SPACE)).unwrap();
    schedule_sweep_after_compile(&config, grown_past_limit(0), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "nothing to measure growth from");

    config.gc.auto = false;
    swept(&store, Duration::from_secs(600), 100);
    schedule_sweep_after_compile(&config, grown_past_limit(0), &disk, &spawn);
    assert_eq!(spawned.get(), 0, "gc.auto = false");
}

#[test]
fn growth_past_the_limit_still_waits_out_the_floor() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.target.views = false;
    config.gc.interval = Duration::from_secs(3600);
    let store = config.store_dir();
    let spawned = std::cell::Cell::new(0);
    let disk = |_path: &Path| {
        Some(crate::util::DiskSpace {
            total: 1000,
            available: 10,
        })
    };
    let spawn = |_config: &Config| {
        spawned.set(spawned.get() + 1);
        Ok(())
    };

    swept(&store, LOW_DISK_INTERVAL - Duration::from_secs(60), 100);
    schedule_sweep_after_compile(
        &config,
        grown_past_limit(40),
        &|_| panic!("the minimum sweep interval has not elapsed"),
        &spawn,
    );
    schedule_sweep_after_compile(&config, grown_past_limit(40), &disk, &spawn);
    assert_eq!(
        spawned.get(),
        0,
        "a burst cannot start a collector after every compilation"
    );

    swept(&store, LOW_DISK_INTERVAL + Duration::from_secs(60), 100);
    schedule_sweep_after_compile(&config, grown_past_limit(40), &disk, &spawn);
    assert_eq!(spawned.get(), 1);
}

/// The check a finished build and the collector itself make, against the
/// real disk: a record no disk could match reads as growth past any limit.
#[test]
fn a_grown_cache_brings_the_next_sweep_forward() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.interval = Duration::from_secs(3600);
    let store = config.store_dir();
    let limited = RetentionSettings {
        max_growth_bytes: Some(u64::MAX / 4),
        ..RetentionSettings::default()
    };

    assert_eq!(
        sweep_interval(&config, &limited),
        config.gc.interval,
        "no collection has recorded the disk yet"
    );
    swept(&store, Duration::ZERO, u64::MAX / 2);
    assert_eq!(sweep_interval(&config, &limited), LOW_DISK_INTERVAL);
    assert_eq!(
        sweep_interval(&config, &RetentionSettings::default()),
        config.gc.interval,
        "no limit, no early sweep"
    );
    swept(&store, Duration::ZERO, 0);
    assert_eq!(
        sweep_interval(&config, &limited),
        config.gc.interval,
        "a disk with more free space than before has lost none"
    );
    swept(&store, Duration::ZERO, u64::MAX / 2);
    config.gc.interval = Duration::ZERO;
    assert_eq!(
        sweep_interval(&config, &limited),
        Duration::ZERO,
        "a shorter configured interval stands"
    );
}

#[test]
fn a_finished_sweep_measures_growth_from_what_it_left() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.auto = true;
    config.gc.interval = Duration::from_secs(3600);
    let store = config.store_dir();
    let limited = RetentionSettings {
        max_growth_bytes: Some(u64::MAX / 4),
        ..RetentionSettings::default()
    };
    // Long enough ago to be due by growth, and not by the interval alone.
    swept(&store, LOW_DISK_INTERVAL * 2, u64::MAX / 2);
    assert!(store::sweep_is_due(
        &store,
        sweep_interval(&config, &limited)
    ));
    assert!(!store::sweep_is_due(&store, config.gc.interval));

    sweep_store(&config, &limited);

    let recorded = FreeSpace::recorded(&store, &config.target.root).unwrap();
    assert!(
        recorded.cache.is_some_and(|free| free < u64::MAX / 4),
        "the sweep recorded the disk as it found it: {recorded:?}"
    );
    assert_eq!(
        sweep_interval(&config, &limited),
        config.gc.interval,
        "growth is measured from the sweep that just finished"
    );
    assert!(!store::sweep_is_due(
        &store,
        sweep_interval(&config, &limited)
    ));
}

#[test]
fn an_explicit_collection_records_free_space_and_a_dry_run_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let retention = RetentionSettings::default();

    gc::run(&config, u64::MAX, true, false, None, &retention).unwrap();
    assert_eq!(FreeSpace::recorded(&store, &config.target.root), None);

    gc::run(&config, u64::MAX, false, false, None, &retention).unwrap();
    assert!(
        FreeSpace::recorded(&store, &config.target.root).is_some_and(|free| free.cache.is_some()),
        "`mbx gc` frees space too, and later growth is measured from there"
    );
    assert!(
        !store.join("gc/v1/last-sweep").exists(),
        "an explicit run still leaves the automatic interval alone"
    );
}

#[cfg(unix)]
#[test]
fn a_record_that_cannot_be_replaced_is_removed() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let retention = RetentionSettings::default();
    gc::run(&config, u64::MAX, false, false, None, &retention).unwrap();
    let record = store.join(SWEEP_FREE_SPACE);
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new()
        .write(true)
        .open(&record)
        .is_ok()
    {
        // Root writes through the mode, so nothing here can fail to record.
        return;
    }

    gc::run(&config, u64::MAX, false, false, None, &retention).unwrap();

    assert_eq!(
        FreeSpace::recorded(&store, &config.target.root),
        None,
        "a record older than the collection would keep counting growth it has already answered"
    );
}

#[test]
fn an_explicit_collection_that_fails_to_report_still_records_free_space() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    // A file where the target views belong: their collection fails, after the
    // store and everything else has been collected.
    let broken = config.target.root.join("v1");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, b"not a directory").unwrap();

    for json in [false, true] {
        let _ = std::fs::remove_file(store.join(SWEEP_FREE_SPACE));
        let result = gc::run(
            &config,
            u64::MAX,
            false,
            json,
            None,
            &RetentionSettings::default(),
        );
        assert!(
            result.is_err(),
            "json={json}: the targets were not collected"
        );
        assert!(
            FreeSpace::recorded(&store, &config.target.root)
                .is_some_and(|free| free.cache.is_some()),
            "json={json}: what the run freed before it failed is gone from the disk either way"
        );
    }
}

#[test]
fn a_short_disk_collects_live_targets_past_their_budget() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    // Long ago, so neither reads as a build that is starting, and in order,
    // so `newer` is the most recently used.
    let views = [("older", 1), ("newer", 2)].map(|(name, updated_secs)| {
        low_disk_view(
            &config,
            directory.path(),
            name,
            updated_secs,
            &[("artifact", 64)],
            false,
        )
    });

    let unlimited = RetentionSettings {
        min_free: None,
        ..always_short()
    };
    let report = prune_targets(&config, &unlimited, config.gc.max_bytes);
    assert_eq!(report.freed_bytes, 0, "no budget and room to spare");
    assert!(views.iter().all(|view| view.exists()));

    let report = prune_targets(&config, &always_short(), config.gc.max_bytes);

    assert!(!has_outputs(&views[0]), "the older checkout's target went");
    assert!(
        !has_outputs(&views[1]),
        "the newest inactive target also goes"
    );
    assert_eq!(report.freed_bytes, 128);
    assert!(
        report.removals[0].contains("under the"),
        "the report says why: {:?}",
        report.removals
    );
}

#[test]
fn json_report_includes_low_disk_target_removals() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let views = [("older", 1), ("newer", 2)].map(|(name, updated_secs)| {
        low_disk_view(
            &config,
            directory.path(),
            name,
            updated_secs,
            &[("artifact", 64)],
            false,
        )
    });

    let retention = always_short();
    let low_disk = collect_low_disk(&config, &retention);
    assert!(
        !has_outputs(&views[0]),
        "low-disk collection removed the older target"
    );

    let report = low_disk.target_report(&Default::default());
    assert!(report.removed_directories > 0);
    assert!(report.removed_bytes > 0);
}

#[test]
fn a_short_disk_reaches_the_store_after_private_collections() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let contents = b"an unrooted shared cache object";
    let digest = CacheDigest::blake3(contents);
    LocalCas::new(&store)
        .store_bytes(&digest, contents)
        .unwrap();
    assert_eq!(
        crate::store::stats(&store).unwrap().total_bytes(),
        contents.len() as u64
    );

    gc::run(
        &config,
        config.gc.max_bytes,
        false,
        false,
        None,
        &always_short(),
    )
    .unwrap();

    assert_eq!(
        crate::store::stats(&store).unwrap().total_bytes(),
        0,
        "low-disk collection reaches the shared store after private tiers"
    );
}

/// Publish a result with one output and record it for `group`, as a CI
/// build does with `MBX_CACHE_EXPORT_GROUP` set.
fn record_grouped_result(store: &Path, workspace: &Path, group: &str) -> CacheDigest {
    use mbx_cache_core::{
        ActionPrediction, CacheDirectory, CacheFileNode, LocalActionCache, RemoteActionResult,
    };
    let put = |contents: &[u8]| {
        let digest = CacheDigest::blake3(contents);
        LocalCas::new(store).store_bytes(&digest, contents).unwrap();
        digest
    };
    let output = put(b"an artifact the job has yet to export");
    let tree = serde_json::to_vec(&CacheDirectory {
        directories: Vec::new(),
        files: vec![CacheFileNode {
            digest: output,
            executable: false,
            mode: 0o644,
            name: "output".into(),
        }],
        symlinks: Vec::new(),
        version: 1,
    })
    .unwrap();
    let action = put(b"a grouped action");
    LocalActionCache::new(store)
        .store(&RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: Some(put(&tree)),
        })
        .unwrap();
    store::record_build_receipt(
        store,
        &"a".repeat(64),
        &"b".repeat(64),
        workspace,
        Some(group),
        vec![ActionPrediction {
            invocation: CacheDigest::blake3(b"a grouped invocation"),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    )
    .unwrap();
    action
}

#[test]
fn a_short_disk_keeps_results_a_group_has_not_exported() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let group = "github-run-42/short-disk";
    record_grouped_result(&store, &workspace, group);
    let spare = CacheDigest::blake3(b"an unrooted shared cache object");
    LocalCas::new(&store)
        .store_bytes(&spare, b"an unrooted shared cache object")
        .unwrap();

    // The shortfall is larger than the store, so the sweep wants all of it.
    let collection = collect_low_disk(&config, &always_short());

    assert!(
        LocalCas::new(&store).find(&spare).unwrap().is_none(),
        "objects no pending export needs still go"
    );
    let kept = collection
        .lines
        .iter()
        .filter(|line| line.contains("have not exported yet"))
        .collect::<Vec<_>>();
    assert_eq!(
        kept.len(),
        1,
        "the sweep says once what it left: {:?}",
        collection.lines
    );
    assert!(
        kept[0].starts_with("kept 3 shared cache objects ("),
        "{}",
        kept[0]
    );
    let exported = store::export_group(&store, group, &directory.path().join("job.tar")).unwrap();
    assert_eq!(
        exported.actions, 1,
        "the job's post step can still export what it built"
    );
}

#[test]
fn a_short_disk_reports_a_failed_lease_probe_without_claiming_a_running_build() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let object = CacheDigest::blake3(b"the lease state is unknown");
    LocalCas::new(&store)
        .store_bytes(&object, b"the lease state is unknown")
        .unwrap();
    std::fs::create_dir_all(store.join("build-receipts/v1/locks/export-runs.lock")).unwrap();

    let collection = collect_low_disk(&config, &always_short());

    assert!(LocalCas::new(&store).find(&object).unwrap().is_some());
    assert!(
        collection
            .lines
            .iter()
            .any(|line| line.ends_with("because the export group lease could not be checked")),
        "{:?}",
        collection.lines
    );
    assert!(
        collection
            .lines
            .iter()
            .all(|line| !line.contains("holds the export group lease")),
        "{:?}",
        collection.lines
    );
}

#[test]
fn a_short_disk_says_when_a_recorded_result_could_not_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let action = record_grouped_result(&store, &workspace, "github-run-42/locked-record");
    let record = mbx_cache_core::LocalActionCache::new(&store)
        .path_for(&action)
        .unwrap();
    // Unreadable but present, as a record another process has locked is on
    // Windows.
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();

    let collection = collect_low_disk(&config, &always_short());

    assert_eq!(crate::store::stats(&store).unwrap().objects, 3);
    assert!(
        collection.lines.iter().any(|line| {
            line.starts_with("kept 3 shared cache objects (")
                && line.ends_with("because a result an export group recorded could not be read")
        }),
        "{:?}",
        collection.lines
    );
}

#[test]
fn a_short_disk_leaves_the_store_to_a_running_grouped_build() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    // Compiled by a build that has not finished, so no receipt names it.
    let in_flight = CacheDigest::blake3(b"compiled a moment ago");
    LocalCas::new(&store)
        .store_bytes(&in_flight, b"compiled a moment ago")
        .unwrap();
    let lease = store::lease_export_run(&store).unwrap();

    let collection = collect_low_disk(&config, &always_short());

    assert!(LocalCas::new(&store).find(&in_flight).unwrap().is_some());
    assert_eq!(
        collection
            .lines
            .iter()
            .filter(|line| line.starts_with("kept 1 shared cache objects (")
                && line.ends_with("while another process holds the export group lease"))
            .count(),
        1,
        "{:?}",
        collection.lines
    );

    drop(lease);
    collect_low_disk(&config, &always_short());
    assert!(
        LocalCas::new(&store).find(&in_flight).unwrap().is_none(),
        "a build that ended without a receipt holds nothing"
    );
}

#[test]
fn a_stamp_error_still_runs_the_full_automatic_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = super::cargo_tests::managed_target_config(directory.path());
    config.gc.auto = true;
    config.gc.interval = Duration::ZERO;
    let store = config.store_dir();
    let contents = b"an unrooted shared cache object";
    let digest = CacheDigest::blake3(contents);
    LocalCas::new(&store)
        .store_bytes(&digest, contents)
        .unwrap();
    let stamp = store.join("gc/v1/last-sweep");
    std::fs::create_dir_all(&stamp).unwrap();

    let sweep = sweep_store(&config, &always_short());

    assert!(
        sweep.delta.freed_store_bytes > 0,
        "a failed completion stamp still reaches store collection"
    );
    assert!(
        sweep.lines.iter().any(|line| {
            line.contains("below gc.max_size")
                && line.contains("under gc.min_free_size")
                && line.contains("logical freed")
        }),
        "store relief explains why it went below its budget: {:?}",
        sweep.lines
    );
    assert_eq!(crate::store::stats(&store).unwrap().total_bytes(), 0);
}

#[test]
fn a_directory_and_one_inside_it_are_on_the_same_disk() {
    let directory = tempfile::tempdir().unwrap();
    let nested = directory.path().join("not/created/yet");

    assert!(crate::util::same_disk(directory.path(), &nested));
    #[cfg(target_os = "linux")]
    assert!(
        !crate::util::same_disk(directory.path(), Path::new("/proc")),
        "procfs is a filesystem of its own"
    );
}

#[test]
fn a_combined_budget_shares_unoccupied_store_capacity() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = super::cargo_tests::managed_target_config(directory.path());
        config.gc.auto = true;
        config.gc.interval = Duration::ZERO;
        config.gc.max_bytes = 160;
        let retention = RetentionSettings {
            max_total_bytes: Some(160),
            min_free: None,
            ..always_short()
        };
        let views = [("older", 1), ("newer", 2)].map(|(name, updated_secs)| {
            low_disk_view(
                &config,
                directory.path(),
                name,
                updated_secs,
                &[("artifact", 64)],
                false,
            )
        });
        let collect = || {
            if automatic {
                sweep_store(&config, &retention);
            } else {
                gc::run(&config, config.gc.max_bytes, false, false, None, &retention).unwrap();
            }
        };
        collect();
        assert!(
            views.iter().all(|view| has_outputs(view)),
            "an empty store leaves all 128 target bytes within budget"
        );

        // Store occupancy, rather than its potential 160-byte allowance,
        // now puts the combined cache over budget.
        let objects = config.store_dir().join("cas/v1");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("object"), [0_u8; 64]).unwrap();
        assert_eq!(occupied_store_budget(&config, &retention, 160), 64);
        assert_eq!(occupied_store_budget(&config, &retention, 32), 32);
        gc::run(&config, config.gc.max_bytes, true, false, None, &retention).unwrap();
        assert!(
            views.iter().all(|view| has_outputs(view)),
            "dry runs preserve targets"
        );
        collect();
        assert!(
            !has_outputs(&views[0]),
            "the older target makes room for the occupied store"
        );
        assert!(
            has_outputs(&views[1]),
            "the newest target still fits the budget"
        );
        let tight = RetentionSettings {
            max_total_bytes: Some(32),
            ..retention
        };
        let sweep = sweep_store(&config, &tight);
        assert!(
            !has_outputs(&views[1]),
            "a tighter budget also evicts the newest inactive target"
        );
        assert!(
            !sweep
                .lines
                .iter()
                .any(|line| line.contains("over gc.max_total_size")),
            "without protected targets the budget can be met: {:?}",
            sweep.lines
        );
    }
}

#[test]
fn unavailable_component_sizes_do_not_leave_room_in_a_combined_budget() {
    for component in ["targets", "incremental", "generated"] {
        for automatic in [false, true] {
            for combined in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let mut config = super::cargo_tests::managed_target_config(directory.path());
                config.gc.auto = true;
                config.gc.interval = Duration::ZERO;
                config.gc.max_bytes = 160;
                let retention = RetentionSettings {
                    max_total_bytes: combined.then_some(160),
                    min_free: None,
                    ..always_short()
                };
                let broken = match component {
                    "targets" => config.target.root.join("v1"),
                    "incremental" => config.cache_dir.join("incremental"),
                    _ => config.cache_dir.join(crate::out_dir::ROOT),
                };
                // A file where a directory is required fails listing on every
                // platform, including when the tests run with root privileges.
                std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
                std::fs::write(&broken, b"not a directory").unwrap();
                let objects = config.store_dir().join("cas/v1");
                std::fs::create_dir_all(&objects).unwrap();
                std::fs::write(objects.join("object"), [0_u8; 64]).unwrap();

                if automatic {
                    let sweep = sweep_store(&config, &retention);
                    assert_eq!(
                        sweep
                            .lines
                            .iter()
                            .any(|line| line.contains("could not be verified")),
                        combined,
                        "{component}: {:?}",
                        sweep.lines
                    );
                } else {
                    // Even a failed preview must leave shared objects alone.
                    let _ = gc::run(&config, 160, true, false, None, &retention);
                    assert_eq!(
                        crate::store::stats(&config.store_dir())
                            .unwrap()
                            .total_bytes(),
                        64
                    );
                    let result = gc::run(&config, 160, false, false, None, &retention);
                    assert_eq!(result.is_err(), component == "targets");
                }
                assert_eq!(
                    crate::store::stats(&config.store_dir())
                        .unwrap()
                        .total_bytes(),
                    if combined { 0 } else { 64 },
                    "{component}, automatic={automatic}, combined={combined}"
                );
                assert!(broken.exists(), "the unmeasurable component is left alone");
            }
        }
    }
}

#[test]
fn incremental_report_merges_unit_counts_and_serializes_additively() {
    let initial = crate::incremental::PruneOutcome {
        removed_units: 2,
        removed_directories: 1,
        removed_bytes: 20,
        remaining_units: 5,
        removed_sessions: 4,
        session_units: ["/units/a", "/units/b"].map(PathBuf::from).into(),
        kept_hot_units: 3,
        ..Default::default()
    };
    let later = crate::incremental::PruneOutcome {
        removed_units: 3,
        removed_bytes: 30,
        remaining_units: 2,
        skipped_active_units: 1,
        removed_sessions: 2,
        // `a` again, trimmed further by the low-disk pass, and a new one.
        session_units: ["/units/a", "/units/c"].map(PathBuf::from).into(),
        ..Default::default()
    };
    let report = serde_json::to_value(merged_incremental_report(&initial, Some(&later))).unwrap();
    assert_eq!(report["removed_units"], 5);
    assert_eq!(report["remaining_units"], 2);
    assert_eq!(report["skipped_active_units"], 1);
    assert_eq!(report["removed_directories"], 1);
    assert_eq!(report["removed_bytes"], 50);
    assert_eq!(report["removed_sessions"], 6);
    assert_eq!(
        report["session_units"], 3,
        "a unit trimmed twice counts once"
    );
    assert_eq!(
        report["kept_hot_units"], 0,
        "the low-disk pass ignores the floor"
    );
    assert_eq!(
        incremental_removal_lines(&initial, false),
        [
            "removed 2 learned incremental units and 1 checkout directories (20 B logical); 5 units (0 B logical) remain",
            "removed 4 sessions from 2 learned incremental units in live checkouts",
            "kept 3 learned incremental units used in the last hour",
        ]
    );
}

#[test]
fn generated_trees_get_a_bounded_first_share_despite_busy_incremental_state() {
    for automatic in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let config = super::cargo_tests::managed_target_config(directory.path());
        let incremental = config.cache_dir.join("incremental/untracked");
        std::fs::create_dir_all(&incremental).unwrap();
        std::fs::write(incremental.join("busy"), [0; 200]).unwrap();
        let root = config.cache_dir.join(crate::out_dir::ROOT);
        for name in ["1".repeat(64), "2".repeat(64)] {
            let tree = root.join(name);
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(tree.join("generated.rs"), [0; 4]).unwrap();
        }
        let mut retention = RetentionSettings {
            incremental_max_bytes: Some(100),
            incremental_max_age: None,
            build_server_max_bytes: None,
            events_max_age: Some(Duration::from_secs(7 * 86_400)),
            events_max_sessions: Some(256),
            rustc_max_age: None,
            target_max_bytes: None,
            target_max_age: None,
            min_free: None,
            ..always_short()
        };
        let collect = |retention: &RetentionSettings| {
            if automatic {
                prune_targets(&config, retention, config.gc.max_bytes);
            } else {
                gc::run(&config, config.gc.max_bytes, false, false, None, retention).unwrap();
            }
        };
        collect(&retention);
        let generated = crate::out_dir::stats(&root).unwrap();
        assert_eq!(generated.remaining_directories, 2);
        assert_eq!(
            generated.remaining_bytes, 8,
            "under the 10-byte first share"
        );
        assert!(incremental.join("busy").exists());
        retention.incremental_max_bytes = Some(40);
        collect(&retention);
        let generated = crate::out_dir::stats(&root).unwrap();
        assert_eq!(generated.remaining_directories, 1);
        assert_eq!(
            generated.remaining_bytes, 4,
            "capped at one tenth of the share"
        );
    }
}

/// A short disk collects generated sources further than the size budget would.
/// What the budget would have left still counts against incremental state when
/// deciding which of the two to blame for its removal.
#[test]
fn a_short_disk_is_not_blamed_for_state_the_size_budget_would_remove() {
    for automatic in [false, true] {
        for (spare, reason) in [(4, "collected-size"), (8, "collected-disk")] {
            let directory = tempfile::tempdir().unwrap();
            let config = super::cargo_tests::managed_target_config(directory.path());
            let generated = config.cache_dir.join(crate::out_dir::ROOT);
            for name in ["1".repeat(64), "2".repeat(64)] {
                let tree = generated.join(name);
                std::fs::create_dir_all(&tree).unwrap();
                std::fs::write(tree.join("generated.rs"), [0; 4]).unwrap();
            }
            let incremental = config.cache_dir.join("incremental");
            let workspace = directory.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let checkout = crate::incremental::touch(&incremental, &workspace).unwrap();
            let unit = checkout.directory.join("blake3/unit");
            let session = unit.join("widget-0abc/s-1-a-finished");
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join("dep-graph.bin"), [0; 200]).unwrap();
            crate::filetime_compat::set_file_mtime(
                &session,
                filetime::FileTime::from_unix_time(1, 0),
            )
            .unwrap();
            drop(checkout);
            // Room for the state and `spare` of the 8 generated bytes.
            let used = crate::incremental::stats(&incremental).unwrap().bytes;
            let retention = RetentionSettings {
                incremental_max_bytes: Some(used + spare),
                incremental_max_age: None,
                ..always_short()
            };
            if automatic {
                prune_targets(&config, &retention, config.gc.max_bytes);
            } else {
                gc::run(&config, config.gc.max_bytes, false, false, None, &retention).unwrap();
            }
            assert!(!unit.exists());
            assert_eq!(crate::incremental::empty_reason(&unit), reason);
        }
    }
}

/// The rounds after the first sweep reach state that was in use during it,
/// which the combined budget may not have room for either.
#[test]
fn later_low_disk_rounds_know_the_combined_budget() {
    for (room, reason) in [(-1, "collected-size"), (100, "collected-disk")] {
        let directory = tempfile::tempdir().unwrap();
        let config = super::cargo_tests::managed_target_config(directory.path());
        LocalCas::new(config.store_dir())
            .store_bytes(&CacheDigest::blake3(b"shared"), b"shared")
            .unwrap();
        let shared = store::stats(&config.store_dir()).unwrap().total_bytes();
        let incremental = config.cache_dir.join("incremental");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let checkout = crate::incremental::touch(&incremental, &workspace).unwrap();
        let unit = checkout.directory.join("blake3/unit");
        let session = unit.join("widget-0abc/s-1-a-finished");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("dep-graph.bin"), [0; 200]).unwrap();
        crate::filetime_compat::set_file_mtime(&session, filetime::FileTime::from_unix_time(1, 0))
            .unwrap();
        drop(checkout);
        let used = crate::incremental::stats(&incremental).unwrap().bytes;
        let retention = RetentionSettings {
            max_total_bytes: (shared + used).checked_add_signed(room),
            ..always_short()
        };
        collect_low_disk(&config, &retention);
        assert!(!unit.exists());
        assert_eq!(crate::incremental::empty_reason(&unit), reason);
    }
}

#[test]
fn target_report_carries_what_eviction_released_on_disk() {
    let initial = crate::target::CollectionOutcome {
        removed_views: 1,
        removed_bytes: 2048,
        released_bytes: 1024,
        remaining_bytes: 4096,
        ..Default::default()
    };
    let later = crate::target::CollectionOutcome {
        removed_units: 1,
        removed_unit_bytes: 512,
        released_bytes: 512,
        ..Default::default()
    };
    let report = serde_json::to_value(merged_target_report(&initial, Some(&later))).unwrap();
    assert_eq!(report["removed_bytes"], 2048);
    assert_eq!(report["released_bytes"], 1536);

    assert_eq!(
        target_removals(&initial, false),
        [
            "removed 1 target directories (2.0 KiB logical, 0 whose checkouts are gone and 0 whose checkouts may still exist); 4.0 KiB logical remain, 1.0 KiB released on disk"
        ]
    );
    assert_eq!(
        target_removals(&later, false),
        ["removed 1 unused build units from live target directories (512 B logical)"],
        "said only when it differs"
    );
}

#[test]
fn leftovers_of_an_interrupted_view_removal_are_reported() {
    let outcome = crate::target::CollectionOutcome {
        removed_bytes: 2048,
        released_bytes: 2048,
        ..Default::default()
    };
    assert_eq!(
        target_removals(&outcome, false),
        ["removed target directories an interrupted collection left (2.0 KiB logical)"]
    );
}

/// A managed view for `name`, last used at `updated_secs`, holding `files`.
/// With `gone`, its checkout no longer exists.
fn low_disk_view(
    config: &Config,
    root: &Path,
    name: &str,
    updated_secs: u64,
    files: &[(&str, usize)],
    gone: bool,
) -> PathBuf {
    let workspace = root.join(name);
    std::fs::create_dir_all(&workspace).unwrap();
    let view = crate::target::place(
        config,
        &workspace,
        &workspace.join("target"),
        false,
        &crate::target::ViewLease::acquire(&config.target.root, &workspace).unwrap(),
    )
    .expect("the target is managed");
    for (file, bytes) in files {
        std::fs::write(view.join(file), vec![0_u8; *bytes]).unwrap();
    }
    let record = view.with_extension("json");
    let mut fields: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    fields["updated_secs"] = updated_secs.into();
    std::fs::write(&record, serde_json::to_vec(&fields).unwrap()).unwrap();
    if gone {
        std::fs::remove_dir_all(&workspace).unwrap();
    }
    view
}

#[cfg(unix)]
#[test]
fn a_target_round_that_frees_nothing_logical_still_progresses() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    // A view no record this build reads describes is never collected, and
    // keeps the file the removable view links.
    let kept = crate::target::view_dir(&config.target.root, Path::new("/elsewhere"));
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.with_extension("json"), b"{}").unwrap();
    std::fs::write(kept.join("shared"), vec![0_u8; 64]).unwrap();
    let view = low_disk_view(&config, directory.path(), "gone", 1, &[], true);
    std::fs::hard_link(kept.join("shared"), view.join("shared")).unwrap();

    let mut collection = LowDiskCollection::default();
    assert!(collect_low_disk_targets(
        &config,
        &always_short(),
        u64::MAX,
        &mut collection
    ));
    assert!(!has_outputs(&view));
    let targets = collection.targets.as_ref().unwrap();
    assert_eq!(
        targets.freed_bytes(),
        0,
        "the kept view still holds the file"
    );
    assert_eq!(targets.deleted_files, 1);

    assert!(
        !collect_low_disk_targets(&config, &always_short(), u64::MAX, &mut collection),
        "nothing is left to remove"
    );
    assert!(kept.join("shared").exists());
}

#[test]
fn a_target_round_that_only_finishes_leftovers_progresses() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let live = low_disk_view(&config, directory.path(), "live", 1, &[], false);
    let leftover = live.with_file_name(format!("abandoned{}1-x", crate::target::REMOVAL_SUFFIX));
    std::fs::create_dir_all(leftover.join("debug/deps")).unwrap();
    std::fs::write(leftover.join("debug/deps/libold.rlib"), b"old").unwrap();
    // No shortfall leaves the budget at what the views hold, and no age
    // limit prunes units, so the leftovers are all this round removes.
    let mut collection = LowDiskCollection::default();
    assert!(collect_low_disk_targets(
        &config,
        &always_short(),
        0,
        &mut collection
    ));
    assert!(!leftover.exists());
    assert!(live.exists());
    let targets = collection.targets.as_ref().unwrap();
    assert_eq!(targets.removed_views, 0);
    assert_eq!(targets.removed_units, 0);
    assert_eq!(targets.deleted_files, 1);
}

#[cfg(unix)]
#[test]
fn the_low_disk_target_line_says_what_was_released_on_disk() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let view = low_disk_view(&config, directory.path(), "gone", 1, &[("own", 1024)], true);
    let object = directory.path().join("store-object");
    std::fs::write(&object, vec![0_u8; 1024]).unwrap();
    std::fs::hard_link(&object, view.join("restored")).unwrap();

    let collection = collect_low_disk(&config, &always_short());

    assert!(!has_outputs(&view));
    let line = collection
        .lines
        .iter()
        .find(|line| line.contains("target directories"))
        .expect("a target line");
    assert!(
        line.contains("(2.0 KiB logical") && line.ends_with(", 1.0 KiB released on disk"),
        "{line}"
    );
    let report = collection.target_report(&Default::default());
    assert_eq!(report.removed_bytes, 2048);
    assert_eq!(report.released_bytes, 1024);
}

#[test]
fn an_incremental_round_progresses_on_any_deletion() {
    use crate::incremental::PruneOutcome;
    assert!(!gc::incremental_progressed(&PruneOutcome::default()));
    let partly_evicted = PruneOutcome {
        session_units: [PathBuf::from("unit")].into_iter().collect(),
        ..PruneOutcome::default()
    };
    assert!(gc::incremental_progressed(&partly_evicted));
    let freed = PruneOutcome {
        removed_bytes: 1,
        ..PruneOutcome::default()
    };
    assert!(gc::incremental_progressed(&freed));
    let removed_unit = PruneOutcome {
        removed_units: 1,
        ..PruneOutcome::default()
    };
    assert!(gc::incremental_progressed(&removed_unit));
}

#[test]
fn the_released_figure_never_lands_on_the_line_about_kept_directories() {
    let outcome = crate::target::CollectionOutcome {
        removed_bytes: 2048,
        released_bytes: 1024,
        kept_active_views: 2,
        ..Default::default()
    };
    assert_eq!(
        target_removals(&outcome, false),
        [
            "removed target directories an interrupted collection left (2.0 KiB logical), 1.0 KiB released on disk",
            "kept 2 target directories in use by running commands",
        ]
    );
}

#[test]
fn the_released_figure_sits_beside_the_total_when_several_removals_print() {
    let outcome = crate::target::CollectionOutcome {
        removed_views: 1,
        removed_bytes: 2048,
        removed_units: 3,
        removed_unit_bytes: 1024,
        released_bytes: 1024,
        remaining_bytes: 4096,
        kept_active_views: 1,
        ..Default::default()
    };
    assert_eq!(
        target_removals(&outcome, false),
        [
            "removed 1 target directories (2.0 KiB logical, 0 whose checkouts are gone and 0 whose checkouts may still exist, 1 kept because it may be in use); 4.0 KiB logical remain",
            "removed 3 unused build units from live target directories (1.0 KiB logical)",
            "1.0 KiB of the 3.0 KiB logical removed was released on disk",
        ]
    );
    assert_eq!(
        target_removals(&outcome, true)[2],
        "1.0 KiB of the 3.0 KiB logical to remove would be released on disk"
    );
}

// Re-execute only this test in a child. Pipes synchronize at the start of the
// real sweep body, after the collector lock and due check, without sleeps.
#[test]
fn automatic_collector_subprocess() {
    let Some(root) = std::env::var_os("MBX_TEST_SWEEP_ROOT") else {
        return;
    };
    let mut config = super::cargo_tests::managed_target_config(Path::new(&root));
    config.gc.auto = true;
    config.gc.interval = Duration::from_secs(3600);
    if std::env::var_os("MBX_TEST_SWEEP_ABORT").is_some() {
        let store = config.store_dir();
        std::panic::set_hook(Box::new(move |_| {
            // The collector's hook must stamp before chaining to this one.
            if !store::sweep_is_due(&store, Duration::from_secs(3600)) {
                std::fs::write(store.join("panic-hook-chained"), b"stamped").unwrap();
            }
            std::process::abort();
        }));
    }
    run_automatic(&config, &RetentionSettings::default()).unwrap();
}

struct TestCollector(std::process::Child);

impl TestCollector {
    fn start(root: &Path, abort: bool) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "cli::gc_tests::automatic_collector_subprocess",
                "--exact",
                "--nocapture",
            ])
            .env("MBX_TEST_SWEEP_ROOT", root)
            .env("MBX_TEST_SWEEP_BODY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if abort {
            command.env("MBX_TEST_SWEEP_ABORT", "1");
        }
        Self(command.spawn().unwrap())
    }

    /// Wait, at most a minute, for the collector to reach its sweep body.
    ///
    /// Bounded so that a collector which deadlocks before the body fails the
    /// test instead of hanging the suite.
    fn entered(&mut self) {
        use std::io::BufRead as _;
        let stderr = self.0.stderr.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::BufReader::new(stderr).read_line(&mut line);
            let _ = sender.send(line);
        });
        let line = receiver
            .recv_timeout(Duration::from_secs(60))
            .expect("the collector should reach its sweep body");
        assert_eq!(line.trim(), "sweep body entered");
    }

    /// Wait, at most a minute, for the collector to exit.
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the collector should exit"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn release(&mut self, command: &[u8]) {
        use std::io::Write as _;
        self.0.stdin.take().unwrap().write_all(command).unwrap();
    }
}

impl Drop for TestCollector {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stale_sweep_store(root: &Path) -> PathBuf {
    let config = super::cargo_tests::managed_target_config(root);
    let store = config.store_dir();
    store::record_sweep(&store).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(store.join("gc/v1/last-sweep"))
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    store
}

#[test]
fn a_killed_automatic_collector_leaves_the_sweep_due() {
    let root = tempfile::tempdir().unwrap();
    let store = stale_sweep_store(root.path());
    let mut collector = TestCollector::start(root.path(), false);
    collector.entered();
    assert!(store::sweep_is_due(&store, Duration::from_secs(3600)));
    collector.0.kill().unwrap();
    assert!(!collector.wait().success());
    assert!(store::sweep_is_due(&store, Duration::from_secs(3600)));
    assert_eq!(
        std::fs::metadata(store.join("gc/v1/last-sweep"))
            .unwrap()
            .modified()
            .unwrap(),
        std::time::SystemTime::UNIX_EPOCH
    );
}

#[test]
fn a_completed_automatic_collector_records_completion() {
    let root = tempfile::tempdir().unwrap();
    let store = stale_sweep_store(root.path());
    let mut collector = TestCollector::start(root.path(), false);
    collector.entered();
    assert!(store::sweep_is_due(&store, Duration::from_secs(3600)));
    collector.release(b"finish\n");
    assert!(collector.wait().success());
    assert!(!store::sweep_is_due(&store, Duration::from_secs(3600)));
}

#[test]
fn competing_automatic_collectors_leave_the_stamp_to_the_winner() {
    let root = tempfile::tempdir().unwrap();
    let store = stale_sweep_store(root.path());
    let mut first = TestCollector::start(root.path(), false);
    first.entered();
    let mut second = TestCollector::start(root.path(), false);
    assert!(second.wait().success());
    use std::io::Read as _;
    let mut output = String::new();
    second
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(
        output.is_empty(),
        "the second collector never enters the body"
    );
    assert!(store::sweep_is_due(&store, Duration::from_secs(3600)));
    first.release(b"finish\n");
    assert!(first.wait().success());
    assert!(!store::sweep_is_due(&store, Duration::from_secs(3600)));
}

#[test]
fn a_panicking_automatic_collector_records_before_the_previous_hook_aborts() {
    let root = tempfile::tempdir().unwrap();
    let store = stale_sweep_store(root.path());
    let mut collector = TestCollector::start(root.path(), true);
    collector.entered();
    collector.release(b"panic\n");
    assert!(!collector.wait().success());
    assert!(!store::sweep_is_due(&store, Duration::from_secs(3600)));
    assert_eq!(
        std::fs::read(store.join("panic-hook-chained")).unwrap(),
        b"stamped"
    );
    assert!(
        store.join(SWEEP_FREE_SPACE).exists(),
        "growth is measured from where the stamped sweep stopped"
    );
}

#[cfg(unix)]
#[test]
fn a_short_disk_retries_targets_after_sparse_files_release_little_space() {
    use std::os::unix::fs::MetadataExt as _;

    let directory = tempfile::tempdir().unwrap();
    // Probe with a small file before creating the large logical fixtures.
    let probe_path = directory.path().join("sparse-probe");
    let probe = std::fs::File::create(&probe_path).unwrap();
    probe.set_len(1024 * 1024).unwrap();
    if probe.metadata().unwrap().blocks() * 512 >= 1024 * 1024 {
        eprintln!("skipping: the test filesystem does not create sparse files with set_len");
        return;
    }
    drop(probe);
    std::fs::remove_file(probe_path).unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let mut views = Vec::new();
    for (name, updated_secs) in [("older", 1), ("newer", 2)] {
        let view = low_disk_view(&config, directory.path(), name, updated_secs, &[], false);
        // Logical eviction exceeds the shortfall, but releases almost no blocks.
        let sparse = std::fs::File::create(view.join("sparse")).unwrap();
        if let Err(error) = sparse.set_len(128 * 1024 * 1024 * 1024) {
            eprintln!("skipping: the test filesystem cannot hold a 128 GiB file: {error}");
            return;
        }
        views.push(view);
    }
    let available = crate::util::disk_space(&config.target.root)
        .unwrap()
        .available;
    let retention = RetentionSettings {
        min_free: Some(crate::config::MinFree::Bytes(
            available + 64 * 1024 * 1024 * 1024,
        )),
        ..always_short()
    };

    let collection = collect_low_disk(&config, &retention);

    assert!(!has_outputs(&views[0]), "the first logical eviction ran");
    assert!(
        !has_outputs(&views[1]),
        "the disk is still short after the first eviction, so collection must retry"
    );
    assert_eq!(collection.targets.unwrap().removed_views, 2);
}

/// A budget sweep keeps a target a program is using without a lease, and
/// says so; a sweep on a short disk takes it anyway, in its first pass and in
/// the low-disk rounds after it (jdx/mr-boxington#872).
#[cfg(target_os = "linux")]
#[test]
fn a_program_keeps_its_target_from_the_budget_but_not_from_a_short_disk() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let view = low_disk_view(
        &config,
        directory.path(),
        "busy",
        1,
        &[("artifact", 64)],
        false,
    );
    let budget = RetentionSettings {
        target_max_bytes: Some(0),
        min_free: None,
        ..always_short()
    };
    let _open = std::fs::File::open(view.join("artifact")).unwrap();

    let report = prune_targets(&config, &budget, config.gc.max_bytes);

    assert!(view.exists());
    assert_eq!(report.freed_bytes, 0);
    assert!(
        report
            .removals
            .iter()
            .any(|line| line == "kept 1 target directories in use by running commands"),
        "{:?}",
        report.removals
    );

    let report = prune_targets(&config, &always_short(), config.gc.max_bytes);
    assert!(!has_outputs(&view), "{:?}", report.removals);

    let view = low_disk_view(
        &config,
        directory.path(),
        "busy",
        1,
        &[("artifact", 64)],
        false,
    );
    let _open = std::fs::File::open(view.join("artifact")).unwrap();
    let mut collection = LowDiskCollection::default();
    assert!(collect_low_disk_targets(
        &config,
        &always_short(),
        u64::MAX,
        &mut collection
    ));
    assert!(!has_outputs(&view));
}

#[test]
fn configured_session_count_reaches_gc_and_dry_run() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let sessions = config.store_dir().join("sessions/v1");
    std::fs::create_dir_all(&sessions).unwrap();
    for id in ["100-1-aaaa", "200-1-bbbb"] {
        std::fs::write(sessions.join(format!("{id}.jsonl")), b"{}\n").unwrap();
    }
    let retention = RetentionSettings {
        events_max_age: None,
        events_max_sessions: Some(1),
        min_free: None,
        ..RetentionSettings::default()
    };
    gc::run(&config, u64::MAX, true, false, None, &retention).unwrap();
    assert!(sessions.join("100-1-aaaa.jsonl").exists());
    gc::run(&config, u64::MAX, false, false, None, &retention).unwrap();
    assert!(!sessions.join("100-1-aaaa.jsonl").exists());
    assert!(sessions.join("200-1-bbbb.jsonl").exists());
}

// Collection may leave an empty placeholder; old outputs must be gone.
fn has_outputs(path: &std::path::Path) -> bool {
    if path.is_file() {
        return true;
    }
    std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some())
}

/// A build-server input of `bytes` bytes under `config`'s cache, last used
/// `ago`.
fn build_server_input(config: &Config, name: &str, bytes: usize, ago: Duration) -> PathBuf {
    let state = build_server::state_dir(&config.cache_dir);
    let path = build_server::inputs_dir(&state).join(&name[..2]).join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, vec![0; bytes]).unwrap();
    let at = filetime::FileTime::from_system_time(std::time::SystemTime::now() - ago);
    crate::filetime_compat::set_file_times(&path, at, at).unwrap();
    path
}

#[test]
fn gc_keeps_build_server_inputs_to_their_budget_and_a_dry_run_only_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let hour = Duration::from_secs(60 * 60);
    let oldest = build_server_input(&config, "aa-oldest", 100, 3 * hour);
    let older = build_server_input(&config, "bb-older", 100, 2 * hour);
    let newest = build_server_input(&config, "cc-newest", 100, hour);
    let retention = RetentionSettings {
        build_server_max_bytes: Some(150),
        ..RetentionSettings::default()
    };

    let projected = collect_build_server(&config, retention.build_server_max_bytes, true).unwrap();
    assert_eq!(projected.removed_inputs, 2);
    assert_eq!(
        build_server_removal_lines(Some(&projected), true),
        ["would remove 2 build-server inputs (200 B logical); 1 inputs (100 B logical) remain"]
    );
    gc::run(&config, u64::MAX, true, false, None, &retention).unwrap();
    assert!(oldest.exists() && older.exists() && newest.exists());

    gc::run(&config, u64::MAX, false, false, None, &retention).unwrap();
    assert!(
        !oldest.exists() && !older.exists(),
        "least recently used first"
    );
    assert!(newest.exists());
    let left = build_server::stats(&build_server::state_dir(&config.cache_dir)).unwrap();
    assert_eq!((left.remaining_inputs, left.remaining_bytes), (1, 100));
    assert_eq!(
        crate::savings::read_tally(&config.store_dir()).freed_target_bytes,
        200,
        "counted with the rest of what collection freed"
    );
}

#[test]
fn an_automatic_sweep_keeps_build_server_inputs_to_their_budget() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let hour = Duration::from_secs(60 * 60);
    let older = build_server_input(&config, "aa-older", 100, 2 * hour);
    let newer = build_server_input(&config, "bb-newer", 100, hour);
    let retention = RetentionSettings {
        build_server_max_bytes: Some(100),
        ..RetentionSettings::default()
    };

    let sweep = run_sweep_body(&config, &retention);

    assert!(!older.exists() && newer.exists());
    assert!(
        sweep
            .lines
            .iter()
            .any(|line| line.starts_with("removed 1 build-server inputs")),
        "{:?}",
        sweep.lines
    );
    assert_eq!(sweep.delta.freed_target_bytes, 100);
}

#[test]
fn a_machine_that_never_served_reports_no_build_server_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    assert!(collect_build_server(&config, Some(0), false).is_none());
    assert!(build_server_removal_lines(None, false).is_empty());
    gc::run(
        &config,
        u64::MAX,
        false,
        false,
        None,
        &RetentionSettings::default(),
    )
    .unwrap();
    assert!(
        !build_server::state_dir(&config.cache_dir).exists(),
        "collection creates no build-server directory"
    );
}

#[test]
fn a_short_disk_takes_build_server_inputs_before_shared_cache_objects() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let store = config.store_dir();
    let contents = b"an unrooted shared cache object";
    LocalCas::new(&store)
        .store_bytes(&CacheDigest::blake3(contents), contents)
        .unwrap();
    // Well inside its budget: only the short disk takes it.
    let input = build_server_input(&config, "aa-input", 64, Duration::from_secs(60));
    let retention = RetentionSettings {
        build_server_max_bytes: None,
        ..always_short()
    };

    let collection = collect_low_disk(&config, &retention);

    assert!(!input.exists());
    let position = |needle: &str| {
        collection
            .lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} line in {:?}", collection.lines))
    };
    assert!(
        position("build-server inputs") < position("shared cache objects"),
        "a transfer is cheaper to repeat than a compilation: {:?}",
        collection.lines
    );
    let report = merged_build_server_report(None, collection.build_server.as_ref());
    assert_eq!((report.removed_inputs, report.removed_bytes), (1, 64));
}

#[test]
fn a_short_disk_lowers_the_build_server_budget_before_other_tiers_are_sized() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let roomy = RetentionSettings {
        build_server_max_bytes: Some(1000),
        min_free: None,
        ..always_short()
    };
    assert_eq!(
        build_server_limit(&config, &roomy),
        Some(1000),
        "the budget alone"
    );
    build_server_input(&config, "aa-input", 64, Duration::from_secs(60));
    let short = RetentionSettings {
        build_server_max_bytes: Some(1000),
        ..always_short()
    };
    assert_eq!(
        build_server_limit(&config, &short),
        Some(0),
        "all of it, toward a shortfall larger than the inputs"
    );
}

#[test]
fn an_automatic_sweep_on_a_short_disk_takes_build_server_inputs_before_targets() {
    let directory = tempfile::tempdir().unwrap();
    let config = super::cargo_tests::managed_target_config(directory.path());
    let view = low_disk_view(
        &config,
        directory.path(),
        "checkout",
        1,
        &[("artifact", 64)],
        false,
    );
    // Well inside its budget: only the short disk takes it.
    let input = build_server_input(&config, "aa-input", 64, Duration::from_secs(60));
    let retention = RetentionSettings {
        build_server_max_bytes: Some(1 << 30),
        ..always_short()
    };

    let sweep = run_sweep_body(&config, &retention);

    assert!(!input.exists() && !has_outputs(&view));
    assert!(
        sweep.lines[0].starts_with("removed 1 build-server inputs"),
        "{:?}",
        sweep.lines
    );
}

#[test]
fn only_a_build_server_size_seen_whole_is_recorded_for_other_accounts() {
    let whole = build_server::PruneOutcome {
        remaining_bytes: 300,
        ..Default::default()
    };
    let partial = build_server::PruneOutcome {
        remaining_bytes: 100,
        unlisted: 1,
        ..Default::default()
    };
    let after_low_disk = build_server::PruneOutcome {
        remaining_bytes: 50,
        ..Default::default()
    };
    assert_eq!(build_server_holding(None, None), None, "not collected");
    assert_eq!(build_server_holding(Some(&whole), None), Some(300));
    assert_eq!(
        build_server_holding(Some(&whole), Some(&after_low_disk)),
        Some(50),
        "what the last collection left"
    );
    assert_eq!(
        build_server_holding(Some(&partial), None),
        None,
        "a part would hide the rest"
    );
}
