// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;

fn wait_until(description: &str, mut ready: impl FnMut() -> bool) {
    // Wait for the event itself; the deadline only catches a stuck worker.
    let started = Instant::now();
    while !ready() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {description}"
        );
        std::thread::yield_now();
    }
}

pub(super) fn pool_at(dir: &Path, capacity: u64, bytes_per_permit: u64) -> Pool {
    let mut pool = Pool::new(
        dir.to_path_buf(),
        capacity,
        bytes_per_permit,
        SchedulerPriority::Normal,
    );
    // Tests must not depend on how much memory the machine running them has
    // free; anything that wants the gate closed injects its own probe.
    pool.domain_capacity = capacity;
    pool.legacy_domain_capacity = capacity;
    pool.domain_memory_capacity = capacity.saturating_mul(bytes_per_permit);
    pool.available_memory = || None;
    pool.pressure = false;
    // Leases that do not say where they sit count against every gate, which
    // is what the tests that do not care about cgroups expect.
    pool.memory_cgroups = &[];
    pool.cgroup_contains = listed;
    pool
}

/// Membership by the lists alone, for cgroups that exist only in a test.
fn listed(_: &Path, scope: &str, cgroups: &[String], _: Option<crate::util::Stamp>) -> bool {
    cgroups.iter().any(|id| id == scope)
}

/// A reading whose only short figure is `cgroup`'s headroom.
fn cgroup_short(cgroup: &str) -> crate::pressure::Reading {
    crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        limits: vec![
            crate::util::Limit {
                cgroup: None,
                bytes: 50,
            },
            crate::util::Limit {
                cgroup: Some(cgroup.into()),
                bytes: 0,
            },
        ],
        ..Default::default()
    }
}

/// A low-priority pool with the same host independence as `pool_at`.
fn low_pool_at(dir: &Path, capacity: u64) -> Pool {
    let mut pool = pool_at(dir, capacity, 0);
    pool.priority = SchedulerPriority::Low;
    pool
}

fn calibrate_kind(pool: &Pool, kind: &str) {
    let mut ledger = read_ledger(&pool.ledger_path());
    for index in 0..10 {
        let key = match kind {
            "link" => format!("calibration-{index} [link]"),
            "test-binary" => format!("calibration-{index} [test]"),
            _ => format!("calibration-{index} [compile mode]"),
        };
        ledger.memory_windows.insert(key, vec![100, 145, 213, 320]);
    }
    // These fixtures establish only the calibration threshold; keep recorded
    // spread values stable for tests that check exact estimator vectors.
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
}

fn encode_history_map(binary: &str, records: &BTreeMap<u64, TestMeasurement>) -> Vec<u8> {
    let records: Vec<_> = records
        .iter()
        .map(|(hash, measurement)| TestHistoryRecord {
            hash: *hash,
            measurement: *measurement,
        })
        .collect();
    encode_test_history(binary, &records)
}

#[test]
fn capacity_is_enforced_and_released() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 2, 0);

    let first = pool.try_admit(1, None).unwrap().expect("first permit");
    let second = pool.try_admit(1, None).unwrap().expect("second permit");
    assert!(
        pool.try_admit(1, None).unwrap().is_none(),
        "a full pool must refuse"
    );

    drop(first);
    let third = pool.try_admit(1, None).unwrap();
    assert!(third.is_some(), "a released permit frees capacity");
    drop(second);
    drop(third);

    // Not merely unlocked: a released lease leaves no file behind. Windows
    // refuses to delete a file anyone still holds open, so a permit that only
    // unlocked its handle would leave one of these per compilation there --
    // capacity would stay correct and the directory would grow forever.
    let leases: Vec<_> = std::fs::read_dir(directory.path().join(LEASES_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(leases.is_empty(), "released leases are removed: {leases:?}");
}

#[test]
fn leases_never_collide_with_a_name_already_taken() {
    // This test's own counter: the process-wide one is advanced by every test
    // running in parallel, which could hand the stand-in's name to a lease
    // below or skip past it, and then the test would not exercise a collision.
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 0);
    pool.lease_nonce = || NONCE.fetch_add(1, Ordering::Relaxed);
    let leases = directory.path().join(LEASES_DIR);

    let held: Vec<_> = (0..4)
        .map(|_| pool.try_admit(1, None).unwrap().expect("permit"))
        .collect();
    let names: std::collections::BTreeSet<_> = std::fs::read_dir(&leases)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 4, "every live lease has its own file");

    // A pid is unique only inside its namespace, so a name that is merely
    // "pid plus counter" collides between two containers sharing a cache --
    // silently truncating a live holder's record. Stood in for by a lease
    // somebody else holds the lock on, since that is what makes the name
    // genuinely taken: an unlocked file of the same name is a dead holder's,
    // and reclaiming it is correct.
    let taken = NONCE.load(Ordering::Relaxed);
    let squatted = leases.join(format!(
        "{}-{}-{taken}",
        std::process::id(),
        process_token()
    ));
    std::fs::write(&squatted, b"another namespace's lease").unwrap();
    let mut elsewhere = fslock::LockFile::open(&squatted).unwrap();
    assert!(
        elsewhere.try_lock().unwrap(),
        "the stand-in holds its lease"
    );

    let next = pool.try_admit(1, None).unwrap().expect("permit");
    assert_eq!(
        NONCE.load(Ordering::Relaxed),
        taken + 2,
        "the grant tried the taken name and moved on to the next"
    );
    assert!(
        leases
            .join(format!(
                "{}-{}-{}",
                std::process::id(),
                process_token(),
                taken + 1
            ))
            .exists(),
        "the successful retry uses the next nonce"
    );
    assert_eq!(
        std::fs::read(&squatted).unwrap(),
        b"another namespace's lease",
        "a name in use is left exactly as it was found"
    );
    drop(next);
    drop(held);
}

#[test]
fn weights_count_against_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);

    let heavy = pool.try_admit(3, None).unwrap().expect("heavy permit");
    let light = pool.try_admit(1, None).unwrap().expect("last permit");
    assert!(pool.try_admit(1, None).unwrap().is_none());
    drop(heavy);
    assert!(pool.try_admit(3, None).unwrap().is_some());
    drop(light);
}

#[test]
fn a_reservation_charges_cpu_and_memory_separately() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1024);

    let reservation = pool.reserve(Some(1), Some(3 * 1024)).unwrap();
    let cpu_only =
        vector_attempt(&pool, 2, 0).expect("memory reservations leave CPU capacity free");
    assert!(
        vector_attempt(&pool, 1, 2 * 1024).is_none(),
        "memory still has its own limit"
    );
    drop(cpu_only);
    drop(reservation);
    assert!(pool.try_admit(4, None).unwrap().is_some());
}

#[test]
fn a_reservation_requires_a_requested_resource() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1024);

    assert!(pool.reserve(None, None).is_err());
}

#[test]
fn a_memory_reservation_needs_a_memory_budget() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);

    assert!(pool.reserve(None, Some(1024)).is_err());
}

#[test]
fn a_waiting_normal_reservation_holds_low_priority_work_back() {
    let directory = tempfile::tempdir().unwrap();
    let normal = pool_at(directory.path(), 1, 0);
    let held = normal.try_admit(1, None).unwrap().expect("first permit");
    let waiting_dir = directory.path().to_path_buf();
    let waiter = std::thread::spawn(move || {
        let pool = pool_at(&waiting_dir, 1, 0);
        pool.reserve(Some(1), None).unwrap()
    });

    wait_until(
        "the normal reservation to announce it is waiting for capacity",
        || directory.path().join(PRIORITY_WAIT_STAMP).exists(),
    );
    drop(held);
    drop(waiter.join().unwrap());
}

#[test]
fn a_build_limit_counts_only_that_builds_leases() {
    let directory = tempfile::tempdir().unwrap();
    let mut other = pool_at(directory.path(), 6, 0);
    other.build = Some(("other".into(), 6));
    let elsewhere = other.try_admit(2, None).unwrap().expect("other build");

    let mut limited = pool_at(directory.path(), 6, 0);
    limited.build = Some(("limited".into(), 2));
    let own = limited
        .try_admit(2, None)
        .unwrap()
        .expect("two permits beside another build");
    assert!(
        limited.try_admit(1, None).unwrap().is_none(),
        "the build cannot exceed its own ceiling even with machine capacity free"
    );

    drop(own);
    assert!(
        limited.try_admit(3, None).unwrap().is_some(),
        "one demand heavier than the build ceiling still makes progress"
    );
    drop(elsewhere);
}

#[test]
fn a_dead_holders_lease_is_reclaimed() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 1, 0);

    // A lease file nobody holds a lock on is what a killed shim leaves behind.
    let leases = directory.path().join(LEASES_DIR);
    std::fs::create_dir_all(&leases).unwrap();
    let stale = leases.join("999999-0");
    std::fs::write(
        &stale,
        serde_json::to_vec(&Lease {
            executable: false,
            reservation: false,
            name: None,
            mode_key: None,
            version: LEASE_VERSION,
            weight: 1,
            cpu: None,
            memory_bytes: None,
            priority: "normal".into(),
            build_id: None,
            domain: None,
            cgroups: None,
            written: None,
            bytes_per_permit: 0,
        })
        .unwrap(),
    )
    .unwrap();

    let permit = pool.try_admit(1, None).unwrap();
    assert!(permit.is_some(), "a stale lease must not hold capacity");
    assert!(!stale.exists(), "the stale lease is removed");
}

#[test]
fn a_demand_heavier_than_the_pool_runs_alone_rather_than_never() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 2, 0);

    // Heavier than the whole machine, and gated by a probe that reports no
    // memory at all: it still compiles, alone.
    let mut short = pool_at(directory.path(), 2, 0);
    short.available_memory = || Some(crate::util::Available::host(0));
    let permit = short.try_admit(10, Some(u64::MAX)).unwrap();
    assert!(permit.is_some(), "an oversized demand is admitted alone");
    // And while it runs, nothing else fits.
    assert!(pool.try_admit(1, None).unwrap().is_none());
}

#[test]
fn low_priority_leaves_the_reserve_even_on_an_idle_pool() {
    let directory = tempfile::tempdir().unwrap();
    let low = low_pool_at(directory.path(), 4);
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();

    // An idle pool is the ordinary state between two compilations, so it is
    // no licence to stop yielding: three of the four permits are what a
    // low-priority build may take while somebody is waiting.
    let admitted = low.try_admit(3, None).unwrap();
    assert!(admitted.is_some(), "what fits beside the reserve is taken");
    let leases = std::fs::read_dir(directory.path().join(LEASES_DIR))
        .unwrap()
        .count();
    assert_eq!(leases, 1);
    drop(admitted);
}

#[test]
fn a_weight_the_reserve_would_never_admit_still_runs_alone() {
    let directory = tempfile::tempdir().unwrap();
    let low = low_pool_at(directory.path(), 4);
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();

    // Four permits out of four never fits beside a reserve of one, and a
    // weight is already clamped to the capacity, so refusing here would not
    // be yielding -- it would be a compilation that never runs at all for as
    // long as anybody keeps waiting. It goes alone instead.
    assert!(
        low.try_admit(4, None).unwrap().is_some(),
        "a demand the reserve excludes outright runs by itself"
    );
}

#[test]
fn a_predicted_heavy_compile_does_not_wait_out_the_gate_on_an_idle_machine() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1024;
    let mut pool = pool_at(directory.path(), 4, bytes_per_permit);
    // Short of memory, and nothing running that could give any back.
    pool.available_memory = || Some(crate::util::Available::host(1));
    // Through `plan`, because that is the only weight production ever asks
    // for -- and it clamps to the capacity, so a rule written against
    // heavier-than-capacity weights would never fire for a real compilation.
    pool.record_peak(&ledger_key("enormous", true), bytes_per_permit * 1000, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("enormous", true));
    assert_eq!(
        weight, 4,
        "a clamped weight is what admission actually sees"
    );

    assert!(
        pool.try_admit(weight, predicted).unwrap().is_some(),
        "an idle machine admits it rather than waiting out the gate deadline"
    );
}

#[test]
fn the_reserve_never_swallows_the_whole_pool() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();

    // A quarter of one permit rounds up to one, which would leave a
    // single-permit machine reserving everything -- and then the only way a
    // low-priority build could ever run would be the oversized-demand escape,
    // which hands it the whole machine at once. Yielding must not invert.
    for capacity in 1..=8 {
        let low = low_pool_at(directory.path(), capacity);
        assert!(
            low.reserved() < capacity,
            "capacity {capacity} reserved all of itself"
        );
        let permit = low.try_admit(1, None).unwrap();
        assert!(
            permit.is_some(),
            "low priority makes progress at capacity {capacity}"
        );
    }
}

#[test]
fn a_prediction_that_exactly_fits_available_memory_is_admitted() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 1024);
    pool.available_memory = || Some(crate::util::Available::host(1024));
    let running = pool.try_admit(1, None).unwrap().expect("first permit");
    let fitting = pool.try_admit(1, Some(1024)).unwrap();
    assert!(fitting.is_some(), "all predicted bytes are available");
    drop(running);
}

#[test]
fn the_memory_gate_defers_predicted_heavy_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 0);
    pool.available_memory = || Some(crate::util::Available::host(1024));

    let running = pool.try_admit(1, None).unwrap().expect("first permit");
    assert!(
        pool.try_admit(2, Some(2048)).unwrap().is_none(),
        "a predicted-heavy job defers while memory is short"
    );
    assert!(
        pool.try_admit(2, Some(512)).unwrap().is_some(),
        "a prediction that fits is admitted"
    );
    assert!(
        pool.try_admit(2, None).unwrap().is_some(),
        "an unpredicted job is not gated"
    );
    drop(running);
}

#[test]
fn low_priority_leaves_the_reserve_while_a_normal_build_waits() {
    let directory = tempfile::tempdir().unwrap();
    let normal = pool_at(directory.path(), 4, 0);
    let low = low_pool_at(directory.path(), 4);

    let held = normal.try_admit(2, None).unwrap().expect("two permits");
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();

    // capacity 4 minus a reserve of 1: the two held plus one more would fit,
    // but low priority must leave the reserve for whoever stamped.
    assert!(low.try_admit(2, None).unwrap().is_none());
    let admitted = low.try_admit(1, None).unwrap();
    assert!(admitted.is_some(), "low priority still uses spare capacity");
    // The normal build takes the reserved permit low priority left alone.
    assert!(normal.try_admit(1, None).unwrap().is_some());
    drop(held);
    drop(admitted);
}

#[test]
fn plans_weigh_history_links_and_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1024;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);
    pool.record_peak("heavy", 3500, false).unwrap();
    pool.record_peak("enormous", 1024 * 1024, false).unwrap();

    let (weight, predicted) = pool.plan(&Demand::new("unseen", false));
    assert_eq!((weight, predicted), (1, None));

    let (weight, predicted) = pool.plan(&Demand::new("unseen", true));
    assert_eq!(
        (weight, predicted),
        (LINK_WEIGHT, Some(LINK_WEIGHT * bytes_per_permit)),
        "an unmeasured link starts at the link floor"
    );

    let (weight, predicted) = pool.plan(&Demand::new("heavy", false));
    assert_eq!((weight, predicted), (4, Some(3500)));

    // "heavy" was measured compiling to metadata, and a link of that same
    // crate must not inherit it: `cargo check` and `cargo build` name one
    // crate for two very different workloads, and the metadata-only number
    // is the smaller. Inheriting it retires the link floor with a
    // measurement that was never a link's -- over-admission with a
    // plausible number attached. An unmeasured link keeps the floor.
    let (weight, predicted) = pool.plan(&Demand::new("heavy", true));
    assert_eq!(
        (weight, predicted),
        (LINK_WEIGHT, Some(LINK_WEIGHT * bytes_per_permit)),
        "a metadata-only measurement never speaks for the link beside it"
    );

    // A link measured *as a link* is weighted by what it used, whichever
    // side of the floor that falls on -- above it,
    pool.record_peak(&ledger_key("heavy", true), 9000, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("heavy", true));
    assert_eq!(
        (weight, predicted),
        (8, Some(9000)),
        "a link's own history above the floor wins"
    );
    // and below it, which is the floor being retired rather than raised.
    pool.record_peak(&ledger_key("light-link", true), 700, true)
        .unwrap();
    let (weight, predicted) = pool.plan(&Demand::new("light-link", true));
    assert_eq!(
        (weight, predicted),
        (1, Some(700)),
        "a link's own history below the floor also wins"
    );
    // The two entries are genuinely separate, not one overwriting the other.
    assert_eq!(
        pool.plan(&Demand::new("heavy", false)),
        (4, Some(3500)),
        "the metadata entry survives the link entry beside it"
    );

    let (weight, _) = pool.plan(&Demand::new("enormous", false));
    assert_eq!(weight, 8, "weights clamp to the capacity");

    // Without a memory budget there is no ledger and no prediction; only the
    // static link floor remains.
    let unweighted = pool_at(directory.path(), 8, 0);
    assert_eq!(unweighted.plan(&Demand::new("heavy", false)), (1, None));
    assert_eq!(
        unweighted.plan(&Demand::new("heavy", true)),
        (LINK_WEIGHT, None)
    );
}

/// A test binary is charged for its threads as well as its memory, and never
/// shares a ledger entry with the crate compiled under the same name.
#[test]
fn test_binaries_weigh_their_threads_and_their_own_history() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1000;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);

    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (4, None),
        "an unstated thread count takes half the pool"
    );
    assert_eq!(pool.plan(&Demand::test("suite", Some(3))), (3, None));
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(64))),
        (8, None),
        "threads clamp to the capacity"
    );

    // The compile of `suite` measured light and the run measured heavy; each
    // is planned from its own entry.
    pool.record_peak("suite", 1500, false).unwrap();
    pool.record_peak("suite [test, 1 threads]", 6500, false)
        .unwrap();
    assert_eq!(pool.plan(&Demand::new("suite", false)), (2, Some(1500)));
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(1))),
        (7, Some(6500)),
        "memory outweighs a single thread"
    );

    let odd = pool_at(directory.path(), 5, 0);
    assert_eq!(
        odd.plan(&Demand::test("suite", None)),
        (3, None),
        "half an odd pool rounds up"
    );
    assert_eq!(
        pool_at(directory.path(), 1, 0).plan(&Demand::test("suite", Some(0))),
        (1, None),
        "a demand never weighs nothing"
    );
}

/// A test binary's measured core count replaces the guess, is kept per thread
/// setting, and is never lowered by a reading taken on a busier machine.
#[test]
fn test_binaries_are_weighed_by_the_cores_they_were_measured_using() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 0);

    pool.record_cpu("suite [test]", 2).unwrap();
    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (2, None),
        "a measurement replaces half the pool, even without a memory budget"
    );
    assert_eq!(
        pool.plan(&Demand::test("suite", Some(6))),
        (6, None),
        "a stated thread count has its own history"
    );
    assert_eq!(
        pool.plan(&Demand::new("suite", false)),
        (1, None),
        "a compilation does not borrow a test binary's cores"
    );

    pool.record_cpu("suite [test]", 1).unwrap();
    assert_eq!(pool.plan(&Demand::test("suite", None)), (2, None));
    pool.record_cpu("suite [test]", 12).unwrap();
    assert_eq!(
        pool.plan(&Demand::test("suite", None)),
        (8, None),
        "a higher reading raises it, clamped to the capacity"
    );
}

/// A compiler measured keeping several cores busy is charged for them: rustc
/// compiles codegen units on as many threads as its build's jobserver allows,
/// which the pool would otherwise count as one.
#[test]
fn compilers_are_charged_the_cores_they_were_measured_using() {
    let directory = tempfile::tempdir().unwrap();
    {
        let pool = pool_at(directory.path(), 8, 1 << 30);
        let cores = |demand: &Demand| pool.demand_vector(demand).resources.cpu;
        let compile = || Demand::new("big", false).with_link_profile(&[]);
        let key = compile().cpu_key().unwrap();
        assert_eq!(cores(&compile()), 1, "an unmeasured compile is one core");

        pool.record_compiler_cpu(&key, 6).unwrap();
        assert_eq!(cores(&compile()), 6, "a measurement raises it at once");
        assert_eq!(
            cores(&Demand::test("big", None)),
            4,
            "a test binary of the same name does not borrow it"
        );

        pool.record_compiler_cpu(&key, 2).unwrap();
        assert_eq!(cores(&compile()), 5, "a lower reading lowers it one core");
        pool.record_compiler_cpu(&key, 12).unwrap();
        assert_eq!(cores(&compile()), 8, "a higher reading raises it, clamped");

        // Stored as measured, 12, and clamped only when charged.
        for _ in 0..11 {
            pool.record_compiler_cpu(&key, 1).unwrap();
        }
        assert_eq!(cores(&compile()), 1);
        assert!(
            !read_ledger(&pool.ledger_path())
                .compiler_cpus
                .contains_key(&key),
            "a mode back at one core is forgotten"
        );
        pool.record_compiler_cpu(&key, 1).unwrap();
        assert!(
            !read_ledger(&pool.ledger_path())
                .compiler_cpus
                .contains_key(&key)
        );
    }

    // Without a memory budget a compile's admission reads no history.
    let pool = pool_at(directory.path(), 8, 0);
    let compile = Demand::new("big", false).with_link_profile(&[]);
    pool.record_compiler_cpu(&compile.cpu_key().unwrap(), 6)
        .unwrap();
    assert_eq!(pool.demand_vector(&compile).resources.cpu, 1);
}

/// Compile modes are remembered apart from test binaries, so a pool full of
/// compile modes cannot evict what a test suite was measured using.
#[test]
fn compiler_cores_are_kept_apart_from_test_cores() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1 << 30);
    pool.record_cpu("suite [test]", 1).unwrap();
    for crate_index in 0..=MAX_LEDGER_ENTRIES {
        pool.record_compiler_cpu(&format!("crate{crate_index} [compile]"), 4)
            .unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.cpus.get("suite [test]"), Some(&1));
    assert_eq!(ledger.compiler_cpus.len(), MAX_LEDGER_ENTRIES);
}

/// Only a compile beneath another compiler's permit for the same build counts
/// as nested; one that ran without a permit for any other reason is measured.
#[test]
fn only_an_enclosing_permit_for_this_build_counts_as_nested() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 8, 1 << 30);
    assert!(!pool.permit_held_by_enclosing(Some("build-1")), "no build");
    pool.build = Some(("build-1".to_owned(), 4));
    assert!(pool.permit_held_by_enclosing(Some("build-1")));
    assert!(!pool.permit_held_by_enclosing(Some("build-2")));
    assert!(!pool.permit_held_by_enclosing(None));
}

/// A link is remembered under its link profile, apart from the same crate's
/// metadata-only compile.
#[test]
fn links_learn_cores_apart_from_compiles() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1 << 30);
    let link = || Demand::new("app", true).with_link_profile(&[]);
    let compile = || Demand::new("app", false).with_link_profile(&[]);
    assert_ne!(link().cpu_key(), compile().cpu_key());
    assert_eq!(Demand::test("app", None).cpu_key(), None);

    pool.record_compiler_cpu(&link().cpu_key().unwrap(), 3)
        .unwrap();
    assert_eq!(pool.demand_vector(&link()).resources.cpu, 3);
    assert_eq!(pool.demand_vector(&compile()).resources.cpu, 1);
}

#[test]
fn average_cores_round_to_the_nearest_core() {
    let seconds = Duration::from_secs_f64;
    assert_eq!(average_cores(seconds(0.01), seconds(2.0)), 1);
    assert_eq!(average_cores(seconds(2.8), seconds(2.0)), 1);
    assert_eq!(average_cores(seconds(3.2), seconds(2.0)), 2);
    assert_eq!(average_cores(seconds(15.0), seconds(2.0)), 8);
    assert_eq!(average_cores(seconds(1.0), Duration::ZERO), 1);
}

/// Every test binary is its own crate name, so a cold `cargo test --no-run`
/// never finds a per-crate entry for the link in front of it. What the machine
/// has learned about links in general is what it has to go on instead.
#[test]
fn an_unmeasured_link_is_weighed_by_what_this_machine_s_links_have_cost() {
    let directory = tempfile::tempdir().unwrap();
    let bytes_per_permit = 1000;
    let pool = pool_at(directory.path(), 8, bytes_per_permit);

    // A cold key can use the existing profile window from its first sample.
    pool.record_peak(&ledger_key("first", true), 5000, true)
        .unwrap();
    pool.record_peak(&ledger_key("second", true), 4000, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("unseen", true)),
        (5, Some(5000)),
        "any available profile samples supply the cold link fallback"
    );

    // More samples preserve the maximum as the cold-key guess.
    pool.record_peak(&ledger_key("third", true), 3000, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("unseen", true)),
        (5, Some(5000)),
        "an unmeasured link is weighed by the heaviest link this machine made"
    );

    // A link this machine has actually measured still speaks for itself.
    pool.record_peak(&ledger_key("known", true), 1500, true)
        .unwrap();
    assert_eq!(
        pool.plan(&Demand::new("known", true)),
        (2, Some(1500)),
        "a crate's own calibrated window outranks the machine's"
    );

    // And nothing about this reaches a compilation that never links.
    assert_eq!(pool.plan(&Demand::new("unseen", false)), (1, None));
}

/// The window is what links cost *lately*, so it forgets in order and keeps
/// recording even when the crate's own entry has nothing to learn.
#[test]
fn the_link_window_is_bounded_and_records_every_link() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1000);

    for index in 0..MAX_LINK_SAMPLES + 4 {
        pool.record_peak(&ledger_key("crate", true), 1000 + index as u64, true)
            .unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.link_peaks.len(), MAX_LINK_SAMPLES);
    assert_eq!(
        ledger.link_peaks.first().copied(),
        Some(1000 + 4),
        "the oldest measurements are the ones dropped"
    );

    // A measurement no higher than the crate's recorded peak leaves the entry
    // alone, but the window still saw a link happen.
    let before = read_ledger(&pool.ledger_path()).link_peaks.len();
    pool.record_peak(&ledger_key("crate", true), 1, true)
        .unwrap();
    let after = read_ledger(&pool.ledger_path());
    assert_eq!(after.link_peaks.len(), before);
    assert_eq!(after.link_peaks.last().copied(), Some(1));
    assert_eq!(
        after.crates.get(&ledger_key("crate", true)).copied(),
        Some(1000 + MAX_LINK_SAMPLES as u64 + 3),
        "a lower measurement never shrinks the recorded peak"
    );
}

/// A repeat compilation that teaches the ledger nothing writes nothing: the
/// file is rewritten under a lock, and every crate in a build would otherwise
/// pay for it on every build after the first.
#[test]
fn a_measurement_that_changes_nothing_leaves_the_ledger_alone() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1000);
    pool.record_peak("crate", 4000, false).unwrap();

    let written = || {
        std::fs::metadata(pool.ledger_path())
            .and_then(|metadata| metadata.modified())
            .unwrap()
    };
    let before = written();
    // Coarse filesystem timestamps would hide a rewrite that happened within
    // the same tick, so the check is on the bytes as well.
    let bytes = std::fs::read(pool.ledger_path()).unwrap();
    pool.record_peak("crate", 1000, false).unwrap();
    assert_eq!(std::fs::read(pool.ledger_path()).unwrap(), bytes);
    assert_eq!(written().duration_since(before).unwrap().as_nanos(), 0);

    // A link, though, always has a window entry to add.
    pool.record_peak(&ledger_key("crate", true), 1, true)
        .unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).link_peaks,
        vec![1],
        "a link's measurement lands in the window even when it teaches the entry nothing"
    );
}

#[test]
fn the_ledger_only_remembers_what_matters_and_never_shrinks_a_peak() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1000);

    // Under one permit's worth of memory: not worth a ledger entry.
    assert_eq!(ledger_peak(900, false, false, true, 1000), None);
    // Over it: recorded as measured.
    assert_eq!(ledger_peak(1500, false, false, true, 1000), Some(1500));
    // A link that succeeded is recorded even light, because that is what
    // retires its floor.
    assert_eq!(ledger_peak(900, false, true, true, 1000), Some(900));

    pool.record_peak("crate", 1500, false).unwrap();
    pool.record_peak("crate", 1200, false).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).crates.get("crate"),
        Some(&1500),
        "a lower later measurement never shrinks the recorded peak"
    );

    let garbage = pool.ledger_path();
    std::fs::write(&garbage, b"not json").unwrap();
    assert!(read_ledger(&garbage).crates.is_empty());
    pool.record_peak("crate", 1500, false).unwrap();
    assert_eq!(read_ledger(&garbage).crates.get("crate"), Some(&1500));
}

#[test]
fn an_oom_kill_escalates_past_what_was_measured() {
    // The killer stopped it at 1500; the record says it needs more than that.
    assert_eq!(ledger_peak(1500, true, false, false, 1000), Some(3000));
    // Even a tiny measurement escalates past one permit, so the weight rises.
    assert_eq!(ledger_peak(10, true, false, false, 1000), Some(1001));
    // A killed link escalates too, rather than recording what it reached.
    assert_eq!(ledger_peak(1500, true, true, false, 1000), Some(3000));
}

#[test]
fn a_link_that_never_reached_the_linker_cannot_cheapen_the_ones_that_do() {
    // Whether an invocation links is its crate type, not its outcome: a
    // binary that dies in type checking is a "link" that never ran one. Its
    // small peak must not retire the floor -- machine-wide, for every later
    // build sharing the cache -- on the strength of a compilation that never
    // did the expensive thing.
    assert_eq!(
        ledger_peak(900, false, true, false, 1000),
        None,
        "a failed link records nothing it could later be admitted on"
    );
    // The failure can still say something is heavy, which is the direction
    // that keeps a link that died reaching for memory from repeating itself.
    assert_eq!(ledger_peak(4000, false, true, false, 1000), Some(4000));
    // And the successful link of the same shape still retires its floor.
    assert_eq!(ledger_peak(900, false, true, true, 1000), Some(900));
}

#[test]
fn the_ledger_drops_its_smallest_entries_at_the_cap() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 1);

    for index in 0..MAX_LEDGER_ENTRIES + 10 {
        pool.record_peak(&format!("crate-{index}"), 100 + index as u64, false)
            .unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates.len(), MAX_LEDGER_ENTRIES);
    assert!(
        !ledger.crates.contains_key("crate-0"),
        "the smallest entries go first"
    );
    let largest = format!("crate-{}", MAX_LEDGER_ENTRIES + 9);
    assert!(ledger.crates.contains_key(&largest));
}

#[cfg(target_os = "linux")]
#[test]
fn a_flight_leaves_its_prediction_for_the_next_build() {
    let directory = tempfile::tempdir().unwrap();

    let first = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert!(!first.waited(), "an empty pool has nothing to wait on");
    assert_eq!(first.inherited(), None, "nothing was left before");
    first.leave("the prediction");
    drop(first);

    let second = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert!(!second.waited(), "the first flight released its lock");
    assert_eq!(
        second.inherited(),
        Some("the prediction"),
        "what a flight leaves outlives it"
    );
}

#[test]
fn a_waiter_wakes_to_what_its_holder_left() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path().to_path_buf();

    let holder = flight_at(&dir, "rustc", "abc123").unwrap();
    holder.leave("previous prediction");
    let blocked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiter_blocked = blocked.clone();
    let waiter = std::thread::spawn(move || {
        flight_at_inner(
            &dir,
            "rustc",
            "abc123",
            "crate",
            FlightWait::default(),
            || {
                waiter_blocked.store(true, Ordering::Release);
            },
            |_| {},
        )
        .unwrap()
    });
    wait_until(
        "the second flight to find the first flight's lock held",
        || blocked.load(Ordering::Acquire),
    );
    holder.leave("freshly published");
    drop(holder);

    let waiter = waiter.join().unwrap();
    assert!(waiter.waited(), "the second flight blocked on the first");
    assert_eq!(waiter.inherited(), Some("freshly published"));
    assert!(waiter.published_while_waiting());
}

#[test]
fn a_record_that_does_not_describe_this_flight_is_not_inherited() {
    let directory = tempfile::tempdir().unwrap();

    let holder = flight_at(directory.path(), "rustc", "abc123").unwrap();
    holder.leave("a rustc prediction");
    drop(holder);

    // Same file name could never collide across these, but the record itself
    // must also say what it is: a version bump or a corrupt write reads as
    // nothing rather than as a prediction.
    let other = flight_at(directory.path(), "cc", "abc123").unwrap();
    assert_eq!(other.inherited(), None);
    drop(other);

    let path = directory
        .path()
        .join(INFLIGHT_DIR)
        .join("rustc-abc123.prediction");
    std::fs::write(&path, b"not json").unwrap();
    let corrupt = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert_eq!(corrupt.inherited(), None, "garbage reads as nothing");
}

#[test]
fn the_sweep_keeps_fresh_and_held_flights_and_drops_the_rest() {
    let cache = tempfile::tempdir().unwrap();
    let scheduler = cache.path().join(SCHEDULER_DIR);
    let inflight = scheduler.join(INFLIGHT_DIR);

    let old = flight_at(&scheduler, "rustc", "old").unwrap();
    old.leave("stale");
    drop(old);
    let fresh = flight_at(&scheduler, "rustc", "fresh").unwrap();
    fresh.leave("current");
    drop(fresh);
    let held = flight_at(&scheduler, "rustc", "held").unwrap();

    let backdate = |name: &str| {
        let ancient = std::time::SystemTime::now() - FLIGHT_MAX_AGE - Duration::from_secs(60);
        for path in [
            inflight.join(name),
            inflight.join(format!("{name}.prediction")),
            inflight.join(format!("{name}.attempt")),
            inflight.join(format!("{name}.owner")),
        ] {
            if path.exists() {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(ancient)
                    .unwrap();
            }
        }
    };
    backdate("rustc-old");
    backdate("rustc-held");

    prune_flights(cache.path());

    assert!(!inflight.join("rustc-old").exists(), "stale flights go");
    assert!(!inflight.join("rustc-old.prediction").exists());
    assert!(!inflight.join("rustc-old.attempt").exists());
    assert!(!inflight.join("rustc-old.owner").exists());
    assert!(inflight.join("rustc-fresh").exists(), "fresh flights stay");
    assert!(inflight.join("rustc-fresh.prediction").exists());
    assert!(inflight.join("rustc-fresh.owner").exists());
    assert!(inflight.join("rustc-held.owner").exists());
    assert!(
        inflight.join("rustc-held").exists(),
        "a lock that cannot be taken is a live compilation, whatever its age"
    );
    drop(held);
}

#[test]
fn an_oversized_payload_is_not_left_behind() {
    let directory = tempfile::tempdir().unwrap();

    let holder = flight_at(directory.path(), "rustc", "abc123").unwrap();
    holder.leave(&"x".repeat(MAX_FLIGHT_PAYLOAD + 1));
    drop(holder);

    let next = flight_at(directory.path(), "rustc", "abc123").unwrap();
    assert_eq!(next.inherited(), None);
}

