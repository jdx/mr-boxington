//! What `cargo test` binaries were measured using, one small file per binary.
//!
//! A run narrowed to some of a binary's tests is remembered under what it
//! selected, never as the suite: its measurements say nothing about the tests
//! it left out. The suite's own peak is kept here as well, because the shared
//! ledger keeps its heaviest entries and would soon evict a small suite's.
use super::*;

const VERSION: u8 = 1;
/// Selections remembered for one test binary. The least recently used go
/// first, so someone trying many different filters cannot grow the file, and
/// a light filter is not evicted for being light.
pub(super) const MAX_SELECTIONS: usize = 128;

/// The part of a suite a run was narrowed to by its harness arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    /// A digest of the arguments that select tests.
    key: String,
    /// Whether an ordinary complete run includes all of these tests, so that
    /// its cost bounds theirs. Not so for ignored tests, or for arguments
    /// whose meaning is unknown.
    within_suite: bool,
}

impl Selection {
    pub(crate) fn new(selectors: &[String], within_suite: bool) -> Self {
        use sha2::Digest as _;
        let mut digest = sha2::Sha256::new();
        for selector in selectors {
            digest.update((selector.len() as u64).to_le_bytes());
            digest.update(selector.as_bytes());
        }
        Self {
            key: hex::encode(&digest.finalize()[..8]),
            within_suite,
        }
    }

    #[cfg(test)]
    pub(crate) fn within_suite(&self) -> bool {
        self.within_suite
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SuiteHistory {
    version: u8,
    /// The demand this is about, which the file name is only a digest of.
    name: String,
    /// The largest peak of any run of these tests, all or some of them.
    #[serde(default)]
    suite_peak: Option<u64>,
    /// Whether a complete run has succeeded. Until then the peak is only a
    /// minimum.
    #[serde(default)]
    suite_passed: bool,
    /// Least recently used first.
    #[serde(default)]
    selections: Vec<Measured>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Measured {
    selection: String,
    #[serde(default)]
    peak: Option<u64>,
    #[serde(default)]
    cores: Option<u64>,
    /// Whether these tests have succeeded. Until then the peak is only a
    /// minimum: they may need more once they get further.
    #[serde(default)]
    passed: bool,
}

fn raise(known: &mut Option<u64>, value: Option<u64>) -> bool {
    let raised = value > *known;
    if raised {
        *known = value;
    }
    raised
}

impl SuiteHistory {
    /// Anything unreadable, from another version or about another binary is
    /// no history.
    fn read(path: &Path, name: &str) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|history| history.version == VERSION && history.name == name)
            .unwrap_or_else(|| Self {
                version: VERSION,
                name: name.to_owned(),
                ..Self::default()
            })
    }

    fn selection(&self, selection: &Selection) -> Option<&Measured> {
        self.selections
            .iter()
            .find(|known| known.selection == selection.key)
    }

    /// Raise what is known. `false` when there is nothing worth writing.
    fn record(
        &mut self,
        selection: Option<&Selection>,
        peak: Option<u64>,
        cores: Option<u64>,
        passed: bool,
    ) -> bool {
        let passed = passed && peak.is_some();
        // What some of the suite's tests reached, the suite can reach too.
        let mut raised = selection.is_none_or(|selection| selection.within_suite)
            && raise(&mut self.suite_peak, peak);
        let Some(selection) = selection else {
            raised |= passed && !self.suite_passed;
            self.suite_passed |= passed;
            return raised;
        };
        if peak.is_none() && cores.is_none() {
            return raised;
        }
        let position = self
            .selections
            .iter()
            .position(|known| known.selection == selection.key);
        let mut entry = position.map_or_else(
            || Measured {
                selection: selection.key.clone(),
                ..Measured::default()
            },
            |index| self.selections[index].clone(),
        );
        raised |= raise(&mut entry.peak, peak)
            | raise(&mut entry.cores, cores)
            | (passed && !entry.passed);
        entry.passed |= passed;
        // Using an entry renews it, but only once it is halfway to eviction,
        // so that most runs write nothing.
        let old = position.is_some_and(|index| self.selections.len() - index > MAX_SELECTIONS / 2);
        if !raised && !old {
            return false;
        }
        if let Some(index) = position {
            self.selections.remove(index);
        }
        self.selections.push(entry);
        let surplus = self.selections.len().saturating_sub(MAX_SELECTIONS);
        self.selections.drain(..surplus);
        true
    }
}

impl Pool {
    pub(super) fn suite_history_path(&self, name: &str) -> PathBuf {
        test_history_path(&self.dir.join(TEST_HISTORY_DIR), name).with_extension("json")
    }

