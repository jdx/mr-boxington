//! Advisory, pool-wide pressure sampling. Call `sample` under the registrar lock.
//! Missing probes and stale state fail open; no sample is an OS memory limit.
//!
//! A pool is shared by every process using one cache directory, which can span
//! several containers. Each container is its own memory domain, so the pool
//! keeps one state file per domain rather than one for the whole pool.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const INTERVAL_MS: u64 = 500;
/// Headroom, as a share of total memory, below which a sample is bad.
const BAD_HEADROOM: f64 = 0.05;
/// Headroom a sample needs, above this share, to count as healthy.
const HEALTHY_HEADROOM: f64 = 0.10;
/// Full-stall percentage at which a sample is bad.
const BAD_STALL: f64 = 10.0;
/// Full-stall percentage a sample must stay below to count as healthy.
const HEALTHY_STALL: f64 = 2.0;
const STALE_MS: u64 = 3_000;
const VERSION: u8 = 1;
/// Pool subdirectory holding one state file per memory domain.
const DOMAINS_DIR: &str = "pressure";
/// A domain file this old belongs to a container or cgroup that is gone. Its
/// state expired long before this, so removing it loses nothing.
const DOMAIN_FILE_RETENTION: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The newest state this process sampled but could not save. Without it, a
/// failing write would re-probe on every admission poll and reset hysteresis.
static UNSAVED: Mutex<Option<(PathBuf, State)>> = Mutex::new(None);

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Reading {
    pub total: Option<u64>,
    pub available: Option<u64>,
    /// Every figure bounding `available`; see `util::Available`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<crate::util::Limit>,
    /// Full-stall microseconds, keyed by the source (never sum nested groups).
    pub stalls: BTreeMap<String, u64>,
    /// The cgroup each stall source describes, by identity. A source missing
    /// here describes the whole host.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stall_cgroups: BTreeMap<String, String>,
    /// Pages scanned by kswapd plus direct-reclaim stalls, counting only
    /// reclaim for the machine's memory, not for any cgroup's limit. `None`
    /// where the kernel does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_reclaim: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct State {
    version: u8,
    pub sampled_ms: u64,
    reading: Reading,
    bad_samples: u8,
    healthy_since: Option<u64>,
    /// Every figure found unhealthy since this episode of pressure began,
    /// by scope: a cgroup identity, or `None` for the host. Kept until
    /// recovery ends, because the figures that started the pressure are what
    /// recovery protects even after they read healthy again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blamed: Vec<Option<String>>,
    pub pressured: bool,
    pub valid: bool,
    pub recovered_ms: Option<u64>,
    pub last_admission_ms: Option<u64>,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Names the memory domain this process's probes describe.
///
/// A pathname cannot do this. Every container sees its own cgroup at
/// `/sys/fs/cgroup`, so two containers sharing a pool read different stall
/// counters and memory limits from identical paths. Subtracting one
/// container's counter from another's produces stalls that never happened,
/// and mixing their samples breaks hysteresis in both. The device and inode of
/// each memory cgroup directory do tell domains apart: a cgroup's inode is its
/// kernel-wide id, whichever namespace or mount shows it.
///
/// `/proc/pressure/memory` is left out. It reports the whole machine in every
/// container, and its identity changes with each proc mount, so including it
/// would split one cgroup's state between processes with different proc
/// mounts and let both skip the recovery spacing meant for that cgroup.
///
/// Computed once: a process does not change domain while it compiles.
pub(crate) fn domain() -> &'static str {
    static DOMAIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DOMAIN.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            use sha2::Digest;
            let identities = crate::cgroup::pressure_identities();
            if !identities.is_empty() {
                let mut hasher = sha2::Sha256::new();
                for identity in identities {
                    hasher.update(format!("{identity}\n"));
                }
                return hex::encode(&hasher.finalize()[..8]);
            }
        }
        // Without a visible cgroup the probes read only machine-wide figures,
        // which every process on the machine shares.
        "host".into()
    })
}