#[test]
fn session_environment_states_off_explicitly() {
    let config = crate::config::Config::for_test(Path::new("/cache"));
    assert_eq!(
        session_environment_with_jobs(&config, None),
        vec![(SCHED_DIR_ENV.to_string(), String::new())]
    );

    let mut config = crate::config::Config::for_test(Path::new("/cache"));
    config.scheduler.enabled = true;
    config.scheduler.cpus = 8;
    config.scheduler.reserve_cpus = 2;
    config.scheduler.memory_bytes = Some(8000);
    let environment = session_environment_with_jobs(&config, None);
    let value = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    };
    assert_eq!(
        value(SCHED_DIR_ENV),
        Path::new("/cache").join("scheduler").to_str().unwrap()
    );
    // One share is the local memory ceiling over the local CPUs, both after
    // the reserve; the pool itself keeps the configured size.
    let local = 6.min(local_cpus(2));
    assert_eq!(value(SCHED_SLOTS_ENV), "6");
    assert_eq!(value(SCHED_SLOT_BYTES_ENV), (8000 / local).to_string());
    assert_eq!(value(SCHED_MEMORY_DEFAULT_ENV), "0");
    assert_eq!(value(SCHED_PRIORITY_ENV), "normal");
    assert!(!value(SCHED_BUILD_ID_ENV).is_empty());
    assert_eq!(value(SCHED_BUILD_SLOTS_ENV), local.to_string());

    let environment = session_environment_with_jobs(&config, Some(3));
    let value = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    };
    assert_eq!(value(SCHED_SLOTS_ENV), "6", "the machine pool stays global");
    assert_eq!(value(SCHED_SLOT_BYTES_ENV), (8000 / local).to_string());
    assert_eq!(value(SCHED_BUILD_SLOTS_ENV), 3.min(local).to_string());
}

#[test]
fn pressure_blocks_unknown_demands_but_keeps_idle_progress() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, 100);
    pool.pressure = true;
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    };
    let first = pool.try_admit(1, None).unwrap().unwrap();
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // Even a demand with no history, or an expired prediction gate, waits.
    CLOCK.store(2_000, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    let mut state = AdmissionState::new(0);
    state.feedback_due = true;
    let request = Resources {
        cpu: 1,
        memory_bytes: 100,
    };
    let mut wait_message = |pool: &Pool| {
        assert!(
            pool.try_admit_state(request, 1, None, &mut state, None)
                .unwrap()
                .is_none()
        );
        state
            .feedback
            .as_ref()
            .unwrap()
            .message("normal", state.last_gate)
    };
    let message = wait_message(&pool);
    assert!(
        message.contains("waiting for memory pressure to ease"),
        "{message}"
    );
    assert!(
        message.contains("100 B of 400 B pool memory; 0 B available at last sample"),
        "{message}"
    );
    // The first healthy sample starts recovery but does not admit work yet.
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(50),
        ..Default::default()
    };
    CLOCK.store(2_500, Ordering::SeqCst);
    let message = wait_message(&pool);
    assert!(
        message.contains("waiting for memory pressure recovery"),
        "{message}"
    );
    assert!(
        message.contains("50 B available at last sample"),
        "{message}"
    );
    drop(first);
    let first = pool.try_admit(1, None).unwrap().unwrap();
    pool.pressure = false;
    let second = pool.try_admit(1, None).unwrap().unwrap();
    drop((first, second));
}

#[test]
fn recovery_spaces_admissions_and_probe_failure_fails_open() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 8, 100);
    pool.pressure = true;
    pool.clock = || CLOCK.load(Ordering::SeqCst);
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    };
    let first = pool.try_admit(1, None).unwrap().unwrap();
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    pool.pressure_probe = || crate::pressure::Reading {
        total: Some(100),
        available: Some(50),
        ..Default::default()
    };
    for now in (2_000..7_000).step_by(500) {
        CLOCK.store(now, Ordering::SeqCst);
        assert!(pool.try_admit(1, None).unwrap().is_none());
    }
    CLOCK.store(7_000, Ordering::SeqCst);
    let second = pool.try_admit(1, None).unwrap().unwrap();
    assert!(pool.try_admit(1, None).unwrap().is_none());
    CLOCK.store(7_500, Ordering::SeqCst);
    let third = pool.try_admit(1, None).unwrap().unwrap();
    pool.pressure_probe = Default::default;
    CLOCK.store(8_000, Ordering::SeqCst);
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop((first, second, third));
}

#[test]
fn containers_sharing_a_pool_are_gated_by_their_own_pressure() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    fn container(counter: u64) -> crate::pressure::Reading {
        crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            // The same pathname names a different cgroup in each container.
            stalls: [("/sys/fs/cgroup/memory.pressure".into(), counter)].into(),
            ..Default::default()
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let container_pool = |domain, probe| {
        let mut pool = pool_at(directory.path(), 64, 100);
        pool.pressure = true;
        pool.pressure_domain = domain;
        pool.pressure_probe = probe;
        pool.clock = || CLOCK.load(Ordering::SeqCst);
        pool
    };
    // Three idle containers whose stall counters never move, as in the
    // reported build, plus one that is genuinely short of memory.
    let idle = [
        container_pool("one", || container(21_764_622)),
        container_pool("two", || container(200_000_000)),
        container_pool("three", || container(393_795_795)),
    ];
    let short = container_pool("short", || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    });
    let held = short
        .try_admit(1, None)
        .unwrap()
        .expect("an idle pool admits");
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(short.try_admit(1, None).unwrap().is_none());
    for (step, now) in (2_000..60_000).step_by(500).enumerate() {
        CLOCK.store(now, Ordering::SeqCst);
        let permit = idle[step % 3].try_admit(1, None).unwrap();
        assert!(
            permit.is_some(),
            "another container's pressure gated this one"
        );
        assert!(short.try_admit(1, None).unwrap().is_none());
    }
    drop(held);
}

/// A pool in its own container, sitting in `cgroups`, whose pressure lives in
/// `domain` and is read by `probe`.
fn container_pool(
    directory: &Path,
    domain: &'static str,
    cgroups: &'static [String],
    probe: fn() -> crate::pressure::Reading,
    clock: fn() -> u64,
) -> Pool {
    let mut pool = pool_at(directory, 64, 100);
    pool.pressure = true;
    pool.pressure_domain = domain;
    pool.memory_cgroups = cgroups;
    pool.pressure_probe = probe;
    pool.clock = clock;
    pool
}

fn cgroups(ids: &[&str]) -> &'static [String] {
    Box::leak(ids.iter().map(|id| id.to_string()).collect())
}

/// Latch `pool`'s pressure without admitting anything.
fn latch_pressure(pool: &Pool, start: u64) {
    let state = crate::pressure::domain_state(&pool.dir, pool.pressure_domain);
    for now in [start, start + 500] {
        let state = crate::pressure::sample(&state, now, pool.pressure_probe).unwrap();
        assert!(state.pressured || now == start);
    }
}

#[test]
fn a_container_short_of_its_own_memory_waits_only_for_its_own_compilations() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let clock = || CLOCK.load(Ordering::SeqCst);
    let directory = tempfile::tempdir().unwrap();
    let other = container_pool(
        directory.path(),
        "other",
        cgroups(&["0:1", "0:20"]),
        || crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            ..Default::default()
        },
        clock,
    );
    // At its own limit: the container's cgroup, not the host, is short.
    let short = container_pool(
        directory.path(),
        "short",
        cgroups(&["0:1", "0:30"]),
        || cgroup_short("0:30"),
        clock,
    );
    let elsewhere = other.try_admit(1, None).unwrap().expect("healthy");
    latch_pressure(&short, 1_000);
    CLOCK.store(1_500, Ordering::SeqCst);
    // Another container's compilation returns nothing to this one, so it
    // does not hold this container's admissions closed.
    let first = short.try_admit(1, None).unwrap();
    assert!(first.is_some(), "another container's work gated this one");
    // Its own compilation does: this container runs one at a time.
    for now in [2_000, 2_500] {
        CLOCK.store(now, Ordering::SeqCst);
        assert!(short.try_admit(1, None).unwrap().is_none());
    }
    drop(first);
    CLOCK.store(3_000, Ordering::SeqCst);
    let second = short.try_admit(1, None).unwrap();
    assert!(second.is_some(), "a finished compilation lets the next run");
    drop((second, elsewhere));
}

#[test]
fn a_lease_follows_its_compiler_into_a_supervised_cgroup() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 100);
    pool.memory_cgroups = cgroups(&["0:1"]);
    let earlier = pool.try_admit(1, None).unwrap().unwrap();
    let compiler = pool.try_admit(1, None).unwrap().unwrap();
    pool.relocate_lease(Some("0:9"));
    let read = |permit: &Permit| {
        serde_json::from_slice::<Lease>(&std::fs::read(&permit.path).unwrap())
            .unwrap()
            .cgroups
    };
    // Only the lease for the compiler just launched moves.
    assert_eq!(read(&compiler), Some(vec!["0:9".to_string()]));
    assert_eq!(read(&earlier), Some(vec!["0:1".to_string()]));
    // A finished supervised compiler puts the lease back for a retry.
    pool.relocate_lease(None);
    assert_eq!(read(&compiler), Some(vec!["0:1".to_string()]));
    drop((earlier, compiler));
}

#[test]
fn a_host_short_of_memory_or_an_unplaced_lease_still_gates_every_container() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK: AtomicU64 = AtomicU64::new(1_000);
    let clock = || CLOCK.load(Ordering::SeqCst);
    let healthy = || crate::pressure::Reading {
        total: Some(100),
        available: Some(50),
        ..Default::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let other = container_pool(
        directory.path(),
        "other",
        cgroups(&["0:20"]),
        healthy,
        clock,
    );
    // The host's own figure is the smaller one, so every compilation on the
    // machine holds memory this container is short of.
    let host_short = container_pool(
        directory.path(),
        "host-short",
        cgroups(&["0:30"]),
        || crate::pressure::Reading {
            total: Some(100),
            available: Some(0),
            ..Default::default()
        },
        clock,
    );
    let elsewhere = other.try_admit(1, None).unwrap().expect("healthy");
    latch_pressure(&host_short, 1_000);
    CLOCK.store(1_500, Ordering::SeqCst);
    assert!(host_short.try_admit(1, None).unwrap().is_none());
    drop(elsewhere);

    // A lease that does not say where it sits, as older wrappers write, may
    // be inside the cgroup that is short.
    let unplaced = container_pool(directory.path(), "unplaced", &[], healthy, clock);
    let unplaced = unplaced.try_admit(1, None).unwrap().expect("healthy");
    let short = container_pool(
        directory.path(),
        "short",
        cgroups(&["0:40"]),
        || cgroup_short("0:40"),
        clock,
    );
    latch_pressure(&short, 1_000);
    assert!(short.try_admit(1, None).unwrap().is_none());
    drop(unplaced);
    assert!(short.try_admit(1, None).unwrap().is_some());
}

#[test]
fn the_available_memory_gate_waits_only_for_compilations_holding_the_short_memory() {
    let directory = tempfile::tempdir().unwrap();
    let mut other = pool_at(directory.path(), 64, 100);
    other.memory_cgroups = cgroups(&["0:20"]);
    let elsewhere = other.try_admit(1, None).unwrap().unwrap();
    let mut short = pool_at(directory.path(), 64, 100);
    short.memory_cgroups = cgroups(&["0:30"]);
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![
                crate::util::Limit {
                    cgroup: None,
                    bytes: 1_000,
                },
                crate::util::Limit {
                    cgroup: Some("0:30".into()),
                    bytes: 0,
                },
            ],
        })
    };
    let first = short.try_admit(1, Some(100)).unwrap();
    assert!(first.is_some(), "another container's work gated this one");
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    // A sibling under a parent cgroup that is also too small counts.
    drop(first);
    let mut sibling = pool_at(directory.path(), 64, 100);
    sibling.memory_cgroups = cgroups(&["0:31", "0:10"]);
    let beside = sibling.try_admit(1, None).unwrap().unwrap();
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![
                crate::util::Limit {
                    cgroup: Some("0:30".into()),
                    bytes: 0,
                },
                crate::util::Limit {
                    cgroup: Some("0:10".into()),
                    bytes: 50,
                },
            ],
        })
    };
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(beside);
    // Short on the host's figure, the other container's work counts too.
    short.available_memory = || Some(crate::util::Available::host(0));
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(elsewhere);
}

#[test]
fn an_incompletely_identified_lease_gates_available_memory_in_every_container() {
    let directory = tempfile::tempdir().unwrap();
    let mut unidentified = pool_at(directory.path(), 64, 100);
    // Failed cgroup metadata collection produces no IDs, never a partial list.
    unidentified.memory_cgroups = &[];
    let compiler = unidentified.try_admit(1, None).unwrap().unwrap();
    let lease: Lease = serde_json::from_slice(&std::fs::read(&compiler.path).unwrap()).unwrap();
    assert!(lease.cgroups.is_none());

    let mut short = pool_at(directory.path(), 64, 100);
    short.memory_cgroups = cgroups(&["0:30"]);
    short.available_memory = || {
        Some(crate::util::Available {
            bytes: 0,
            limits: vec![crate::util::Limit {
                cgroup: Some("0:30".into()),
                bytes: 0,
            }],
        })
    };
    assert!(short.try_admit(1, Some(100)).unwrap().is_none());
    drop(compiler);
    assert!(short.try_admit(1, Some(100)).unwrap().is_some());
}

#[test]
fn an_oversized_idle_grant_spaces_the_next_pools_admission() {
    let directory = tempfile::tempdir().unwrap();
    let mut low = pool_at(directory.path(), 4, 100);
    low.pressure = true;
    low.priority = SchedulerPriority::Low;
    low.clock = || 7_000;
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
    // Establish a recovered state without granting a compilation in the ramp.
    let state = crate::pressure::domain_state(directory.path(), low.pressure_domain);
    crate::pressure::sample(&state, 1_000, || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    })
    .unwrap();
    crate::pressure::sample(&state, 1_500, || crate::pressure::Reading {
        total: Some(100),
        available: Some(0),
        ..Default::default()
    })
    .unwrap();
    for now in (2_000..=7_000).step_by(500) {
        crate::pressure::sample(&state, now, || crate::pressure::Reading {
            total: Some(100),
            available: Some(50),
            ..Default::default()
        })
        .unwrap();
    }
    let first = low.try_admit(4, None).unwrap().unwrap();
    let mut wider = pool_at(directory.path(), 8, 100);
    wider.pressure = true;
    wider.clock = || 7_000;
    assert!(wider.try_admit(1, None).unwrap().is_none());
    drop(first);
}

#[test]
fn frozen_work_has_admission_priority_until_its_heartbeat_expires() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 100);
    pool.pressure = true;
    pool.pressure_probe = Default::default;
    pool.clock = || 1_000;
    let first = pool.try_admit(1, None).unwrap().unwrap();
    let pending = directory.path().join("suspended");
    std::fs::create_dir(&pending).unwrap();
    std::fs::write(pending.join("generation"), "1000").unwrap();
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // A dead supervisor cannot hold admissions closed indefinitely.
    pool.clock = || 4_000;
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(first);
}

#[test]
fn link_profile_separates_release_from_dev_links() {
    let args = |flags: &[&str]| -> Vec<std::ffi::OsString> {
        flags.iter().map(std::ffi::OsString::from).collect()
    };
    let release = args(&["-C", "opt-level=3", "-C", "lto", "-C", "codegen-units=1"]);
    let dev = args(&["-C", "debuginfo=0", "-C", "opt-level=0"]);
    let release_demand = Demand::new("fallow", true).with_link_profile(&release);
    let dev_demand = Demand::new("fallow", true).with_link_profile(&dev);
    assert_ne!(
        ledger_key(&release_demand.name, true),
        ledger_key(&dev_demand.name, true)
    );

    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1024);
    pool.record_peak(&ledger_key(&release_demand.name, true), 10_000_000, true)
        .unwrap();
    let (_, predicted) = pool.plan(&dev_demand);
    assert_ne!(
        predicted,
        Some(10_000_000),
        "a release peak must not charge a dev link"
    );
    let (_, predicted) = pool.plan(&release_demand);
    // Before link calibration, the window peak is the warmup cap.
    assert_eq!(predicted, Some(10_000_000));

    // Spelled `-Clto=fat` or as separate arguments, the profile is the same;
    // non-links are untouched.
    assert_eq!(
        link_profile(&args(&["-Clto=fat", "-Copt-level=3", "-Ccodegen-units=1"])),
        link_profile(&release)
    );
    assert_eq!(
        Demand::new("lib", false).with_link_profile(&release).name,
        "lib"
    );
}

#[test]
fn link_profile_reads_every_spelling_and_keeps_windows_apart() {
    let args = |flags: &[&str]| -> Vec<std::ffi::OsString> {
        flags.iter().map(std::ffi::OsString::from).collect()
    };
    assert_eq!(
        link_profile(&args(&["-O"])),
        link_profile(&args(&["-C", "opt-level=3"]))
    );
    assert_eq!(
        link_profile(&args(&["--codegen=lto", "--codegen", "codegen-units=1"])),
        link_profile(&args(&["-Clto", "-Ccodegen-units=1"]))
    );
    assert_ne!(
        link_profile(&args(&[])),
        link_profile(&args(&["-C", "lto=off"])),
        "an absent lto setting is not an explicit off"
    );

    // Three release links must not make a never-measured dev link
    // inherit a release-sized prediction.
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1024);
    let release = Demand::new("bin", true).with_link_profile(&args(&["-Clto", "-Copt-level=3"]));
    for _ in 0..3 {
        pool.record_link_peak(
            &ledger_key(&release.name, true),
            1_000_000,
            true,
            release.profile.as_deref(),
        )
        .unwrap();
    }
    let dev = Demand::new("bin", true).with_link_profile(&args(&["-Copt-level=0"]));
    let (_, predicted) = pool.plan(&dev);
    assert_eq!(predicted, Some(LINK_WEIGHT * 1024));
    let (_, predicted) = pool.plan(&release);
    assert!(predicted.unwrap() >= 1_000_000);
}

#[test]
fn nextest_history_only_raises_measurements() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "project/package::integration";
    pool.record_test_history(binary, "test_a", Some(20), Some(2))
        .unwrap();
    pool.record_test_history(binary, "test_a", Some(10), Some(1))
        .unwrap();
    let path = test_history_path(&directory.path().join(TEST_HISTORY_DIR), binary);
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        TEST_HISTORY_HEADER_LEN + TEST_HISTORY_RECORD_LEN
    );

    pool.record_test_history(binary, "test_a", Some(25), Some(3))
        .unwrap();
    let records = read_test_history_records(&path, binary);
    assert_eq!(
        records
            .iter()
            .find(|record| record.hash == test_history_hash("test_a"))
            .map(|record| record.measurement),
        Some(TestMeasurement {
            peak: Some(25),
            cores: Some(3),
        })
    );
}

#[test]
fn nextest_history_binary_search_finds_first_last_and_missing_records() {
    let directory = tempfile::tempdir().unwrap();
    for count in [1, 2, 512] {
        let binary = format!("project/package-{count}");
        let names: Vec<_> = (0..count).map(|index| format!("test_{index}")).collect();
        let mut records = BTreeMap::new();
        for (index, name) in names.iter().enumerate() {
            records.insert(
                test_history_hash(name),
                TestMeasurement {
                    peak: Some(index as u64 + 10),
                    cores: Some(index as u64 % 8 + 1),
                },
            );
        }
        assert_eq!(records.len(), count);
        let path = test_history_path(directory.path(), &binary);
        std::fs::write(&path, encode_history_map(&binary, &records)).unwrap();

        let mut ordered: Vec<_> = names
            .iter()
            .map(|name| (test_history_hash(name), name.as_str()))
            .collect();
        ordered.sort_unstable_by_key(|(hash, _)| *hash);
        for (_, name) in [ordered[0], ordered[count - 1]] {
            let lookup = lookup_test_history(&path, &binary, name);
            assert_eq!(lookup.test, Some(records[&test_history_hash(name)]));
            assert_eq!(lookup.header.count, count as u64);
        }
        let missing = "not-in-this-file";
        assert!(!records.contains_key(&test_history_hash(missing)));
        assert_eq!(
            lookup_test_history(&path, &binary, missing).test,
            None,
            "missing hash in {count}-record file"
        );
    }
}

#[test]
fn nextest_plan_uses_header_maxima_for_a_new_test() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "project/bin";
    pool.record_test_history(binary, "heavy", Some(450), Some(3))
        .unwrap();
    pool.record_test_history(binary, "small", Some(100), Some(1))
        .unwrap();

    let new_test = Demand::nextest(binary, "new");
    assert_eq!(pool.plan(&new_test), (5, Some(450)));
    assert_eq!(
        new_test.per_test.as_ref().unwrap().known.get(),
        Some(TestMeasurement::default()),
        "a missing test keeps its own measurement unknown"
    );
}

#[test]
fn nextest_history_rejects_bad_headers_and_ignores_partial_tail() {
    let directory = tempfile::tempdir().unwrap();
    let binary = "binary-a";
    let path = test_history_path(directory.path(), binary);
    let records = BTreeMap::from([
        (
            test_history_hash("first"),
            TestMeasurement {
                peak: Some(12),
                cores: Some(2),
            },
        ),
        (
            test_history_hash("last"),
            TestMeasurement {
                peak: Some(42),
                cores: Some(4),
            },
        ),
    ]);
    let bytes = encode_history_map(binary, &records);

    std::fs::write(&path, []).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);
    std::fs::write(&path, &bytes[..17]).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);

    let mut bad_magic = bytes.clone();
    bad_magic[0] ^= 1;
    std::fs::write(&path, bad_magic).unwrap();
    assert_eq!(lookup_test_history(&path, binary, "first").header.count, 0);

    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        lookup_test_history(&path, "binary-b", "first").header.count,
        0
    );

    let mut partial_tail = bytes;
    partial_tail.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7]);
    std::fs::write(&path, partial_tail).unwrap();
    let lookup = lookup_test_history(&path, binary, "last");
    assert_eq!(lookup.header.count, 2);
    assert_eq!(lookup.test, Some(records[&test_history_hash("last")]));
    assert_eq!(read_test_history_records(&path, binary).len(), 2);

    let pool = pool_at(directory.path(), 8, 100);
    let collision_path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), binary);
    std::fs::create_dir_all(collision_path.parent().unwrap()).unwrap();
    std::fs::write(&collision_path, encode_history_map("binary-b", &records)).unwrap();
    pool.record_test_history(binary, "replacement", Some(7), None)
        .unwrap();
    let rewritten = read_test_history_records(&collision_path, binary);
    assert_eq!(rewritten.len(), 1);
    assert_eq!(rewritten[0].hash, test_history_hash("replacement"));
    assert_eq!(
        read_test_history_header(&File::open(collision_path).unwrap(), binary)
            .unwrap()
            .maximum
            .peak,
        Some(7)
    );
}

#[test]
fn nextest_history_cap_drops_the_smallest_peak_first() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let binary = "binary-with-many-tests";
    let path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), binary);
    let records: BTreeMap<_, _> = (1..=MAX_TEST_HISTORY_ENTRIES as u64 + 1)
        .map(|hash| {
            (
                hash,
                TestMeasurement {
                    peak: Some(hash),
                    cores: Some(1),
                },
            )
        })
        .collect();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, encode_history_map(binary, &records)).unwrap();

    let new_test = "new-test";
    let new_hash = test_history_hash(new_test);
    assert!(!records.contains_key(&new_hash));
    pool.record_test_history(
        binary,
        new_test,
        Some(MAX_TEST_HISTORY_ENTRIES as u64 + 10),
        None,
    )
    .unwrap();
    let capped = read_test_history_records(&path, binary);
    assert_eq!(capped.len(), MAX_TEST_HISTORY_ENTRIES);
    assert!(
        !capped.iter().any(|record| record.hash == 1),
        "the smallest peak should be dropped"
    );
    assert!(capped.iter().any(|record| record.hash == new_hash));
    assert_eq!(
        std::fs::metadata(path).unwrap().len(),
        TEST_HISTORY_HEADER_LEN + TEST_HISTORY_RECORD_LEN * MAX_TEST_HISTORY_ENTRIES as u64
    );
}

#[test]
fn nextest_history_cap_breaks_equal_peak_ties_by_cores() {
    let mut records = vec![
        TestHistoryRecord {
            hash: 1,
            measurement: TestMeasurement {
                peak: Some(10),
                cores: Some(1),
            },
        },
        TestHistoryRecord {
            hash: 2,
            measurement: TestMeasurement {
                peak: Some(10),
                cores: Some(2),
            },
        },
        TestHistoryRecord {
            hash: 3,
            measurement: TestMeasurement {
                peak: Some(20),
                cores: Some(1),
            },
        },
    ];
    assert!(enforce_test_history_cap(&mut records, 2));
    assert!(!records.iter().any(|record| record.hash == 1));
    assert!(records.iter().any(|record| record.hash == 2));
    assert!(records.iter().any(|record| record.hash == 3));
}

#[test]
fn nextest_plan_uses_test_then_sibling_history_and_cold_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 100);
    let measured = Demand::nextest("project/bin", "known");
    pool.record_test_history("project/bin", "known", Some(350), Some(3))
        .unwrap();
    assert_eq!(pool.plan(&measured), (4, Some(350)));

    let sibling = Demand::nextest("project/bin", "new");
    assert_eq!(pool.plan(&sibling), (4, Some(350)));

    let cold = Demand::nextest("project/cold", "first");
    assert_eq!(pool.plan(&cold), (2, Some(200)));
    let no_memory = pool_at(directory.path(), 8, 0);
    assert_eq!(no_memory.plan(&cold), (1, None));
}

#[test]
fn nextest_plan_clamps_to_capacity_and_ignores_suite_ledger_history() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    let nextest = Demand::nextest("project/bin", "case");
    assert_eq!(pool.plan(&nextest), (2, Some(200)));

    pool.record_test_history("project/bin", "case", Some(900), Some(12))
        .unwrap();
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
    assert!(read_ledger(&pool.ledger_path()).cpus.is_empty());
    assert_eq!(pool.plan(&nextest), (4, Some(900)));

    pool.record_peak(&nextest.name, 9_000, false).unwrap();
    pool.record_cpu(&nextest.name, 9).unwrap();
    assert_eq!(pool.plan(&nextest), (4, Some(900)));

    let suite = Demand::test("project/bin", None);
    pool.record_peak(&suite.name, 100, false).unwrap();
    pool.record_cpu(&suite.name, 3).unwrap();
    assert_eq!(pool.plan(&suite), (3, Some(100)));
    let history = read_test_history_records(
        &test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "project/bin"),
        "project/bin",
    );
    assert_eq!(history.len(), 1);
    assert!(
        history
            .iter()
            .any(|record| record.hash == test_history_hash("case"))
    );
}

#[test]
fn nextest_plan_clamps_heavy_measurements_to_pool_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "heavy", Some(900), Some(12))
        .unwrap();
    assert_eq!(pool.plan(&Demand::nextest("bin", "heavy")), (4, Some(900)));
}

/// Set a file's modification time. Opened for writing, because Windows
/// refuses to change the times of a file opened read-only.
fn backdate(path: &Path, time: std::time::SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(time))
        .unwrap();
}

#[test]
fn nextest_history_pruning_removes_old_regular_files() {
    use std::time::{Duration, SystemTime};

    let directory = tempfile::tempdir().unwrap();
    let scheduler = directory.path().join(SCHEDULER_DIR);
    let history_dir = scheduler.join(TEST_HISTORY_DIR);
    std::fs::create_dir_all(&history_dir).unwrap();
    let stale = history_dir.join("stale.hist");
    let legacy = history_dir.join("legacy.jsonl");
    let recent = history_dir.join("recent.hist");
    std::fs::write(&stale, b"old\n").unwrap();
    std::fs::write(&legacy, b"old\n").unwrap();
    std::fs::write(&recent, b"new\n").unwrap();
    let old = SystemTime::now() - FLIGHT_MAX_AGE - Duration::from_secs(1);
    backdate(&stale, old);
    backdate(&legacy, old);

    // A writer holding the history lock keeps even stale history for now.
    let mut held = fslock::LockFile::open(&scheduler.join(TEST_HISTORY_LOCK)).unwrap();
    held.lock().unwrap();
    prune_test_history(directory.path());
    assert!(stale.exists());
    assert!(legacy.exists());
    drop(held);

    prune_test_history(directory.path());
    assert!(!stale.exists());
    assert!(!legacy.exists());
    assert!(recent.exists());
    // The lock is shared by every writer and is never removed.
    assert!(scheduler.join(TEST_HISTORY_LOCK).exists());
}

#[test]
fn planning_keeps_history_a_stable_suite_still_uses_from_looking_unused() {
    use std::time::{Duration, SystemTime};

    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "case", Some(50), Some(1))
        .unwrap();
    let path = test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "bin");
    let age = |path: &Path| {
        std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap_or_default()
    };
    let old = SystemTime::now() - FLIGHT_MAX_AGE + Duration::from_secs(60);
    backdate(&path, old);

    pool.plan(&Demand::nextest("bin", "case"));
    assert!(age(&path) < TEST_HISTORY_REFRESH);
    prune_test_history(directory.path());
    assert!(path.exists());
}

#[test]
fn a_test_that_raises_nothing_records_without_the_history_lock() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 100);
    pool.record_test_history("bin", "case", Some(50), Some(2))
        .unwrap();
    let demand = Demand::nextest("bin", "case");
    pool.plan(&demand);
    let identity = demand.per_test.as_ref().unwrap();

    // Held elsewhere for the whole call: a recording that needed it would
    // block here instead of returning.
    let mut held = fslock::LockFile::open(&pool.dir.join(TEST_HISTORY_LOCK)).unwrap();
    held.lock().unwrap();
    pool.record_test_measurement(identity, Some(40), Some(2))
        .unwrap();
    pool.record_test_measurement(identity, None, None).unwrap();
    drop(held);

    pool.record_test_measurement(identity, Some(80), None)
        .unwrap();
    let history = read_test_history_records(
        &test_history_path(&pool.dir.join(TEST_HISTORY_DIR), "bin"),
        "bin",
    );
    assert_eq!(
        history
            .iter()
            .find(|record| record.hash == test_history_hash("case"))
            .map(|record| record.measurement),
        Some(TestMeasurement {
            peak: Some(80),
            cores: Some(2)
        })
    );
}

// Regression: S40's eight-permit analysis compile waited over an hour while
// newer small compiles repeatedly refilled the shared pool.
#[test]
fn a_heavy_waiter_drains_the_pool_before_new_small_compilations() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);
    let first = pool.try_admit(2, None).unwrap().unwrap();
    let second = pool.try_admit(1, None).unwrap().unwrap();
    let mut heavy = None;
    assert!(
        pool.try_admit_queued(4, None, &mut heavy)
            .unwrap()
            .is_none()
    );
    for _ in 0..10 {
        assert!(pool.try_admit(1, None).unwrap().is_none());
    }
    drop(first);
    assert!(pool.try_admit(1, None).unwrap().is_none());
    assert!(
        pool.try_admit_queued(4, None, &mut heavy)
            .unwrap()
            .is_none()
    );
    drop(second);
    let admitted = pool.try_admit_queued(4, None, &mut heavy).unwrap().unwrap();
    assert!(heavy.is_none());
    drop(admitted);
    assert!(pool.try_admit(1, None).unwrap().is_some());
}

#[test]
fn cancelled_and_crashed_waiters_release_their_queue_positions() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 4, 0);
    let held = pool.try_admit(3, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    // The only live lease returns three permits; the head needs two, so
    // using the remaining one cannot delay it.
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(queued.take());
    assert!(
        scan_waiters(&directory.path().join(WAITERS_DIR))
            .unwrap()
            .is_empty()
    );
    assert!(pool.try_admit(1, None).unwrap().is_some());
    // A full-pool waiter has zero slack, preserving the crash-recovery
    // assertion that removing its queue position lets a small request pass.
    assert!(
        pool.try_admit_queued(4, None, &mut queued)
            .unwrap()
            .is_none()
    );
    assert!(pool.try_admit(1, None).unwrap().is_none());
    // Leave the file behind with its lock released, as after process death.
    let mut crashed = queued.take().unwrap();
    drop(crashed._guard.lock.take());
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(held);
}

#[test]
fn container_limits_cover_separate_builds_without_blocking_other_containers() {
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.pressure_domain = "container-a";
    a.domain_capacity = 3;
    a.build = Some(("build-a1".into(), 8));
    let mut a2 = pool_at(directory.path(), 8, 0);
    a2.pressure_domain = "container-a";
    a2.domain_capacity = 3;
    a2.build = Some(("build-a2".into(), 8));
    let mut b = pool_at(directory.path(), 8, 0);
    b.pressure_domain = "container-b";
    b.domain_capacity = 3;
    let held = a.try_admit(2, None).unwrap().unwrap();
    let mut queued = None;
    assert!(a2.try_admit_queued(3, None, &mut queued).unwrap().is_none());
    // Do not refill a's last slot; let its oldest request run. b can progress.
    assert!(a.try_admit(1, None).unwrap().is_none());
    let other = b.try_admit(3, None).unwrap().unwrap();
    assert!(b.try_admit(1, None).unwrap().is_none());
    drop(held);
    assert!(a2.try_admit_queued(3, None, &mut queued).unwrap().is_some());
    drop(other);
}

#[test]
fn a_build_ceiling_does_not_reserve_the_host_for_that_build() {
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.build = Some(("a".into(), 3));
    let b = pool_at(directory.path(), 8, 0);
    let held = a.try_admit(2, None).unwrap().unwrap();
    let mut queued = None;
    assert!(a.try_admit_queued(3, None, &mut queued).unwrap().is_none());
    assert!(a.try_admit(1, None).unwrap().is_none());
    assert!(b.try_admit(3, None).unwrap().is_some());
    drop(held);
    assert!(a.try_admit_queued(3, None, &mut queued).unwrap().is_some());
}