    /// Plan a `cargo test` binary.
    ///
    /// Only a complete run can lower the guess for the suite. A selection is
    /// planned from its own measurements, then from the suite it is part of,
    /// then from the guess.
    pub(super) fn suite_plan(&self, demand: &Demand, ledger: &MemoryLedger) -> Plan {
        let path = self.suite_history_path(&demand.name);
        let history = SuiteHistory::read(&path, &demand.name);
        refresh_test_history(&path);
        let selection = demand.selection.as_ref();
        let own = selection
            .and_then(|selection| history.selection(selection))
            .cloned()
            .unwrap_or_default();
        let bounded = selection.is_none_or(|selection| selection.within_suite);

        // What a binary was measured using beats what it said or what its
        // harness would default to: libtest starts a thread per CPU whether or
        // not the tests keep them busy.
        let suite_cores = ledger
            .cpus
            .get(&demand.name)
            .copied()
            .filter(|_| bounded)
            .or(demand.threads)
            .unwrap_or_else(|| self.domain_capacity.div_ceil(2))
            .max(1);
        let cores = own.cores.unwrap_or(suite_cores).max(1);
        if self.bytes_per_permit == 0 {
            return Plan {
                resources: Resources {
                    cpu: cores,
                    memory_bytes: 0,
                },
                weight: cores.min(self.domain_capacity),
                predicted: None,
                source: "unmeasured",
            };
        }

        // The ledger's peak can come from ignored tests, or from a version that
        // did not note whether the whole suite ran, so it counts only until a
        // complete run has succeeded, and only as a minimum.
        let recorded = if history.suite_passed {
            history.suite_peak
        } else {
            ledger
                .crates
                .get(&ledger_key(&demand.name, false))
                .copied()
                .max(
                    history
                        .suite_peak
                        .filter(|peak| *peak > self.bytes_per_permit),
                )
        }
        .filter(|_| bounded);
        let shares = |cores: u64| {
            cores
                .min(self.domain_capacity)
                .saturating_mul(self.bytes_per_permit)
        };
        // A peak is the largest single process, and each of the harness's
        // threads can start one. Allow every thread that peak, up to the
        // whole shares charged without a measurement. A larger peak never
        // gives a smaller charge.
        let charge = |peak: u64, cores: u64| {
            peak.saturating_mul(demand.width)
                .min(shares(cores))
                .max(peak)
        };
        let suite = recorded
            .filter(|_| history.suite_passed)
            .map(|peak| charge(peak, suite_cores));
        // A small peak of tests that never passed predicts nothing.
        let predicted = own
            .peak
            .filter(|peak| own.passed || *peak > self.bytes_per_permit)
            .or(recorded);
        let own_charge = charge(own.peak.unwrap_or(0), cores);
        let memory_bytes = match (selection, suite) {
            (None, Some(suite)) => suite,
            // A filter that matched nothing measures next to nothing, and may
            // match a heavy test after the next edit. Only the suite's own
            // measurement shows that less than a share is enough.
            (Some(_), suite) if own.passed => {
                own_charge.max(suite.unwrap_or(u64::MAX).min(self.bytes_per_permit))
            }
            (Some(_), Some(suite)) => suite.max(own_charge).max(self.bytes_per_permit),
            // The cores a failed filter used say nothing about the memory it
            // needs once it passes, so they do not shrink this guess.
            _ => {
                let minimum = own.peak.max(recorded).unwrap_or(0);
                let whole = minimum
                    .div_ceil(self.bytes_per_permit)
                    .max(suite_cores)
                    .max(cores);
                minimum.max(shares(whole))
            }
        };
        Plan {
            resources: Resources {
                cpu: cores,
                memory_bytes,
            },
            // The only charge older versions sharing the pool read.
            weight: memory_bytes
                .div_ceil(self.bytes_per_permit)
                .max(cores)
                .clamp(1, self.domain_capacity),
            predicted,
            source: if predicted.is_some() {
                "test-history"
            } else {
                "unmeasured"
            },
        }
    }