/// The pool's state file for one memory domain.
///
/// The first time a domain appears, files left by domains that have not
/// sampled for a day are removed, so a host that starts many containers does
/// not collect one file per container forever.
pub(crate) fn domain_state(pool: &Path, domain: &str) -> PathBuf {
    let directory = pool.join(DOMAINS_DIR);
    let path = directory.join(format!("{domain}.json"));
    if !path.exists() {
        prune(&directory, std::time::SystemTime::now());
    }
    path
}

/// Remove `.json` files in `directory` left unwritten for a day.
pub(crate) fn prune(directory: &Path, now: std::time::SystemTime) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= DOMAIN_FILE_RETENTION);
        if old
            && path
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn probe() -> Reading {
    let available = crate::util::memory_available();
    #[allow(unused_mut)]
    let mut reading = Reading {
        total: crate::util::memory_total_bytes(),
        available: available.as_ref().map(|available| available.bytes),
        limits: available
            .map(|available| available.limits)
            .unwrap_or_default(),
        ..Reading::default()
    };
    #[cfg(target_os = "linux")]
    for path in std::iter::once(std::path::PathBuf::from("/proc/pressure/memory"))
        .chain(crate::cgroup::pressure_files())
    {
        if let Some(total) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| full_total(&s))
        {
            let source = path.to_string_lossy().into_owned();
            if let Some(cgroup) = stall_cgroup(&path) {
                reading.stall_cgroups.insert(source.clone(), cgroup);
            }
            reading.stalls.insert(source, total);
        }
    }
    #[cfg(target_os = "linux")]
    {
        reading.global_reclaim = std::fs::read_to_string("/proc/vmstat")
            .ok()
            .and_then(|s| global_reclaim(&s));
    }
    reading
}

/// The cgroup a `memory.pressure` file describes, or `None` for the host.
///
/// The root cgroup has no `cgroup.type` and reports the whole host, like
/// `/proc/pressure/memory`. A container's namespace root has one and reports
/// the container.
#[cfg(target_os = "linux")]
fn stall_cgroup(path: &Path) -> Option<String> {
    path.parent()
        .filter(|_| !path.starts_with("/proc"))
        .filter(|directory| directory.join("cgroup.type").exists())
        .and_then(crate::cgroup::identity)
}

/// The global-reclaim activity counters in `/proc/vmstat`, summed.
///
/// kswapd reclaims only for the machine's own watermarks, and the kernel
/// counts `allocstall_*` only for direct reclaim that is not on behalf of a
/// cgroup limit, so neither moves while one cgroup reclaims against its own
/// `memory.high` or `memory.max`. `pgscan_direct` cannot be used: current
/// kernels count cgroup-limit reclaim in it too. khugepaged reclaims for the
/// machine as well. Proactive reclaim, requested through `memory.reclaim`, is
/// not a shortage and is left out.
#[cfg(any(target_os = "linux", test))]
fn global_reclaim(vmstat: &str) -> Option<u64> {
    let mut found = false;
    let mut sum = 0u64;
    for line in vmstat.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        if matches!(name, "pgscan_kswapd" | "pgscan_khugepaged") || name.starts_with("allocstall_")
        {
            sum = sum.wrapping_add(value.parse().ok()?);
            found = true;
        }
    }
    found.then_some(sum)
}

#[cfg(any(target_os = "linux", test))]
fn full_total(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == "full").then_some(())?;
        fields.find_map(|field| field.strip_prefix("total=")?.parse().ok())
    })
}

impl State {
    pub(crate) fn available_bytes(&self) -> Option<u64> {
        self.reading.available
    }

    pub(crate) fn recovering(&self) -> bool {
        self.healthy_since.is_some() || self.recovered_ms.is_some()
    }

    /// Where memory is short, as `util::short_scopes` reports it.
    ///
    /// Pressure can come from any figure: a cgroup's headroom, the host's, or
    /// the stalls of the host or of any cgroup above this process. Each one
    /// that was unhealthy during this episode names memory some compilations
    /// are using, and all of those compilations count, not just those behind
    /// the smallest headroom. A state with nothing blamed -- written by an
    /// older version, or describing no episode -- names no cause, so every
    /// compilation counts.
    pub(crate) fn short_scopes(&self) -> Option<Vec<String>> {
        crate::util::short_scopes(self.blamed.iter().cloned())
    }