#[test]
fn an_available_memory_gate_releases_the_waiters_place() {
    let directory = tempfile::tempdir().unwrap();
    let mut pool = pool_at(directory.path(), 4, 1024);
    let held = pool.try_admit(3, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    pool.available_memory = || Some(crate::util::Available::host(0));
    assert!(
        pool.try_admit_queued(2, Some(2048), &mut queued)
            .unwrap()
            .is_none()
    );
    assert!(queued.is_none());
    assert!(pool.try_admit(1, None).unwrap().is_some());
    drop(held);
}

#[test]
fn a_budget_change_preserves_the_memory_and_cpu_charges_of_live_leases() {
    let directory = tempfile::tempdir().unwrap();
    let old = pool_at(directory.path(), 4, 1024);
    let new = pool_at(directory.path(), 16, 4096);
    let large_unit = new.try_admit(1, None).unwrap().unwrap();
    // One new permit consumes all four old permits, not just one.
    assert!(old.try_admit(1, None).unwrap().is_none());
    drop(large_unit);
    let cores = old.try_admit(4, None).unwrap().unwrap();
    // Conversely, a four-core reservation cannot shrink to one core merely
    // because the memory budget per permit grew.
    assert!(new.try_admit(13, None).unwrap().is_none());
    drop(cores);
    assert!(new.try_admit(13, None).unwrap().is_some());
}

#[test]
fn queued_domain_limits_use_the_waiters_original_byte_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut old = pool_at(directory.path(), 4, 1024);
    old.pressure_domain = "a";
    let mut new = pool_at(directory.path(), 16, 4096);
    new.pressure_domain = "a";
    let held = new.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        old.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_none()
    );
    assert!(new.try_admit(1, None).unwrap().is_none());
    // The old request is waiting for container a, not for the host pool.
    new.pressure_domain = "b";
    assert!(new.try_admit(1, None).unwrap().is_some());
    drop(held);
    assert!(
        old.try_admit_queued(2, None, &mut queued)
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_waiter_removed_after_its_lock_check_has_left_the_queue() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("released");
    assert!(read_waiter(&path).unwrap().is_none());
    std::fs::write(&path, b"{").unwrap();
    assert!(
        read_waiter(&path).is_err(),
        "a record that is present but unreadable must not be skipped"
    );
}

#[test]
fn an_unlocked_malformed_waiter_is_reclaimed_before_parsing() {
    let directory = tempfile::tempdir().unwrap();
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&waiters).unwrap();
    let path = waiters.join("abandoned");
    std::fs::write(&path, b"{").unwrap();

    assert!(scan_waiters(&waiters).unwrap().is_empty());
    assert!(!path.exists());
}

#[test]
fn a_locked_empty_waiter_has_left_the_queue() {
    let directory = tempfile::tempdir().unwrap();
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&waiters).unwrap();
    let path = waiters.join("released");
    std::fs::write(&path, b"").unwrap();
    let mut lock = fslock::LockFile::open(&path).unwrap();
    assert!(lock.try_lock().unwrap());

    assert!(scan_waiters(&waiters).unwrap().is_empty());
    assert!(path.exists(), "a locked waiter must not be reclaimed");
}

const GIB: u64 = 1 << 30;

#[test]
fn a_cpu_only_local_ceiling_ignores_memory() {
    assert_eq!(
        local_ceiling(16, 0, 4, Some(GIB)),
        Resources {
            cpu: 4,
            memory_bytes: 0
        }
    );
    assert_eq!(local_ceiling(16, 0, 32, Some(GIB)).cpu, 16);
}

#[test]
fn the_local_ceiling_limits_cpu_and_memory_independently() {
    let ceiling = local_ceiling(16, 64 * GIB, 8, Some(20 * GIB));
    assert_eq!(ceiling.cpu, 8);
    assert_eq!(ceiling.memory_bytes, 20 * GIB / 100 * 85);
    assert_eq!(local_ceiling(16, GIB, 2, Some(64 * GIB)).cpu, 2);
    assert_eq!(local_ceiling(3, GIB, 8, Some(64 * GIB)).cpu, 3);
    assert_eq!(local_ceiling(16, GIB, 8, None).memory_bytes, GIB);
}

#[test]
fn an_explicit_local_memory_budget_keeps_its_full_capacity() {
    let budget = 98_590_438_452;
    assert_eq!(
        local_ceiling(120, budget, 120, Some(105_444_319_232)).memory_bytes,
        budget
    );
}

#[test]
fn a_budget_equal_to_local_memory_keeps_its_full_capacity() {
    assert_eq!(
        local_ceiling(10, 100 * GIB, 10, Some(100 * GIB)).memory_bytes,
        100 * GIB
    );
}

#[test]
fn a_budget_above_local_memory_uses_the_85_percent_ceiling() {
    assert_eq!(
        local_ceiling(10, 100 * GIB + 1, 10, Some(100 * GIB)).memory_bytes,
        100 * GIB / 100 * 85
    );
}

#[test]
fn a_container_smaller_than_one_memory_permit_still_admits_one_compilation() {
    let budget = local_ceiling(16, 128 * GIB, 8, Some(4 * GIB));
    assert_eq!(budget.cpu, 8);
    assert!(budget.fits(
        Resources::default(),
        Resources {
            cpu: 1,
            memory_bytes: 8 * GIB
        }
    ));
    assert!(!budget.fits(
        Resources {
            cpu: 1,
            memory_bytes: 8 * GIB
        },
        Resources {
            cpu: 1,
            memory_bytes: GIB
        }
    ));
}

fn compile_demand(name: &str, arguments: &[&str]) -> Demand {
    Demand::new(name, false).with_link_profile(
        &arguments
            .iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>(),
    )
}

#[test]
fn compile_mode_keys_cover_effective_rustc_settings() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    assert_eq!(
        mode(&[]),
        "crate [compile emit=link crate-type= opt0 lto-default cgu- debug0 incremental-off]"
    );
    assert_eq!(
        mode(&["--emit=dep-info,metadata"]),
        "crate [compile emit=metadata crate-type= opt0 lto-default cgu- debug0 incremental-off]"
    );
    assert!(
        mode(&["--emit", "metadata=out,dep-info=dep"])
            .contains("compile emit=metadata crate-type=")
    );
    assert!(
        mode(&["--emit=metadata,llvm-ir"]).contains("compile emit=llvm-ir,metadata crate-type=")
    );
    assert_eq!(
        mode(&[
            "--emit=metadata",
            "--emit=link",
            "--emit",
            "metadata",
            "--test",
            "-O",
            "-Copt-level=1",
            "--codegen=opt-level=2",
            "-C",
            "opt-level=0",
            "-Clto=fat",
            "--codegen",
            "lto=off",
            "-Ccodegen-units=16",
            "-Ccodegen-units=1",
            "-g",
            "-Cdebuginfo=line-tables-only",
            "-Cincremental=first",
            "--codegen=incremental=",
            "-Zthreads=8",
            "-Z",
            "threads=2"
        ]),
        "crate [compile emit=link,metadata crate-type= test opt0 lto-off cgu1 debugline-tables-only incremental-off threads=2]"
    );
    assert!(mode(&["-C", "incremental=second"]).contains("incremental-on"));
    for args in [
        vec!["--emit=link"],
        vec!["--test"],
        vec!["-Copt-level=3"],
        vec!["-Clto"],
        vec!["-Ccodegen-units=2"],
        vec!["-g"],
        vec!["-Cincremental=dir"],
        vec!["-Zthreads=4"],
    ] {
        let baseline = if args == ["--emit=link"] {
            mode(&["--emit=metadata"])
        } else {
            mode(&[])
        };
        assert_ne!(mode(&args), baseline, "{args:?}");
    }
}

#[test]
fn compile_keys_do_not_collide_with_existing_workloads() {
    let demand = compile_demand("crate", &["--test", "--emit=metadata"]);
    let key = demand.compile_mode.unwrap();
    let link = Demand::new("crate", true).with_link_profile(&[]);
    for old in [
        ledger_key("crate", false),
        ledger_key("crate", true),
        ledger_key(&link.name, true),
        Demand::test("crate", None).name,
        Demand::test("crate", Some(2)).name,
    ] {
        assert_ne!(key, old);
    }
    assert!(link.compile_mode.is_none());
    assert!(Demand::test("crate", None).compile_mode.is_none());
}

#[test]
fn compile_modes_use_the_window_from_the_first_successful_sample() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &["--emit=metadata"]);
    pool.record_peak("heavy", 1000, false).unwrap();
    assert_eq!(pool.plan(&demand), (10, Some(1000)));
    for count in 1..=4 {
        pool.record_compile(&demand, 81, false, true).unwrap();
        // After three successes, the previous rule's mode headroom caps the
        // uncalibrated estimate at 122 bytes.
        let charge = [366_u64, 245, 122, 122][count as usize - 1];
        let expected = (charge.div_ceil(100), Some(charge));
        assert_eq!(pool.plan(&demand), expected);
        let ledger = read_ledger(&pool.ledger_path());
        assert_eq!(
            ledger.compile_samples[demand.compile_mode.as_ref().unwrap()],
            count.min(3)
        );
        assert_eq!(ledger.crates["heavy"], 1000);
    }
}

#[test]
fn compile_window_ignores_legacy_caps_and_handles_a_missing_bare_peak() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    for _ in 0..3 {
        pool.record_compile(&demand, 401, false, true).unwrap();
    }
    // The bare crate entry keeps this window at its measured 401-byte peak.
    assert_eq!(pool.plan(&demand), (5, Some(401)));
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.crates.remove("heavy");
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    // Without the bare entry, the previous mode rule supplies 602 bytes.
    assert_eq!(pool.plan(&demand), (7, Some(602)));
    ledger.crates.insert(key.clone(), u64::MAX);
    assert_eq!(
        legacy_compile_prediction(&ledger, "heavy", key),
        (Some(u64::MAX), true)
    );
}

#[test]
fn recreating_a_missing_fallback_covers_all_retained_modes() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let old = compile_demand("heavy", &["--emit=metadata"]);
    for _ in 0..3 {
        pool.record_compile(&old, 1000, false, true).unwrap();
    }
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.crates.remove("heavy");
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let new = compile_demand("heavy", &[]);
    pool.record_compile(&new, 200, false, true).unwrap();
    assert_eq!(read_ledger(&pool.ledger_path()).crates["heavy"], 1000);
    assert_eq!(pool.plan(&old), (10, Some(1000)));
}

#[test]
fn compile_failures_and_oom_raise_peaks_without_successful_samples() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    pool.record_compile(&demand, 200, false, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates["heavy"], 200);
    assert_eq!(ledger.crates[key], 200);
    assert!(!ledger.compile_samples.contains_key(key));
    pool.record_compile(&demand, 301, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates["heavy"], 602);
    assert_eq!(ledger.crates[key], 602);
    assert!(!ledger.compile_samples.contains_key(key));
    pool.record_compile(&demand, 1, true, false).unwrap();
    assert_eq!(read_ledger(&pool.ledger_path()).crates[key], 602);
    assert_eq!(pool.plan(&demand), (7, Some(602)));
}

#[test]
fn light_crates_learn_windows_without_legacy_peaks_and_cpu_only_does_not_learn() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("light", &[]);
    for _ in 0..3 {
        pool.record_compile(&demand, 99, false, true).unwrap();
    }
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
    assert!(directory.path().join(LEDGER_LOCK).exists());
    // Warm-up caps the light crate at the one-permit default the previous rule
    // charged; its uncapped bound would be 248 bytes.
    assert_eq!(pool.plan(&demand), (1, Some(100)));
    let cpu = pool_at(directory.path(), 100, 0);
    cpu.record_compile(&demand, 999, false, true).unwrap();
    assert!(read_ledger(&pool.ledger_path()).crates.is_empty());
}

#[test]
fn old_ledgers_drop_compile_trust_but_keep_the_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    std::fs::write(
        pool.ledger_path(),
        serde_json::to_vec(&serde_json::json!({
            "version": LEDGER_VERSION, "crates": {"heavy": 1000, key: 200}, "link_peaks": []
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pool.plan(&demand), (10, Some(1000)));
}

#[test]
fn evicted_compile_peaks_cannot_reuse_old_sample_counts() {
    let mut ledger = MemoryLedger::default();
    let key =
        "heavy [compile emit=metadata crate-type= opt0 lto-default cgu- debug0 incremental-off]";
    ledger.crates.insert("heavy".into(), 1000);
    ledger.crates.insert(key.into(), 200);
    ledger.compile_samples.insert(key.into(), 3);
    for n in 0..MAX_LEDGER_ENTRIES {
        ledger.crates.insert(format!("other{n}"), 2000);
    }
    trim_compile_ledger(&mut ledger);
    assert!(!ledger.crates.contains_key(key));
    assert!(!ledger.compile_samples.contains_key(key));
    assert!(!ledger.crates.contains_key("heavy"));
    ledger.crates.insert("heavy".into(), 1000);
    ledger.crates.insert(key.into(), 1);
    assert_eq!(
        legacy_compile_prediction(&ledger, "heavy", key),
        (Some(1000), false)
    );
}

#[test]
fn scheduler_stats_read_old_records_without_locking_or_reclaiming_them() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("heavy", &["--emit=metadata"]);
    pool.record_peak("heavy", 1000, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&demand, 81, false, true).unwrap();
    }
    let leases = directory.path().join(LEASES_DIR);
    let waiters = directory.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&leases).unwrap();
    std::fs::create_dir_all(&waiters).unwrap();
    let old_lease = br#"{"version":1,"weight":2,"priority":"normal"}"#;
    let old_waiter = br#"{"ticket":1,"weight":3,"priority":"normal","domain":"old-domain","domain_capacity":10,"bytes_per_permit":100,"build":null}"#;
    assert!(
        serde_json::from_slice::<Lease>(old_lease)
            .unwrap()
            .name
            .is_none()
    );
    assert!(
        serde_json::from_slice::<Waiting>(old_waiter)
            .unwrap()
            .name
            .is_none()
    );
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let held = pool
        .try_admit_named(
            Resources {
                cpu: 2,
                memory_bytes: 200,
            },
            2,
            None,
            &mut None,
            Some(&demand),
        )
        .unwrap()
        .unwrap();
    // Admission reclaimed the deliberately stale records; restore them before
    // reading stats to prove the read-only path leaves them in place.
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            Resources {
                cpu: 100,
                memory_bytes: 10000
            },
            100,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    // Queue admission also reclaims stale records. Restore once more so the
    // stats reader sees both old and current records of each kind.
    std::fs::write(leases.join("stale"), old_lease).unwrap();
    std::fs::write(waiters.join("stale"), old_waiter).unwrap();
    let snapshot = scheduler_snapshot(directory.path(), 100, 100, true);
    let text = snapshot.text();
    assert!(
        text.contains("n=3, window max=81 B, bound=203 B, charge=1 cores + 122 B (window)"),
        "{text}"
    );
    assert!(text.contains("lease unknown: mode=unknown, build=unknown, domain=unknown"));
    assert!(text.contains("waiter unknown: mode=unknown, build=unknown, domain=old-domain"));
    assert!(text.contains("lease heavy: mode=heavy [compile emit=metadata crate-type="));
    assert!(text.contains("waiter heavy: mode=heavy [compile emit=metadata crate-type="));
    assert!(text.contains("age="));
    assert!(leases.join("stale").exists());
    assert!(waiters.join("stale").exists());
    let mut lock = fslock::LockFile::open(&held.path).unwrap();
    assert!(
        !lock.try_lock().unwrap(),
        "stats must leave held locks alone"
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["entries"][1]["source"], "window");
    assert_eq!(json["activity"].as_array().unwrap().len(), 4);
    let cpu = scheduler_snapshot(directory.path(), 100, 0, true);
    assert_eq!(cpu.entries[1].charge_permits, None);
    assert_eq!(cpu.entries[1].charge_bytes, None);
    let mut ledger = read_ledger(&pool.ledger_path());
    ledger.compile_samples.clear();
    ledger.memory_windows.clear();
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let fallback = scheduler_snapshot(directory.path(), 100, 100, true);
    assert!(fallback.text().contains("charge=1 cores + 1000 B (legacy)"));
}

/// A compile mode remembered only for the cores it keeps busy is listed with
/// the charge admission gives it, clamped to capacity, and one core without a
/// memory budget.
#[test]
fn scheduler_stats_list_compile_modes_known_only_for_their_cores() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 8, 1 << 30);
    let key = Demand::new("wide", false)
        .with_link_profile(&[])
        .cpu_key()
        .unwrap();
    pool.record_compiler_cpu(&key, 12).unwrap();
    let charge = |bytes_per_permit| {
        scheduler_snapshot(directory.path(), 8, bytes_per_permit, true)
            .entries
            .into_iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.charge_cpu)
    };
    assert_eq!(charge(1 << 30), Some(Some(8)));
    assert_eq!(charge(0), Some(Some(1)));
    // The report shows the whole charge admission gives it: with nothing
    // measured, memory covers every permit its cores take.
    let admitted = pool
        .demand_vector(&Demand::new("wide", false).with_link_profile(&[]))
        .resources;
    let snapshot = scheduler_snapshot(directory.path(), 8, 1 << 30, true);
    let entry = snapshot
        .entries
        .iter()
        .find(|entry| entry.key == key)
        .unwrap();
    assert_eq!(entry.charge_cpu, Some(admitted.cpu));
    assert_eq!(entry.charge_bytes, Some(admitted.memory_bytes));
    assert_eq!(entry.charge_permits, Some(8));
    let text = snapshot.text();
    let expected = format!("charge=8 cores + {}", crate::stats::size(8 << 30));
    assert!(
        text.lines()
            .any(|line| line.contains(&format!("{key}: ")) && line.contains(&expected)),
        "{text}"
    );

    // A link known only for its cores keeps its floor without a memory budget,
    // as admission charges it.
    let link = Demand::new("wide", true)
        .with_link_profile(&[])
        .cpu_key()
        .unwrap();
    pool.record_compiler_cpu(&link, 3).unwrap();
    let link_charge = |bytes_per_permit| {
        scheduler_snapshot(directory.path(), 8, bytes_per_permit, true)
            .entries
            .into_iter()
            .find(|entry| entry.key == link)
            .map(|entry| entry.charge_cpu)
    };
    assert_eq!(link_charge(1 << 30), Some(Some(3)));
    assert_eq!(link_charge(0), Some(Some(LINK_WEIGHT)));
    // Admission requests the floor even from a pool narrower than it.
    let narrow = scheduler_snapshot(directory.path(), 1, 0, true)
        .entries
        .into_iter()
        .find(|entry| entry.key == link)
        .map(|entry| entry.charge_cpu);
    let admitted = pool_at(directory.path(), 1, 0)
        .demand_vector(&Demand::new("wide", true).with_link_profile(&[]))
        .resources
        .cpu;
    assert_eq!(admitted, LINK_WEIGHT);
    assert_eq!(narrow, Some(Some(admitted)));
}

#[test]
fn scheduler_stats_report_links_and_defer_test_charges_to_admission() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    pool.record_peak("crate [link]", 200, true).unwrap();
    pool.record_peak("crate [test]", 200, false).unwrap();
    pool.record_peak("crate [test, 3 threads]", 200, false)
        .unwrap();
    pool.record_cpu("crate [test]", 4).unwrap();
    for unit in [0, 100] {
        let report = scheduler_snapshot(directory.path(), 10, unit, true);
        for entry in &report.entries {
            if unit > 0 && entry.key.ends_with(" [link]") {
                assert_eq!(entry.charge_bytes, Some(200));
                assert_eq!(entry.charge_permits, Some(2));
            } else {
                assert_eq!(entry.charge_bytes, None, "{}", entry.key);
                assert_eq!(entry.charge_permits, None, "{}", entry.key);
            }
            assert_eq!(entry.recorded_peak_bytes, 200);
        }
        assert!(report.text().contains(
            "peak=200 B, samples=0, n=0, window max=unknown, bound=unknown, charge=see admission"
        ));
        assert!(!report.text().contains("see admission (see admission)"));
    }
}

#[test]
fn compile_emit_sets_combine_normalize_and_distinguish_codegen_outputs() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    assert_eq!(mode(&[]), mode(&["--emit=link"]));
    assert_eq!(
        mode(&["--emit=metadata"]),
        mode(&["--emit", "dep-info=dep,metadata=one", "--emit=metadata=two"])
    );
    assert_eq!(
        mode(&["--emit=link", "--emit", "metadata"]),
        mode(&["--emit=metadata,link,link"])
    );
    assert!(mode(&["--emit=link", "--emit=metadata"]).contains("emit=link,metadata "));
    assert_ne!(
        mode(&["--emit=link", "--emit=metadata"]),
        mode(&["--emit=metadata"])
    );
    let mut keys = std::collections::BTreeSet::new();
    for emit in [
        "metadata", "link", "mir", "obj", "asm", "llvm-ir", "llvm-bc", "dep-info",
    ] {
        assert!(keys.insert(mode(&[&format!("--emit={emit}")])), "{emit}");
    }
    assert!(mode(&["--emit=dep-info"]).contains("emit= crate-type="));
}

#[test]
fn compile_modes_include_all_crate_types_and_every_target() {
    let mode = |args: &[&str]| compile_demand("crate", args).compile_mode.unwrap();
    let types = mode(&["--crate-type=rlib,bin", "--crate-type", "rlib,cdylib"]);
    assert!(types.contains("crate-type=bin,cdylib,rlib "));
    assert_eq!(types, mode(&["--crate-type", "cdylib,bin,rlib"]));
    assert_ne!(mode(&["--crate-type=rlib"]), mode(&["--crate-type=bin"]));
    let repeated = mode(&["--target", "first", "--target=wasm32-unknown-unknown"]);
    assert_ne!(repeated, mode(&["--target=wasm32-unknown-unknown"]));
    assert_ne!(repeated, mode(&["--target=first"]));
    assert!(repeated.contains("targets=[\"first\", \"wasm32-unknown-unknown\"]"));
    assert!(
        mode(&["--target=wasm32-unknown-unknown"]).contains("target=\"wasm32-unknown-unknown\"")
    );
    assert_ne!(mode(&[]), mode(&["--target=wasm32-unknown-unknown"]));
    assert_ne!(
        mode(&["--target=host test"]),
        mode(&["--target=host", "--test"])
    );
}

#[test]
fn unsampled_compile_modes_use_the_sibling_bound_above_the_charge_floor() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    pool.record_peak("crate", 1000, false).unwrap();
    let metadata = compile_demand("crate", &["--crate-type=rlib", "--emit=metadata"]);
    let mir = compile_demand("crate", &["--crate-type=rlib", "--emit=mir"]);
    for _ in 0..3 {
        pool.record_compile(&metadata, 100, false, true).unwrap();
        pool.record_compile(&mir, 100, false, true).unwrap();
    }
    assert_eq!(pool.plan(&metadata), (2, Some(150)));
    for args in [
        vec!["--crate-type=rlib", "--emit=link", "--emit=metadata"],
        vec!["--crate-type=rlib", "--emit=link"],
        vec![
            "--crate-type=bin",
            "--emit=metadata",
            "--target=wasm32-unknown-unknown",
        ],
        vec![
            "--crate-type=rlib",
            "--emit=metadata",
            "--target=wasm32-unknown-unknown",
        ],
        vec!["--crate-type=bin", "--emit=metadata"],
    ] {
        assert_eq!(
            pool.plan(&compile_demand("crate", &args)),
            (4, Some(302)),
            "{args:?}"
        );
    }
}

#[test]
fn wrapper_observations_raise_peaks_but_never_train_a_light_mode() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    pool.record_peak("crate", 1000, false).unwrap();
    let args = vec![std::ffi::OsString::from("--emit=metadata")];
    let wrapped = Demand::new("crate", false).with_compiler_execution(&args, None, true, false);
    let direct = Demand::new("crate", false).with_compiler_execution(&args, None, false, false);
    let key = direct.compile_mode.as_ref().unwrap();
    assert_eq!(wrapped.compile_mode, direct.compile_mode);
    for _ in 0..3 {
        pool.record_compile(&wrapped, 81, false, true).unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.crates[key], 81);
    assert!(!ledger.compile_samples.contains_key(key));
    assert_eq!(pool.plan(&direct), (10, Some(1000)));
    pool.record_compile(&direct, 81, false, true).unwrap();
    pool.record_compile(&wrapped, 1200, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.compile_samples[key], 1);
    assert_eq!(ledger.crates[key], 1200);
    assert_eq!(ledger.crates["crate"], 1200);
    pool.record_compile(&wrapped, 800, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.compile_samples[key], 1);
    assert_eq!(ledger.crates[key], 1600);
    assert_eq!(ledger.crates["crate"], 1600);
}

#[test]
fn compile_keys_do_not_reuse_legacy_classification_samples() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let mut ledger = MemoryLedger::default();
    let old = "crate [compile metadata opt0 lto-default cgu- debug0 incremental-off]";
    ledger.crates.insert("crate".into(), 1000);
    ledger.crates.insert(old.into(), 100);
    ledger.compile_samples.insert(old.into(), 3);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    assert_eq!(
        pool.plan(&compile_demand("crate", &["--emit=metadata"])),
        (10, Some(1000))
    );
}

#[test]
fn scheduler_stats_compile_charges_match_admission_predictions() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 100, 100);
    let demand = compile_demand("crate", &["--emit=metadata"]);
    pool.record_peak("crate", 1000, false).unwrap();
    for _ in 0..4 {
        let snapshot = scheduler_snapshot(directory.path(), 100, 100, true);
        let planned = pool.plan(&demand);
        for entry in &snapshot.entries {
            if entry.key == demand.compile_mode.as_ref().unwrap().as_str() {
                assert_eq!(
                    (entry.charge_permits, entry.charge_bytes),
                    (Some(planned.0), planned.1)
                );
            } else if entry.key == "crate" {
                assert_eq!(entry.charge_bytes, Some(1000));
                assert_eq!(entry.charge_permits, Some(10));
            }
        }
        pool.record_compile(&demand, 81, false, true).unwrap();
    }
}

#[test]
fn idle_capacity_slack_uses_every_possible_completion_subset() {
    assert!(can_pass_waiters(120, &[54, 54], &[54], 12));
    assert!(!can_pass_waiters(120, &[54, 54], &[54], 13));
    assert!(can_pass_waiters(120, &[54, 54, 1], &[54], 11));
    assert!(!can_pass_waiters(120, &[54, 54, 1], &[54], 12));
    let mut live = vec![54];
    live.extend([1; 54]);
    assert!(!can_pass_waiters(120, &live, &[54], 1));
}

#[test]
fn idle_capacity_protects_each_prefix_instead_of_individual_or_summed_heads() {
    // Individual checks would admit two permits, delaying the second waiter
    // when the eight-permit lease ends: both older requests need all ten.
    assert!(!can_pass_waiters(10, &[8], &[6, 4], 2));
    // Summing the heads would admit one permit, delaying the first waiter
    // when the six-permit lease ends while the two-permit lease stays live.
    assert!(!can_pass_waiters(10, &[6, 2], &[8, 1], 1));
}

#[test]
fn idle_capacity_bitset_handles_word_boundaries_and_refuses_excessive_work() {
    assert!(can_pass_waiters(160, &[64, 64], &[64], 32));
    assert!(!can_pass_waiters(160, &[64, 64], &[64], 33));
    assert!(can_pass_waiters(65_536, &[65_534], &[1], 1));
    assert!(!can_pass_waiters(65_537, &[65_535], &[1], 1));
    assert!(!can_pass_waiters(u64::MAX, &[u64::MAX], &[1], 1));
    assert!(!can_pass_waiters(4, &[5], &[4], 1));
    assert!(!can_pass_waiters(4, &[3], &[5], 1));
    assert!(
        can_pass_waiters(4, &[], &[], 5),
        "no waiters leaves admission to fits"
    );
}

#[test]
fn queued_builds_share_only_capacity_they_cannot_use_in_each_scope() {
    for scope in ["global", "domain", "build"] {
        let directory = tempfile::tempdir().unwrap();
        let mut pool = pool_at(
            directory.path(),
            if scope == "global" { 120 } else { 240 },
            0,
        );
        pool.domain_capacity = if scope == "domain" { 120 } else { 240 };
        if scope == "build" {
            pool.build = Some(("bounded-build".into(), 120));
        }
        let first = pool.try_admit(54, None).unwrap().unwrap();
        let second = pool.try_admit(54, None).unwrap().unwrap();
        let mut head = None;
        assert!(
            pool.try_admit_queued(54, None, &mut head)
                .unwrap()
                .is_none(),
            "{scope}"
        );
        let mut newer = None;
        let small = pool
            .try_admit_queued(1, None, &mut newer)
            .unwrap()
            .expect(scope);
        assert!(newer.is_none());
        let additional: Vec<_> = (0..11)
            .map(|_| {
                pool.try_admit_queued(1, None, &mut None)
                    .unwrap()
                    .expect(scope)
            })
            .collect();
        assert!(pool.try_admit_queued(1, None, &mut None).unwrap().is_none());
        drop(first);
        // The passer is still live when the head starts, at exactly the same
        // completion that would have admitted it without any passing.
        let admitted = pool
            .try_admit_queued(54, None, &mut head)
            .unwrap()
            .expect(scope);
        assert!(head.is_none());
        drop((admitted, small, additional, second));
    }
}

#[test]
fn queued_builds_refuse_passing_when_small_live_leases_can_fill_the_head() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 120, 0);
    let large = pool.try_admit(54, None).unwrap().unwrap();
    let small: Vec<_> = (0..54)
        .map(|_| pool.try_admit(1, None).unwrap().unwrap())
        .collect();
    let mut head = None;
    assert!(
        pool.try_admit_queued(54, None, &mut head)
            .unwrap()
            .is_none()
    );
    let mut newer = None;
    assert!(
        pool.try_admit_queued(1, None, &mut newer)
            .unwrap()
            .is_none()
    );
    drop((large, small));
}

#[derive(Clone)]
struct SimRequest {
    arrival: u64,
    duration: u64,
    record: Waiting,
}

fn sim_request(
    ticket: u64,
    arrival: u64,
    weight: u64,
    duration: u64,
    domain: (&str, u64),
    build: Option<(&str, u64)>,
) -> SimRequest {
    SimRequest {
        arrival,
        duration,
        record: Waiting {
            first_arrival_ms: None,
            pid: None,
            name: None,
            mode_key: None,
            ticket,
            weight,
            cpu: None,
            memory_bytes: None,
            cpu_cap: None,
            mem_cap: None,
            domain_memory_cap: None,
            domain_cpu_cap: None,
            cpus_outside_affinity: 0,
            priority: "normal".into(),
            domain: domain.0.into(),
            domain_capacity: domain.1,
            global_capacity: None,
            bytes_per_permit: 0,
            build: build.map(|(id, capacity)| (id.into(), capacity)),
        },
    }
}

fn sim_lease(record: &Waiting) -> Lease {
    Lease {
        executable: false,
        reservation: false,
        version: LEASE_VERSION,
        name: None,
        mode_key: None,
        weight: record.weight,
        cpu: record.cpu,
        memory_bytes: record.memory_bytes,
        priority: record.priority.clone(),
        build_id: record.build.as_ref().map(|(id, _)| id.clone()),
        domain: Some(record.domain.clone()),
        cgroups: None,
        written: None,
        bytes_per_permit: record.bytes_per_permit,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SimPolicy {
    Today,
    TodayOrPass,
    StrictFifo,
}

#[derive(Clone)]
struct AdmissionSimulation<'a> {
    capacity: u64,
    legacy_readers: bool,
    now: u64,
    live: Vec<Lease>,
    finishes: Vec<u64>,
    queue: Vec<usize>,
    requests: &'a [SimRequest],
    started: Vec<Option<u64>>,
}

impl<'a> AdmissionSimulation<'a> {
    fn new(capacity: u64, initial: &[(u64, Waiting)], requests: &'a [SimRequest]) -> Self {
        Self {
            capacity,
            legacy_readers: false,
            now: 0,
            live: initial
                .iter()
                .map(|(_, record)| sim_lease(record))
                .collect(),
            finishes: initial.iter().map(|(finish, _)| *finish).collect(),
            queue: Vec::new(),
            requests,
            started: vec![None; requests.len()],
        }
    }

    fn expire(&mut self) {
        for index in (0..self.live.len()).rev() {
            if self.finishes[index] <= self.now {
                self.live.swap_remove(index);
                self.finishes.swap_remove(index);
            }
        }
    }

    fn decision(&self, position: usize) -> AdmissionDecision {
        let request = &self.requests[self.queue[position]].record;
        self.reader_decision(
            request.global_capacity.unwrap_or(self.capacity),
            &self.live,
            self.queue.iter().map(|id| &self.requests[*id].record),
            request,
        )
    }

    fn reader_decision<'b>(
        &self,
        capacity: u64,
        live: &[Lease],
        waiting: impl Iterator<Item = &'b Waiting>,
        request: &Waiting,
    ) -> AdmissionDecision {
        if !self.legacy_readers || request.cpu.is_some() || request.memory_bytes.is_some() {
            let waiting: Vec<_> = waiting.collect();
            let without_logging =
                admission_decision(capacity, live, waiting.iter().copied(), request);
            let trace = std::cell::RefCell::new(decisions::Trace::default());
            let with_logging = admission_decision_traced(
                capacity,
                live,
                waiting.iter().copied(),
                request,
                Some(&trace),
            );
            assert_eq!(
                without_logging, with_logging,
                "logging must not change admission"
            );
            return without_logging;
        }
        // Use the independent fe73826 reader for the legacy process itself,
        // including in both counterfactual forks and strict FIFO admission.
        let live: Vec<legacy::Lease> = live
            .iter()
            .map(|record| serde_json::from_value(serde_json::to_value(record).unwrap()).unwrap())
            .collect();
        let waiting: Vec<legacy::Waiting> = waiting
            .map(|record| serde_json::from_value(serde_json::to_value(record).unwrap()).unwrap())
            .collect();
        let request = serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
        match legacy::admission_decision(capacity, &live, waiting.iter(), &request) {
            legacy::AdmissionDecision::Ordered => AdmissionDecision::Ordered,
            legacy::AdmissionDecision::Passing => AdmissionDecision::Passing,
            legacy::AdmissionDecision::Waiting => AdmissionDecision::Waiting,
        }
    }

    fn grant(&mut self, position: usize) {
        let id = self.queue.remove(position);
        let request = &self.requests[id];
        self.live.push(sim_lease(&request.record));
        self.finishes.push(self.now + request.duration);
        self.started[id] = Some(self.now);
    }

    fn check_fork(&self, position: usize, strict_fifo: bool) {
        let mut a = self.clone();
        let mut b = self.clone();
        let passer = self.queue[position];
        a.grant(position);
        let policy = if strict_fifo {
            SimPolicy::StrictFifo
        } else {
            SimPolicy::Today
        };
        a.drain(policy);
        b.drain(policy);
        let protected = if strict_fifo {
            &self.queue[..position]
        } else {
            &self.queue[..]
        };
        for id in protected {
            if *id != passer {
                assert!(
                    a.started[*id].unwrap() <= b.started[*id].unwrap(),
                    "passer ticket {} at {} delayed ticket {}: A={:?}, B={:?}",
                    self.requests[passer].record.ticket,
                    self.now,
                    self.requests[*id].record.ticket,
                    a.started[*id],
                    b.started[*id],
                );
            }
        }
    }

    fn step(&mut self, policy: SimPolicy, check_forks: Option<bool>) -> usize {
        let mut position = 0;
        let mut passes = 0;
        while position < self.queue.len() {
            let decision = if policy == SimPolicy::StrictFifo {
                if position != 0 {
                    break;
                }
                // The real decision with an empty older queue still enforces
                // every physical ceiling, without any overtaking exceptions.
                let request = &self.requests[self.queue[position]].record;
                self.reader_decision(
                    request.global_capacity.unwrap_or(self.capacity),
                    &self.live,
                    std::iter::empty(),
                    request,
                )
            } else {
                self.decision(position)
            };
            if decision == AdmissionDecision::Waiting
                || (policy == SimPolicy::Today && decision == AdmissionDecision::Passing)
            {
                position += 1;
                continue;
            }
            if decision == AdmissionDecision::Passing {
                passes += 1;
                if let Some(strict_fifo) = check_forks {
                    self.check_fork(position, strict_fifo);
                }
            }
            self.grant(position);
        }
        passes
    }

    fn drain(&mut self, policy: SimPolicy) {
        while !self.queue.is_empty() {
            self.expire();
            self.step(policy, None);
            if !self.queue.is_empty() {
                self.now = *self
                    .finishes
                    .iter()
                    .min()
                    .expect("a live lease can unblock the queue");
            }
        }
    }
}