    /// Record a finished `cargo test` binary. `cores` is known only for a run
    /// that exited on its own.
    pub(super) fn record_suite_run(
        &self,
        demand: &Demand,
        status: &ExitStatus,
        measured: Option<u64>,
        cores: Option<u64>,
    ) -> Result<()> {
        let selection = demand.selection.as_ref();
        if selection.is_none()
            && let Some(cores) = cores
        {
            self.record_cpu(&demand.name, cores)?;
        }
        // A run killed for its memory needed more than it reached. The peak
        // of any other run is at least a minimum, however small: a measured
        // binary can be charged less than a share.
        let peak = measured
            .filter(|peak| *peak > 0 && self.bytes_per_permit > 0)
            .and_then(|measured| {
                ledger_peak(
                    measured,
                    oom_killed(status),
                    true,
                    true,
                    self.bytes_per_permit,
                )
            });
        self.record_suite_history(&demand.name, selection, peak, cores, status.success())
    }

    pub(super) fn record_suite_history(
        &self,
        name: &str,
        selection: Option<&Selection>,
        peak: Option<u64>,
        cores: Option<u64>,
        passed: bool,
    ) -> Result<()> {
        let path = self.suite_history_path(name);
        if !SuiteHistory::read(&path, name).record(selection, peak, cores, passed) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)
            .wrap_err_with(|| format!("failed to create {}", self.dir.display()))?;
        let mut lock = mbx_cache_core::open_shared_lock(&self.dir.join(TEST_HISTORY_LOCK))?;
        lock.lock()?;
        let mut history = SuiteHistory::read(&path, name);
        if !history.record(selection, peak, cores, passed) {
            return Ok(());
        }
        crate::util::write_advisory(&path, &serde_json::to_vec(&history)?)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::pool_at;
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    const SHARE: u64 = 1000;
    const PASSED: i32 = 0;
    const FAILED: i32 = 101 << 8;
    const KILLED: i32 = 9;
    const INTERRUPTED: i32 = 2;

    fn part(name: &str) -> Option<Selection> {
        Some(Selection::new(&[name.to_owned()], true))
    }

    fn ignored() -> Option<Selection> {
        Some(Selection::new(&["--ignored".to_owned()], false))
    }

    /// Two threads, on a pool of eight permits of `SHARE` bytes.
    fn demand(selection: Option<Selection>) -> Demand {
        let mut demand = Demand::test("suite", None).selecting(selection);
        demand.width = 2;
        demand
    }

    fn charged(pool: &Pool, selection: Option<Selection>) -> (u64, u64) {
        let resources = pool.demand_vector(&demand(selection)).resources;
        (resources.cpu, resources.memory_bytes)
    }

    /// What a finished run records, as `record_test_run` does.
    fn finish(pool: &Pool, selection: Option<Selection>, status: i32, peak: u64, cores: u64) {
        let status = ExitStatus::from_raw(status);
        let demand = demand(selection);
        if let Some(peak) = ledger_peak(peak, oom_killed(&status), false, status.success(), SHARE) {
            pool.record_peak(&demand.name, peak, false).unwrap();
        }
        let cores = status.code().map(|_| cores);
        pool.record_suite_run(&demand, &status, Some(peak), cores)
            .unwrap();
    }

    fn setup() -> (tempfile::TempDir, Pool) {
        let directory = tempfile::tempdir().unwrap();
        let pool = pool_at(directory.path(), 8, SHARE);
        (directory, pool)
    }

    const GUESS: (u64, u64) = (4, 4 * SHARE);

    #[test]
    fn a_filtered_run_teaches_only_its_own_filter() {
        let (_directory, pool) = setup();
        assert_eq!(charged(&pool, part("light")), GUESS);
        finish(&pool, part("light"), PASSED, 2, 1);
        assert_eq!(charged(&pool, part("light")), (1, SHARE));
        assert_eq!(charged(&pool, part("other")), GUESS);
        assert_eq!(charged(&pool, None), GUESS);
        assert_eq!(charged(&pool, ignored()), GUESS);
    }

    #[test]
    fn a_heavy_filter_raises_the_suite_without_replacing_its_guess() {
        let (_directory, pool) = setup();
        finish(&pool, part("heavy"), PASSED, 1500, 1);
        assert_eq!(charged(&pool, part("heavy")), (1, 1500));
        assert_eq!(charged(&pool, None), GUESS, "1500 bytes is only a minimum");
        finish(&pool, part("heavier"), PASSED, 6500, 2);
        assert_eq!(charged(&pool, None), (4, 7 * SHARE));
        assert_eq!(charged(&pool, part("other")), (4, 7 * SHARE));
    }