    fn update(&mut self, now: u64, reading: Reading) {
        // A bad sample or an episode under way with nothing blamed was
        // recorded by a version that kept no causes. Its cause stays unknown
        // until the episode it starts or belongs to ends.
        let unknown_cause = (self.bad_samples > 0 || self.pressured || self.recovered_ms.is_some())
            && self.blamed.is_empty();
        let elapsed = now
            .checked_sub(self.sampled_ms)
            .filter(|n| *n > 0 && *n <= STALE_MS);
        let comparable = self.version == VERSION && elapsed.is_some();
        // Host-wide stalls without global reclaim come from cgroups reclaiming
        // against their own limits, such as a sibling over its `memory.high`.
        // Another compilation would not add to them, and the cgroups this
        // process sits in report their own stalls. That needs a cgroup stall
        // source read in both samples: cgroup v1 has none, so a build at its
        // own v1 limit stalls only in the host's figures. Where the counters
        // are missing or went backwards, host stalls count as before.
        let own_stalls_read = reading.stall_cgroups.keys().any(|source| {
            reading.stalls.contains_key(source) && self.reading.stalls.contains_key(source)
        });
        let host_reclaim_idle = comparable
            && own_stalls_read
            && self
                .reading
                .global_reclaim
                .zip(reading.global_reclaim)
                .is_some_and(|(before, now)| before == now);
        let stalls: Vec<(&String, f64)> = if comparable {
            reading
                .stalls
                .iter()
                .filter_map(|(source, value)| {
                    let delta = value.checked_sub(*self.reading.stalls.get(source)?)?;
                    // An ignored host source still counts as a calm reading,
                    // so recovery keeps its healthy interval and ramp.
                    let ignored = host_reclaim_idle && !reading.stall_cgroups.contains_key(source);
                    let delta = if ignored { 0 } else { delta };
                    Some((source, delta as f64 / (elapsed.unwrap() as f64 * 10.0)))
                })
                .collect()
        } else {
            Vec::new()
        };
        let stall_percent = stalls.iter().map(|(_, percent)| *percent).reduce(f64::max);
        let total = reading.total.filter(|n| *n > 0);
        let headroom = total
            .zip(reading.available)
            .map(|(total, available)| available as f64 / total as f64);
        // The scope of every figure that is not healthy now.
        let unhealthy: Vec<Option<String>> = reading
            .limits
            .iter()
            .filter(|limit| {
                total.is_some_and(|total| limit.bytes as f64 / total as f64 <= HEALTHY_HEADROOM)
            })
            .map(|limit| limit.cgroup.clone())
            .chain(
                stalls
                    .iter()
                    .filter(|(_, percent)| *percent >= HEALTHY_STALL)
                    .map(|(source, _)| reading.stall_cgroups.get(*source).cloned()),
            )
            .collect();
        if !comparable {
            // A forward gap discards stale evidence but not recovery spacing,
            // which expires on its own; a clock step back discards both.
            let spacing = (self.version == VERSION && now > self.sampled_ms).then(|| {
                (
                    self.recovered_ms,
                    self.last_admission_ms,
                    std::mem::take(&mut self.blamed),
                )
            });
            *self = Self::default();
            if let Some((recovered_ms, last_admission_ms, blamed)) = spacing {
                self.recovered_ms = recovered_ms;
                self.last_admission_ms = last_admission_ms;
                if recovered_ms.is_some() {
                    self.blamed = blamed;
                }
            }
        }
        self.valid = headroom.is_some() || stall_percent.is_some();
        let bad = headroom.is_some_and(|v| v < BAD_HEADROOM)
            || stall_percent.is_some_and(|v| v >= BAD_STALL);
        let healthy = self.valid
            && headroom.is_none_or(|v| v > HEALTHY_HEADROOM)
            && stall_percent.is_none_or(|v| v < HEALTHY_STALL);
        if !self.valid {
            self.pressured = false;
            self.bad_samples = 0;
            self.healthy_since = None;
            self.recovered_ms = None;
        } else if bad {
            self.bad_samples = self.bad_samples.saturating_add(1);
            self.healthy_since = None;
            if self.bad_samples >= 2 {
                self.pressured = true;
                self.recovered_ms = None;
            }
        } else {
            self.bad_samples = 0;
            if self.pressured && healthy {
                let start = *self.healthy_since.get_or_insert(now);
                if now.saturating_sub(start) >= 5_000 {
                    self.pressured = false;
                    self.recovered_ms = Some(now);
                    self.healthy_since = None;
                }
            } else {
                self.healthy_since = None;
            }
        }
        // Recovery ramping is temporary, not a permanent two-compiles/sec cap.
        if self
            .recovered_ms
            .is_some_and(|start| now.saturating_sub(start) >= 5_000)
        {
            self.recovered_ms = None;
        }
        if self.pressured || self.recovered_ms.is_some() {
            for scope in unknown_cause.then_some(None).into_iter().chain(unhealthy) {
                if !self.blamed.contains(&scope) {
                    self.blamed.push(scope);
                }
            }
        } else {
            self.blamed = unhealthy;
        }
        self.version = VERSION;
        self.sampled_ms = now;
        self.reading = reading;
    }
}