fn simulate_admission(
    capacity: u64,
    initial: &[(u64, Waiting)],
    requests: &[SimRequest],
    policy: SimPolicy,
    check_forks: Option<bool>,
) -> (Vec<u64>, usize) {
    let mut simulation = AdmissionSimulation::new(capacity, initial, requests);
    let mut next = 0;
    let mut passes = 0;
    loop {
        simulation.expire();
        while next < requests.len() && requests[next].arrival <= simulation.now {
            simulation.queue.push(next);
            next += 1;
        }
        passes += simulation.step(policy, check_forks);
        let event = simulation
            .finishes
            .iter()
            .copied()
            .chain(requests.get(next).map(|request| request.arrival))
            .min();
        let Some(event) = event else { break };
        simulation.now = event;
    }
    assert!(simulation.queue.is_empty());
    (
        simulation.started.into_iter().map(Option::unwrap).collect(),
        passes,
    )
}

#[test]
fn ordered_admission_prefix_regressions_keep_original_admission_times() {
    for (initial, requests) in [
        (vec![(2, 8), (1, 2)], vec![(0, 6, 5), (0, 4, 5), (1, 2, 10)]),
        (
            vec![(2, 6), (10, 2)],
            vec![(0, 8, 5), (0, 1, 5), (1, 1, 10)],
        ),
    ] {
        let initial: Vec<_> = initial
            .into_iter()
            .map(|(end, weight)| (end, sim_request(0, 0, weight, 1, ("host", 10), None).record))
            .collect();
        let requests: Vec<_> = requests
            .into_iter()
            .enumerate()
            .map(|(id, (arrival, weight, duration))| {
                sim_request(id as u64 + 1, arrival, weight, duration, ("host", 10), None)
            })
            .collect();
        let (old, _) = simulate_admission(10, &initial, &requests, SimPolicy::Today, None);
        let (new, _) =
            simulate_admission(10, &initial, &requests, SimPolicy::TodayOrPass, Some(false));
        assert_eq!(new, old);
    }
}

#[test]
fn a_passer_must_protect_the_global_pool_even_when_the_head_is_domain_blocked() {
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 4, 0);
    a.pressure_domain = "A";
    let mut b = pool_at(directory.path(), 4, 0);
    b.pressure_domain = "B";
    let first = a.try_admit(2, None).unwrap().unwrap();
    let second = b.try_admit(1, None).unwrap().unwrap();
    let mut head = None;
    assert!(a.try_admit_queued(3, None, &mut head).unwrap().is_none());
    assert!(a.try_admit_queued(1, None, &mut None).unwrap().is_none());
    drop(first);
    assert!(a.try_admit_queued(3, None, &mut head).unwrap().is_some());
    drop(second);
}

#[test]
fn today_or_pass_keeps_the_unrelated_domain_admission_at_time_one() {
    let initial = vec![(3, sim_request(0, 0, 2, 1, ("A", 2), Some(("a", 4))).record)];
    let requests = vec![
        sim_request(1, 0, 1, 1, ("A", 2), Some(("a", 4))),
        sim_request(2, 1, 2, 4, ("B", 2), Some(("b", 4))),
        sim_request(3, 5, 1, 1, ("B", 2), Some(("b", 4))),
        sim_request(4, 6, 1, 1, ("A", 2), Some(("a", 4))),
    ];
    let (old, _) = simulate_admission(4, &initial, &requests, SimPolicy::Today, None);
    let (new, _) = simulate_admission(4, &initial, &requests, SimPolicy::TodayOrPass, None);
    assert_eq!(new, vec![3, 1, 5, 6]);
    assert_eq!(new, old);
}

#[test]
fn todays_build_exception_can_refill_capacity_after_a_passer_leaves_the_queue() {
    let initial = vec![(2, sim_request(0, 0, 2, 1, ("D", 4), Some(("h", 4))).record)];
    let requests = vec![
        sim_request(1, 0, 3, 1, ("D", 4), Some(("h", 4))),
        sim_request(2, 0, 1, 1, ("D", 4), Some(("h", 4))),
        sim_request(3, 0, 2, 2, ("D", 4), Some(("r", 4))),
    ];
    let mut before = AdmissionSimulation::new(4, &initial, &requests);
    before.queue = vec![0, 1, 2];
    assert_eq!(before.decision(1), AdmissionDecision::Passing);
    let mut a = before.clone();
    a.grant(1);
    a.drain(SimPolicy::Today);
    let mut b = before.clone();
    b.drain(SimPolicy::Today);
    assert_eq!(a.started, vec![Some(3), Some(0), Some(1)]);
    assert_eq!(b.started, vec![Some(2), Some(2), Some(3)]);
    // Today's build exception allows R from another build to refill the
    // capacity after C finishes. It delays H one tick; the pass check itself
    // would refuse that refill. Preserve this known scope-exception behavior.
    assert_eq!(a.started[0].unwrap() - b.started[0].unwrap(), 1);
    before.check_fork(1, true);
}

fn sim_random(state: &mut u64, low: u64, high: u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    low + (*state >> 16) % (high - low + 1)
}

fn check_random_admission_forks(multi_scope: bool, two_dimensions: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // Each seed is an independent simulation, and these four tests are the
    // slowest in the suite in a debug build. Striding the seeds over a few
    // threads keeps every seed while no longer leaving one core to finish them
    // after the rest of the suite is done.
    let total_passes = AtomicUsize::new(0);
    let mixed_budget_workloads = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    std::thread::scope(|scope| {
        for worker in 0..workers {
            let total_passes = &total_passes;
            let mixed_budget_workloads = &mixed_budget_workloads;
            scope.spawn(move || {
                for seed in (worker as u64..512).step_by(workers) {
                    let mut state = seed + 1;
                    let capacity = sim_random(&mut state, 4, 128);
                    let domain_count = if multi_scope {
                        sim_random(&mut state, 2, 4)
                    } else {
                        1
                    } as usize;
                    let domain_capacities: Vec<_> = (0..domain_count)
                        .map(|_| {
                            if multi_scope {
                                sim_random(&mut state, 1, capacity)
                            } else {
                                capacity
                            }
                        })
                        .collect();
                    let mut build_domains = Vec::new();
                    for domain in 0..domain_count {
                        let count = if multi_scope {
                            sim_random(&mut state, 1, 3)
                        } else {
                            1
                        };
                        build_domains.extend(std::iter::repeat_n(domain, count as usize));
                    }
                    let build_capacities: Vec<_> = build_domains
                        .iter()
                        .map(|_| {
                            if multi_scope {
                                sim_random(&mut state, 1, capacity)
                            } else {
                                capacity
                            }
                        })
                        .collect();
                    let make_request = |id, arrival, weight, duration, build: usize| {
                        let domain = build_domains[build];
                        sim_request(
                            id,
                            arrival,
                            weight,
                            duration,
                            (&format!("domain-{domain}"), domain_capacities[domain]),
                            Some((&format!("build-{build}"), build_capacities[build])),
                        )
                    };
                    let mut initial = Vec::new();
                    let mut used = 0;
                    let mut domain_used = vec![0; domain_count];
                    let mut build_used = vec![0; build_domains.len()];
                    for _ in 0..capacity {
                        if sim_random(&mut state, 0, 99) < 15 {
                            break;
                        }
                        let build =
                            sim_random(&mut state, 0, build_domains.len() as u64 - 1) as usize;
                        let domain = build_domains[build];
                        let free = (capacity - used)
                            .min(domain_capacities[domain] - domain_used[domain])
                            .min(build_capacities[build] - build_used[build]);
                        if free != 0 {
                            let weight = sim_random(&mut state, 1, free);
                            let end = sim_random(&mut state, 1, 50);
                            initial.push((end, make_request(0, 0, weight, 1, build).record));
                            used += weight;
                            domain_used[domain] += weight;
                            build_used[build] += weight;
                        }
                    }
                    let mut requests = Vec::new();
                    for arrival in
                        std::iter::repeat_n(0, sim_random(&mut state, 1, 8) as usize).chain(1..=100)
                    {
                        if arrival != 0 && sim_random(&mut state, 0, 99) >= 65 {
                            continue;
                        }
                        let build =
                            sim_random(&mut state, 0, build_domains.len() as u64 - 1) as usize;
                        let limit = domain_capacities[build_domains[build]]
                            .min(build_capacities[build])
                            .min(if arrival == 0 { capacity } else { 3 });
                        let weight = sim_random(&mut state, 1, limit);
                        let duration = sim_random(&mut state, 1, 50);
                        let mut request = make_request(
                            requests.len() as u64 + 1,
                            arrival,
                            weight,
                            duration,
                            build,
                        );
                        request.record.global_capacity = Some(if multi_scope {
                            sim_random(&mut state, weight, capacity)
                        } else {
                            capacity
                        });
                        requests.push(request);
                    }
                    if two_dimensions {
                        let global_memory = capacity * 8 * MEMORY_QUANTUM + 123;
                        let mut domain_memory_used = vec![0; domain_count];
                        let mut used_memory = 0;
                        for (_, record) in &mut initial {
                            let domain = record
                                .domain
                                .strip_prefix("domain-")
                                .unwrap()
                                .parse::<usize>()
                                .unwrap();
                            let local_memory = domain_capacities[domain] * 8 * MEMORY_QUANTUM + 123;
                            let free = (global_memory - used_memory)
                                .min(local_memory - domain_memory_used[domain]);
                            let memory = sim_random(&mut state, 1, free.max(1)).min(free);
                            record.cpu = Some(record.weight);
                            record.memory_bytes = Some(memory);
                            record.mem_cap = Some(global_memory);
                            record.domain_memory_cap = Some(local_memory);
                            used_memory += memory;
                            domain_memory_used[domain] += memory;
                        }
                        for request in &mut requests {
                            let record = &mut request.record;
                            let domain = record
                                .domain
                                .strip_prefix("domain-")
                                .unwrap()
                                .parse::<usize>()
                                .unwrap();
                            let local_memory = domain_capacities[domain] * 8 * MEMORY_QUANTUM + 123;
                            record.cpu = Some(record.weight);
                            record.memory_bytes =
                                Some(sim_random(&mut state, 1, local_memory.min(global_memory)));
                            record.mem_cap = Some(if multi_scope {
                                sim_random(&mut state, 1, global_memory)
                            } else {
                                global_memory
                            });
                            record.domain_memory_cap = Some(local_memory);
                        }
                    }
                    let budgets: std::collections::BTreeSet<_> = requests
                        .iter()
                        .map(|request| request.record.global_capacity)
                        .collect();
                    mixed_budget_workloads
                        .fetch_add(usize::from(budgets.len() > 1), Ordering::Relaxed);
                    let (_, passes) = simulate_admission(
                        capacity,
                        &initial,
                        &requests,
                        SimPolicy::TodayOrPass,
                        Some(multi_scope),
                    );
                    total_passes.fetch_add(passes, Ordering::Relaxed);
                }
            });
        }
    });
    let total_passes = total_passes.into_inner();
    let mixed_budget_workloads = mixed_budget_workloads.into_inner();
    assert!(total_passes > 0, "random workloads must exercise passing");
    if multi_scope {
        assert!(
            mixed_budget_workloads > 0,
            "random workloads must mix global budgets"
        );
    }
}

#[test]
fn single_scope_passes_preserve_all_waiters_in_counterfactuals() {
    check_random_admission_forks(false, false);
}

#[test]
fn shared_scope_passes_preserve_older_waiters_with_fifo_continuations() {
    check_random_admission_forks(true, false);
}

#[test]
fn real_queue_protects_both_prefix_counterexamples() {
    for (weights, heads, drop_before_pass, passer) in
        [([8, 2], [6, 4], true, 2), ([6, 2], [8, 1], false, 1)]
    {
        let directory = tempfile::tempdir().unwrap();
        let mut pool = pool_at(directory.path(), 10, 0);
        pool.domain_capacity = 20;
        let first = pool.try_admit(weights[0], None).unwrap().unwrap();
        let mut second = pool.try_admit(weights[1], None).unwrap();
        let mut head = None;
        let mut next = None;
        assert!(
            pool.try_admit_queued(heads[0], None, &mut head)
                .unwrap()
                .is_none()
        );
        assert!(
            pool.try_admit_queued(heads[1], None, &mut next)
                .unwrap()
                .is_none()
        );
        if drop_before_pass {
            drop(second.take());
        }
        assert!(
            pool.try_admit_queued(passer, None, &mut None)
                .unwrap()
                .is_none()
        );
        drop(first);
        let admitted = pool
            .try_admit_queued(heads[0], None, &mut head)
            .unwrap()
            .unwrap();
        if drop_before_pass {
            assert!(
                pool.try_admit_queued(heads[1], None, &mut next)
                    .unwrap()
                    .is_some()
            );
        }
        drop((admitted, second));
    }
}

#[test]
fn passing_protects_the_waiting_processes_smaller_global_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut older = pool_at(directory.path(), 10, 0);
    let newer = pool_at(directory.path(), 12, 0);
    // Keep the domain ceiling above both global budgets to isolate the
    // process's global limit, independent of its container ceiling.
    older.domain_capacity = 12;
    let first = newer.try_admit(4, None).unwrap().unwrap();
    let second = newer.try_admit(4, None).unwrap().unwrap();
    let mut head = None;
    assert!(
        older
            .try_admit_queued(6, None, &mut head)
            .unwrap()
            .is_none()
    );
    let waiting = scan_waiters(&directory.path().join(WAITERS_DIR)).unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].global_capacity, Some(10));
    let mut small = None;
    assert!(
        newer
            .try_admit_queued(2, None, &mut small)
            .unwrap()
            .is_none()
    );
    // Against capacity 12 the passer would have two permits of slack, but
    // the head's capacity 10 has zero. It starts on this first completion.
    drop(first);
    let admitted = older.try_admit_queued(6, None, &mut head).unwrap().unwrap();
    assert!(head.is_none());
    drop((admitted, second));
}

#[test]
fn old_waiter_records_fall_back_to_the_request_global_capacity() {
    let legacy: Waiting = serde_json::from_str(
        r#"{"ticket":1,"weight":6,"priority":"normal","domain":"host","domain_capacity":12,"bytes_per_permit":0,"build":null}"#,
    ).unwrap();
    assert_eq!(legacy.global_capacity, None);
    let live = vec![sim_lease(&sim_request(0, 0, 4, 1, ("host", 12), None).record); 2];
    let request = sim_request(2, 0, 2, 1, ("host", 12), None).record;
    assert_eq!(
        admission_decision(12, &live, [&legacy].into_iter(), &request),
        AdmissionDecision::Passing
    );
    let protected = Waiting {
        global_capacity: Some(10),
        ..legacy
    };
    assert_eq!(
        admission_decision(12, &live, [&protected].into_iter(), &request),
        AdmissionDecision::Waiting
    );
}

#[test]
fn two_budget_single_scope_passes_preserve_all_waiters() {
    check_random_admission_forks(false, true);
}

#[test]
fn two_budget_shared_scope_passes_preserve_older_waiters() {
    check_random_admission_forks(true, true);
}

fn vector_attempt(pool: &Pool, cpu: u64, memory_bytes: u64) -> Option<Permit> {
    let weight = if pool.bytes_per_permit == 0 {
        cpu
    } else {
        cpu.max(memory_bytes.div_ceil(pool.bytes_per_permit))
    }
    .max(1);
    pool.try_admit_named(
        Resources { cpu, memory_bytes },
        weight,
        None,
        &mut None,
        None,
    )
    .unwrap()
}

#[test]
fn memory_heavy_compiles_leave_cpu_capacity_for_light_requests() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, GIB);
    pool.record_peak("large", 24 * GIB, false).unwrap();
    let large = pool.admit(&Demand::new("large", false)).unwrap();
    let small = pool.admit(&Demand::new("small", false)).unwrap();
    let leases = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(
        scope_used(leases.iter()),
        Resources {
            cpu: 2,
            memory_bytes: 25 * GIB
        }
    );
    assert!(
        vector_attempt(&pool, 1, 8 * GIB).is_none(),
        "free CPUs cannot replace full memory"
    );
    drop((large, small));
}

#[test]
fn oversize_alone_applies_independently_to_each_dimension() {
    let cap = Resources {
        cpu: 4,
        memory_bytes: 100,
    };
    assert!(cap.fits(
        Resources::default(),
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(!cap.fits(
        Resources {
            cpu: 1,
            memory_bytes: 0
        },
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(!cap.fits(
        Resources {
            cpu: 0,
            memory_bytes: 1
        },
        Resources {
            cpu: 8,
            memory_bytes: 200
        }
    ));
    assert!(cap.fits(
        Resources {
            cpu: 0,
            memory_bytes: 50
        },
        Resources {
            cpu: 8,
            memory_bytes: 50
        }
    ));
    assert!(cap.fits(
        Resources {
            cpu: 2,
            memory_bytes: 0
        },
        Resources {
            cpu: 2,
            memory_bytes: 200
        }
    ));
}

#[test]
fn domain_budgets_are_independent_and_build_slots_only_limit_cpu() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, GIB);
    pool.domain_capacity = 4;
    pool.domain_memory_capacity = 8 * GIB;
    pool.build = Some(("build".into(), 2));
    let first = vector_attempt(&pool, 1, 7 * GIB).unwrap();
    let second = vector_attempt(&pool, 1, GIB).expect("build slots do not count memory permits");
    assert!(vector_attempt(&pool, 1, 0).is_none());
    drop(second);
    assert!(vector_attempt(&pool, 1, 2 * GIB).is_none());
    let second = vector_attempt(&pool, 1, GIB).unwrap();
    pool.build = Some(("other".into(), 2));
    let cpu_only = vector_attempt(&pool, 2, 0).unwrap();
    assert!(vector_attempt(&pool, 1, 0).is_none());
    drop((first, second, cpu_only));
}

#[test]
fn reservation_vector_and_legacy_charge_are_both_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    let lease = pool.reserve(Some(2), Some(5 * GIB + 1)).unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 2,
            memory_bytes: 5 * GIB + 1
        }
    );
    assert_eq!(record.weight, 6);
    assert_eq!(record.bytes_per_permit, GIB);
    drop(lease);
    let lease = pool.reserve(Some(2), None).unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 2,
            memory_bytes: 0
        }
    );
    drop(lease);
    let lease = pool.reserve(None, Some(GIB)).unwrap();
    let record: Lease = serde_json::from_slice(&std::fs::read(&lease.path).unwrap()).unwrap();
    assert_eq!(
        record.resources(),
        Resources {
            cpu: 0,
            memory_bytes: GIB
        }
    );
}

#[test]
fn legacy_records_charge_full_weight_on_both_axes() {
    let lease: Lease = serde_json::from_str(
        r#"{"version":1,"weight":4,"priority":"normal","bytes_per_permit":1073741824}"#,
    )
    .unwrap();
    let waiter: Waiting = serde_json::from_str(r#"{"ticket":1,"weight":4,"priority":"normal","domain":"host","domain_capacity":8,"bytes_per_permit":1073741824,"build":null}"#).unwrap();
    let expected = Resources {
        cpu: 4,
        memory_bytes: 4 * GIB,
    };
    assert_eq!(lease.resources(), expected);
    assert_eq!(waiter.resources(), expected);
    let mut request = sim_request(2, 0, 1, 1, ("host", 8), None).record;
    request.cpu = Some(1);
    request.memory_bytes = Some(1);
    request.cpu_cap = Some(8);
    request.mem_cap = Some(4 * GIB);
    request.domain_memory_cap = Some(8 * GIB);
    assert_eq!(
        admission_decision(
            8,
            std::slice::from_ref(&lease),
            std::iter::empty(),
            &request
        ),
        AdmissionDecision::Waiting
    );
    request.mem_cap = Some(8 * GIB);
    request.cpu_cap = Some(4);
    assert_eq!(
        admission_decision(4, &[lease], std::iter::empty(), &request),
        AdmissionDecision::Waiting
    );
}

#[test]
fn demand_vectors_keep_legacy_weights_and_unmeasured_memory_guesses() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    for demand in [
        Demand::new("cold", false),
        Demand::new("cold-link", true),
        Demand::test("cold-suite", None),
        Demand::nextest("cold-bin", "case"),
    ] {
        let plan = pool.demand_vector(&demand);
        assert!(plan.resources.memory_bytes >= plan.weight * GIB);
        assert_eq!(
            (plan.weight, plan.predicted, plan.source),
            pool.prediction(&demand)
        );
    }
    pool.record_peak("crate", GIB, false).unwrap();
    let mut demand = Demand::new("crate", false);
    demand.threads = Some(4);
    let plan = pool.demand_vector(&demand);
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 4,
            memory_bytes: GIB
        }
    );
    assert_eq!(plan.weight, 4);
    pool.record_cpu(&Demand::test("suite", None).name, 3)
        .unwrap();
    let mut suite = Demand::test("suite", None);
    suite.width = 1;
    pool.record_peak(&suite.name, 2 * GIB, false).unwrap();
    assert_eq!(
        pool.demand_vector(&suite).resources,
        Resources {
            cpu: 3,
            memory_bytes: 3 * GIB
        },
        "a narrowed run may have recorded that peak"
    );
    pool.record_suite_history(&suite.name, None, Some(2 * GIB), Some(3), true)
        .unwrap();
    assert_eq!(
        pool.demand_vector(&suite).resources,
        Resources {
            cpu: 3,
            memory_bytes: 2 * GIB
        }
    );
    pool.record_test_history("bin", "case", Some(123), Some(2))
        .unwrap();
    assert_eq!(
        pool.demand_vector(&Demand::nextest("bin", "case"))
            .resources,
        Resources {
            cpu: 2,
            memory_bytes: 123
        }
    );
    let cpu_only = pool_at(dir.path(), 8, 0);
    assert_eq!(
        cpu_only.demand_vector(&demand).resources,
        Resources {
            cpu: 4,
            memory_bytes: 0
        }
    );
}

#[test]
fn low_priority_preserves_headroom_on_both_axes() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 8, GIB);
    pool.priority = SchedulerPriority::Low;
    std::fs::write(dir.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
    assert_eq!(
        pool.effective_budget(),
        Resources {
            cpu: 6,
            memory_bytes: 6 * GIB
        }
    );
    pool.capacity = 1;
    assert_eq!(
        pool.effective_budget(),
        Resources {
            cpu: 1,
            memory_bytes: 6 * GIB
        }
    );
    pool.priority = SchedulerPriority::Normal;
    assert_eq!(
        pool.effective_budget(),
        Resources {
            cpu: 1,
            memory_bytes: 8 * GIB
        }
    );
}

#[test]
fn quantized_memory_slack_never_exceeds_exact_byte_slack() {
    let u = MEMORY_QUANTUM;
    assert!(can_pass_quantized(
        120 * u,
        &[54 * u, 54 * u],
        &[54 * u],
        10 * u,
        u
    ));
    assert!(!can_pass_quantized(u64::MAX, &[65535 * u], &[u], 1, u));
    let mut state = 73;
    let mut accepted = 0;
    for _ in 0..2000 {
        let cap = sim_random(&mut state, 2, 120) * u + sim_random(&mut state, 1, u - 1);
        let live = [
            sim_random(&mut state, 1, cap / 2),
            sim_random(&mut state, 1, cap / 2),
        ];
        let older = [
            sim_random(&mut state, 1, cap),
            sim_random(&mut state, 1, cap),
        ];
        let charge = sim_random(&mut state, 1, cap / 8);
        if can_pass_quantized(cap, &live, &older, charge, u) {
            accepted += 1;
            let mut prefix = 0;
            let mut items = live.to_vec();
            for head in older {
                prefix += head;
                let free = cap - live.iter().sum::<u64>();
                let slack = (0..(1 << items.len()))
                    .filter_map(|mask| {
                        let removed: u64 = items
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| mask & (1 << i) != 0)
                            .map(|(_, w)| *w)
                            .sum();
                        (free + removed).checked_sub(prefix)
                    })
                    .min()
                    .unwrap();
                assert!(charge <= slack);
                items.push(head);
            }
        }
    }
    assert!(accepted > 0);
}

fn executable_link(name: &str) -> Demand {
    Demand::new(name, true).with_link_profile(&["--crate-type".into(), "bin".into()])
}

/// Admits a copy of `app` on another thread, returning once it has been
/// refused. The thread returns the memory it was eventually charged.
fn refused_second_copy(dir: &std::path::Path) -> std::thread::JoinHandle<u64> {
    let dir = dir.to_path_buf();
    let (refused, waiting) = std::sync::mpsc::channel();
    let second = std::thread::spawn(move || {
        let pool = pool_at(&dir, 32, 100);
        let demand = executable_link("app");
        // Called after each refusal, which makes it the signal to wait for.
        let mut report = move |_| {
            let _ = refused.send(());
            None::<()>
        };
        let admission = pool.admit_spilling(&demand, None, Some(&mut report), false);
        assert!(matches!(admission, Admission::Local(Some(_))));
        demand.observation.get().unwrap().resources.memory_bytes
    });
    waiting
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the second copy was never refused");
    second
}

#[test]
fn a_second_copy_of_an_unmeasured_executable_waits_for_the_first_to_be_measured() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let admit = |demand: &Demand| pool.admit_unless_held(demand, None).unwrap();
    let first = executable_link("app");
    let held = admit(&first);
    // Another program is not held back by it, and neither is a build script:
    // every package's has the same name.
    drop(admit(&executable_link("other")));
    let script = admit(&executable_link("build_script_build"));
    drop(admit(&executable_link("build_script_build")));
    drop(script);

    let second = refused_second_copy(dir.path());
    pool.record_link_peak(
        &ledger_key(&first.name, true),
        900,
        true,
        first.profile.as_deref(),
    )
    .unwrap();
    drop(held);
    assert_eq!(second.join().unwrap(), 900);
}

#[test]
fn a_second_copy_starts_when_the_first_ends_unmeasured() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let held = pool
        .admit_unless_held(&executable_link("app"), None)
        .unwrap();
    let second = refused_second_copy(dir.path());
    drop(held);
    second.join().unwrap();
}

#[test]
fn a_program_does_not_wait_for_a_library_that_shares_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let library =
        Demand::new("app", true).with_link_profile(&["--crate-type".into(), "cdylib".into()]);
    let _held = pool.admit_unless_held(&library, None).unwrap();
    let demand = executable_link("app");
    let plan = pool.demand_vector(&demand);
    let mut state = AdmissionState::new(0);
    state.unmeasured_program = demand.unmeasured_program(plan.source);
    assert!(state.unmeasured_program.is_some());
    let attempt = pool
        .try_admit_state(plan.resources, plan.weight, None, &mut state, Some(&demand))
        .unwrap();
    assert!(attempt.is_some());
}

#[test]
fn cargo_arguments_decide_which_links_wait_for_a_first_measurement() {
    let waits = |name: &str, arguments: &[&str]| {
        let arguments: Vec<_> = arguments.iter().map(std::ffi::OsString::from).collect();
        Demand::new(name, true)
            .with_link_profile(&arguments)
            .unmeasured_program("link-floor")
            .is_some()
    };
    assert!(waits("app", &["--crate-type", "bin"]));
    // A `harness = false` test or benchmark names no crate type.
    assert!(waits("own", &["--cfg", "test"]));
    assert!(!waits("suite", &["--test"]));
    assert!(!waits("plugin", &["--crate-type", "cdylib"]));
    // A build script in a file of its own is named after that file.
    assert!(!waits("build_script_main", &["--crate-type", "bin"]));
}

#[test]
fn a_copy_planned_before_the_first_was_measured_is_planned_again() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let demand = executable_link("app");
    let plan = pool.demand_vector(&demand);
    let mut state = AdmissionState::new(0);
    state.unmeasured_program = demand.unmeasured_program(plan.source);
    // The first copy ends between this plan and the attempt to admit it.
    pool.record_link_peak(
        &ledger_key(&demand.name, true),
        900,
        true,
        demand.profile.as_deref(),
    )
    .unwrap();
    let attempt = pool
        .try_admit_state(plan.resources, plan.weight, None, &mut state, Some(&demand))
        .unwrap();
    assert!(attempt.is_none());
}

#[test]
fn a_copy_planned_before_a_failure_raised_the_charge_is_planned_again() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let demand = executable_link("app");
    let plan = pool.demand_vector(&demand);
    let attempt = || {
        let mut state = AdmissionState::new(0);
        state.unmeasured_program = demand.unmeasured_program(plan.source);
        pool.try_admit_state(plan.resources, plan.weight, None, &mut state, Some(&demand))
            .unwrap()
    };
    let fail = |peak| {
        pool.record_link_measurement(
            &ledger_key(&demand.name, true),
            Some(peak),
            true,
            demand.profile.as_deref(),
            None,
            Some(false),
        )
        .unwrap();
    };
    // Nothing the plan asked for has changed.
    fail(150);
    assert!(attempt().is_some());
    fail(350);
    assert!(attempt().is_none());
}

#[test]
fn neither_a_build_script_nor_a_library_is_held_to_the_executable_floor() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let library =
        Demand::new("app", true).with_link_profile(&["--crate-type".into(), "cdylib".into()]);
    pool.record_link_peak(
        &ledger_key(&library.name, true),
        3,
        true,
        library.profile.as_deref(),
    )
    .unwrap();
    let script = pool.demand_vector(&executable_link("build_script_build"));
    assert_eq!(script.resources.memory_bytes, 3);
    // The library's measurement is not the same-named program's.
    let program = executable_link("app");
    let plan = pool.demand_vector(&program);
    assert_eq!(plan.source, "link-floor");
    assert_eq!(plan.resources.memory_bytes, LINK_WEIGHT * 100);
    assert!(program.unmeasured_program(plan.source).is_some());
}

#[test]
fn a_failed_compile_does_not_count_as_a_programs_first_measurement() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let program = executable_link("app");
    let key = ledger_key(&program.name, true);
    let record = |peak: u64, linked: Option<bool>| {
        pool.record_link_measurement(
            &key,
            Some(peak),
            true,
            program.profile.as_deref(),
            None,
            linked,
        )
        .unwrap();
    };
    let planned = || {
        let plan = pool.demand_vector(&program);
        let waits = program.unmeasured_program(plan.source).is_some();
        (plan.resources.memory_bytes, waits)
    };
    record(150, Some(false));
    assert_eq!(planned(), (LINK_WEIGHT * 100, true));
    // What it reached still counts when that is more than the floor. The
    // floor source charges whole permits.
    record(350, Some(false));
    assert_eq!(planned(), (400, true));
    // The report shows what admission charges.
    let report = scheduler_snapshot(dir.path(), 32, 100, true);
    let entry = report
        .entries
        .iter()
        .find(|entry| entry.key == key)
        .unwrap();
    assert_eq!(
        (entry.source, entry.charge_bytes),
        ("link-floor", Some(400))
    );
    // A successful compile is a measurement, sampled or not.
    record(120, Some(true));
    assert_eq!(planned(), (350, false));
    // A later failure restores the protection when nothing else vouches for
    // the figure, as after an upgrade or an older writer dropping the mark.
    record(360, Some(false));
    assert_eq!(planned(), (400, true));
    // Once a link has been sampled, failures do not take it back.
    pool.record_link_peak(&key, 120, true, program.profile.as_deref())
        .unwrap();
    record(400, Some(false));
    assert!(!planned().1);
}

#[test]
fn a_harness_shares_its_programs_failures_but_not_its_floor() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let link = |arguments: &[&str]| {
        let arguments: Vec<_> = arguments.iter().map(std::ffi::OsString::from).collect();
        Demand::new("app", true).with_link_profile(&arguments)
    };
    let program = executable_link("app");
    let harness = link(&["--crate-name", "app", "--test"]);
    let library = link(&["--crate-name", "app", "--crate-type", "lib"]);
    assert_eq!(
        ledger_key(&harness.name, true),
        ledger_key(&program.name, true)
    );
    // A failed harness compile is no measurement of the program either. A
    // library's history is its own.
    assert_eq!(harness.link_outcome(false), Some(false));
    assert_eq!(program.link_outcome(false), Some(false));
    assert_eq!(library.link_outcome(false), None);
    assert_eq!(library.link_outcome(true), Some(true));

    pool.record_link_measurement(
        &ledger_key(&harness.name, true),
        Some(150),
        true,
        harness.profile.as_deref(),
        None,
        harness.link_outcome(false),
    )
    .unwrap();
    assert_eq!(pool.demand_vector(&harness).resources.memory_bytes, 150);
    assert_eq!(
        pool.demand_vector(&program).resources.memory_bytes,
        LINK_WEIGHT * 100
    );
}

#[test]
fn an_unmeasured_executable_is_not_charged_less_than_the_floor_by_other_links() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let link = |name: &str, arguments: &[&str]| {
        let arguments: Vec<_> = arguments.iter().map(std::ffi::OsString::from).collect();
        Demand::new(name, true).with_link_profile(&arguments)
    };
    let program = ["--crate-type", "bin"];
    let small = link(
        "small",
        &["--crate-type", "staticlib", "--crate-type", "rlib"],
    );
    let profile = small.profile.clone();
    pool.record_link_peak(&ledger_key(&small.name, true), 3, true, profile.as_deref())
        .unwrap();

    let plan = pool.demand_vector(&link("app", &program));
    assert_eq!(plan.source, "link-floor");
    assert_eq!(plan.resources.memory_bytes, LINK_WEIGHT * 100);
    // A test harness, one of many in a cold build, still borrows.
    let plan = pool.demand_vector(&link("suite", &["--test"]));
    assert_eq!(
        (plan.source, plan.resources.memory_bytes),
        ("link-window", 3)
    );
    // `cargo rustc -- --test` names a crate type for its harness too.
    let harness = link("harness", &["--crate-type", "bin", "--test"]);
    assert_eq!(pool.demand_vector(&harness).source, "link-window");
    // Its own measurement takes a program below the floor.
    let measured = link("app", &program);
    pool.record_link_peak(
        &ledger_key(&measured.name, true),
        5,
        true,
        profile.as_deref(),
    )
    .unwrap();
    assert_eq!(pool.demand_vector(&measured).resources.memory_bytes, 5);
    // A heavier neighbor still raises a program's guess above the floor.
    pool.record_link_peak(
        &ledger_key(&small.name, true),
        301,
        true,
        profile.as_deref(),
    )
    .unwrap();
    let plan = pool.demand_vector(&link("other", &program));
    assert_eq!(
        (plan.source, plan.resources.memory_bytes),
        ("link-window", 301)
    );
}