    #[test]
    fn a_complete_run_is_charged_its_peak_on_every_thread() {
        let (_directory, pool) = setup();
        finish(&pool, None, PASSED, 20, 3);
        assert_eq!(charged(&pool, None), (3, 40));
        assert_eq!(
            charged(&pool, part("new")),
            (3, SHARE),
            "a filter never seen keeps a whole share"
        );
        finish(&pool, part("new"), PASSED, 10, 1);
        assert_eq!(charged(&pool, part("new")), (1, 40));
        assert_eq!(
            charged(&pool, ignored()),
            GUESS,
            "a complete run leaves ignored tests out"
        );
        // Many threads never cost more than the shares charged before.
        finish(&pool, None, PASSED, 900, 1);
        assert_eq!(charged(&pool, None), (3, 1800));
        let mut wide = demand(None);
        wide.width = 64;
        assert_eq!(pool.demand_vector(&wide).resources.memory_bytes, 3 * SHARE);
        // Nor does a larger peak ever cost less than a smaller one.
        finish(&pool, None, PASSED, 1200, 1);
        assert_eq!(charged(&pool, None), (3, 2400));
        finish(&pool, None, PASSED, 3500, 1);
        assert_eq!(charged(&pool, None), (3, 3500));
    }

    #[test]
    fn a_filter_is_never_charged_less_than_it_measured() {
        let (_directory, pool) = setup();
        finish(&pool, None, PASSED, 20, 1);
        finish(&pool, part("grown"), PASSED, 700, 1);
        assert_eq!(charged(&pool, part("grown")), (1, SHARE));
        finish(&pool, part("grown"), PASSED, 5, 1);
        assert_eq!(charged(&pool, part("grown")), (1, SHARE));
    }

    #[test]
    fn a_failed_filter_keeps_its_memory_guess_until_it_passes() {
        let (_directory, pool) = setup();
        finish(&pool, part("red"), FAILED, 2, 1);
        assert_eq!(charged(&pool, part("red")), (1, 4 * SHARE));
        finish(&pool, part("red"), FAILED, 1500, 1);
        assert_eq!(charged(&pool, part("red")), (1, 4 * SHARE), "a minimum");
        finish(&pool, part("red"), FAILED, 5500, 1);
        assert_eq!(charged(&pool, part("red")), (1, 6 * SHARE));
        finish(&pool, part("red"), PASSED, 2, 1);
        assert_eq!(charged(&pool, part("red")), (1, 5500));

        let (_directory, pool) = setup();
        finish(&pool, part("red"), FAILED, 2, 1);
        finish(&pool, part("red"), PASSED, 2, 1);
        assert_eq!(charged(&pool, part("red")), (1, SHARE));
    }

    #[test]
    fn a_failed_suite_does_not_make_a_filters_peak_its_own() {
        let (_directory, pool) = setup();
        finish(&pool, None, FAILED, 2, 3);
        finish(&pool, part("heavy"), PASSED, 1500, 1);
        assert_eq!(charged(&pool, None), (3, 3 * SHARE));
        assert_eq!(charged(&pool, part("new")), (3, 3 * SHARE));
        finish(&pool, None, PASSED, 1500, 3);
        assert_eq!(charged(&pool, None), (3, 3 * SHARE));
    }

    #[test]
    fn ignored_tests_do_not_inherit_the_suites_peak() {
        let (_directory, pool) = setup();
        finish(&pool, None, PASSED, 6500, 1);
        assert_eq!(charged(&pool, None), (1, 6500));
        assert_eq!(charged(&pool, ignored()), GUESS);
    }

    #[test]
    fn a_signal_never_lowers_the_guess() {
        for selection in [None, part("stopped")] {
            let (_directory, pool) = setup();
            finish(&pool, selection.clone(), INTERRUPTED, 2, 1);
            assert_eq!(charged(&pool, selection.clone()), GUESS);
            finish(&pool, selection.clone(), KILLED, 3000, 1);
            assert_eq!(charged(&pool, selection), (4, 6 * SHARE));
        }
    }

    #[test]
    fn a_stopped_or_failed_run_never_lowers_a_measured_charge() {
        for status in [INTERRUPTED, FAILED] {
            for selection in [None, part("a")] {
                let (_directory, pool) = setup();
                finish(&pool, selection.clone(), PASSED, 900, 2);
                assert_eq!(charged(&pool, selection.clone()), (2, 1800));
                finish(&pool, selection.clone(), status, 1200, 1);
                assert_eq!(charged(&pool, selection.clone()), (2, 2 * SHARE));
                finish(&pool, selection.clone(), status, 2500, 1);
                assert_eq!(charged(&pool, selection), (2, 2500));
            }
        }
    }