/// The caller holds the pool registrar lock across sampling and any state write.
///
/// Every process sampling into `path` must read the same memory domain; see
/// `domain`.
pub(crate) fn sample(path: &Path, now: u64, probe: fn() -> Reading) -> jdx_err::Result<State> {
    let mut state: State = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((kept_path, kept)) = unsaved.as_ref()
        && kept_path == path
        && (state.version != VERSION || kept.sampled_ms > state.sampled_ms)
    {
        state = kept.clone();
    }
    if state.version == VERSION
        && now
            .checked_sub(state.sampled_ms)
            .is_some_and(|age| age < INTERVAL_MS)
    {
        return Ok(state);
    }
    state.update(now, probe());
    let saved = save(path, &state);
    if saved.is_err() {
        *unsaved = Some((path.to_path_buf(), state.clone()));
    } else if unsaved
        .as_ref()
        .is_some_and(|(kept_path, _)| kept_path == path)
    {
        *unsaved = None;
    }
    saved.map(|()| state)
}

pub(crate) fn save(path: &Path, state: &State) -> jdx_err::Result<()> {
    crate::util::write_advisory(path, &serde_json::to_vec(state)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    #[test]
    fn a_domain_is_named_by_its_cgroup_device_and_inode() {
        use sha2::Digest;
        use std::os::unix::fs::MetadataExt;

        let identities: Vec<_> = crate::cgroup::memory_directories()
            .iter()
            .filter_map(|path| std::fs::metadata(path).ok())
            .map(|metadata| format!("{}:{}\n", metadata.dev(), metadata.ino()))
            .collect();
        if identities.is_empty() {
            assert_eq!(domain(), "host");
        } else {
            // Paths repeat across containers; kernel identities do not.
            let digest = sha2::Sha256::digest(identities.concat());
            assert_eq!(domain(), hex::encode(&digest[..8]));
        }
    }

    fn memory(available: u64) -> Reading {
        Reading {
            total: Some(100),
            available: Some(available),
            ..Reading::default()
        }
    }
    #[test]
    fn hysteresis_and_stale_recovery() {
        let mut state = State::default();
        state.update(1_000, memory(4));
        assert!(!state.pressured);
        state.update(1_500, memory(4));
        assert!(state.pressured);
        for now in (2_000..7_000).step_by(500) {
            state.update(now, memory(11));
            assert!(state.pressured);
        }
        state.update(7_000, memory(11));
        assert!(!state.pressured);
        assert_eq!(state.recovered_ms, Some(7_000));
        state.last_admission_ms = Some(7_000);
        let mut gap = state.clone();
        gap.update(10_100, memory(11));
        assert_eq!(gap.recovered_ms, Some(7_000), "a stale gap keeps spacing");
        assert_eq!(gap.last_admission_ms, Some(7_000));
        gap.update(12_000, memory(11));
        assert_eq!(gap.recovered_ms, None, "spacing still expires");
        let mut back = state.clone();
        back.update(6_000, memory(11));
        assert_eq!(back.recovered_ms, None, "a clock step back resets spacing");
        state.update(7_500, memory(0));
        state.update(8_000, memory(0));
        assert!(state.pressured);
        state.update(12_000, memory(0));
        assert!(
            !state.pressured,
            "stale observations cannot count as consecutive"
        );
        state.update(11_000, Reading::default());
        assert!(!state.valid);
    }
    #[test]
    fn psi_uses_deltas_and_discards_reset_counters() {
        fn psi(total: u64) -> Reading {
            Reading {
                stalls: BTreeMap::from([("host".into(), total)]),
                ..Reading::default()
            }
        }
        let mut state = State::default();
        state.update(1_000, psi(100));
        assert!(!state.valid);
        state.update(1_500, psi(50_100));
        state.update(2_000, psi(100_100));
        assert!(state.pressured);
        state.update(2_500, psi(0));
        assert!(!state.valid);
        assert!(!state.pressured);
        assert_eq!(
            full_total("some total=55\nfull avg10=0.0 total=42"),
            Some(42)
        );
        assert_eq!(full_total("some total=55"), None);
    }
    #[test]
    fn sampling_is_shared_and_rate_limited() {
        let dir = tempfile::tempdir().unwrap();
        let path = domain_state(dir.path(), "a");
        sample(&path, 1_000, || memory(0)).unwrap();
        sample(&path, 1_100, || panic!("too soon")).unwrap();
        let state = sample(&path, 1_500, || memory(0)).unwrap();
        assert!(state.pressured);
        let state = sample(&path, 1_600, || panic!("shared state")).unwrap();
        assert!(state.pressured);
    }
    #[test]
    fn failed_saves_keep_rate_limit_and_hysteresis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pressure.json");
        // A directory in place of the file makes every atomic write fail.
        std::fs::create_dir(&path).unwrap();
        assert!(sample(&path, 1_000, || memory(0)).is_err());
        let state = sample(&path, 1_100, || panic!("too soon")).unwrap();
        assert_eq!(state.sampled_ms, 1_000);
        assert!(sample(&path, 1_500, || memory(0)).is_err());
        let state = sample(&path, 1_600, || panic!("too soon")).unwrap();
        assert!(state.pressured);
    }
    fn limit(cgroup: Option<&str>, bytes: u64) -> crate::util::Limit {
        crate::util::Limit {
            cgroup: cgroup.map(Into::into),
            bytes,
        }
    }

    /// Two samples a second apart in which `source` stalled for `stall_ms`.
    fn scopes_after(
        limits: Vec<crate::util::Limit>,
        source: &str,
        stall_ms: u64,
    ) -> Option<Vec<String>> {
        let reading = |counter| Reading {
            total: Some(100),
            available: limits.iter().map(|limit| limit.bytes).min(),
            limits: limits.clone(),
            stalls: BTreeMap::from([(source.into(), counter)]),
            stall_cgroups: BTreeMap::from([(
                "/sys/fs/cgroup/memory.pressure".into(),
                "0:7".into(),
            )]),
            global_reclaim: None,
        };
        let mut state = State::default();
        state.update(1_000, reading(0));
        state.update(2_000, reading(stall_ms * 1_000));
        state.short_scopes()
    }

    #[test]
    fn each_unhealthy_figure_names_the_memory_that_is_short() {
        let cgroup_stalls = "/sys/fs/cgroup/memory.pressure";
        let host_stalls = "/proc/pressure/memory";
        // A cgroup stalling is short even when the host's headroom is smaller.
        assert_eq!(
            scopes_after(
                vec![limit(None, 20), limit(Some("0:7"), 30)],
                cgroup_stalls,
                500
            ),
            Some(vec!["0:7".into()])
        );
        // The host stalling is short even when a cgroup's headroom is smaller.
        assert_eq!(
            scopes_after(
                vec![limit(None, 50), limit(Some("0:7"), 3)],
                host_stalls,
                500
            ),
            None
        );
        // Every short cgroup counts, not just the one with least headroom.
        assert_eq!(
            scopes_after(
                vec![
                    limit(None, 90),
                    limit(Some("0:7"), 3),
                    limit(Some("0:8"), 8)
                ],
                cgroup_stalls,
                0
            ),
            Some(vec!["0:7".into(), "0:8".into()])
        );
        // Nothing unhealthy names no cause.
        assert_eq!(
            scopes_after(
                vec![limit(None, 90), limit(Some("0:8"), 40)],
                cgroup_stalls,
                0
            ),
            None
        );
        // Older readings carry no figures at all, so nothing is ruled out.
        assert_eq!(scopes_after(Vec::new(), cgroup_stalls, 0), None);
    }

    #[test]
    fn recovery_keeps_blaming_what_started_the_pressure() {
        let host_stalls = "/proc/pressure/memory";
        // A child cgroup has the least headroom, but the host stalled.
        let reading = |counter| Reading {
            total: Some(100),
            available: Some(40),
            limits: vec![limit(None, 90), limit(Some("0:8"), 40)],
            stalls: BTreeMap::from([(host_stalls.into(), counter)]),
            ..Reading::default()
        };
        let mut state = State::default();
        for (now, counter) in [(1_000, 0), (1_500, 250_000), (2_000, 500_000)] {
            state.update(now, reading(counter));
        }
        assert!(state.pressured);
        assert_eq!(state.short_scopes(), None);
        // Five healthy seconds end the pressure; five more end recovery.
        for now in (2_500..12_500).step_by(500) {
            state.update(now, reading(500_000));
            assert_eq!(state.short_scopes(), None, "at {now}");
        }
        assert!(!state.pressured && state.recovered_ms.is_some());
        state.update(12_500, reading(500_000));
        assert_eq!(state.recovered_ms, None);
        assert!(state.blamed.is_empty(), "the episode is over");
    }

    #[test]
    fn a_pressured_state_from_an_older_version_blames_the_host() {
        // Older versions keep the same state version but drop `blamed`.
        let mut state = State::default();
        let reading = Reading {
            total: Some(100),
            available: Some(2),
            limits: vec![limit(None, 90), limit(Some("0:8"), 2)],
            ..Reading::default()
        };
        state.update(1_000, reading.clone());
        state.update(1_500, reading);
        assert!(state.pressured);
        assert_eq!(state.short_scopes(), Some(vec!["0:8".into()]));
        let mut older: serde_json::Value = serde_json::to_value(&state).unwrap();
        older.as_object_mut().unwrap().remove("blamed");
        let mut older: State = serde_json::from_value(older).unwrap();
        assert!(older.pressured);
        assert_eq!(older.short_scopes(), None);
        // Later samples blaming a child do not narrow the unknown cause.
        older.update(2_000, reading_short_child());
        assert!(older.pressured);
        assert_eq!(older.short_scopes(), None);
    }

    #[test]
    fn a_first_bad_sample_from_an_older_version_blames_the_host() {
        let mut state = State::default();
        state.update(1_000, reading_short_child_bad());
        assert_eq!(state.bad_samples, 1);
        let mut older: serde_json::Value = serde_json::to_value(&state).unwrap();
        older.as_object_mut().unwrap().remove("blamed");
        let mut older: State = serde_json::from_value(older).unwrap();
        older.update(1_500, reading_short_child_bad());
        assert!(older.pressured);
        assert_eq!(older.short_scopes(), None);
    }

    fn reading_short_child_bad() -> Reading {
        Reading {
            available: Some(2),
            limits: vec![limit(None, 90), limit(Some("0:8"), 2)],
            ..reading_short_child()
        }
    }

    fn reading_short_child() -> Reading {
        Reading {
            total: Some(100),
            available: Some(8),
            limits: vec![limit(None, 90), limit(Some("0:8"), 8)],
            ..Reading::default()
        }
    }

    /// Containers expose different cgroups at the same pathname. Each counter
    /// below is stationary, so no container is stalling at all.
    const COUNTERS: [u64; 3] = [21_764_622, 200_000_000, 393_795_795];
    fn container(counter: u64) -> Reading {
        Reading {
            total: Some(100),
            available: Some(50),
            stalls: BTreeMap::from([("/sys/fs/cgroup/memory.pressure".into(), counter)]),
            ..Reading::default()
        }
    }
    #[test]
    fn one_state_for_several_containers_invents_lasting_stalls() {
        // The hazard the per-domain files exist for. Rotating samples subtract
        // one container's counter from another's: each rise reads as a full
        // stall, so pressure begins and every rise restarts the healthy time
        // that recovery needs.
        let mut state = State::default();
        for (step, now) in (1_000..60_000).step_by(500).enumerate() {
            state.update(now, container(COUNTERS[step % 3]));
            if now >= 2_000 {
                assert!(state.pressured, "pressured from the third sample on");
            }
        }
    }
    #[test]
    fn containers_sharing_a_pool_keep_separate_state() {
        let dir = tempfile::tempdir().unwrap();
        let probes: [fn() -> Reading; 3] = [
            || container(COUNTERS[0]),
            || container(COUNTERS[1]),
            || container(COUNTERS[2]),
        ];
        let paths = ["one", "two", "three"].map(|name| domain_state(dir.path(), name));
        assert_ne!(paths[0], paths[1]);
        // Each domain samples at the pressure interval, interleaved with the others.
        for (step, now) in (1_000..60_000).step_by(100).enumerate() {
            let index = step % 3;
            let state = sample(&paths[index], now, probes[index]).unwrap();
            assert!(state.valid);
            assert!(!state.pressured, "no container stalled");
        }
    }
    #[test]
    fn a_new_domain_prunes_files_left_by_gone_domains() {
        let dir = tempfile::tempdir().unwrap();
        let path = domain_state(dir.path(), "live");
        sample(&path, 1_000, || memory(50)).unwrap();
        let gone = dir.path().join(DOMAINS_DIR).join("gone.json");
        std::fs::write(&gone, b"{}").unwrap();
        let later = std::time::SystemTime::now() + DOMAIN_FILE_RETENTION;
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        // An existing domain never scans the directory.
        domain_state(dir.path(), "live");
        assert!(gone.exists());
        prune(&dir.path().join(DOMAINS_DIR), later);
        assert!(!gone.exists(), "a day without samples");
        assert!(path.exists(), "a domain that sampled recently stays");
        assert!(!domain().is_empty());
    }

    /// The reporter's sibling case from discussion 1054: a sibling cgroup over
    /// its `memory.high` makes the host and root cgroup stall heavily while
    /// this process's own cgroup is calm and headroom is ample.
    fn sibling_reclaim(step: u64, reclaim: Option<u64>) -> Reading {
        let own = "/sys/fs/cgroup/build/holder/memory.pressure";
        Reading {
            total: Some(1_000),
            available: Some(870),
            stalls: BTreeMap::from([
                ("/proc/pressure/memory".into(), step * 450_000),
                ("/sys/fs/cgroup/memory.pressure".into(), step * 450_000),
                (own.into(), 0),
            ]),
            stall_cgroups: BTreeMap::from([(own.into(), "0:9".into())]),
            global_reclaim: reclaim,
            ..Reading::default()
        }
    }

    #[test]
    fn host_stalls_without_global_reclaim_do_not_gate() {
        let mut state = State::default();
        for step in 0..6 {
            state.update(1_000 + step * 500, sibling_reclaim(step, Some(1_234)));
            assert!(!state.pressured, "sample {step}");
        }
        assert!(state.valid);
    }

    #[test]
    fn host_stalls_with_global_reclaim_still_gate() {
        let mut state = State::default();
        for step in 0..3 {
            state.update(1_000 + step * 500, sibling_reclaim(step, Some(step * 64)));
        }
        assert!(state.pressured);
        assert_eq!(state.short_scopes(), None, "the host is blamed");
    }

    #[test]
    fn host_stalls_gate_when_reclaim_counters_are_unknown() {
        // Missing, or gone backwards as if reset.
        for counters in [[Some(100), None, None], [Some(100), Some(50), Some(10)]] {
            let mut state = State::default();
            for (step, reclaim) in counters.into_iter().enumerate() {
                state.update(
                    1_000 + step as u64 * 500,
                    sibling_reclaim(step as u64, reclaim),
                );
            }
            assert!(state.pressured, "{counters:?}");
        }
    }

    #[test]
    fn own_cgroup_stalls_and_headroom_gate_without_global_reclaim() {
        let own = "/sys/fs/cgroup/build/memory.pressure";
        let stalled = |step: u64| Reading {
            total: Some(100),
            available: Some(50),
            stalls: BTreeMap::from([(own.into(), step * 450_000)]),
            stall_cgroups: BTreeMap::from([(own.into(), "0:9".into())]),
            global_reclaim: Some(7),
            ..Reading::default()
        };
        let mut state = State::default();
        for step in 0..3 {
            state.update(1_000 + step * 500, stalled(step));
        }
        assert!(state.pressured);
        assert_eq!(state.short_scopes(), Some(vec!["0:9".into()]));

        // The reporter's ancestor-cap case: little headroom, no stalls.
        let short = Reading {
            global_reclaim: Some(7),
            ..memory(3)
        };
        let mut state = State::default();
        state.update(1_000, short.clone());
        state.update(1_500, short);
        assert!(state.pressured);
    }

    #[test]
    fn global_reclaim_sums_kswapd_khugepaged_and_allocstalls() {
        let vmstat = "pgscan_kswapd 100\npgscan_direct 9999\npgscan_khugepaged 5\n\
                      pgscan_proactive 777\nallocstall_normal 3\nallocstall_movable 2\n";
        assert_eq!(global_reclaim(vmstat), Some(110));
        assert_eq!(global_reclaim("nr_free_pages 1\n"), None);
        assert_eq!(global_reclaim("pgscan_kswapd x\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_host_root_cgroup_reports_host_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let host_root = dir.path().join("host");
        let container_root = dir.path().join("container");
        for root in [&host_root, &container_root] {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("memory.pressure"), "full total=0\n").unwrap();
        }
        std::fs::write(container_root.join("cgroup.type"), "domain\n").unwrap();

        assert_eq!(stall_cgroup(&host_root.join("memory.pressure")), None);
        assert_eq!(
            stall_cgroup(&container_root.join("memory.pressure")),
            crate::cgroup::identity(&container_root)
        );
        assert!(stall_cgroup(&container_root.join("memory.pressure")).is_some());
        assert_eq!(stall_cgroup(Path::new("/proc/pressure/memory")), None);
    }

    #[test]
    fn host_stalls_gate_without_a_cgroup_stall_source() {
        // Cgroup v1, or a process in the root cgroup: the host's figures are
        // the only place this build's own stalls show.
        let host_only = |step: u64| Reading {
            stalls: BTreeMap::from([("/proc/pressure/memory".into(), step * 450_000)]),
            global_reclaim: Some(1_234),
            ..memory(87)
        };
        let mut state = State::default();
        for step in 0..3 {
            state.update(1_000 + step * 500, host_only(step));
        }
        assert!(state.pressured);
    }

    #[test]
    fn ignored_host_stalls_keep_recovery_spacing_without_headroom() {
        let no_headroom = |step: u64, reclaim: u64| Reading {
            total: None,
            available: None,
            ..sibling_reclaim(step, Some(reclaim))
        };
        let mut state = State::default();
        for step in 0..3 {
            state.update(1_000 + step * 500, no_headroom(step, step * 64));
        }
        assert!(state.pressured);
        // Reclaim stops while the sibling keeps stalling the host.
        let mut now = 2_000;
        for step in 3..13 {
            now += 500;
            state.update(now, no_headroom(step, 128));
            assert!(state.valid, "a calm reading at {now}");
            assert!(state.pressured, "still pressured at {now}");
        }
        now += 500;
        state.update(now, no_headroom(13, 128));
        assert!(!state.pressured);
        assert_eq!(state.recovered_ms, Some(now), "recovery ramps admissions");
    }
}