#[test]
fn demand_vectors_keep_mode_link_window_and_nextest_predictions_in_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 32, 100);
    let demand = compile_demand("crate", &["--emit=metadata"]);
    pool.record_peak("crate", 1000, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&demand, 200, false, true).unwrap();
    }
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.source, "window");
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 1,
            memory_bytes: 300
        }
    );
    assert_eq!(plan.weight, 3);
    for _ in 0..MIN_LINK_SAMPLES {
        pool.record_link_peak("known [link]", 301, true, None)
            .unwrap();
    }
    let plan = pool.demand_vector(&Demand::new("unknown", true));
    assert_eq!(plan.source, "link-window");
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 1,
            memory_bytes: 301
        }
    );
    assert_eq!(plan.weight, 4);
    pool.record_test_history("bin", "case", Some(123), Some(64))
        .unwrap();
    let plan = pool.demand_vector(&Demand::nextest("bin", "case"));
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 64,
            memory_bytes: 123
        }
    );
    assert_eq!(plan.weight, 32, "legacy charge retains its capacity clamp");
}

#[test]
fn exact_memory_budget_and_legacy_transport_defaults_are_conservative() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_test(dir.path());
    config.scheduler.enabled = true;
    config.scheduler.cpus = 8;
    config.scheduler.reserve_cpus = 2;
    config.scheduler.memory_bytes = Some(12001);
    let pool = Pool::from_config(&config).unwrap();
    let share = 12001 / 6.min(local_cpus(2));
    assert_eq!(pool.capacity, 6);
    assert_eq!(pool.bytes_per_permit, share);
    assert_eq!(pool.memory_capacity, 12001);
    assert_eq!(scheduler_report(&config).memory_capacity, 12001);
    let env = session_environment_with_jobs(&config, None);
    assert!(env.contains(&(SCHED_MEMORY_BYTES_ENV.into(), "12001".into())));
    assert!(env.contains(&(SCHED_SLOT_BYTES_ENV.into(), share.to_string())));
    assert!(env.contains(&(SCHED_SLOTS_ENV.into(), "6".into())));
    assert_eq!(
        Pool::new(dir.path().into(), 6, 2000, SchedulerPriority::Normal).memory_capacity,
        12000
    );
}

#[test]
fn old_and_new_readers_share_records_without_losing_legacy_charges() {
    #[derive(Deserialize)]
    struct OldLease {
        weight: u64,
        bytes_per_permit: u64,
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, GIB);
    pool.record_peak("measured", GIB + 1, false).unwrap();
    let mut demand = Demand::new("measured", false);
    demand.threads = Some(4);
    let permit = pool.admit(&demand).unwrap();
    let bytes = std::fs::read(&permit.path).unwrap();
    let old: OldLease = serde_json::from_slice(&bytes).unwrap();
    let new: Lease = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(old.weight, 4);
    assert_eq!(old.bytes_per_permit, GIB);
    assert!(old.weight >= new.resources().cpu);
    assert!(old.weight * old.bytes_per_permit >= new.resources().memory_bytes);
    // Strip the vector to stand in for an old process's live lease.
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value.as_object_mut().unwrap().remove("cpu");
    value.as_object_mut().unwrap().remove("memory_bytes");
    let legacy: Lease = serde_json::from_value(value).unwrap();
    assert_eq!(
        legacy.resources(),
        Resources {
            cpu: 4,
            memory_bytes: 4 * GIB
        }
    );
    let mut queued = None;
    pool.try_admit_named(
        Resources {
            cpu: 8,
            memory_bytes: GIB,
        },
        8,
        None,
        &mut queued,
        Some(&demand),
    )
    .unwrap();
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].cpu_cap, Some(8));
    assert_eq!(waiting[0].mem_cap, Some(8 * GIB));
    let snapshot = scheduler_snapshot(dir.path(), 8, GIB, true);
    assert!(snapshot.text().contains("charge=4 cores + 1.0 GiB"));
    let activity = snapshot
        .activity
        .iter()
        .find(|item| item.kind == "lease")
        .unwrap();
    assert_eq!(activity.charged_cpu, 4);
    assert_eq!(activity.charged_memory_bytes, GIB + 1);
}

#[test]
fn passing_protects_the_waiting_processes_smaller_memory_budget() {
    let u = MEMORY_QUANTUM;
    let mut older = sim_request(1, 0, 1, 1, ("host", 100), None).record;
    older.cpu = Some(1);
    older.memory_bytes = Some(6 * u);
    older.cpu_cap = Some(100);
    older.mem_cap = Some(10 * u);
    older.domain_memory_cap = Some(100 * u);
    let mut request = older.clone();
    request.ticket = 2;
    request.memory_bytes = Some(2 * u);
    request.mem_cap = Some(12 * u);
    let mut active = older.clone();
    active.memory_bytes = Some(4 * u);
    let live = vec![sim_lease(&active); 2];
    assert_eq!(
        admission_decision(100, &live, [&older].into_iter(), &request),
        AdmissionDecision::Waiting
    );
    assert_eq!(
        admission_decision(100, &live[1..], std::iter::empty(), &older),
        AdmissionDecision::Ordered
    );
}

#[test]
fn resource_admission_refuses_arithmetic_overflow() {
    assert!(!fits(u64::MAX, 1, u64::MAX));
    assert!(!fits(u64::MAX - 1, 2, u64::MAX));
    assert!(fits(0, u64::MAX, 1));
}

#[test]
fn new_processes_with_different_capacities_read_exact_oversize_memory() {
    let dir = tempfile::tempdir().unwrap();
    let small = pool_at(dir.path(), 8, GIB);
    let large = pool_at(dir.path(), 128, GIB);
    small.record_peak("oversize", 100 * GIB, false).unwrap();
    let demand = Demand::new("oversize", false);
    let held = small.admit(&demand).expect("oversize request runs alone");
    let records = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(records[0].weight, 8, "retain the old writer-capacity clamp");
    assert_eq!(
        records[0].resources(),
        Resources {
            cpu: 1,
            memory_bytes: 100 * GIB
        }
    );
    assert!(
        vector_attempt(&large, 1, 29 * GIB).is_none(),
        "the larger pool reads 100 GiB, not eight legacy permits"
    );
    let admitted = vector_attempt(&large, 1, 28 * GIB).expect("exactly the remaining memory fits");
    drop((held, admitted));
}

// Pure scalar policy and prediction copied from fe73826 for compatibility
// assertions. This reader deliberately knows no vector or exact-cap fields.
mod legacy {
    use super::*;
    include!("scheduler_legacy_tests.rs");
}

#[test]
fn old_reader_refuses_passing_a_new_memory_limited_domain_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, GIB);
    pool.pressure_domain = "host";
    pool.domain_capacity = 8;
    pool.domain_memory_capacity = local_memory_ceiling(16 * GIB, Some(5 * GIB));
    pool.legacy_domain_capacity = legacy_local_ceiling(16, GIB, 8, Some(5 * GIB));
    let first = vector_attempt(&pool, 1, GIB).unwrap();
    let second = vector_attempt(&pool, 1, GIB).unwrap();
    pool.record_peak("head", 3 * GIB, false).unwrap();
    let demand = Demand::new("head", false);
    let plan = pool.demand_vector(&demand);
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            plan.resources,
            plan.weight,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    let mut value = serde_json::to_value(&waiting[0]).unwrap();
    assert_eq!(value["domain_capacity"], 4);
    assert_eq!(value["domain_cpu_cap"], 8);
    assert_eq!(
        waiting[0].domain_budget(),
        Resources {
            cpu: 8,
            memory_bytes: pool.domain_memory_capacity
        }
    );
    let older: legacy::Waiting = serde_json::from_value(value.clone()).unwrap();
    let live: Vec<legacy::Lease> = scan_leases(&dir.path().join(LEASES_DIR))
        .unwrap()
        .into_iter()
        .map(|lease| serde_json::from_value(serde_json::to_value(lease).unwrap()).unwrap())
        .collect();
    let younger: legacy::Waiting = serde_json::from_value(serde_json::json!({
        "ticket": 2, "weight": 2, "bytes_per_permit": GIB / 2,
        "priority": "normal", "domain": "host", "domain_capacity": 8,
        "global_capacity": 16, "build": null,
    }))
    .unwrap();
    assert_eq!(
        legacy::admission_decision(16, &live, [&older].into_iter(), &younger),
        legacy::AdmissionDecision::Waiting
    );
    // The reviewer observed this unsafe pass before the legacy field was fixed.
    value["domain_capacity"] = serde_json::json!(8);
    let incorrect: legacy::Waiting = serde_json::from_value(value).unwrap();
    assert_eq!(
        legacy::admission_decision(16, &live, [&incorrect].into_iter(), &younger),
        legacy::AdmissionDecision::Passing
    );
    drop((first, second, queued));
}

#[test]
fn missing_exact_domain_caps_fall_back_to_the_legacy_scalar_on_both_axes() {
    let mut record = sim_request(1, 0, 3, 1, ("host", 4), None).record;
    record.bytes_per_permit = GIB;
    let mut value = serde_json::to_value(record).unwrap();
    value.as_object_mut().unwrap().remove("domain_cpu_cap");
    value.as_object_mut().unwrap().remove("domain_memory_cap");
    let mut record: Waiting = serde_json::from_value(value).unwrap();
    assert_eq!(record.domain_cpu_cap, None);
    assert_eq!(record.domain_memory_cap, None);
    assert_eq!(
        record.domain_budget(),
        Resources {
            cpu: 4,
            memory_bytes: 4 * GIB
        }
    );
    record.domain_cpu_cap = Some(8);
    record.domain_memory_cap = Some(17 * GIB / 4);
    assert_eq!(
        record.domain_budget(),
        Resources {
            cpu: 8,
            memory_bytes: 17 * GIB / 4
        }
    );
}

fn assert_legacy_record_fields(
    pool: &Pool,
    demand: Option<&Demand>,
    weight: u64,
    resources: Resources,
) {
    std::fs::write(pool.dir.join(PRIORITY_WAIT_STAMP), b"").unwrap();
    let held = vector_attempt(pool, pool.capacity, 0).unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(resources, weight, None, &mut queued, demand)
            .unwrap()
            .is_none()
    );
    let records = scan_waiters(&pool.dir.join(WAITERS_DIR)).unwrap();
    assert_eq!(records.len(), 1);
    let waiting = &records[0];
    let legacy_waiting: legacy::Waiting =
        serde_json::from_value(serde_json::to_value(waiting).unwrap()).unwrap();
    let name = demand.map(|d| d.name.clone());
    let mode = demand.map(|d| {
        d.compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&d.name, d.links))
    });
    let global = pool.capacity
        - if pool.priority == SchedulerPriority::Low {
            (pool.capacity / 4).max(1).min(pool.capacity - 1)
        } else {
            0
        };
    assert_eq!(
        serde_json::to_value(legacy_waiting).unwrap(),
        serde_json::json!({
            "name": name, "mode_key": mode, "ticket": 1, "weight": weight,
            "priority": pool.priority.as_str(), "domain": pool.pressure_domain,
            "domain_capacity": pool.legacy_domain_capacity, "global_capacity": global,
            "bytes_per_permit": pool.bytes_per_permit, "build": pool.build,
        })
    );
    assert_eq!(waiting.domain_cpu_cap, Some(pool.domain_capacity));
    assert_eq!(waiting.domain_memory_cap, Some(pool.domain_memory_capacity));
    assert_eq!(waiting.domain_budget().cpu, pool.domain_capacity);
    drop((held, queued));
    let permit = pool
        .try_admit_named(resources, weight, None, &mut None, demand)
        .unwrap()
        .unwrap();
    let lease: legacy::Lease =
        serde_json::from_slice(&std::fs::read(&permit.path).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(lease).unwrap(),
        serde_json::json!({
            "version": 1, "name": name, "mode_key": mode, "weight": weight,
            "priority": pool.priority.as_str(), "build_id": pool.build.as_ref().map(|(id, _)| id),
            "domain": pool.pressure_domain, "bytes_per_permit": pool.bytes_per_permit,
        })
    );
}

#[test]
fn legacy_lease_and_waiter_schema_is_preserved_across_estimator_demands_and_limits() {
    for (unit, local_cpus, local_memory) in [
        (GIB, 8, Some(5 * GIB)),
        (GIB / 2, 8, Some(5 * GIB)),
        (0, 8, Some(5 * GIB)),
        (GIB, 8, Some(64 * GIB)),
        (GIB, 32, Some(GIB)),
        (GIB, 32, None),
        (13, 32, Some(208)),
    ] {
        for priority in [SchedulerPriority::Normal, SchedulerPriority::Low] {
            let dir = tempfile::tempdir().unwrap();
            let mut pool = Pool::new(dir.path().into(), 16, unit, priority);
            assert_eq!(
                pool.legacy_domain_capacity,
                legacy::local_ceiling(
                    16,
                    unit,
                    default_capacity(),
                    crate::util::memory_total_bytes()
                )
            );
            pool.available_memory = || None;
            pool.pressure = false;
            std::fs::write(dir.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
            pool.pressure_domain = "host";
            pool.build = Some(("build".into(), 12));
            pool.domain_capacity = 16.min(local_cpus);
            // The old ceiling uses the rounded permit budget even when the
            // exact byte budget crosses the local-memory boundary.
            pool.memory_capacity = 16 * unit + u64::from(unit == 13);
            pool.domain_memory_capacity = local_memory_ceiling(pool.memory_capacity, local_memory);
            pool.legacy_domain_capacity = legacy_local_ceiling(16, unit, local_cpus, local_memory);
            assert_eq!(
                pool.legacy_domain_capacity,
                legacy::local_ceiling(16, unit, local_cpus, local_memory)
            );
            pool.record_peak("measured", 7 * GIB + 1, false).unwrap();
            let mode = compile_demand("mode", &["--emit=metadata"]);
            pool.record_peak("mode", 7 * GIB, false).unwrap();
            for _ in 0..3 {
                pool.record_compile(&mode, GIB + 1, false, true).unwrap();
            }
            pool.record_peak("measured-link", 3 * GIB + 1, true)
                .unwrap();
            for _ in 0..MIN_LINK_SAMPLES {
                pool.record_link_peak("window-sample [link]", 2 * GIB + 1, true, None)
                    .unwrap();
            }
            let suite = Demand::test("suite", None);
            pool.record_peak(&suite.name, 2 * GIB + 1, false).unwrap();
            pool.record_cpu(&suite.name, 3).unwrap();
            pool.record_test_history("bin", "case", Some(GIB + 1), Some(2))
                .unwrap();
            let mut measured = Demand::new("measured", false);
            measured.threads = Some(4);
            for demand in [
                Demand::new("cold", false),
                Demand::new("cold-link", true)
                    .with_link_profile(&[std::ffi::OsString::from("-Clto=fat")]),
                Demand::test("cold-suite", Some(3)),
                Demand::test("default-suite", None),
                Demand::nextest("cold-bin", "case"),
                measured,
                mode,
                Demand::new("measured-link", true),
                Demand::new("window-link", true),
                suite,
                Demand::nextest("bin", "case"),
            ] {
                // Request sizing retains the legacy calculation at the local
                // CPU ceiling, rather than the shared host capacity.
                let host_capacity = pool.capacity;
                pool.capacity = pool.domain_capacity;
                let expected = legacy::prediction(&pool, &demand);
                pool.capacity = host_capacity;
                let plan = pool.demand_vector(&demand);
                if demand.compile_mode.is_none() && !demand.links {
                    assert_eq!((plan.weight, plan.predicted), (expected.0, expected.1));
                }
                assert_legacy_record_fields(&pool, Some(&demand), plan.weight, plan.resources);
            }
            let memory = (unit > 0).then_some(3 * unit + 1);
            let reservation_weight = 2.max(memory.map_or(0, |bytes| bytes.div_ceil(unit)));
            assert_eq!(
                pool.reservation_weight(Some(2), memory).unwrap(),
                reservation_weight
            );
            assert_legacy_record_fields(
                &pool,
                None,
                reservation_weight,
                Resources {
                    cpu: 2,
                    memory_bytes: memory.unwrap_or(0),
                },
            );
        }
    }
}

fn mixed_legacy_pass_fixture() -> (Vec<Lease>, Waiting, Waiting) {
    let mut head = sim_request(1, 0, 4, 1, ("host", 12), None).record;
    head.bytes_per_permit = GIB;
    head.global_capacity = Some(12);
    let mut request = head.clone();
    request.ticket = 2;
    request.weight = 1;
    request.cpu = Some(1);
    request.memory_bytes = Some(GIB);
    let live = [(4, 1), (1, 4), (2, 2)]
        .map(|(cpu, mem)| {
            let mut record = request.clone();
            record.weight = cpu.max(mem);
            record.cpu = Some(cpu);
            record.memory_bytes = Some(mem * GIB);
            sim_lease(&record)
        })
        .to_vec();
    (live, head, request)
}

#[test]
fn mixed_legacy_waiter_requires_scalar_and_vector_slack() {
    let (live, head, request) = mixed_legacy_pass_fixture();
    // Marking the head as a new writer leaves the vector-only policy in place.
    let mut vector_head = head.clone();
    vector_head.cpu = Some(4);
    vector_head.memory_bytes = Some(4 * GIB);
    assert_eq!(
        admission_decision(12, &live, [&vector_head].into_iter(), &request),
        AdmissionDecision::Passing
    );
    assert_eq!(
        admission_decision(12, &live, [&head].into_iter(), &request),
        AdmissionDecision::Waiting
    );
    // The weight-2 completion frees exactly enough scalar room without a passer.
    let old_head: legacy::Waiting =
        serde_json::from_value(serde_json::to_value(&head).unwrap()).unwrap();
    let mut remaining: Vec<legacy::Lease> = live[..2]
        .iter()
        .map(|lease| serde_json::from_value(serde_json::to_value(lease).unwrap()).unwrap())
        .collect();
    assert_eq!(
        legacy::admission_decision(12, &remaining, std::iter::empty(), &old_head),
        legacy::AdmissionDecision::Ordered
    );
    remaining
        .push(serde_json::from_value(serde_json::to_value(sim_lease(&request)).unwrap()).unwrap());
    assert_eq!(
        legacy::admission_decision(12, &remaining, std::iter::empty(), &old_head),
        legacy::AdmissionDecision::Waiting
    );
    // Scalar slack alone is insufficient when the exact CPU ceiling is tighter.
    let mut tight = request.clone();
    tight.cpu_cap = Some(11);
    tight.domain_capacity = 20;
    assert!(can_pass_waiters(20, &[4, 4, 2], &[4], 1));
    let mut roomy_head = head.clone();
    roomy_head.global_capacity = Some(20);
    roomy_head.domain_capacity = 20;
    assert_eq!(
        admission_decision(20, &live, [&roomy_head].into_iter(), &tight),
        AdmissionDecision::Waiting
    );
    let mut roomy = request.clone();
    roomy.global_capacity = Some(20);
    roomy.domain_capacity = 20;
    roomy_head.domain_capacity = 20;
    assert_eq!(
        admission_decision(20, &live, [&roomy_head].into_iter(), &roomy),
        AdmissionDecision::Passing
    );
}

#[test]
fn mixed_legacy_waiter_blocks_passer_in_real_pool() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 12, GIB);
    pool.pressure_domain = "host";
    let held: Vec<_> = [(4, 1), (1, 4), (2, 2)]
        .into_iter()
        .map(|(cpu, mem)| pool.reserve(Some(cpu), Some(mem * GIB)).unwrap())
        .collect();
    let (live, head, request) = mixed_legacy_pass_fixture();
    let waiters = dir.path().join(WAITERS_DIR);
    std::fs::create_dir_all(&waiters).unwrap();
    let _head_guard = pool
        .lock_record(&waiters, &serde_json::to_vec(&head).unwrap(), None)
        .unwrap();
    let mut vector_head = head.clone();
    vector_head.cpu = Some(4);
    vector_head.memory_bytes = Some(4 * GIB);
    assert_eq!(
        admission_decision(12, &live, [&vector_head].into_iter(), &request),
        AdmissionDecision::Passing
    );
    assert!(pool.try_admit_queued(1, None, &mut None).unwrap().is_none());
    drop(_head_guard);
    let _vector_head_guard = pool
        .lock_record(&waiters, &serde_json::to_vec(&vector_head).unwrap(), None)
        .unwrap();
    assert!(pool.try_admit_queued(1, None, &mut None).unwrap().is_some());
    drop(held);
}

#[test]
fn mixed_version_passes_preserve_legacy_waiters_in_counterfactuals() {
    let mut total_passes = 0;
    for seed in 0..512_u64 {
        let mut state = seed + 1;
        let capacity = sim_random(&mut state, 8, 24);
        let mut make_record = |ticket| {
            let unit = GIB * sim_random(&mut state, 1, 2);
            let weight = sim_random(&mut state, 1, 4);
            let mut record = sim_request(
                ticket,
                0,
                weight,
                1,
                ("host", capacity),
                Some(("build", capacity)),
            )
            .record;
            record.global_capacity = Some(sim_random(&mut state, 8, capacity));
            record.bytes_per_permit = unit;
            // Every third waiter is genuinely legacy-only. New records keep
            // a conservative scalar weight but vary their dominant resource.
            if ticket % 3 != 1 {
                record.cpu = Some(sim_random(&mut state, 1, weight));
                record.memory_bytes = Some(sim_random(&mut state, 1, weight) * unit);
            }
            record
        };
        let initial: Vec<_> = (0..3).map(|_| (1, make_record(0))).collect();
        let mut requests: Vec<_> = (1..=12)
            .map(|ticket| SimRequest {
                arrival: 0,
                duration: 1,
                record: make_record(ticket),
            })
            .collect();
        // Different completion times exercise every admitted passer's fork.
        let initial: Vec<_> = initial
            .into_iter()
            .map(|(_, record)| (sim_random(&mut state, 1, 20), record))
            .collect();
        for request in &mut requests {
            request.duration = sim_random(&mut state, 1, 20);
        }
        let mut simulation = AdmissionSimulation::new(capacity, &initial, &requests);
        simulation.legacy_readers = true;
        simulation.queue = (0..requests.len()).collect();
        while !simulation.queue.is_empty() {
            simulation.expire();
            total_passes += simulation.step(SimPolicy::TodayOrPass, Some(true));
            if !simulation.queue.is_empty() {
                simulation.now = *simulation
                    .finishes
                    .iter()
                    .min()
                    .expect("live work unblocks queue");
            }
        }
    }
    eprintln!("mixed-version seeds 0..512: {total_passes} passes checked");
    assert!(
        total_passes > 0,
        "mixed-version workloads must exercise passing"
    );
}

#[test]
fn legacy_waiter_scalar_slack_uses_its_units_and_each_shared_ceiling() {
    for scope in [
        "global",
        "missing-global",
        "domain",
        "build",
        "changed-unit",
    ] {
        let (mut live, mut head, mut request) = mixed_legacy_pass_fixture();
        head.global_capacity = Some(20);
        head.domain_capacity = 20;
        request.global_capacity = Some(20);
        request.domain_capacity = 20;
        match scope {
            "global" => head.global_capacity = Some(12),
            "missing-global" => head.global_capacity = None,
            "domain" => head.domain_capacity = 12,
            "build" => {
                head.build = Some(("build".into(), 12));
                request.build = Some(("build".into(), 20));
                for lease in &mut live {
                    lease.build_id = Some("build".into());
                }
            }
            "changed-unit" => {
                // The head's half-sized units double every lease and the
                // passer, while retaining the CPU floor of its own weight.
                head.bytes_per_permit = GIB / 2;
                head.weight = 8;
                head.global_capacity = Some(24);
                head.domain_capacity = 40;
            }
            _ => unreachable!(),
        }
        let fallback = if scope == "missing-global" { 12 } else { 20 };
        let mut vector_head = head.clone();
        vector_head.cpu = Some(head.weight);
        vector_head.memory_bytes = Some(head.weight * head.bytes_per_permit);
        assert_eq!(
            admission_decision(fallback, &live, [&vector_head].into_iter(), &request),
            AdmissionDecision::Passing,
            "vector policy: {scope}"
        );
        assert_eq!(
            admission_decision(fallback, &live, [&head].into_iter(), &request),
            AdmissionDecision::Waiting,
            "scalar policy: {scope}"
        );
    }
}

#[test]
fn calibrated_windows_preserve_legacy_ledger_fields_against_f47d416() {
    for unit in [0, 10, 100, 1000] {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old = pool_at(old_dir.path(), 100, unit);
        let new = pool_at(new_dir.path(), 100, unit);
        for (index, (peak, oom, success, wrapped)) in [
            (1, false, true, false),
            (99, false, true, false),
            (200, false, false, false),
            (81, false, true, true),
            (1000, false, true, false),
            (81, false, true, false),
            (81, false, true, false),
            (81, false, true, false),
            (80, true, false, false),
            (1200, false, true, true),
            (900, true, false, true),
            (1, true, false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut demand = compile_demand(
                "crate",
                if index % 2 == 0 {
                    &["--emit=metadata"]
                } else {
                    &[]
                },
            );
            demand.count_compile_samples = !wrapped;
            legacy::record_compile(&old, &demand, peak, oom, success).unwrap();
            new.record_compile(&demand, peak, oom, success).unwrap();
            let before = read_ledger(&old.ledger_path());
            let after = read_ledger(&new.ledger_path());
            assert_eq!(before.crates, after.crates, "step={index}, unit={unit}");
            assert_eq!(before.compile_samples, after.compile_samples);
            assert_eq!(before.link_peaks, after.link_peaks);
            assert_eq!(before.profile_link_peaks, after.profile_link_peaks);
        }
        for peak in [1000, 200, 300, 400, 200, 1].into_iter().cycle().take(40) {
            for (key, links, profile) in [
                ("crate [link]", true, None),
                ("other [opt3] [link]", true, Some("opt3")),
                ("suite [test]", false, None),
            ] {
                legacy::record_link_peak(&old, key, peak, links, profile).unwrap();
                new.record_link_peak(key, peak, links, profile).unwrap();
                let before = read_ledger(&old.ledger_path());
                let after = read_ledger(&new.ledger_path());
                assert_eq!(before.crates, after.crates);
                assert_eq!(before.compile_samples, after.compile_samples);
                assert_eq!(before.link_peaks, after.link_peaks);
                assert_eq!(before.profile_link_peaks, after.profile_link_peaks);
            }
        }
    }
}

#[test]
fn calibrated_compile_oom_windows_roll_and_residual_features_are_frozen() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    pool.record_compile(&demand, 200, false, true).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key],
        vec![200]
    );
    pool.demand_vector(&demand);
    // A concurrent completion changes the window after this plan was admitted.
    let concurrent = compile_demand("crate", &[]);
    pool.record_compile(&concurrent, 100, false, true).unwrap();
    pool.record_compile(&demand, 400, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert!((ledger.memory_residuals["compile"].last().unwrap() - 2.0_f64.ln()).abs() < 1e-12);
    pool.record_compile(&demand, 900, true, false).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows[key], vec![200, 100, 400, 1800]);
    calibrate_kind(&pool, "compile");
    assert!(pool.demand_vector(&demand).resources.memory_bytes >= 1800);
    let mut wrapped = compile_demand("crate", &[]);
    wrapped.count_compile_samples = false;
    pool.record_compile(&wrapped, 9999, false, true).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key],
        vec![200, 100, 400, 1800]
    );
    pool.record_compile(&wrapped, 2000, true, false).unwrap();
    assert_eq!(
        read_ledger(&pool.ledger_path()).memory_windows[key].last(),
        Some(&4000)
    );
    for _ in 0..16 {
        pool.record_compile(&demand, 100, false, true).unwrap();
    }
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows[key], vec![100; 16]);
    assert!(pool.demand_vector(&demand).resources.memory_bytes < 1800);
    assert_eq!(ledger.crates["crate"], 9999);
}

#[test]
fn calibrated_link_hierarchy_and_wrapped_failures_preserve_legacy_windows() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = Demand::new("crate", true);
    assert_eq!(pool.demand_vector(&demand).source, "link-floor");
    pool.record_link_measurement("crate [link]", Some(300), true, None, None, Some(true))
        .unwrap();
    assert_eq!(pool.demand_vector(&demand).source, "legacy");
    assert_eq!(pool.demand_vector(&demand).resources.memory_bytes, 300);
    assert!(
        !read_ledger(&pool.ledger_path())
            .memory_windows
            .contains_key("crate [link]")
    );
    pool.record_link_measurement(
        "crate [link]",
        Some(200),
        true,
        None,
        Some(memory::Sample {
            peak: 200,
            features: None,
            calibrate: true,
        }),
        Some(true),
    )
    .unwrap();
    calibrate_kind(&pool, "link");
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.source, "window");
    // One sample of its own: held to its legacy 300 bytes, not the 904-byte bound.
    assert_eq!(plan.resources.memory_bytes, 300);
    pool.record_link_measurement(
        "crate [link]",
        Some(1000),
        true,
        None,
        Some(memory::Sample {
            peak: 1000,
            features: demand.memory_features.take(),
            calibrate: false,
        }),
        Some(true),
    )
    .unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(ledger.memory_windows["crate [link]"], vec![200, 1000]);
    assert!(!ledger.memory_residuals.contains_key("link"));
    let profiled = Demand::new("new", true).with_link_profile(&["-Clto=fat".into()]);
    assert_eq!(pool.demand_vector(&profiled).source, "link-floor");
}

#[test]
fn calibrated_stats_show_window_math_and_kind_calibration() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let demand = compile_demand("crate", &[]);
    pool.record_compile(&demand, 100, false, true).unwrap();
    calibrate_kind(&pool, "compile");
    let report = scheduler_snapshot(dir.path(), 100, 100, true);
    let json = serde_json::to_value(&report).unwrap();
    let entry = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["key"] == demand.compile_mode.as_ref().unwrap().as_str())
        .unwrap();
    assert_eq!(entry["n"], 1);
    assert_eq!(entry["window_max_bytes"], 100);
    assert_eq!(entry["bound_bytes"], 452);
    // One sample of its own: a light crate is held to the one-permit default.
    assert_eq!(entry["charge_bytes"], 100);
    assert_eq!(entry["source"], "window");
    assert_eq!(
        json["memory_calibration"][0]["sigma_pool"],
        0.5002389229311026
    );
    assert_eq!(json["memory_calibration"][0]["target_p"], 0.95);
    assert_eq!(json["memory_calibration"][0]["residual_count"], 0);
    let text = report.text();
    assert!(
        text.contains("n=1, window max=100 B, bound=452 B"),
        "{text}"
    );
    assert!(text.contains("sigma_pool=0.500000, residuals=0, p=0.95"));
}

#[test]
fn native_filename_collisions_keep_the_legacy_maximum_and_never_teach_windows() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    for name in ["cc:common.cpp", "other-plain-key"] {
        let demand = Demand::new(name, false);
        assert_eq!(pool.demand_vector(&demand).source, "legacy");
        assert_eq!(pool.demand_vector(&demand).resources.memory_bytes, unit);
        for peak in std::iter::once(GIB).chain(std::iter::repeat_n(unit, 16)) {
            pool.record_link_measurement(
                name,
                ledger_peak(peak, false, false, true, unit),
                false,
                None,
                Some(memory::Sample {
                    peak,
                    features: None,
                    calibrate: true,
                }),
                Some(true),
            )
            .unwrap();
        }
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(pool.ledger_path()).unwrap()).unwrap();
        assert!(
            !stored["memory_windows"]
                .as_object()
                .unwrap()
                .contains_key(name)
        );
        assert!(stored["memory_log_ratios"].as_object().unwrap().is_empty());
        // Even stale windows from the previous implementation must not retire
        // the filename's maximum or influence the pooled spread on read.
        let mut ledger = read_ledger(&pool.ledger_path());
        ledger.memory_windows.insert(name.into(), vec![unit; 16]);
        std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
        let plan = pool.demand_vector(&demand);
        assert_eq!(plan.predicted, Some(GIB));
        assert_eq!(plan.resources.memory_bytes, GIB);
        assert_eq!(plan.source, "legacy");
        let ledger = read_ledger(&pool.ledger_path());
        assert!(!ledger.memory_windows.contains_key(name));
        assert!(ledger.memory_residuals.is_empty());
        let report = scheduler_snapshot(dir.path(), 100, unit, true);
        let entry = report.entries.iter().find(|e| e.key == name).unwrap();
        assert_eq!(entry.charge_bytes, Some(GIB));
        assert_eq!(entry.source, "legacy");
        assert_eq!(entry.n, 0);
    }
}

#[test]
fn a_cold_compile_does_not_calibrate_from_another_completion_while_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let waiting = compile_demand("crate", &[]);
    assert_eq!(pool.demand_vector(&waiting).source, "default");
    let first = compile_demand("crate", &[]);
    pool.record_compile(&first, 200, false, true).unwrap();
    pool.record_compile(&waiting, 300, false, true).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    assert_eq!(
        ledger.memory_windows[waiting.compile_mode.as_ref().unwrap()],
        vec![200, 300]
    );
    assert!(ledger.memory_residuals.is_empty());
}

#[test]
fn missing_windows_consult_legacy_keys_before_siblings_and_profile_links() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    let heavy_link = Demand::new("heavy", true).with_link_profile(&[]);
    let mode = compile_demand("crate", &["--emit=metadata"]);
    let sibling = compile_demand("crate", &["--emit=mir"]);
    pool.record_link_peak(
        &ledger_key(&heavy_link.name, true),
        GIB,
        true,
        heavy_link.profile.as_deref(),
    )
    .unwrap();
    for _ in 0..16 {
        pool.record_link_peak("tiny [link]", unit, true, heavy_link.profile.as_deref())
            .unwrap();
        pool.record_compile(&sibling, unit, false, true).unwrap();
    }
    pool.record_peak("crate", 2 * GIB, false).unwrap();
    for _ in 0..3 {
        pool.record_compile(&mode, GIB, false, true).unwrap();
    }
    let mut ledger = read_ledger(&pool.ledger_path());
    // Reproduce eviction without dropping the sibling or profile windows.
    ledger
        .memory_windows
        .remove(&ledger_key(&heavy_link.name, true));
    ledger
        .memory_windows
        .remove(mode.compile_mode.as_ref().unwrap());
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    for (demand, expected) in [(&heavy_link, GIB), (&mode, GIB + GIB / 2)] {
        let plan = pool.demand_vector(demand);
        assert_eq!(plan.source, "legacy");
        assert_eq!(plan.resources.memory_bytes, expected);
        let report = scheduler_snapshot(dir.path(), 100, unit, true);
        let key = demand
            .compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&demand.name, true));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap();
        assert_eq!(entry.source, plan.source);
        assert_eq!(entry.charge_bytes, plan.predicted);
    }
}