    #[test]
    fn a_failed_runs_small_peak_still_raises_a_smaller_charge() {
        for status in [INTERRUPTED, FAILED] {
            for selection in [None, part("a")] {
                let (_directory, pool) = setup();
                finish(&pool, None, PASSED, 20, 1);
                finish(&pool, selection.clone(), PASSED, 10, 1);
                assert_eq!(charged(&pool, selection.clone()), (1, 40));
                finish(&pool, selection.clone(), status, 300, 1);
                assert_eq!(charged(&pool, selection), (1, 600));
            }
        }
    }

    #[test]
    fn a_passing_suite_drops_what_ignored_tests_needed() {
        let (_directory, pool) = setup();
        finish(&pool, ignored(), PASSED, 6500, 1);
        finish(&pool, None, PASSED, 20, 1);
        assert_eq!(charged(&pool, None), (1, 40));
        finish(&pool, ignored(), PASSED, 7000, 1);
        assert_eq!(charged(&pool, None), (1, 40));
        finish(&pool, part("grown"), PASSED, 3000, 1);
        assert_eq!(charged(&pool, None), (1, 3000), "part of the suite");
    }

    #[test]
    fn older_versions_see_all_the_memory_a_run_reserves() {
        let (_directory, pool) = setup();
        finish(&pool, None, PASSED, 6500, 1);
        finish(&pool, part("red"), FAILED, 1500, 1);
        let plan = pool.demand_vector(&demand(part("red")));
        assert_eq!(plan.resources.memory_bytes, 6500);
        assert_eq!(plan.weight, 7);
    }

    #[test]
    fn cores_are_learned_per_selection_without_a_memory_budget() {
        let directory = tempfile::tempdir().unwrap();
        let pool = pool_at(directory.path(), 8, 0);
        let passed = ExitStatus::from_raw(PASSED);
        pool.record_suite_run(&demand(part("a")), &passed, Some(5), Some(1))
            .unwrap();
        assert_eq!(charged(&pool, part("a")), (1, 0));
        assert_eq!(charged(&pool, None), (4, 0));
        // A budget set later must not take that run for a measurement.
        let pool = pool_at(directory.path(), 8, SHARE);
        assert_eq!(charged(&pool, part("a")), (1, 4 * SHARE));
        assert_eq!(pool.demand_vector(&demand(part("a"))).source, "unmeasured");
    }

    #[test]
    fn a_stated_thread_count_keeps_its_own_filters() {
        let (_directory, pool) = setup();
        finish(&pool, part("a"), PASSED, 2, 1);
        let narrow = Demand::test("suite", Some(3)).selecting(part("a"));
        assert_eq!(pool.demand_vector(&narrow).resources.cpu, 3);
    }

    #[test]
    fn history_keeps_the_filters_used_last() {
        let (_directory, pool) = setup();
        let name = demand(None).name;
        finish(&pool, None, PASSED, 20, 1);
        for index in 0..MAX_SELECTIONS * 2 {
            let peak = Some(5000 - index as u64);
            pool.record_suite_history(
                &name,
                part(&index.to_string()).as_ref(),
                peak,
                Some(1),
                true,
            )
            .unwrap();
            pool.record_suite_history(&name, part("0").as_ref(), Some(1), Some(1), true)
                .unwrap();
        }
        let path = pool.suite_history_path(&name);
        let history = SuiteHistory::read(&path, &name);
        assert!(history.suite_passed);
        assert_eq!(history.suite_peak, Some(5000));
        assert_eq!(history.selections.len(), MAX_SELECTIONS);
        let known = |name: &str| history.selection(&part(name).unwrap()).is_some();
        assert!(known("0"), "a filter in use is renewed");
        assert!(known(&(MAX_SELECTIONS * 2 - 1).to_string()));
        assert!(!known("1"));
        assert!(std::fs::metadata(path).unwrap().len() < 16 * 1024);
    }

    #[test]
    fn unreadable_or_foreign_history_is_ignored_and_replaced() {
        let (_directory, pool) = setup();
        let path = pool.suite_history_path(&demand(None).name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for contents in [
            "",
            "{",
            r#"{"version":2,"name":"suite [test]","suite_peak":1}"#,
            r#"{"version":1,"name":"another [test]","suite_peak":1}"#,
        ] {
            std::fs::write(&path, contents).unwrap();
            assert_eq!(charged(&pool, None), GUESS, "{contents}");
        }
        finish(&pool, part("a"), PASSED, 2, 1);
        assert_eq!(charged(&pool, part("a")), (1, SHARE));
    }
}