#[test]
fn an_old_writer_rewrite_preserves_at_least_f47d416_mode_and_link_charges() {
    let dir = tempfile::tempdir().unwrap();
    let unit = 1024 * 1024;
    let pool = pool_at(dir.path(), 100, unit);
    let mut demands = Vec::new();
    // Include untrusted modes (1/2 samples), trusted modes, and different
    // profile links. Old charges include the original headroom/capping rule.
    for count in 1..=4 {
        let name = format!("crate{count}");
        pool.record_peak(&name, 2 * GIB, false).unwrap();
        let mode = compile_demand(&name, &["--emit=metadata"]);
        for _ in 0..count {
            pool.record_compile(&mode, GIB, false, true).unwrap();
        }
        demands.push(mode);
    }
    for flags in [vec![], vec!["-Clto=fat".into()]] {
        let link = Demand::new("heavy", true).with_link_profile(&flags);
        pool.record_link_peak(
            &ledger_key(&link.name, true),
            GIB,
            true,
            link.profile.as_deref(),
        )
        .unwrap();
        for _ in 0..16 {
            pool.record_link_peak("tiny [link]", unit, true, link.profile.as_deref())
                .unwrap();
        }
        demands.push(link);
    }
    // Include the unrelated small link too: check every recorded link key.
    demands.push(Demand::new("tiny", true));
    let mut json = serde_json::to_value(read_ledger(&pool.ledger_path())).unwrap();
    let object = json.as_object_mut().unwrap();
    object.remove("memory_windows");
    object.remove("memory_residuals");
    assert!(!object.contains_key("pooled_spreads"));
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&json).unwrap()).unwrap();
    let report = scheduler_snapshot(dir.path(), 100, unit, true);
    for demand in demands {
        let (_, old_charge, _) = legacy::prediction(&pool, &demand);
        let plan = pool.demand_vector(&demand);
        assert!(
            plan.predicted.unwrap() >= old_charge.unwrap(),
            "{}",
            demand.name
        );
        assert_eq!(plan.source, "legacy");
        let key = demand
            .compile_mode
            .clone()
            .unwrap_or_else(|| ledger_key(&demand.name, true));
        let entry = report
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap();
        assert_eq!(entry.source, plan.source);
        assert_eq!(entry.charge_bytes, plan.predicted);
    }
    assert!(read_ledger(&pool.ledger_path()).memory_windows.is_empty());
}

#[test]
fn sibling_residuals_only_use_frozen_successful_unwrapped_admissions() {
    for (succeeded, oom, wrapped) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool_at(dir.path(), 100, 100);
        let sibling = compile_demand("crate", &["--emit=metadata"]);
        pool.record_compile(&sibling, 200, false, true).unwrap();
        let mut demand = compile_demand("crate", &[]);
        demand.count_compile_samples = !wrapped;
        assert_eq!(pool.demand_vector(&demand).source, "sibling");
        let features = demand.sibling_features.get().unwrap();
        assert_eq!(demand.memory_features.get().unwrap().scale, 0.0);
        // A concurrent completion changes both windows before this admission
        // finishes. Neither residual history may use those newer features.
        pool.record_compile(&sibling, 1000, false, true).unwrap();
        let concurrent = compile_demand("crate", &[]);
        pool.record_compile(&concurrent, 250, false, true).unwrap();
        let own_residual_count = read_ledger(&pool.ledger_path())
            .memory_residuals
            .get("compile")
            .map_or(0, Vec::len);
        pool.record_compile(&demand, 300, oom, succeeded).unwrap();
        let ledger = read_ledger(&pool.ledger_path());
        assert_eq!(
            ledger.memory_residuals.get("compile").map_or(0, Vec::len),
            own_residual_count
        );
        if succeeded && !oom && !wrapped {
            assert_eq!(ledger.sibling_residuals.len(), 1);
            assert!(
                (ledger.sibling_residuals[0] - (300.0_f64.ln() - features.mean) / features.scale)
                    .abs()
                    < 1e-12
            );
            assert_eq!(
                ledger.memory_windows[demand.compile_mode.as_ref().unwrap()].last(),
                Some(&300)
            );
        } else {
            assert!(ledger.sibling_residuals.is_empty());
        }
        // Direct recording and an own-window admission do not train siblings.
        let count = ledger.sibling_residuals.len();
        let own = compile_demand("crate", &[]);
        assert_eq!(pool.demand_vector(&own).source, "window");
        assert!(own.sibling_features.get().is_none());
        pool.record_compile(&own, 400, false, true).unwrap();
        assert_eq!(
            read_ledger(&pool.ledger_path()).sibling_residuals.len(),
            count
        );
        let report = scheduler_snapshot(dir.path(), 100, 100, true);
        let calibration = report
            .memory_calibration
            .iter()
            .find(|c| c.kind == "compile-sibling")
            .unwrap();
        assert_eq!(calibration.residual_count, count);
        assert_eq!(calibration.sigma_pool, 0.5);
        assert!(
            report
                .text()
                .contains("compile-sibling: between_mode_spread=0.500000")
        );
    }
}

#[test]
fn sibling_stats_include_the_bound_for_an_unsampled_active_mode() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 100, 100);
    let sibling = compile_demand("crate", &["--emit=metadata"]);
    pool.record_compile(&sibling, 200, false, true).unwrap();
    let demand = compile_demand("crate", &[]);
    let mode = demand.compile_mode.as_ref().unwrap();
    // Active modes need not have a ledger key yet.
    std::fs::create_dir_all(dir.path().join(WAITERS_DIR)).unwrap();
    std::fs::write(
        dir.path().join(WAITERS_DIR).join("active.json"),
        serde_json::to_vec(&serde_json::json!({
            "pid": std::process::id(), "weight": 2, "ticket": 1,
            "name": "crate", "mode_key": mode,
            "bytes_per_permit": 100, "domain": "test",
            "domain_capacity": 100, "priority": "background", "build": null
        }))
        .unwrap(),
    )
    .unwrap();
    let report = scheduler_snapshot(dir.path(), 100, 100, true);
    let entry = report.entries.iter().find(|e| &e.key == mode).unwrap();
    let ledger = read_ledger(&pool.ledger_path());
    let estimate = memory::sibling_estimate(&ledger, "crate", 100).unwrap();
    assert_eq!(entry.source, "sibling");
    assert_eq!(entry.bound_bytes, Some(estimate.bound));
    assert_eq!(entry.q, Some(estimate.q));
    assert_eq!(entry.charge_bytes, Some(estimate.charge));
    assert!(report.text().contains("(sibling)"));
}

#[test]
fn waiting_prediction_refreshes_charge_and_admission_features() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let mut cache = LedgerCache::default();
    let plan = pool.demand_vector_with_ledger(&demand, cache.read(&pool.ledger_path()));
    let live = pool.try_admit(9, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_named(
            plan.resources,
            plan.weight,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let ticket = queued.as_ref().unwrap().ticket;
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    let refreshed = pool.demand_vector_with_ledger(&demand, cache.read(&pool.ledger_path()));
    assert!(refreshed.resources.memory_bytes < plan.resources.memory_bytes);
    // Still queued: publish the new charge while preserving queue order.
    assert!(
        pool.try_admit_named(
            Resources {
                cpu: 2,
                ..refreshed.resources
            },
            10,
            None,
            &mut queued,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(queued.as_ref().unwrap().ticket, ticket);
    let waiting = scan_waiters(&dir.path().join(WAITERS_DIR)).unwrap();
    assert_eq!(
        waiting[0].memory_bytes,
        Some(refreshed.resources.memory_bytes)
    );
    let permit = pool
        .try_admit_named(
            refreshed.resources,
            refreshed.weight,
            None,
            &mut queued,
            Some(&demand),
        )
        .unwrap()
        .unwrap();
    ledger.memory_windows.insert(key.clone(), vec![1000; 4]);
    std::fs::write(pool.ledger_path(), serde_json::to_vec(&ledger).unwrap()).unwrap();
    pool.record_compile(&demand, 20, false, true).unwrap();
    let recorded = read_ledger(&pool.ledger_path());
    assert!((recorded.memory_residuals["compile"].last().unwrap() - 2.0_f64.ln()).abs() < 1e-12);
    drop((permit, live));
}

#[test]
#[cfg(unix)]
fn ledger_cache_notices_atomic_replacement_with_same_time_and_size() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER_FILE);
    let mut ledger = MemoryLedger::default();
    ledger.crates.insert("crate".into(), 100);
    crate::util::write_advisory(&path, &serde_json::to_vec(&ledger).unwrap()).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mut cache = LedgerCache::default();
    assert_eq!(cache.read(&path).crates["crate"], 100);
    ledger.crates.insert("crate".into(), 200);
    let mut replacement = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    replacement
        .write_all(&serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    crate::filetime_compat::set_file_mtime(
        replacement.path(),
        crate::filetime_compat::modified(&metadata),
    )
    .unwrap();
    replacement.persist(&path).unwrap();
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(metadata.len(), after.len());
    assert_eq!(metadata.modified().unwrap(), after.modified().unwrap());
    assert_eq!(cache.read(&path).crates["crate"], 200);
}

#[test]
fn ledger_cache_bounds_staleness_when_file_metadata_does_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER_FILE);
    let mut ledger = MemoryLedger::default();
    ledger.crates.insert("crate".into(), 100);
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mut cache = LedgerCache::default();
    assert_eq!(cache.read(&path).crates["crate"], 100);
    ledger.crates.insert("crate".into(), 200);
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
    crate::filetime_compat::set_file_mtime(&path, crate::filetime_compat::modified(&metadata))
        .unwrap();
    assert!(cache.stamp == LedgerStamp::read(&path));
    assert_eq!(cache.read(&path).crates["crate"], 100);
    cache.loaded_at = Some(Instant::now() - LEDGER_CACHE_MAX_AGE);
    assert_eq!(cache.read(&path).crates["crate"], 200);
}

#[test]
fn a_waiting_admission_plan_refreshes_when_history_changes() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let mut cache = None;
    let first = pool.admission_plan(&demand, &mut cache);
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let mut state = AdmissionState::new(100);
    assert!(
        pool.try_admit_state(
            first.resources,
            first.weight,
            first.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );

    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let changed = pool.admission_plan(&demand, &mut cache);
    assert!(changed.resources.memory_bytes < first.resources.memory_bytes);
    assert_eq!(demand.memory_features.get().unwrap().mean, 10.0_f64.ln());
    assert!(
        pool.try_admit_state(
            changed.resources,
            changed.weight,
            changed.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_some()
    );
    drop(held);
}

#[test]
fn a_waiting_compile_refreshes_its_plan_before_admission() {
    let directory = tempfile::tempdir().unwrap();
    let pool = pool_at(directory.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap().clone();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let ledger_path = pool.ledger_path();
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _permit = pool.admit(&demand).unwrap();
        let admission = demand.observation.get().unwrap();
        send.send((
            admission.resources.memory_bytes,
            demand.memory_features.get().unwrap().mean,
        ))
        .unwrap();
    });
    wait_until("the compile to queue", || {
        directory.path().join(PRIORITY_WAIT_STAMP).exists()
    });
    ledger.memory_windows.insert(key, vec![10; 4]);
    // Windows refuses to replace a file the waiting compile has open while it
    // rereads history; production drops such a write, the test retries it.
    let contents = serde_json::to_vec(&ledger).unwrap();
    let mut written = crate::util::write_advisory(&ledger_path, &contents);
    for _ in 0..500 {
        if written.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        written = crate::util::write_advisory(&ledger_path, &contents);
    }
    written.unwrap();

    let admitted = receive.recv_timeout(Duration::from_secs(30));
    // Always release the blocker so a stale plan fails without stranding a worker.
    drop(held);
    worker.join().unwrap();
    let (memory, mean) = admitted.expect("the refreshed compile fits beside the held permit");
    assert!(memory <= 100);
    assert_eq!(mean, 10.0_f64.ln());
}

#[test]
fn waiting_prediction_is_reused_until_ledger_reload() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 10, 100);
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let mut cache = LedgerCache::default();
    let predictions = std::cell::Cell::new(0);
    let predict = |ledger: &MemoryLedger| {
        predictions.set(predictions.get() + 1);
        pool.demand_vector_with_ledger(&demand, ledger)
    };
    let first = cache.prediction(&pool.ledger_path(), predict);
    let features = demand.memory_features.get().unwrap();
    for _ in 0..10 {
        let reused = cache.prediction(&pool.ledger_path(), predict);
        assert_eq!(reused.resources, first.resources);
        assert_eq!(reused.weight, first.weight);
        assert_eq!(reused.predicted, first.predicted);
        assert_eq!(reused.source, first.source);
    }
    assert_eq!(predictions.get(), 1);
    // Expiry with identical content recomputes once without changing the plan
    // or its admission-time calibration features.
    cache.loaded_at = Some(Instant::now() - LEDGER_CACHE_MAX_AGE);
    let same = cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 2);
    assert_eq!(same.resources, first.resources);
    assert_eq!(same.weight, first.weight);
    assert_eq!(same.predicted, first.predicted);
    assert_eq!(same.source, first.source);
    assert_eq!(demand.memory_features.get().unwrap().mean, features.mean);
    assert_eq!(demand.memory_features.get().unwrap().scale, features.scale);
    cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 2);
    // A changed ledger refreshes both the charge and the frozen denominator.
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    crate::util::write_advisory(&pool.ledger_path(), &serde_json::to_vec(&ledger).unwrap())
        .unwrap();
    let changed = cache.prediction(&pool.ledger_path(), predict);
    assert_eq!(predictions.get(), 3);
    assert!(changed.resources.memory_bytes < first.resources.memory_bytes);
    assert_eq!(demand.memory_features.get().unwrap().mean, 10.0_f64.ln());
}

#[test]
fn repredicted_waiter_gate_logs_current_charge_and_dequeues_old_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 10, 100);
    pool.events = true;
    pool.clock = || 1_000;
    let demand = compile_demand("crate", &[]);
    let key = demand.compile_mode.as_ref().unwrap();
    let mut ledger = MemoryLedger::default();
    ledger.memory_windows.insert(key.clone(), vec![500; 4]);
    let plan = pool.demand_vector_with_ledger(&demand, &ledger);
    let held = pool.try_admit(9, None).unwrap().unwrap();
    let mut state = AdmissionState::new(100);
    assert!(
        pool.try_admit_state(
            plan.resources,
            plan.weight,
            plan.predicted,
            &mut state,
            Some(&demand)
        )
        .unwrap()
        .is_none()
    );
    let ticket = state.queued.as_ref().unwrap().ticket;
    ledger.memory_windows.insert(key.clone(), vec![10; 4]);
    let refreshed = pool.demand_vector_with_ledger(&demand, &ledger);
    assert!(refreshed.resources.memory_bytes < plan.resources.memory_bytes);
    pool.available_memory = || Some(crate::util::Available::host(0));
    for _ in 0..2 {
        assert!(
            pool.try_admit_state(
                refreshed.resources,
                refreshed.weight,
                refreshed.predicted,
                &mut state,
                Some(&demand)
            )
            .unwrap()
            .is_none()
        );
    }
    assert!(state.queued.is_none());
    let events: Vec<serde_json::Value> =
        std::fs::read_to_string(dir.path().join("decisions.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let gated: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "gated")
        .collect();
    assert_eq!(gated.len(), 1, "same-reason retry is suppressed");
    assert_eq!(gated[0]["memory_bytes"], refreshed.resources.memory_bytes);
    assert_eq!(gated[0]["first_arrival_ms"], 100);
    assert_eq!(gated[0]["reason"], "available-memory");
    let dequeued = events
        .iter()
        .find(|event| event["event"] == "dequeued")
        .unwrap();
    assert_eq!(dequeued["memory_bytes"], plan.resources.memory_bytes);
    assert_eq!(dequeued["ticket"], ticket);
    assert_eq!(dequeued["first_arrival_ms"], 100);
    assert_eq!(dequeued["waited_ms"], 900);
    drop(held);
}

#[test]
fn nextest_admission_reads_only_per_test_history() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 100);
    pool.record_test_history("project/bin", "case", Some(350), Some(3))
        .unwrap();
    let demand = Demand::nextest("project/bin", "case");
    let mut cache = None;
    let plan = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    assert_eq!(
        plan.resources,
        Resources {
            cpu: 3,
            memory_bytes: 350
        }
    );
    LEDGER_READS.with(|reads| reads.set(0));
    let permit = pool.admit(&demand).unwrap();
    assert_eq!(LEDGER_READS.with(|reads| reads.get()), 0);
    let observation = demand.observation.get().unwrap();
    assert_eq!(observation.resources, plan.resources);
    assert_eq!(observation.source, "test-history");
    drop(permit);
    // Per-test history changes must be visible without a compiler-ledger reload.
    pool.record_test_history("project/bin", "case", Some(450), Some(4))
        .unwrap();
    let refreshed = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    assert_eq!(
        refreshed.resources,
        Resources {
            cpu: 4,
            memory_bytes: 450
        }
    );
}

#[test]
fn cpu_only_compile_admission_does_not_read_compiler_history() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let demand = compile_demand("crate", &[]);
    let mut cache = None;
    let plan = pool.admission_plan(&demand, &mut cache);
    assert!(cache.is_none());
    LEDGER_READS.with(|reads| reads.set(0));
    let permit = pool.admit(&demand).unwrap();
    assert_eq!(LEDGER_READS.with(|reads| reads.get()), 0);
    assert_eq!(demand.observation.get().unwrap().resources, plan.resources);
    assert_eq!(plan.resources.memory_bytes, 0);
    drop(permit);
}

#[test]
fn a_released_flight_can_still_publish() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = flight_at(dir.path(), "rustc", "release").unwrap();
    first.release();
    let second = flight_at(dir.path(), "rustc", "release").unwrap();
    assert!(!second.waited());
    first.leave("published after release");
    drop(second);
    assert_eq!(
        flight_at(dir.path(), "rustc", "release")
            .unwrap()
            .inherited(),
        Some("published after release")
    );
}

#[test]
fn an_unpublished_holder_does_not_release_its_waiter_on_a_miss() {
    for old_record in [None, Some("unchanged prediction")] {
        let dir = tempfile::tempdir().unwrap();
        if let Some(payload) = old_record {
            let previous = flight_at(dir.path(), "rustc", "unchanged").unwrap();
            previous.leave(payload);
        }
        let holder = flight_at(dir.path(), "rustc", "unchanged").unwrap();
        let mut waiter = flight_at_inner(
            dir.path(),
            "rustc",
            "unchanged",
            "crate",
            FlightWait::default(),
            || drop(holder),
            |_| {},
        )
        .unwrap();
        assert!(!waiter.published_while_waiting());
        waiter.finish_restore(false);
        let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
        assert!(!probe.try_lock().unwrap());
    }
}

#[test]
#[cfg(unix)]
fn stalled_progress_cannot_stop_admission_or_a_flight_timeout() {
    const CHILD: &str = "MBX_TEST_STALLED_PROGRESS_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let pool = pool_at(&root.join("pool"), 1, 0);
        let held = pool.try_admit(1, None).unwrap().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            tx.send(pool.reserve(Some(1), None).unwrap()).unwrap();
        });
        wait_until("fake agent to accept progress", || {
            root.join("release").exists()
        });
        drop(held);
        let permit = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("admission must proceed while progress is stalled");
        waiter.join().unwrap();
        drop(permit);
        let holder = flight_at(&root, "rustc", "stalled").unwrap();
        assert!(
            flight_at_inner(
                &root,
                "rustc",
                "stalled",
                "crate",
                FlightWait {
                    notice: Duration::from_millis(5),
                    limit: Some(Duration::from_millis(30)),
                    ..Default::default()
                },
                || {},
                crate::session::report_shim_progress
            )
            .is_err()
        );
        drop(holder);
        assert!(!flight_at(&root, "rustc", "stalled").unwrap().waited());
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "scheduler::tests::stalled_progress_cannot_stop_admission_or_a_flight_timeout",
            "--nocapture",
        ])
        .env(CHILD, directory.path())
        .env("MBX_SOCKET", socket)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            other => {
                let _ = child.kill();
                panic!("no progress connection: {other:?}");
            }
        }
    };
    // Keep the socket open without answering even the handshake. Release the
    // actual permit first: the child must exit while this peer is still stalled.
    std::fs::write(directory.path().join("release"), "").unwrap();
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    drop(peer);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn admission_feedback_tracks_live_peers_without_decision_logging() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 2, 100);
    pool.events = false;
    let held = pool.try_admit(2, None).unwrap().unwrap();
    let resources = Resources {
        cpu: 1,
        memory_bytes: 100,
    };
    let mut low_pool = pool_at(dir.path(), 2, 100);
    low_pool.events = false;
    low_pool.priority = SchedulerPriority::Low;
    let mut low = AdmissionState::new(0);
    assert!(
        low_pool
            .try_admit_state(resources, 1, None, &mut low, None)
            .unwrap()
            .is_none()
    );
    let mut first = AdmissionState::new(0);
    first.feedback_due = true;
    assert!(
        pool.try_admit_state(resources, 1, None, &mut first, None)
            .unwrap()
            .is_none()
    );
    assert!(
        first.queued.as_ref().unwrap().record.is_none(),
        "events are off"
    );
    assert_eq!(first.feedback.as_ref().unwrap().queue, Some((1, 1)));
    let mut second = AdmissionState::new(0);
    second.feedback_due = true;
    assert!(
        pool.try_admit_state(resources, 1, None, &mut second, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(second.feedback.as_ref().unwrap().queue, Some((2, 2)));
    assert!(
        pool.try_admit_state(resources, 1, None, &mut first, None)
            .unwrap()
            .is_none()
    );
    let snapshot = first.feedback.as_ref().unwrap();
    assert_eq!(snapshot.queue, Some((1, 2)), "retry counts self once");
    assert_eq!(snapshot.active, 1);
    assert_eq!(
        snapshot.charged,
        Resources {
            cpu: 2,
            memory_bytes: 200
        }
    );
    assert!(
        snapshot
            .message("normal", None)
            .contains("queue position 1 of 2 among normal-priority requests")
    );
    drop(first);
    assert!(
        pool.try_admit_state(resources, 1, None, &mut second, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        second.feedback.as_ref().unwrap().queue,
        Some((1, 1)),
        "cancelled peer leaves queue"
    );

    pool.available_memory = || Some(crate::util::Available::host(0));
    assert!(
        pool.try_admit_state(resources, 1, Some(100), &mut second, None)
            .unwrap()
            .is_none()
    );
    assert!(second.queued.is_none());
    let snapshot = second.feedback.as_ref().unwrap();
    assert!(
        snapshot.queue.is_none(),
        "a gate must not show the old position"
    );
    assert!(
        snapshot
            .message("normal", second.last_gate)
            .contains("not queued; waiting for available-memory")
    );
    assert_eq!(snapshot.available, Some(0));
    drop((held, low));
}

#[test]
fn flight_feedback_uses_advisory_owner_identity_and_historical_duration() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "owner").unwrap();
    let status = flight_owner_status(&holder.path, Some(Duration::from_secs(187)));
    assert!(status.contains(&format!("wrapper PID {}", std::process::id())));
    assert!(status.contains("ownership reported"));
    assert!(status.contains(
        "estimated compile duration 3m07s (based on previous run; excludes queue and restore time)"
    ));
    let mut owner: FlightOwner =
        serde_json::from_slice(&std::fs::read(owner_path(&holder.path)).unwrap()).unwrap();
    owner.attempt = "old-holder".into();
    std::fs::write(
        owner_path(&holder.path),
        serde_json::to_vec(&owner).unwrap(),
    )
    .unwrap();
    assert!(
        flight_owner_status(&holder.path, None).is_empty(),
        "stale owner ignored"
    );
    std::fs::write(owner_path(&holder.path), b"invalid").unwrap();
    assert!(flight_owner_status(&holder.path, Some(Duration::ZERO)).is_empty());
    std::fs::remove_file(owner_path(&holder.path)).unwrap();
    assert!(
        flight_owner_status(&holder.path, None).is_empty(),
        "old holder has no metadata"
    );
    assert!(flight_owner_status(&holder.path, Some(Duration::from_millis(10))).contains("<1s"));
}

#[test]
fn unavailable_owner_metadata_does_not_abandon_a_flight() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(owner_path(
        &dir.path().join(INFLIGHT_DIR).join("cc-unwritable"),
    ))
    .unwrap();
    let holder = flight_at(dir.path(), "cc", "unwritable").unwrap();
    holder.leave("prediction");
    drop(holder);
    assert_eq!(
        flight_at(dir.path(), "cc", "unwritable")
            .unwrap()
            .inherited(),
        Some("prediction")
    );
}

#[test]
fn a_short_flight_wait_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = Some(flight_at(dir.path(), "rustc", "notice").unwrap());
    let waiter = flight_at_inner(
        dir.path(),
        "rustc",
        "notice",
        "example_crate",
        FlightWait::default(),
        || drop(holder.take()),
        |message| panic!("short flight wait must not warn: {message}"),
    )
    .unwrap();
    assert!(waiter.waited());
}

#[test]
fn a_flight_wait_repeats_feedback_until_the_holder_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = Some(flight_at(dir.path(), "rustc", "repeat").unwrap());
    let mut messages = Vec::new();
    let interval = Duration::from_millis(20);
    let waiter = flight_at_inner(
        dir.path(),
        "rustc",
        "repeat",
        "example_crate",
        FlightWait {
            notice: interval,
            limit: Some(Duration::from_secs(10)),
            ..Default::default()
        },
        || {},
        |message| {
            messages.push(message.to_owned());
            if messages.len() == 4 {
                drop(holder.take());
            }
        },
    )
    .unwrap();
    assert!(waiter.waited());
    assert_eq!(messages.len(), 4);
    assert!(waiter.wait_duration >= interval * 4);
    assert!(messages[0].starts_with("waiting ("));
    for message in &messages[1..] {
        assert!(message.starts_with("still waiting ("));
        assert!(message.contains("example_crate"));
        assert!(message.contains("reuse its result if it matches"));
    }
}

/// A workspace flight's holder that left nothing is not queued behind again.
#[test]
fn a_workspace_flight_waiter_releases_when_the_holder_left_nothing() {
    for (adapter, released) in [(WORKSPACE_FLIGHT, true), ("rustc", false)] {
        let dir = tempfile::tempdir().unwrap();
        let mut holder = Some(flight_at(dir.path(), adapter, "failed").unwrap());
        let mut waiter = flight_at_inner(
            dir.path(),
            adapter,
            "failed",
            "example_crate",
            FlightWait {
                notice: Duration::ZERO,
                ..Default::default()
            },
            || {},
            |_| drop(holder.take()),
        )
        .unwrap();
        assert!(waiter.waited());
        waiter.finish_restore(false);
        assert_eq!(waiter.released(), released, "{adapter}");
    }
}

#[test]
fn an_uncontended_flight_does_not_warn() {
    let dir = tempfile::tempdir().unwrap();
    let flight = flight_at_inner(
        dir.path(),
        "cc",
        "uncontended",
        "example.c",
        FlightWait::default(),
        || panic!("uncontended flight must not wait"),
        |_| panic!("uncontended flight must not warn"),
    )
    .unwrap();
    assert!(!flight.waited());
}

#[test]
fn a_flight_wait_times_out_without_a_phantom_holder() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "timeout").unwrap();
    let mut messages = Vec::new();
    let result = flight_at_inner(
        dir.path(),
        "rustc",
        "timeout",
        "example_crate",
        FlightWait {
            notice: Duration::MAX,
            limit: Some(Duration::from_millis(35)),
            ..Default::default()
        },
        || {},
        |message| messages.push(message.to_owned()),
    );
    assert!(result.is_err());
    assert_eq!(messages.len(), 1, "only the timeout: {messages:?}");
    assert!(messages[0].contains("stopped waiting"));
    assert!(messages[0].contains("example_crate"));
    drop(holder);
    let next = flight_at(dir.path(), "rustc", "timeout").unwrap();
    assert!(!next.waited());
}

#[test]
fn flight_wait_limit_uses_the_previous_compiler_duration() {
    for (payload, expected) in [
        ("{}", 600),
        ("not json", 600),
        (r#"{"compiler_duration_ns":1000000000}"#, 600),
        (r#"{"compiler_duration_ns":200000000000}"#, 800),
        (r#"{"compiler_duration_ns":-1}"#, 600),
    ] {
        let record = serde_json::to_vec(&FlightRecord {
            version: FLIGHT_VERSION,
            adapter: "rustc".into(),
            invocation: "limit".into(),
            payload: payload.into(),
            attempt: None,
        })
        .unwrap();
        assert_eq!(
            flight_wait_limit(Some(&record)),
            Duration::from_secs(expected)
        );
    }
    assert_eq!(flight_wait_limit(None), FLIGHT_WAIT_MIN);
}

#[test]
fn a_holder_publishing_before_the_waiter_arrives_releases_it_on_a_miss() {
    for adapter in ["rustc", "cc"] {
        let dir = tempfile::tempdir().unwrap();
        let holder = flight_at(dir.path(), adapter, "early").unwrap();
        holder.leave("already published");
        let mut waiter = flight_at_inner(
            dir.path(),
            adapter,
            "early",
            "crate",
            FlightWait::default(),
            || drop(holder),
            |_| {},
        )
        .unwrap();
        assert!(waiter.waited());
        assert_eq!(waiter.inherited(), Some("already published"));
        assert!(waiter.published_while_waiting());
        waiter.finish_restore(false);
        let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
        assert!(
            probe.try_lock().unwrap(),
            "{adapter} waiter must compile in parallel"
        );
    }
}

#[test]
fn legacy_predictions_do_not_release_waiters_on_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let holder = flight_at(dir.path(), "rustc", "legacy").unwrap();
    holder.leave("old format");
    let path = record_path(&holder.path);
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("attempt");
    std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    let mut waiter = flight_at_inner(
        dir.path(),
        "rustc",
        "legacy",
        "crate",
        FlightWait::default(),
        || drop(holder),
        |_| {},
    )
    .unwrap();
    assert_eq!(waiter.inherited(), Some("old format"));
    assert!(!waiter.published_while_waiting());
    waiter.finish_restore(false);
    let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
    assert!(!probe.try_lock().unwrap());
}

#[test]
fn a_released_publish_is_not_attributed_to_the_current_holder() {
    let dir = tempfile::tempdir().unwrap();
    let mut released = flight_at(dir.path(), "cc", "late").unwrap();
    released.release();
    let holder = flight_at(dir.path(), "cc", "late").unwrap();
    released.leave("late publication from an earlier attempt");
    let mut waiter = flight_at_inner(
        dir.path(),
        "cc",
        "late",
        "file.c",
        FlightWait::default(),
        || drop(holder),
        |_| {},
    )
    .unwrap();
    assert!(waiter.inherited().is_some());
    assert!(!waiter.published_while_waiting());
    waiter.finish_restore(false);
    let mut probe = fslock::LockFile::open(&waiter.path).unwrap();
    assert!(!probe.try_lock().unwrap());
}

#[test]
fn a_compiler_beneath_a_permit_holder_does_not_ask_for_a_second_permit() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 1, 0);
    pool.build = Some(("nested-build".into(), 1));
    pool.export_permit_marker = true;
    let outer = pool.admit(&Demand::new("outer", false)).unwrap();
    // The outer admission must hand the marker to the compiler it runs.
    let mut child = std::process::Command::new("true");
    outer.mark_held(&mut child);
    let marked = child
        .get_envs()
        .find(|(name, _)| *name == SCHED_PERMIT_HELD_ENV);
    assert_eq!(
        marked.and_then(|(_, value)| value),
        Some("nested-build".as_ref())
    );
    // A nested mbx-rustc inherits it. Without this it would block forever on
    // this one-slot pool, since the only slot is held by its own parent.
    assert!(
        pool.admit_unless_held(&Demand::new("inner", false), Some("nested-build"))
            .is_none()
    );
    drop(outer);
}

#[test]
fn a_request_that_would_wait_is_offered_elsewhere_and_leaves_the_queue_when_taken() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    // With room here nothing is offered.
    let mut offers = 0;
    let admission = pool.admit_or_spill(&Demand::new("first", false), &mut |_| {
        offers += 1;
        Some(())
    });
    let Admission::Local(Some(held)) = admission else {
        panic!("a request with room must run locally");
    };
    assert_eq!(offers, 0);
    // With the only slot held, the next request is offered at once, and one
    // that is taken holds nothing here.
    let admission = pool.admit_or_spill(&Demand::new("second", false), &mut |_| Some("taken"));
    assert!(matches!(admission, Admission::Spilled("taken")));
    drop(held);
    // It left no place in the queue behind: the slot it did not take is free
    // for the next request immediately.
    let admission = pool.admit_or_spill(&Demand::new("third", false), &mut |_| Some(()));
    assert!(matches!(admission, Admission::Local(Some(_))));
}

#[test]
fn a_request_that_would_fill_the_machine_is_offered_before_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    // A quarter of eight cores is kept for work that cannot go elsewhere.
    let pool = pool_at(dir.path(), 8, 0);
    let mut held = Vec::new();
    let mut offers = 0;
    // Six slots leave at least two free, and nothing is offered.
    for _ in 0..6 {
        let admission = pool.admit_or_offload(&Demand::new("early", false), &mut |_| {
            offers += 1;
            Some(())
        });
        let Admission::Local(Some(permit)) = admission else {
            panic!("a request that leaves room must run locally");
        };
        held.push(permit);
    }
    assert_eq!(offers, 0);
    // The seventh would leave one free, so it is offered first; taken, it
    // holds nothing here and was never queued.
    let admission = pool.admit_or_offload(&Demand::new("seventh", false), &mut |_| Some("taken"));
    assert!(matches!(admission, Admission::Spilled("taken")));
    // Declined, it runs here all the same, offered once and no more.
    let admission = pool.admit_or_offload(&Demand::new("seventh", false), &mut |_| {
        offers += 1;
        None::<()>
    });
    assert!(matches!(admission, Admission::Local(Some(_))));
    assert_eq!(offers, 1);
    // The plain spill keeps no room: it offers only once it would wait.
    drop(held.pop());
    let admission = pool.admit_or_spill(&Demand::new("plain", false), &mut |_| {
        offers += 1;
        Some(())
    });
    assert!(matches!(admission, Admission::Local(Some(_))));
    assert_eq!(offers, 1);
}

#[test]
fn the_room_kept_free_is_rounded_up_to_at_least_a_quarter() {
    let dir = tempfile::tempdir().unwrap();
    // Six cores keep two free, not one: the fifth compile is offered.
    let pool = pool_at(dir.path(), 6, 0);
    let mut held = Vec::new();
    for _ in 0..4 {
        let Admission::Local(Some(permit)) =
            pool.admit_or_offload(&Demand::new("early", false), &mut |_| Some(()))
        else {
            panic!("a request that leaves two of six free must run locally");
        };
        held.push(permit);
    }
    let admission = pool.admit_or_offload(&Demand::new("fifth", false), &mut |_| Some("taken"));
    assert!(matches!(admission, Admission::Spilled("taken")));
}

#[test]
fn a_request_refused_for_a_full_pool_waits_like_any_other() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let mut held: Vec<_> = (0..8)
        .map(|_| pool.admit(&Demand::new("busy", false)).unwrap())
        .collect();
    let last = std::sync::Arc::new(std::sync::Mutex::new(held.pop()));
    // Full: refused for that, not for the room it would leave, and offered
    // as a waiting request. The offer releases one slot before it answers.
    // Taking that slot leaves none of eight free, but a request that has
    // waited is not offered again for that: it takes the slot. Should it
    // never be offered, the slot is released anyway after a while, so the
    // test fails on the count of offers instead of waiting forever.
    let fallback = {
        let last = last.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(10));
            drop(last.lock().unwrap().take());
        })
    };
    let mut offers = 0;
    let admission = pool.admit_or_offload(&Demand::new("waiting", false), &mut |_| {
        offers += 1;
        drop(last.lock().unwrap().take());
        None::<()>
    });
    assert!(matches!(admission, Admission::Local(Some(_))));
    assert_eq!(
        offers, 1,
        "offered once while waiting, and not again on admission"
    );
    drop(held);
    drop(fallback);
}

#[test]
fn a_container_keeps_a_quarter_of_its_own_cores_free() {
    let dir = tempfile::tempdir().unwrap();
    // Four cores of a 32-core pool: three compiles leave one of the four
    // free, so the fourth is offered though the pool has 28 to spare.
    let mut pool = pool_at(dir.path(), 32, 0);
    pool.pressure_domain = "container";
    pool.domain_capacity = 4;
    let mut held = Vec::new();
    for _ in 0..3 {
        let Admission::Local(Some(permit)) =
            pool.admit_or_offload(&Demand::new("early", false), &mut |_| Some(()))
        else {
            panic!("a request that leaves a quarter of the container free must run locally");
        };
        held.push(permit);
    }
    let admission = pool.admit_or_offload(&Demand::new("fourth", false), &mut |_| Some("taken"));
    assert!(matches!(admission, Admission::Spilled("taken")));
}

#[test]
fn a_one_core_machine_starts_its_own_compile_without_offering_it() {
    let dir = tempfile::tempdir().unwrap();
    // A quarter of one core is no core, so nothing is kept free.
    let pool = pool_at(dir.path(), 1, 0);
    let mut offers = 0;
    let admission = pool.admit_or_offload(&Demand::new("only", false), &mut |_| {
        offers += 1;
        Some(())
    });
    assert!(matches!(admission, Admission::Local(Some(_))));
    assert_eq!(offers, 0);
}

#[test]
fn a_request_nobody_takes_waits_for_a_local_slot() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.admit(&Demand::new("first", false)).unwrap();
    // The slot is released once the request has been offered, and no
    // sooner, so the offer cannot be missed on a slow machine. If it is
    // never offered the slot is released anyway and the count below fails.
    let (offered, seen) = std::sync::mpsc::channel();
    let release = std::thread::spawn(move || {
        let _ = seen.recv_timeout(Duration::from_secs(30));
        drop(held);
    });
    let mut offers = 0;
    let admission = pool.admit_or_spill(&Demand::new("second", false), &mut |_| {
        offers += 1;
        let _ = offered.send(());
        None::<()>
    });
    release.join().unwrap();
    assert!(matches!(admission, Admission::Local(Some(_))));
    assert!(offers >= 1, "a waiting request must be offered");
}

#[test]
fn eight_machine_cpus_allow_two_four_cpu_domains() {
    let directory = tempfile::tempdir().unwrap();
    let mut a = pool_at(directory.path(), 8, 0);
    a.pressure_domain = "container-a";
    a.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let mut b = pool_at(directory.path(), 8, 0);
    b.pressure_domain = "container-b";
    b.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let mut c = pool_at(directory.path(), 8, 0);
    c.pressure_domain = "container-c";
    c.domain_capacity = local_ceiling(8, 0, 4, None).cpu;
    let first = a.try_admit(4, None).unwrap().unwrap();
    assert!(a.try_admit(1, None).unwrap().is_none());
    let second = b.try_admit(4, None).unwrap().unwrap();
    assert!(c.try_admit(1, None).unwrap().is_none());
    drop(first);
    assert!(c.try_admit(4, None).unwrap().is_some());
    drop(second);
}

fn host_pool_with_container_budget(dir: &Path, domain: &'static str) -> Pool {
    let memory = 256 * GIB / 100 * 85;
    let mut pool = pool_at(dir, 32, memory / 32);
    pool.pressure_domain = domain;
    pool.set_local_budget(memory, true, 4, Some(8 * GIB));
    pool
}

#[test]
fn local_estimates_allow_four_cold_compiles_per_container() {
    let dir = tempfile::tempdir().unwrap();
    let a = host_pool_with_container_budget(dir.path(), "a");
    let b = host_pool_with_container_budget(dir.path(), "b");
    assert_eq!(a.bytes_per_permit, (8 * GIB / 100 * 85) / 4);
    let demand = Demand::new("cold", false);
    let mut held = Vec::new();
    for pool in [&a, &b] {
        let plan = pool.demand_vector(&demand);
        for _ in 0..4 {
            held.push(
                pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(
            pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn an_unsized_container_test_uses_local_threads_and_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let demand = Demand::test("cold-suite", None);
    let plan = pool.demand_vector(&demand);
    assert_eq!(plan.resources.cpu, 2);
    assert!(
        pool.try_admit_named(plan.resources, plan.weight, None, &mut None, Some(&demand))
            .unwrap()
            .is_some()
    );
    // A declared thread count is charged in full, so other builds sharing the
    // pool see what it really uses; it runs once its container is idle.
    let demand = Demand::test("wide", Some(64));
    let wide = pool.demand_vector(&demand);
    assert_eq!(wide.resources.cpu, 64);
    assert!(
        wide.weight <= 4,
        "the legacy weight stays within the container"
    );
    let other = host_pool_with_container_budget(dir.path(), "b");
    let held = other
        .try_admit_named(plan.resources, plan.weight, None, &mut None, None)
        .unwrap()
        .unwrap();
    assert!(
        pool.try_admit_named(wide.resources, wide.weight, None, &mut None, Some(&demand))
            .unwrap()
            .is_none(),
        "it waits while another build holds part of the host"
    );
    drop(held);
    assert!(
        pool.try_admit_named(wide.resources, wide.weight, None, &mut None, Some(&demand))
            .unwrap()
            .is_some()
    );
    assert!(pool.demand_vector(&Demand::new("link", true)).resources.cpu <= 4);
}

#[test]
fn bare_host_request_estimates_preserve_the_original_units() {
    let dir = tempfile::tempdir().unwrap();
    let memory = 256 * GIB / 100 * 85;
    for reserve in [0, 2] {
        let capacity = 32 - reserve;
        let mut pool = pool_at(dir.path(), capacity, memory / capacity);
        // Callers pass the local CPUs already less the reserve.
        pool.set_local_budget(memory, true, 32 - reserve, Some(256 * GIB));
        assert_eq!(pool.bytes_per_permit, memory / capacity);
        assert_eq!(
            pool.demand_vector(&Demand::test("cold-suite", None))
                .resources
                .cpu,
            capacity.div_ceil(2)
        );
    }
}

#[test]
fn a_default_memory_budget_leaves_a_large_cgroup_its_headroom() {
    // 100 GiB host, so the default shared budget is 85 GiB.
    let host = 100 * GIB / 100 * 85;
    let container = 90 * GIB;
    assert_eq!(
        domain_memory_ceiling(host, true, Some(container)),
        container / 100 * 85,
        "a default leaves the container 15% of its limit"
    );
    assert_eq!(
        domain_memory_ceiling(host, false, Some(container)),
        host,
        "a configured budget that fits the limit applies as configured"
    );
    assert_eq!(domain_memory_ceiling(host, true, Some(100 * GIB)), host);
    assert_eq!(domain_memory_ceiling(host, true, None), host);

    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 32, host / 32);
    pool.set_local_budget(host, true, 32, Some(container));
    assert_eq!(pool.domain_memory_capacity, container / 100 * 85);
    assert_eq!(
        pool.memory_capacity, host,
        "the shared pool keeps the host budget"
    );
}

#[test]
fn a_reserve_in_a_container_keeps_the_budget_it_had() {
    // A 4-CPU, 8 GiB container on a 32-CPU host with two CPUs reserved. Before
    // the pool was sized from the machine, its builds had 4 - 2 CPUs and one
    // share of 85% of 8 GiB over those two.
    let dir = tempfile::tempdir().unwrap();
    let memory = 256 * GIB / 100 * 85;
    let mut pool = pool_at(dir.path(), 30, memory / 30);
    pool.set_local_budget(memory, true, 4 - 2, Some(8 * GIB));
    assert_eq!(pool.domain_capacity, 2);
    assert_eq!(pool.bytes_per_permit, (8 * GIB / 100 * 85) / 2);
    assert_eq!(local_cpus(0), default_capacity());
    assert_eq!(local_cpus(default_capacity() + 5), 1);
}

#[test]
fn a_reserve_comes_off_the_processs_own_cpus_as_well_as_the_pool() {
    // A configured host budget larger than this process's CPUs, with a
    // reserve that leaves the process one CPU of its own.
    let local = default_capacity();
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_test(dir.path());
    config.scheduler.enabled = true;
    config.scheduler.cpus = local + 10;
    config.scheduler.reserve_cpus = local - 1;
    let memory = crate::util::memory_total_bytes().unwrap_or(GIB).min(GIB) / 2;
    config.scheduler.memory_bytes = Some(memory);
    let pool = Pool::from_config(&config).unwrap();
    assert_eq!(pool.capacity, 11);
    assert_eq!(pool.domain_capacity, 1);
    assert_eq!(pool.bytes_per_permit, memory);
    let env = session_environment_with_jobs(&config, None);
    assert!(env.contains(&(SCHED_BUILD_SLOTS_ENV.into(), "1".into())));
    assert!(env.contains(&(SCHED_SLOT_BYTES_ENV.into(), memory.to_string())));
}

#[test]
fn a_reserved_slice_ignores_a_waiting_normal_build() {
    let directory = tempfile::tempdir().unwrap();
    let low = low_pool_at(directory.path(), 8);
    std::fs::write(directory.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
    assert_eq!(low.reserved(), 2, "the machine pool yields to the waiter");

    let slice = low.within_reservation(directory.path().join("run"), 4, None);
    assert_eq!(slice.reserved(), 0, "a run's slice does not yield again");
}

#[test]
fn nextest_reserves_only_what_its_container_can_use() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let memory = pool.domain_memory_capacity;
    for threads in [4, 64] {
        let size = pool.nextest_run_reservation(&["cold".into()], threads);
        assert_eq!(size.cpus, 4);
        assert_eq!(size.memory.unwrap().total, memory);
    }
    pool.record_test_history("measured", "case", Some(2 * GIB), Some(2))
        .unwrap();
    let size = pool.nextest_run_reservation(&["measured".into()], 4);
    assert_eq!(size.cpus, 4);
    assert_eq!(size.memory.unwrap().total, memory.min(8 * GIB));

    let mut cpu_only = pool_at(dir.path(), 32, 0);
    cpu_only.domain_capacity = 4;
    assert_eq!(
        cpu_only.nextest_run_reservation(&["cold".into()], 64),
        RunSize {
            cpus: 4,
            memory: None
        }
    );
}

#[test]
fn nextest_reserves_the_measured_peak_for_each_thread() {
    const MIB: u64 = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 2 * GIB);
    for (binary, peak) in [("small", 50 * MIB), ("larger", 300 * MIB)] {
        pool.record_test_history(binary, "case", Some(peak), Some(1))
            .unwrap();
    }
    let memory = |binaries: &[&str]| {
        let binaries: Vec<_> = binaries.iter().map(|name| name.to_string()).collect();
        let size = pool.nextest_run_reservation(&binaries, 16);
        assert_eq!(size.cpus, 16);
        size.memory.unwrap()
    };
    assert_eq!(memory(&["small"]).total, 16 * 50 * MIB);
    // Every binary in the run counts, in whichever order they are listed.
    assert_eq!(memory(&["small", "larger"]).total, 16 * 300 * MIB);
    assert_eq!(memory(&["larger", "small"]).total, 16 * 300 * MIB);
    // One without tests never has history, so it decides only on its own.
    assert_eq!(memory(&["empty", "small"]).total, 16 * 50 * MIB);
    let cold = memory(&["empty"]);
    assert_eq!((cold.total, cold.measured), (32 * GIB, false));
}

#[test]
fn nextest_reserves_the_same_cores_in_whichever_order_binaries_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    pool.record_test_history("wide", "case", None, Some(4))
        .unwrap();
    let size = |binaries: &[&str]| {
        let binaries: Vec<_> = binaries.iter().map(|name| name.to_string()).collect();
        pool.nextest_run_reservation(&binaries, 2)
    };
    assert_eq!(size(&["wide", "cold"]).cpus, 8);
    assert_eq!(size(&["cold", "wide"]).cpus, 8);
    assert!(size(&["cold", "wide"]).outgrows(&size(&["cold"])));
    assert!(!size(&["cold"]).outgrows(&size(&["wide"])));
}

#[test]
fn an_unmeasured_test_fits_beside_the_others_in_a_measured_run() {
    const MIB: u64 = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 2 * GIB);
    let demand = Demand::nextest("new", "case");
    let slice = || pool.within_reservation(dir.path().join("run"), 16, Some(800 * MIB));
    assert_eq!(
        slice().demand_vector(&demand).resources.memory_bytes,
        4 * GIB
    );
    let sized = slice().guessing_tests_at(Some(50 * MIB));
    assert_eq!(
        sized.demand_vector(&demand).resources.memory_bytes,
        50 * MIB
    );
    // A test's own history still wins.
    pool.record_test_history("new", "case", Some(300 * MIB), Some(1))
        .unwrap();
    assert_eq!(
        sized.demand_vector(&demand).resources.memory_bytes,
        300 * MIB
    );
}

#[test]
fn a_reservation_does_not_wait_for_memory_no_compilation_can_return() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, 2 * GIB);
    pool.available_memory = || Some(crate::util::Available::host(15 * GIB));
    let _compiling = pool.try_admit(2, None).unwrap().unwrap();
    let attempt = |gib: u64, reservation: bool| {
        let mut state = AdmissionState::new(0);
        state.reservation = reservation;
        let permit = pool
            .try_admit_state(
                record_resources(Some(1), Some(gib * GIB), 1, 2 * GIB),
                1,
                Some(gib * GIB),
                &mut state,
                None,
            )
            .unwrap();
        (permit.is_some(), state.last_gate, state.queued.is_some())
    };
    // The compilation holds 4 GiB: with that back, 18 GiB is there.
    assert_eq!(attempt(18, true), (false, Some("available-memory"), false));
    // 30 GiB never is, so take a place in the queue at once.
    assert_eq!(attempt(30, true), (false, None, true));
    // Compilations keep waiting.
    assert_eq!(attempt(30, false), (false, Some("available-memory"), false));
}

#[test]
fn a_reservation_counts_only_memory_its_short_cgroup_can_get_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 16, 2 * GIB);
    // Both the host and this container are short of what is asked for.
    pool.available_memory = || {
        Some(crate::util::Available {
            bytes: 4 * GIB,
            limits: vec![
                crate::util::Limit {
                    cgroup: None,
                    bytes: 9 * GIB,
                },
                crate::util::Limit {
                    cgroup: Some("a".into()),
                    bytes: 4 * GIB,
                },
            ],
        })
    };
    pool.memory_cgroups = cgroups(&["b"]);
    let _elsewhere = pool.try_admit(8, None).unwrap().unwrap();
    pool.memory_cgroups = cgroups(&["a"]);
    let _here = pool.try_admit(1, None).unwrap().unwrap();
    let gate = |gib: u64| {
        let mut state = AdmissionState::new(0);
        state.reservation = true;
        let resources = record_resources(Some(1), Some(gib * GIB), 1, 2 * GIB);
        let _permit = pool
            .try_admit_state(resources, 1, Some(gib * GIB), &mut state, None)
            .unwrap();
        state.last_gate
    };
    // The compilation in this container returns 2 GiB, enough for 6 GiB. The
    // 16 GiB held in the other container never comes back to this one.
    assert_eq!(gate(6), Some("available-memory"));
    assert_eq!(gate(10), None);
}

#[test]
fn a_reserved_slice_keeps_its_containers_limits() {
    let dir = tempfile::tempdir().unwrap();
    let pool = host_pool_with_container_budget(dir.path(), "a");
    let slice = pool.within_reservation(dir.path().join("run"), 32, Some(64 * GIB));
    assert_eq!(slice.domain_capacity, 4);
    assert_eq!(slice.memory_capacity, pool.domain_memory_capacity);
    assert_eq!(slice.domain_memory_capacity, pool.domain_memory_capacity);
    assert_eq!(slice.bytes_per_permit, pool.bytes_per_permit);
    let held = vector_attempt(&slice, 4, pool.domain_memory_capacity).unwrap();
    assert!(vector_attempt(&slice, 1, 0).is_none());
    assert!(vector_attempt(&slice, 0, 1).is_none());
    drop(held);
    assert!(vector_attempt(&slice, 1, 1).is_some());
}

#[test]
fn low_priority_work_leaves_headroom_inside_a_container() {
    for same_container in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut normal = pool_at(dir.path(), 32, 0);
        normal.domain_capacity = 4;
        normal.build = Some(("normal".into(), 2));
        let first = normal.try_admit(1, None).unwrap().unwrap();
        let mut queued = None;
        let request = Resources {
            cpu: 2,
            memory_bytes: 0,
        };
        assert!(
            normal
                .try_admit_named(request, 2, None, &mut queued, None)
                .unwrap()
                .is_none()
        );
        std::fs::write(dir.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
        let mut low = pool_at(dir.path(), 32, 0);
        low.domain_capacity = 4;
        low.priority = SchedulerPriority::Low;
        if !same_container {
            low.pressure_domain = "other-container";
        }
        // Reserve a CPU only where the normal waiter could actually use it.
        let background = low
            .try_admit(if same_container { 2 } else { 4 }, None)
            .unwrap()
            .unwrap();
        assert!(low.try_admit(1, None).unwrap().is_none());
        drop(first);
        assert!(
            normal
                .try_admit_named(request, 2, None, &mut queued, None)
                .unwrap()
                .is_some()
        );
        drop(background);
    }
}

#[test]
fn local_memory_headroom_is_reserved_only_for_local_waiters() {
    for same_container in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut normal = pool_at(dir.path(), 32, GIB);
        normal.domain_capacity = 4;
        normal.domain_memory_capacity = 8 * GIB;
        normal.build = Some(("normal".into(), 2));
        let first = normal.try_admit(1, None).unwrap().unwrap();
        let mut queued = None;
        let request = Resources {
            cpu: 2,
            memory_bytes: 0,
        };
        assert!(
            normal
                .try_admit_named(request, 2, None, &mut queued, None)
                .unwrap()
                .is_none()
        );
        std::fs::write(dir.path().join(PRIORITY_WAIT_STAMP), b"").unwrap();
        let mut low = pool_at(dir.path(), 32, GIB);
        low.domain_capacity = 4;
        low.domain_memory_capacity = 8 * GIB;
        low.priority = SchedulerPriority::Low;
        if !same_container {
            low.pressure_domain = "other-container";
        }
        // The normal build already holds one GiB; leave two more free only
        // when its queued work shares this container.
        let memory = if same_container { 5 * GIB } else { 8 * GIB };
        let background = vector_attempt(&low, 1, memory).unwrap();
        assert!(vector_attempt(&low, 1, 1).is_none());
        drop((background, first));
    }
}

#[test]
fn memory_gated_normal_work_reserves_only_its_own_containers_headroom() {
    for same_container in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut normal = pool_at(dir.path(), 32, GIB);
        normal.domain_capacity = 4;
        normal.domain_memory_capacity = 8 * GIB;
        let held = normal.try_admit(1, None).unwrap().unwrap();
        normal.available_memory = || Some(crate::util::Available::host(GIB));
        let mut state = AdmissionState::new(0);
        assert!(
            normal
                .try_admit_state(
                    Resources {
                        cpu: 2,
                        memory_bytes: 3 * GIB
                    },
                    3,
                    Some(3 * GIB),
                    &mut state,
                    None,
                )
                .unwrap()
                .is_none()
        );
        assert!(
            scan_waiters(&dir.path().join(WAITERS_DIR))
                .unwrap()
                .is_empty()
        );
        normal.mark_priority_wait();
        let mut low = pool_at(dir.path(), 32, GIB);
        low.domain_capacity = 4;
        low.domain_memory_capacity = 8 * GIB;
        low.priority = SchedulerPriority::Low;
        if !same_container {
            low.pressure_domain = "other-container";
        }
        let background = vector_attempt(
            &low,
            if same_container { 2 } else { 4 },
            if same_container { 5 * GIB } else { 8 * GIB },
        )
        .unwrap();
        assert!(vector_attempt(&low, 1, 1).is_none());
        drop((background, held));
    }
}

#[test]
fn an_idle_container_keeps_headroom_for_a_younger_normal_waiter() {
    for memory in [0, 8 * GIB] {
        let dir = tempfile::tempdir().unwrap();
        let unit = if memory == 0 { 0 } else { GIB };
        let mut elsewhere = pool_at(dir.path(), 32, unit);
        elsewhere.pressure_domain = "other-container";
        let machine_full = vector_attempt(&elsewhere, 32, 0).unwrap();
        let mut low = pool_at(dir.path(), 32, unit);
        low.priority = SchedulerPriority::Low;
        low.domain_capacity = 4;
        low.domain_memory_capacity = memory;
        let request = Resources {
            cpu: if memory == 0 { 4 } else { 1 },
            memory_bytes: memory,
        };
        let mut low_queue = None;
        assert!(
            low.try_admit_named(request, 4, None, &mut low_queue, None)
                .unwrap()
                .is_none()
        );
        let mut normal = pool_at(dir.path(), 32, unit);
        normal.domain_capacity = 4;
        normal.domain_memory_capacity = memory;
        let normal_request = Resources {
            cpu: 1,
            memory_bytes: unit,
        };
        let mut normal_queue = None;
        assert!(
            normal
                .try_admit_named(normal_request, 1, None, &mut normal_queue, None)
                .unwrap()
                .is_none()
        );
        normal.mark_priority_wait();
        drop(machine_full);
        assert!(
            low.try_admit_named(request, 4, None, &mut low_queue, None)
                .unwrap()
                .is_none(),
            "the idle-scope escape must not consume local priority headroom"
        );
        assert!(
            low_queue.is_none(),
            "an ineligible request must not block the queue"
        );
        let smaller = vector_attempt(&low, 1, unit)
            .expect("smaller background work can use unreserved capacity");
        let foreground = normal
            .try_admit_named(normal_request, 1, None, &mut normal_queue, None)
            .unwrap()
            .unwrap();
        drop((foreground, smaller));
        std::fs::remove_file(normal.domain_priority_stamp()).unwrap();
        assert!(
            low.try_admit_named(request, 4, None, &mut low_queue, None)
                .unwrap()
                .is_some(),
            "background work resumes once the local priority wait ends"
        );
    }
}

#[test]
fn new_priority_domains_prune_old_hints_without_removing_fresh_ones() {
    let dir = tempfile::tempdir().unwrap();
    let mut active = pool_at(dir.path(), 32, 0);
    active.pressure_domain = "active";
    active.mark_priority_wait();
    let directory = dir.path().join(PRIORITY_DOMAINS_DIR);
    let gone = directory.join("gone.json");
    let unrelated = directory.join("keep.txt");
    for path in [&gone, &unrelated] {
        std::fs::write(path, b"").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60),
                ),
            )
            .unwrap();
    }
    let mut new = pool_at(dir.path(), 32, 0);
    new.pressure_domain = "new";
    new.mark_priority_wait();
    assert!(!gone.exists());
    assert!(active.domain_priority_wait_is_fresh());
    assert!(new.domain_priority_wait_is_fresh());
    assert!(unrelated.exists());
}

#[test]
fn a_charged_permit_gives_cores_back_and_takes_them_again() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let test = pool.reserve(Some(6), None).unwrap();
    assert_eq!(test.granted_cpu(), Some(6));
    assert!(
        pool.try_admit(4, None).unwrap().is_none(),
        "6 of 8 are held"
    );

    test.charge_cpu(2).unwrap();
    let other = pool.try_admit(4, None).unwrap();
    assert!(other.is_some(), "the 4 cores given back are free");

    test.charge_cpu(100).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    let mut cores: Vec<_> = live.iter().map(|lease| lease.resources().cpu).collect();
    cores.sort_unstable();
    assert_eq!(cores, [4, 6], "never past the grant, and still held");

    test.charge_cpu(0).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert!(live.iter().any(|lease| lease.cpu == Some(0)));
    drop(other);
    assert!(
        pool.try_admit(8, None).unwrap().is_some(),
        "a test charged no core leaves the whole pool free"
    );
}

#[test]
fn tests_waiting_on_a_lock_leave_the_machine_to_the_build_they_wait_for() {
    // A nextest run holds the whole machine and runs a test on every core.
    // All of them wait on a lock that a build outside the run must finish
    // before it gives up, and that build waits for a core.
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 4, 0);
    let run = pool.reserve(Some(4), None).unwrap();
    let slice = pool.within_reservation(dir.path().join("run"), 4, None);
    let tests: Vec<_> = (0..4)
        .map(|_| slice.reserve(Some(1), None).unwrap())
        .collect();
    assert!(pool.try_admit(1, None).unwrap().is_none());

    // Idle, each test is charged no core, and the run follows their total.
    for test in &tests {
        test.charge_cpu(0).unwrap();
    }
    let demand = slice.demand().unwrap();
    assert_eq!(demand, 0);
    run.charge_cpu(demand).unwrap();
    assert!(
        pool.try_admit(1, None).unwrap().is_some(),
        "the outside build is admitted and can release its lock"
    );
}

#[test]
fn a_charged_permit_keeps_its_memory() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let test = pool.reserve(Some(4), Some(3 * 1024)).unwrap();
    test.charge_cpu(1).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].cpu, Some(1));
    assert_eq!(live[0].memory_bytes, Some(3 * 1024));
    assert_eq!(live[0].weight, 3, "the memory still costs three permits");
}

#[test]
fn a_waiters_record_cannot_be_charged() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let record = pool.lock_record(dir.path(), b"{}", None).unwrap();
    assert!(record.charge_cpu(1).is_err());
}

#[test]
fn holders_are_named_and_counted_busiest_first() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let _first = pool.reserve(Some(1), None).unwrap();
    let _second = pool.reserve(Some(1), None).unwrap();
    let _suite = pool.admit(&Demand::test("suite", Some(3))).unwrap();
    assert_eq!(
        pool.holders().unwrap(),
        [
            Holder {
                name: Some("suite [test, 3 threads]".into()),
                cpu: 3,
                leases: 1,
            },
            Holder {
                name: None,
                cpu: 2,
                leases: 2,
            },
        ]
    );
}

#[test]
fn a_runs_demand_counts_its_tests_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let slice = pool.within_reservation(dir.path().join("run"), 4, None);
    assert_eq!(slice.demand().unwrap(), 0, "no test has started");

    let _machine = pool.reserve(Some(5), None).unwrap();
    let test = slice.reserve(Some(3), None).unwrap();
    assert_eq!(slice.demand().unwrap(), 3);
    test.charge_cpu(1).unwrap();
    assert_eq!(slice.demand().unwrap(), 1);
}

/// The charge of `permit`'s lease, where `charge_cpu` keeps it.
fn charge_file(permit: &Permit) -> PathBuf {
    charge_paths(&permit.path).unwrap().0
}

/// What the one live lease in `dir` counts for: cores, memory and weight.
fn counted(dir: &Path) -> (Option<u64>, Option<u64>, u64) {
    let live = scan_leases(&dir.join(LEASES_DIR)).unwrap();
    assert_eq!(live.len(), 1);
    (live[0].cpu, live[0].memory_bytes, live[0].weight)
}

#[test]
fn a_charge_leaves_the_lease_record_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 16, 0);
    let permit = pool.reserve(Some(12), None).unwrap();
    let before = std::fs::read(&permit.path).unwrap();
    permit.charge_cpu(1).unwrap();
    assert_eq!(std::fs::read(&permit.path).unwrap(), before);
    assert_eq!(counted(dir.path()).0, Some(1));
}

#[test]
fn a_charge_that_cannot_be_written_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = pool.reserve(Some(4), Some(3 * 1024)).unwrap();
    permit.charge_cpu(1).unwrap();
    assert_eq!(counted(dir.path()), (Some(1), Some(3 * 1024), 3));
    // The new charge cannot be staged, and the old one is taken away.
    std::fs::create_dir(charge_paths(&permit.path).unwrap().1).unwrap();
    assert!(permit.charge_cpu(2).is_err());
    assert_eq!(counted(dir.path()), (Some(4), Some(3 * 1024), 4));
}

#[test]
fn a_charge_that_can_be_neither_written_nor_removed_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = pool.reserve(Some(4), Some(3 * 1024)).unwrap();
    // Nothing can be renamed over a directory that holds a file, nor can it
    // be removed as one.
    let charge = charge_file(&permit);
    std::fs::create_dir_all(charge.join("in-the-way")).unwrap();
    assert!(permit.charge_cpu(1).is_err());
    assert!(charge.is_dir());
    assert_eq!(counted(dir.path()), (Some(4), Some(3 * 1024), 4));
}

#[test]
fn a_charge_that_cannot_be_read_counts_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = pool.reserve(Some(4), Some(1024)).unwrap();
    permit.charge_cpu(1).unwrap();
    let charge = charge_file(&permit);
    for (written, cpu) in [("half a", 4), ("", 4), ("100", 4), ("0", 0), ("2\n", 2)] {
        std::fs::write(&charge, written).unwrap();
        assert_eq!(counted(dir.path()).0, Some(cpu), "{written:?}");
    }
}

/// Date the charge of `permit` `age` ago, as if its follower last wrote it
/// then.
fn age_charge(permit: &Permit, age: Duration) {
    std::fs::File::options()
        .write(true)
        .open(charge_file(permit))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

#[test]
fn a_charge_that_is_not_renewed_lapses_to_the_full_grant() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = pool.reserve(Some(4), Some(1024)).unwrap();
    permit.charge_cpu(1).unwrap();
    age_charge(&permit, CHARGE_LAPSE - CHARGE_SKEW - Duration::from_secs(1));
    assert_eq!(counted(dir.path()).0, Some(1), "still renewed in time");
    age_charge(&permit, CHARGE_LAPSE - CHARGE_SKEW + Duration::from_secs(1));
    assert_eq!(counted(dir.path()), (Some(4), Some(1024), 4));
    // A charge dated ahead of the clock counts only within the skew, so it
    // cannot outlast the lapse either.
    let date_ahead = |ahead| {
        std::fs::File::options()
            .write(true)
            .open(charge_file(&permit))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + ahead)
            .unwrap();
    };
    date_ahead(CHARGE_SKEW / 2);
    assert_eq!(counted(dir.path()).0, Some(1));
    date_ahead(CHARGE_SKEW + Duration::from_secs(1));
    assert_eq!(counted(dir.path()).0, Some(4));
}

#[test]
fn a_charge_at_the_full_grant_leaves_no_charge_behind() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let permit = pool.reserve(Some(4), None).unwrap();
    permit.charge_cpu(1).unwrap();
    permit.charge_cpu(4).unwrap();
    assert!(!charge_file(&permit).exists());
    assert_eq!(counted(dir.path()).0, Some(4));
}

/// A reduced charge that can be neither replaced nor removed stays readable
/// and counts until it lapses, and then the full grant does.
#[cfg(unix)]
#[test]
fn a_stranded_charge_lapses_to_the_full_grant() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: `geteuid` only reads the caller's identity.
    if unsafe { libc::geteuid() } == 0 {
        // Root writes into a directory whatever its permissions.
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 1024);
    let permit = pool.reserve(Some(4), Some(1024)).unwrap();
    permit.charge_cpu(1).unwrap();
    let charges = dir.path().join(CHARGES_DIR);
    std::fs::set_permissions(&charges, std::fs::Permissions::from_mode(0o555)).unwrap();
    let raised = permit.charge_cpu(3);
    let rewritten = std::fs::read_to_string(charge_file(&permit));
    age_charge(&permit, CHARGE_LAPSE + Duration::from_secs(2));
    let lapsed = counted(dir.path());
    std::fs::set_permissions(&charges, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(raised.is_err());
    assert_eq!(rewritten.unwrap(), "1", "the old charge is still there");
    assert_eq!(lapsed, (Some(4), Some(1024), 4));
}

#[test]
fn a_charge_goes_with_its_lease() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let permit = pool.reserve(Some(4), None).unwrap();
    permit.charge_cpu(1).unwrap();
    let charge = charge_file(&permit);
    drop(permit);
    assert!(!charge.exists());

    // A dead holder's lease and the charge it left.
    let dead = dir.path().join(LEASES_DIR).join("dead");
    std::fs::write(&dead, b"{}").unwrap();
    let left = dir.path().join(CHARGES_DIR).join("dead");
    std::fs::write(&left, b"1").unwrap();
    assert!(
        scan_leases(&dir.path().join(LEASES_DIR))
            .unwrap()
            .is_empty()
    );
    assert!(!dead.exists());
    assert!(!left.exists());
}

/// A pool of four cores in a four-core cgroup, as a process pinned to
/// `pinned` of them sees it.
fn pinned_pool(dir: &Path, pinned: u64) -> Pool {
    let mut pool = pool_at(dir, 4, 0);
    pool.set_local_budget(0, true, pinned, None);
    pool.set_cpus_outside_affinity(4, 0);
    pool
}

#[test]
fn a_pinned_compile_starts_beside_a_reservation_that_fits_on_other_cpus() {
    let dir = tempfile::tempdir().unwrap();
    let reserving = pinned_pool(dir.path(), 4);
    let _reservation = reserving.reserve(Some(3), None).unwrap();
    let pinned = pinned_pool(dir.path(), 3);
    assert_eq!(pinned.cpus_outside_affinity, 1);
    assert!(pinned.try_admit(1, None).unwrap().is_some());
}

#[test]
fn a_pinned_compile_waits_for_a_reservation_that_fills_the_cgroup() {
    let dir = tempfile::tempdir().unwrap();
    let reserving = pinned_pool(dir.path(), 4);
    let _reservation = reserving.reserve(Some(4), None).unwrap();
    let pinned = pinned_pool(dir.path(), 3);
    let mut state = AdmissionState::new(0);
    let one = record_resources(None, None, 1, 0);
    assert!(
        pinned
            .try_admit_state(one, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    // Four reserved, one of them assumed to sit outside the pin. The pool is
    // full too, but the reservation is still what fills this ceiling.
    assert_eq!(
        state.held_back_by_reservation,
        Some(HeldBack {
            cpu: Some((4, 3)),
            memory: None
        })
    );
}

#[test]
fn compiles_are_charged_in_full_against_a_pinned_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let pinned = pinned_pool(dir.path(), 3);
    let demand = Demand::new("compile", false);
    let one = record_resources(None, None, 1, 0);
    let held: Vec<_> = (0..3)
        .map(|_| {
            pinned
                .try_admit_named(one, 1, None, &mut None, Some(&demand))
                .unwrap()
                .unwrap()
        })
        .collect();
    let mut state = AdmissionState::new(0);
    assert!(
        pinned
            .try_admit_state(one, 1, None, &mut state, Some(&demand))
            .unwrap()
            .is_none()
    );
    assert_eq!(state.held_back_by_reservation, None);
    drop(held);
}

#[test]
fn an_unpinned_compile_names_the_reservation_that_holds_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pinned_pool(dir.path(), 4);
    assert_eq!(pool.cpus_outside_affinity, 0);
    let _reservation = pool.reserve(Some(4), None).unwrap();
    let mut state = AdmissionState::new(0);
    let one = record_resources(None, None, 1, 0);
    assert!(
        pool.try_admit_state(one, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        state.held_back_by_reservation,
        Some(HeldBack {
            cpu: Some((4, 4)),
            memory: None
        })
    );
}

#[test]
fn only_marked_reservations_are_discounted_outside_the_pin() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pinned_pool(dir.path(), 3);
    let demand = Demand::new("compile", false);
    let one = record_resources(None, None, 1, 0);
    let compiler = pool
        .try_admit_named(one, 1, None, &mut None, Some(&demand))
        .unwrap()
        .unwrap();
    let reservation = pool.reserve(Some(1), None).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    // The reservation sits outside the pin; the compiler does not.
    assert_eq!(domain_used(&live, pool.pressure_domain, 1).cpu, 1);
    drop((compiler, reservation));

    let unreadable: Lease =
        serde_json::from_str(r#"{"version":1,"weight":1,"priority":"normal"}"#).unwrap();
    assert_eq!(domain_used(&[unreadable], "any", 1).cpu, 1);
}

#[test]
fn a_memory_reservation_is_named_as_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, GIB);
    pool.domain_memory_capacity = 4 * GIB;
    let _reservation = pool.reserve(None, Some(4 * GIB)).unwrap();
    let mut state = AdmissionState::new(0);
    let one = record_resources(Some(1), Some(GIB), 1, GIB);
    assert!(
        pool.try_admit_state(one, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    let held = state.held_back_by_reservation.take().unwrap();
    assert_eq!(held.cpu, None);
    assert_eq!(held.memory, Some((4 * GIB, 4 * GIB)));
    assert!(held.warning().contains("4.0 GiB of memory"));
    assert!(!held.warning().contains("cores"));
}

#[test]
fn a_gated_attempt_forgets_the_reservation_it_saw_before() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pinned_pool(dir.path(), 4);
    let reservation = pool.reserve(Some(4), None).unwrap();
    let mut state = AdmissionState::new(0);
    let one = record_resources(None, None, 1, 0);
    assert!(
        pool.try_admit_state(one, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    assert!(state.held_back_by_reservation.is_some());
    drop(reservation);

    let _running = pool.reserve(Some(1), None).unwrap();
    pool.available_memory = || Some(crate::util::Available::host(0));
    assert!(
        pool.try_admit_state(one, 1, Some(GIB), &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.last_gate, Some("available-memory"));
    assert_eq!(state.held_back_by_reservation, None);
}

#[test]
fn domain_budgets_that_differ_only_outside_the_pin_are_each_checked() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let _reservation = pool.reserve(Some(2), None).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    let one = record_resources(None, None, 1, 0);
    let record = |ticket, outside| {
        let mut record = pool.waiting_record(one, 1, None, 0, ticket);
        record.domain_cpu_cap = Some(4);
        record.cpus_outside_affinity = outside;
        record
    };
    // The same ceiling: only the excluded CPUs tell the two checks apart, and
    // the second waiter, which the reservation counts against, refuses.
    let older = [record(1, 2), record(2, 0)];
    assert!(
        admission_decision(8, &live, older.iter(), &record(3, 2)) == AdmissionDecision::Waiting
    );
}

#[test]
fn a_pass_accounts_for_the_discount_moving_between_reservations() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let _small = pool.reserve(Some(1), None).unwrap();
    let _large = pool.reserve(Some(3), None).unwrap();
    let mut live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    // The small one first, so that a per-lease discount would fall on it.
    live.sort_by_key(|lease| lease.cpu);
    let record = |ticket, cpu| {
        let resources = record_resources(Some(cpu), None, cpu, 0);
        let mut record = pool.waiting_record(resources, cpu, None, 0, ticket);
        record.domain_cpu_cap = Some(4);
        record.cpus_outside_affinity = 2;
        record
    };
    // Once the one-core reservation exits, the other charges one core and the
    // older request fits, unless a newer compilation has taken its room.
    let older = [record(1, 3)];
    assert!(
        admission_decision(8, &live, older.iter(), &record(2, 1)) == AdmissionDecision::Waiting
    );
}

#[test]
fn a_gated_attempt_still_names_the_reservation_holding_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, GIB);
    pool.domain_memory_capacity = 4 * GIB;
    let _reservation = pool.reserve(None, Some(4 * GIB)).unwrap();
    pool.available_memory = || Some(crate::util::Available::host(0));
    let mut state = AdmissionState::new(0);
    let one = record_resources(Some(1), Some(GIB), 1, GIB);
    assert!(
        pool.try_admit_state(one, 1, Some(GIB), &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.last_gate, Some("available-memory"));
    assert_eq!(
        state.held_back_by_reservation.and_then(|held| held.memory),
        Some((4 * GIB, 4 * GIB))
    );
}

/// Whether starting `charge` cores delays no queued prefix, found by trying
/// every set of running work, reservations and earlier requests that may have
/// finished.
fn delays_nobody(
    capacity: u64,
    compiles: &[u64],
    reservations: &[u64],
    outside: u64,
    older: &[u64],
    charge: u64,
) -> bool {
    let charged = |finished: u32| {
        let running = |items: &[u64], offset: usize| -> u64 {
            items
                .iter()
                .enumerate()
                .filter(|(index, _)| finished & (1 << (offset + index)) == 0)
                .map(|(_, cpu)| cpu)
                .sum()
        };
        running(compiles, 0) + running(reservations, compiles.len()).saturating_sub(outside)
    };
    if charged(0) + charge > capacity {
        return false;
    }
    let leases = compiles.len() + reservations.len();
    (0..older.len()).all(|last| {
        let mut ever_fits = false;
        for finished in 0..1_u32 << (leases + last) {
            let queued: u64 = older[..=last]
                .iter()
                .enumerate()
                .filter(|(index, _)| finished & (1 << (leases + index)) == 0)
                .map(|(_, cpu)| cpu)
                .sum();
            let used = charged(finished) + queued;
            if used <= capacity {
                ever_fits = true;
                if used + charge > capacity {
                    return false;
                }
            }
        }
        ever_fits
    })
}

#[test]
fn passing_beside_reservations_matches_trying_every_completion_order() {
    const LISTS: [&[u64]; 10] = [
        &[],
        &[1],
        &[2],
        &[3],
        &[1, 1],
        &[1, 3],
        &[2, 1],
        &[2, 2],
        &[2, 3],
        &[3, 1],
    ];
    for capacity in 1..=6 {
        for (compiles, reservations) in LISTS.iter().flat_map(|a| LISTS.iter().map(move |b| (a, b)))
        {
            for older in LISTS.iter().filter(|older| !older.is_empty()) {
                for (outside, charge) in (1..4).flat_map(|o| (1..4).map(move |c| (o, c))) {
                    let held: u64 = reservations.iter().sum();
                    let allowed = pass_beside_reservations(
                        capacity,
                        held.saturating_sub(outside),
                        compiles,
                        older,
                        charge,
                        |_, _| {},
                    );
                    // A nextest run gives its cores back one at a time.
                    let cores = vec![1; held as usize];
                    let safe = delays_nobody(capacity, compiles, &cores, outside, older, charge);
                    assert!(
                        !allowed || safe,
                        "unsafe pass: {capacity} {compiles:?} {reservations:?} -{outside} {older:?} +{charge}"
                    );
                    assert!(
                        allowed || !safe,
                        "safe pass refused: {capacity} {compiles:?} {reservations:?} -{outside} {older:?} +{charge}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_gated_low_priority_attempt_is_attributed_within_its_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let normal = pool_at(dir.path(), 4, 0);
    let _reservation = normal.reserve(Some(3), None).unwrap();
    normal.mark_priority_wait();
    let mut low = pool_at(dir.path(), 4, 0);
    low.priority = SchedulerPriority::Low;
    low.available_memory = || Some(crate::util::Available::host(0));
    let mut state = AdmissionState::new(0);
    let one = record_resources(None, None, 1, 0);
    assert!(
        low.try_admit_state(one, 1, Some(GIB), &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.last_gate, Some("available-memory"));
    // One core is left for normal work, so three reserved fill the other three.
    assert_eq!(
        state.held_back_by_reservation.and_then(|held| held.cpu),
        Some((3, 3))
    );
}

#[test]
fn an_unreadable_queue_does_not_get_an_attempt_past_the_memory_gate() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_at(dir.path(), 4, 0);
    let _running = pool.reserve(Some(1), None).unwrap();
    let waiters = dir.path().join(WAITERS_DIR);
    let _ = std::fs::remove_dir_all(&waiters);
    std::fs::write(&waiters, b"not a directory").unwrap();
    pool.available_memory = || Some(crate::util::Available::host(0));
    let mut state = AdmissionState::new(0);
    let one = record_resources(None, None, 1, 0);
    assert!(
        pool.try_admit_state(one, 1, Some(GIB), &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.last_gate, Some("available-memory"));
}

#[test]
fn a_reservation_that_shrinks_without_exiting_does_not_open_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 8, 0);
    let _reservation = pool.reserve(Some(4), None).unwrap();
    let live = scan_leases(&dir.path().join(LEASES_DIR)).unwrap();
    let record = |ticket, cpu| {
        let resources = record_resources(Some(cpu), None, cpu, 0);
        let mut record = pool.waiting_record(resources, cpu, None, 0, ticket);
        record.domain_cpu_cap = Some(4);
        record.cpus_outside_affinity = 2;
        record
    };
    // A nextest run can give back one core: the older request then fits,
    // unless a newer compilation has taken its room.
    let older = [record(1, 3)];
    assert!(
        admission_decision(8, &live, older.iter(), &record(2, 1)) == AdmissionDecision::Waiting
    );
}

#[test]
fn a_request_too_large_for_its_headroom_blames_no_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let normal = pool_at(dir.path(), 8, 0);
    let _reservation = normal.reserve(Some(1), None).unwrap();
    normal.mark_priority_wait();
    let mut low = pool_at(dir.path(), 8, 0);
    low.priority = SchedulerPriority::Low;
    low.available_memory = || Some(crate::util::Available::host(0));
    let mut state = AdmissionState::new(0);
    let seven = record_resources(None, None, 7, 0);
    assert!(
        low.try_admit_state(seven, 7, Some(GIB), &mut state, None)
            .unwrap()
            .is_none()
    );
    assert_eq!(state.held_back_by_reservation, None);
}

/// Several builds at once queue a few hundred requests for work that takes
/// tens of milliseconds each, as build scripts compiling C do. Admission has
/// to keep pace with the releases, or permits sit free with work queued for
/// them. When every queued request attempted forty times a second and read
/// the whole queue under the registrar lock each time, the lock was never
/// free and the requests at the front seldom got it: each admission from
/// this queue came after several thousand records had been read, and found
/// two or three of the other seven permits in use.
///
/// Judged by the records read for each admission. How full the pool stays is
/// what matters, but it follows the machine: a virtual machine with four
/// cores kept four of the seven in use with the code that keeps six in use
/// on a workstation. The reading that kept the lock busy is counted the same
/// on both.
#[test]
fn a_long_queue_of_short_work_is_admitted_without_reading_it_over() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    const PERMITS: u64 = 8;
    const REQUESTERS: u64 = 200;
    const WORK: Duration = Duration::from_millis(80);
    // The first admissions are the requesters all arriving at once, which
    // says nothing of how full a queue keeps the pool.
    const SETTLING: u64 = 64;
    const ADMISSIONS: u64 = 300;
    /// Tells the requesters to stop and stops counting, however the test
    /// ends: one that fails must not leave them asking, or its counter
    /// behind for the tests that run after it.
    struct Finish {
        stop: Arc<AtomicBool>,
        reads: Arc<AtomicU64>,
    }
    impl Drop for Finish {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            QUEUE_READS
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(_, counted)| !Arc::ptr_eq(counted, &self.reads));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    QUEUE_READS
        .write()
        .unwrap()
        .push((dir.path().join(WAITERS_DIR), reads.clone()));
    let finish = Finish {
        stop: stop.clone(),
        reads: reads.clone(),
    };
    let in_use = Arc::new(AtomicU64::new(0));
    let admitted = Arc::new(AtomicU64::new(0));
    let others_in_use = Arc::new(AtomicU64::new(0));
    let requesters: Vec<_> = (0..REQUESTERS)
        .map(|index| {
            let (in_use, admitted, others_in_use, stop) = (
                in_use.clone(),
                admitted.clone(),
                others_in_use.clone(),
                stop.clone(),
            );
            let path = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let pool = pool_at(&path, PERMITS, 0);
                let demand = Demand::new(&format!("work-{index}"), false);
                while !stop.load(Ordering::Relaxed) {
                    let permit = pool
                        .admit_unless_held(&demand, None)
                        .expect("the pool admits");
                    let others = in_use.fetch_add(1, Ordering::SeqCst);
                    let turn = admitted.fetch_add(1, Ordering::SeqCst);
                    if (SETTLING..ADMISSIONS).contains(&turn) {
                        others_in_use.fetch_add(others, Ordering::SeqCst);
                    }
                    // Once the count is in, the rest only have to get out.
                    if !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(WORK);
                    }
                    in_use.fetch_sub(1, Ordering::SeqCst);
                    drop(permit);
                }
            })
        })
        .collect();
    let started = Instant::now();
    while admitted.load(Ordering::SeqCst) < ADMISSIONS
        && started.elapsed() < Duration::from_secs(120)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Taken before the requesters are told to stop: what they read and are
    // admitted for while leaving is not the queue being judged.
    let admitted = admitted.load(Ordering::SeqCst);
    let read = reads.load(Ordering::Relaxed);
    // Said before waiting for the requesters, which would wait for ever on
    // one whose admission never comes. They are told to stop all the same,
    // and left to it.
    assert!(
        admitted >= ADMISSIONS,
        "only {admitted} requests were admitted in two minutes"
    );
    drop(finish);
    for requester in requesters {
        requester.join().unwrap();
    }
    let others = others_in_use.load(Ordering::SeqCst) as f64 / (ADMISSIONS - SETTLING) as f64;
    // Reading the whole queue once for every admission would be `REQUESTERS`
    // records each. Reading it on every attempt came to 3,500 where this
    // test was written, and to 9,500 with one core to run on; reading only
    // as far as each attempt needs comes to about 40 on either.
    assert!(
        read / admitted < REQUESTERS,
        "{} queue records were read for each admission from a queue of {REQUESTERS}, \
         which found {others:.1} of the other {} permits in use",
        read / admitted,
        PERMITS - 1
    );
}

/// Admission reads the queue oldest first and stops reading at a refusal.
/// That is the decision the whole queue would give only if no request
/// further down can take a refusal back, whatever mix of sizes, builds,
/// containers, priorities, reservations and older writers it holds.
#[test]
fn a_refusal_by_the_oldest_requests_stands_with_the_rest_of_the_queue() {
    let (mut refused_early, mut refused_late, mut admitted) = (0, 0, 0);
    for seed in 0..4096_u64 {
        let mut state = seed + 1;
        // Half the pools are roomy and lightly limited, so that requests
        // are also let through.
        let roomy = seed % 2 == 0;
        let capacity = if roomy {
            sim_random(&mut state, 24, 96)
        } else {
            sim_random(&mut state, 2, 24)
        };
        let least = if roomy { capacity / 2 } else { 1 };
        let unit = GIB * sim_random(&mut state, 1, 3);
        let domains: Vec<_> = (0..sim_random(&mut state, 1, 3))
            .map(|index| {
                (
                    format!("domain-{index}"),
                    sim_random(&mut state, least, capacity),
                )
            })
            .collect();
        let builds: Vec<_> = (0..sim_random(&mut state, 1, 4))
            .map(|index| {
                (
                    format!("build-{index}"),
                    sim_random(&mut state, least, capacity),
                )
            })
            .collect();
        let make_record = |ticket: u64, state: &mut u64| {
            let domain = &domains[sim_random(state, 0, domains.len() as u64 - 1) as usize];
            let build = &builds[sim_random(state, 0, builds.len() as u64 - 1) as usize];
            let weight = sim_random(state, 1, 6);
            let mut record = sim_request(
                ticket,
                0,
                weight,
                1,
                (&domain.0, domain.1),
                (sim_random(state, 0, 3) > 0).then_some((build.0.as_str(), build.1)),
            )
            .record;
            record.bytes_per_permit = unit;
            if sim_random(state, 0, 3) > 0 {
                record.global_capacity = Some(sim_random(state, least, capacity));
            }
            // One in four is a record from a version that charged one weight.
            if sim_random(state, 0, 3) > 0 {
                record.cpu = Some(sim_random(state, 0, weight));
                record.memory_bytes = Some(sim_random(state, 0, weight * 2) * unit / 2);
                record.cpu_cap = Some(sim_random(state, least, capacity));
                record.mem_cap = Some(sim_random(state, least, capacity) * unit);
                record.domain_cpu_cap = Some(sim_random(state, least.min(domain.1), domain.1));
                record.domain_memory_cap =
                    Some(sim_random(state, least.min(domain.1), domain.1) * unit);
                record.cpus_outside_affinity = sim_random(state, 0, 3).saturating_sub(1);
            }
            if sim_random(state, 0, 4) == 0 {
                record.priority = "low".into();
            }
            record
        };
        let live: Vec<_> = (0..sim_random(&mut state, 0, 12))
            .map(|_| {
                let mut lease = sim_lease(&make_record(0, &mut state));
                lease.reservation = sim_random(&mut state, 0, 4) == 0;
                lease
            })
            .collect();
        let queue: Vec<_> = (1..=sim_random(&mut state, 1, if roomy { 8 } else { 24 }))
            .map(|ticket| make_record(ticket, &mut state))
            .collect();
        let request = make_record(100, &mut state);
        let whole = admission_decision(capacity, &live, queue.iter(), &request);
        if whole != AdmissionDecision::Waiting {
            admitted += 1;
        }
        for read in 0..queue.len() {
            let oldest = admission_decision(capacity, &live, queue[..read].iter(), &request);
            if oldest == AdmissionDecision::Waiting {
                assert_eq!(
                    whole,
                    AdmissionDecision::Waiting,
                    "seed {seed}: the oldest {read} of {} requests refuse it and all of them do not",
                    queue.len()
                );
                if read == 0 {
                    refused_early += 1;
                } else {
                    refused_late += 1;
                }
                break;
            }
        }
    }
    // The cases have to include refusals that needed part of the queue, and
    // requests the whole queue lets through.
    assert!(refused_early > 100, "{refused_early} refused unread");
    assert!(
        refused_late > 100,
        "{refused_late} refused by part of the queue"
    );
    assert!(admitted > 100, "{admitted} admitted");
}

#[test]
fn a_queue_records_name_carries_its_ticket() {
    let named = |name: &str| named_ticket(std::ffi::OsStr::new(name));
    assert_eq!(named("4021-Ab3dE9xQ-17-t5"), Some(5));
    assert_eq!(
        named("4021-Ab3dE9xQ-17-t18446744073709551615"),
        Some(u64::MAX)
    );
    // Records from versions that did not name the ticket, whose process
    // token can itself begin with the mark's letter.
    assert_eq!(named("4021-Ab3dE9xQ-17"), None);
    assert_eq!(named("4021-t3dE9xQ7-17"), None);
    assert_eq!(named("4021-Ab3dE9xQ-17-t"), None);
    assert_eq!(named("4021-Ab3dE9xQ-17-t5x"), None);
    assert_eq!(named("4021-Ab3dE9xQ-17-t99999999999999999999"), None);

    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut queued = None;
    assert!(
        pool.try_admit_queued(1, None, &mut queued)
            .unwrap()
            .is_none()
    );
    let entry = queued.as_ref().unwrap();
    assert_eq!(
        named_ticket(entry._guard.path.file_name().unwrap()),
        Some(entry.ticket)
    );
    drop(held);
}

/// What keeps an attempt cheap in a long queue: it lists every record and
/// reads only the ones it is asked for, never one younger than the request.
#[test]
fn a_queue_is_read_only_as_far_as_asked() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut entries: Vec<_> = (0..12).map(|_| None).collect();
    for entry in &mut entries {
        assert!(pool.try_admit_queued(1, None, entry).unwrap().is_none());
    }
    let waiters = dir.path().join(WAITERS_DIR);
    let tenth = entries[9].as_ref().unwrap().ticket;
    let unread = |queue: &Queue| {
        queue
            .slots
            .iter()
            .filter(|slot| matches!(slot.record, Probed::Unread))
            .count()
    };
    let mut queue = Queue::list(&waiters, tenth, false, None, &mut Vec::new()).unwrap();
    assert_eq!((queue.slots.len(), queue.older, unread(&queue)), (9, 9, 9));
    assert_eq!(queue.newest, entries[11].as_ref().unwrap().ticket);
    assert!(!queue.read_oldest(4, None, &mut Vec::new()).unwrap());
    assert_eq!(unread(&queue), 5);
    let tickets: Vec<_> = queue.oldest(4).map(|record| record.ticket).collect();
    let expected: Vec<_> = entries[..4]
        .iter()
        .map(|entry| entry.as_ref().unwrap().ticket)
        .collect();
    assert_eq!(tickets, expected);
    assert!(
        queue
            .read_oldest(usize::MAX, None, &mut Vec::new())
            .unwrap()
    );
    assert_eq!((unread(&queue), queue.read().count()), (0, 9));

    // A caller that asks about younger requests gets every record read.
    let whole = Queue::list(&waiters, tenth, true, None, &mut Vec::new()).unwrap();
    assert_eq!((whole.slots.len(), whole.older, unread(&whole)), (12, 9, 0));

    // A request that left is passed over, and one whose record names a
    // ticket it does not hold fails the scan, as any unreadable record does.
    entries[1] = None;
    let mut queue = Queue::list(&waiters, tenth, false, None, &mut Vec::new()).unwrap();
    assert_eq!(queue.older, 8);
    let record = serde_json::to_vec(&Waiting {
        ticket: 3,
        ..queue
            .probe(0, None, &mut Vec::new())
            .unwrap()
            .unwrap()
            .clone()
    })
    .unwrap();
    let _misnamed = pool.lock_record(&waiters, &record, Some(1)).unwrap();
    let mut queue = Queue::list(&waiters, tenth, false, None, &mut Vec::new()).unwrap();
    assert!(
        queue
            .read_oldest(usize::MAX, None, &mut Vec::new())
            .is_err()
    );
    drop(held);
}

/// A request far back in the queue sleeps on the record of a request ahead
/// of it, and has to wake when that request leaves or dies. Not on Windows,
/// where it looks for the record instead; see `Watch::start`.
#[cfg(not(windows))]
#[test]
fn a_watched_queue_record_reports_when_its_holder_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut ahead = None;
    assert!(
        pool.try_admit_queued(1, None, &mut ahead)
            .unwrap()
            .is_none()
    );
    let path = ahead.as_ref().unwrap()._guard.path.clone();
    let watch = Watch::start(&path).unwrap();
    assert!(
        watch
            .released
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "the record's holder is still queued"
    );
    drop(ahead);
    assert_eq!(
        watch.released.recv_timeout(Duration::from_secs(30)),
        Ok(true)
    );
    // A record already removed was let go of too.
    assert!(wait_for_release(&path));
    drop(held);
}

/// Another program can have a record open when its holder removes it: a
/// virus scanner, or a request watching the record. On Windows the name then
/// stays in the directory, and nothing can open it, until that program lets
/// go. A scan that meets it there has met a request that left, and must not
/// fail over it the way it does over a record it is not allowed to read.
#[test]
fn a_record_removed_while_another_program_has_it_open_has_left() {
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let path = records.join("watched");
    std::fs::write(&path, b"{}").unwrap();
    let open = File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    // Where removal takes the name away at once, the Windows probe creates
    // the file it looks for and finds nobody holding it.
    assert!(matches!(
        Record::probe(&path, true).unwrap(),
        Record::Gone | Record::Abandoned(_)
    ));
    assert!(scan_leases(&records).unwrap().is_empty());
    assert!(scan_waiters(&records).unwrap().is_empty());
    assert!(wait_for_release(&path));
    drop(open);
    assert!(departures(Some(&records))(&path));

    // What cannot be opened for another reason is still an error. Windows
    // refuses a directory the same way it refuses a file being removed.
    std::fs::create_dir(records.join("directory")).unwrap();
    assert!(Record::probe(&records.join("directory"), true).is_err());
    assert!(scan_leases(&records).is_err());
    assert!(scan_waiters(&records).is_err());
}

/// A request far back attempts seconds apart. Low-priority work is held back
/// only while normal-priority requests keep saying that they wait, which
/// they used to say at each attempt, so a long wait has to say it too.
#[test]
fn a_long_wait_keeps_saying_that_a_normal_request_waits() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut entries: Vec<_> = (0..QUEUE_FRONT).map(|_| None).collect();
    for entry in &mut entries {
        assert!(pool.try_admit_queued(1, None, entry).unwrap().is_none());
    }
    let resources = record_resources(None, None, 1, pool.bytes_per_permit);
    let mut state = AdmissionState::new(0);
    assert!(
        pool.try_admit_state(resources, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );
    let stamp = dir.path().join(PRIORITY_WAIT_STAMP);
    assert!(!stamp.exists(), "an attempt alone says nothing");

    // In a queue this long the wait may last eight seconds or more. Nothing
    // it waits for changes until it has said a second time that it waits,
    // which it can only have done after sleeping through a look, and then a
    // request just ahead leaves, which the next look finds. So how often it
    // said so does not depend on how fast this machine is, short of one that
    // stalls for those eight seconds.
    let mut outlook = state.outlook.take().unwrap();
    assert_eq!(outlook.ahead, QUEUE_FRONT);
    outlook.queued = 2048;
    //
    // By that second time the mark is made to look as old as a wait of
    // seconds would leave it, too old to hold low-priority work back, and
    // saying so again is what has to make it fresh.
    let mut stamped = None;
    let mut said_waiting = 0;
    let mut went_stale = false;
    let mut pacing = Pacing::new();
    let woke = pacing.wait(Some(&outlook), None, &mut || {
        said_waiting += 1;
        if said_waiting == 2 {
            std::fs::File::options()
                .write(true)
                .open(&stamp)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - PRIORITY_WAIT_FRESHNESS * 2)
                .unwrap();
            went_stale = !Pool::priority_stamp_is_fresh(&stamp);
            stamped = Instant::now().checked_sub(PRIORITY_STAMP_INTERVAL);
            entries[QUEUE_FRONT / 2] = None;
        }
        pool.keep_priority_wait_marked(&mut stamped);
    });
    assert_eq!(woke, Wake::Nearer);
    assert_eq!(said_waiting, 2);
    assert!(went_stale, "the mark was not made old");
    assert!(
        Pool::priority_stamp_is_fresh(&stamp),
        "a long wait let the mark go stale"
    );
    drop(held);
}

#[test]
fn a_long_wait_ends_when_the_request_is_due_to_be_offered_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut entries: Vec<_> = (0..QUEUE_FRONT).map(|_| None).collect();
    for entry in &mut entries {
        assert!(pool.try_admit_queued(1, None, entry).unwrap().is_none());
    }
    let resources = record_resources(None, None, 1, pool.bytes_per_permit);
    let mut state = AdmissionState::new(0);
    assert!(
        pool.try_admit_state(resources, 1, None, &mut state, None)
            .unwrap()
            .is_none()
    );

    // In a queue this long the request would go eight seconds or more
    // without attempting, and say sixteen times or more that it waits.
    // Its next offer to another machine is due long before that, and the
    // wait is over by then: after the one look that fits, or none on a
    // machine too busy to start one in time, with nothing it waits for
    // having changed.
    let mut outlook = state.outlook.take().unwrap();
    assert_eq!(outlook.ahead, QUEUE_FRONT);
    outlook.queued = 2048;
    let due = Instant::now() + POLL_MAX;
    let mut said_waiting = 0;
    let mut pacing = Pacing::new();
    let woke = pacing.wait(Some(&outlook), Some(due), &mut || said_waiting += 1);
    assert_eq!(woke, Wake::Timer);
    assert!(said_waiting <= 1, "it looked {said_waiting} times");
    assert!(Instant::now() >= due, "the wait ended early");

    // An offer that is already due leaves no wait at all.
    let looked = said_waiting;
    let woke = pacing.wait(Some(&outlook), Some(due), &mut || said_waiting += 1);
    assert_eq!((woke, said_waiting), (Wake::Timer, looked));
    drop(entries);
    drop(held);
}

#[test]
fn a_waiting_compilation_comes_back_when_it_owes_an_offer_or_a_warning() {
    let now = Instant::now();
    let offer = now + SPILL_RETRY_MAX;
    let warning = now + RESERVATION_NOTICE;
    // Work nobody else can take, with no reservation in its way, waits for
    // as long as the queue has it wait.
    assert_eq!(next_due(None, None, false), None);
    assert_eq!(next_due(Some(offer), None, false), Some(offer));
    // A reservation has to be warned of once it has held the compilation
    // back for ten seconds, which may end before a wait of twelve does.
    assert_eq!(next_due(None, Some(now), false), Some(warning));
    // Whichever is due first ends the wait.
    assert_eq!(next_due(Some(offer), Some(now), false), Some(offer));
    assert_eq!(
        next_due(Some(warning + SPILL_RETRY_MAX), Some(now), false),
        Some(warning)
    );
    // The warning is given once.
    assert_eq!(next_due(None, Some(now), true), None);
    assert_eq!(next_due(Some(offer), Some(now), true), Some(offer));
}

#[test]
fn a_request_far_back_looks_again_when_a_nearer_one_leaves_out_of_turn() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 1, 0);
    let held = pool.try_admit(1, None).unwrap().unwrap();
    let mut entries: Vec<_> = (0..10).map(|_| None).collect();
    for entry in &mut entries {
        assert!(pool.try_admit_queued(1, None, entry).unwrap().is_none());
    }
    let record = |entry: &Option<QueueEntry>| entry.as_ref().unwrap()._guard.path.clone();
    let resources = record_resources(None, None, 1, pool.bytes_per_permit);
    let mut state = AdmissionState::new(0);
    let attempt = |state: &mut AdmissionState| {
        assert!(
            pool.try_admit_state(resources, 1, None, state, None)
                .unwrap()
                .is_none()
        );
    };

    // Ten older requests are in its way. It counts the nearest eight, and
    // names them from the nearest to the one it waits to see leave.
    attempt(&mut state);
    let outlook = state.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.queued), (QUEUE_FRONT, 10));
    let expected: Vec<_> = entries[2..].iter().rev().map(record).collect();
    assert_eq!(outlook.blockers, expected);

    // One of the nearer ones is admitted out of turn, as when it passes a
    // request too large for what is free. The wait ends on the first look
    // for it, long before the timer of a queue this long.
    entries[6] = None;
    let mut outlook = state.outlook.take().unwrap();
    outlook.queued = 128;
    let mut pacing = Pacing::new();
    let mut said_waiting = 0;
    assert_eq!(
        pacing.wait(Some(&outlook), None, &mut || said_waiting += 1),
        Wake::Nearer,
        "a request that had already left was not looked for"
    );
    // It says that it is still waiting before each look, however long the
    // whole wait is allowed to be.
    assert_eq!(said_waiting, 1);
    assert_eq!(
        pacing.watch.is_some(),
        cfg!(not(windows)),
        "the oldest it counted is still queued, and watched where it can be"
    );

    // Nine are still in its way, so it stays that far back, behind the next
    // older one, and keeps the watch it has. It is queued itself by now.
    attempt(&mut state);
    let outlook = state.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.queued), (QUEUE_FRONT, 10));
    assert_eq!(outlook.blockers.last(), Some(&record(&entries[1])));

    // The watch it kept is on the request it named furthest ahead the first
    // time, which this attempt counts as a nearer one. When that request
    // leaves, eight are still in its way: it is not near the front, and
    // looks again as it does when any other nearer one leaves.
    entries[2] = None;
    let mut outlook = state.outlook.take().unwrap();
    outlook.queued = 128;
    assert_eq!(
        pacing.wait(Some(&outlook), None, &mut || ()),
        Wake::Nearer,
        "a nearer request that left was taken for the one furthest ahead"
    );
    attempt(&mut state);
    let outlook = state.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.queued), (QUEUE_FRONT, 9));
    assert_eq!(outlook.blockers.last(), Some(&record(&entries[0])));

    // With two more gone it is near the front and names no records.
    entries[0] = None;
    entries[1] = None;
    attempt(&mut state);
    let outlook = state.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.queued), (6, 7));
    assert!(outlook.blockers.is_empty());
    drop(held);
}

#[test]
fn a_request_that_fits_behind_one_that_does_not_is_known_to_wait_on_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    let pool = pool_at(dir.path(), 4, 0);
    let resources = |weight| record_resources(None, None, weight, pool.bytes_per_permit);
    let attempt = |weight, state: &mut AdmissionState| {
        pool.try_admit_state(resources(weight), weight, None, state, None)
            .unwrap()
    };
    let first = pool.try_admit(2, None).unwrap().unwrap();
    let second = pool.try_admit(2, None).unwrap().unwrap();

    // The oldest request wants the whole pool. One permit is free beside it,
    // but taking it would leave the pool short when the other lease ends, so
    // the small request is refused, and only a release can change that.
    let mut whole = AdmissionState::new(0);
    assert!(attempt(4, &mut whole).is_none());
    drop(second);
    let mut small = AdmissionState::new(0);
    assert!(attempt(1, &mut small).is_none());
    let outlook = small.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.room), (1, 2));
    assert!(outlook.passes);
    drop(whole);
    drop(small);

    // The oldest request fits what is free and has not come back for it yet.
    // The small one is refused the same way, but what it waits for now is
    // that request's turn.
    let second = pool.try_admit(2, None).unwrap().unwrap();
    let mut half = AdmissionState::new(0);
    assert!(attempt(2, &mut half).is_none());
    drop(second);
    let mut small = AdmissionState::new(0);
    assert!(attempt(1, &mut small).is_none());
    let outlook = small.outlook.as_ref().unwrap();
    assert_eq!((outlook.ahead, outlook.room), (1, 2));
    assert!(!outlook.passes);
    drop(first);
}
