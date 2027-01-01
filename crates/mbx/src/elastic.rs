//! Keeping a running test's permit near the cores it keeps busy.
//!
//! A test binary is admitted for the cores it is expected to use, but a suite
//! spends stretches using fewer: waiting on I/O or a timer, or running the
//! last few slow tests on one thread while the rest of its threads sit idle.
//! While it runs, the permit is charged for the most cores the test kept busy
//! in any second of the last few. The rest go back to the pool for other
//! builds and tests. A burst takes them back at once, never past what the test
//! was admitted for.
//!
//! A test that keeps no core busy is charged none. Tests in one suite often
//! wait on a lock while one of them builds a shared artifact, and a build
//! outside the suite can hold a lock that build needs while it waits for
//! cores. Were the waiting tests charged even one core apiece, enough of them
//! would hold the whole pool, and that outside build would never be admitted.
//!
//! The charge is accounting, not a limit: a test is never slowed down. Taking
//! cores back can briefly oversubscribe the machine when another build was
//! admitted into them, until one of the two finishes.

use crate::scheduler::Permit;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How often the work is sampled.
pub(crate) const INTERVAL: Duration = Duration::from_secs(1);

/// Samples a lower charge must hold for before cores are given back.
const WINDOW: usize = 5;

/// Busy time just past a whole core that does not cost another: a test whose
/// main thread is busy and whose helper wakes now and then is one core, and
/// one that only wakes now and then while it waits is none.
const SLACK: f64 = 0.1;

/// The charge one permit follows, from the cores observed each interval.
#[derive(Debug)]
pub(crate) struct Follower {
    granted: u64,
    charged: u64,
    recent: VecDeque<u64>,
}

impl Follower {
    pub(crate) fn new(granted: u64) -> Self {
        let granted = granted.max(1);
        Self {
            granted,
            charged: granted,
            recent: VecDeque::with_capacity(WINDOW),
        }
    }

    /// Record that `cores` were kept busy over the last interval, and return
    /// the new charge when it changes.
    ///
    /// The charge rises as soon as one interval needs more, and falls only
    /// to the most any of the last `WINDOW` intervals needed, once there have
    /// been that many: a suite between two busy tests keeps its cores.
    pub(crate) fn observe(&mut self, cores: f64) -> Option<u64> {
        let needed = ((cores - SLACK).ceil().max(0.0) as u64).min(self.granted);
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(needed);
        let charge = if needed > self.charged {
            needed
        } else if self.recent.len() == WINDOW {
            self.recent.iter().copied().max().unwrap_or(self.charged)
        } else {
            self.charged
        };
        (charge != self.charged).then(|| {
            self.charged = charge;
            charge
        })
    }

    /// The charge to write again although it has not changed: one below the
    /// grant lapses unless it is renewed.
    pub(crate) fn renewal(&self) -> Option<u64> {
        (self.charged < self.granted).then_some(self.charged)
    }
}

/// Keep `permit` charged for the cores `sample` reports used, until `done`
/// delivers or disconnects.
///
/// `sample` returns the CPU time the work has used so far, or `None` once it
/// cannot tell, which ends following and leaves the charge where it is.
/// Only Linux has a sampler for a running test.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn follow(
    permit: &Permit,
    mut sample: impl FnMut() -> Option<Duration>,
    done: &Receiver<()>,
) {
    let Some(granted) = permit.granted_cpu() else {
        return;
    };
    let mut follower = Follower::new(granted);
    let Some(mut used) = sample() else {
        return;
    };
    let mut at = Instant::now();
    loop {
        match done.recv_timeout(INTERVAL) {
            Err(RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        let Some(now_used) = sample() else {
            return;
        };
        let now = Instant::now();
        let wall = now.duration_since(at).as_secs_f64();
        let cores = if wall > 0.0 {
            now_used.saturating_sub(used).as_secs_f64() / wall
        } else {
            0.0
        };
        (used, at) = (now_used, now);
        if let Some(charge) = follower.observe(cores).or_else(|| follower.renewal())
            && let Err(error) = permit.charge_cpu(charge)
        {
            log::debug!("a running test keeps the cores it was admitted for: {error:#}");
            return;
        }
    }
}

/// CPU time used so far by the process `root` and every process beneath it,
/// counting descendants that have already exited and been waited for.
///
/// The builds a test starts are charged to its permit, so they count here.
/// A descendant that has exited is in its parent's counters once it has
/// been waited for, so the total moves smoothly as processes come and go.
#[cfg(target_os = "linux")]
pub(crate) fn tree_cpu(root: u32) -> Option<Duration> {
    // SAFETY: `sysconf` only reads a configuration value.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let ticks = u64::try_from(ticks).ok().filter(|ticks| *ticks > 0)?;
    let mut total = stat_ticks(root)?;
    let mut pending = children(root);
    let mut seen = std::collections::HashSet::from([root]);
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        // A descendant that exited between listing and reading is in its
        // parent's counters by the next sample.
        if let Some(used) = stat_ticks(pid) {
            total = total.saturating_add(used);
            pending.extend(children(pid));
        }
    }
    Some(Duration::from_secs_f64(total as f64 / ticks as f64))
}

/// User and system time, in clock ticks, of one process and the children it
/// has waited for.
#[cfg(target_os = "linux")]
fn stat_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_ticks(&stat)
}

/// `utime + stime + cutime + cstime` from a `/proc/<pid>/stat` line.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_ticks(stat: &str) -> Option<u64> {
    // The command name is in parentheses and may itself contain spaces or
    // parentheses, so the fields are counted from the last `)`.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    // After the name: state, ppid, ..., utime is field 14 of the line, which
    // is index 11 here, followed by stime, cutime and cstime.
    fields
        .get(11..15)?
        .iter()
        .map(|field| {
            field
                .parse::<i64>()
                .ok()
                .and_then(|v| u64::try_from(v).ok())
        })
        .try_fold(0u64, |sum, value| Some(sum.saturating_add(value?)))
}

/// Best-effort lookup without scanning unrelated processes.
#[cfg(target_os = "linux")]
pub(crate) fn task_children(pid: u32) -> Option<Vec<u32>> {
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        let mut found = Vec::new();
        let mut listed = false;
        for task in tasks.flatten() {
            if let Ok(list) = std::fs::read_to_string(task.path().join("children")) {
                listed = true;
                found.extend(
                    list.split_whitespace()
                        .filter_map(|child| child.parse::<u32>().ok()),
                );
            }
        }
        if listed {
            return Some(found);
        }
    }
    None
}

/// The children of every thread of `pid`.
///
/// Read from `/proc/<pid>/task/<tid>/children` where the kernel offers it,
/// and otherwise from every process's parent in `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn children(pid: u32) -> Vec<u32> {
    if let Some(children) = task_children(pid) {
        return children;
    }
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|child| {
            std::fs::read_to_string(format!("/proc/{child}/stat"))
                .ok()
                .and_then(|stat| parse_stat_parent(&stat))
                == Some(pid)
        })
        .collect()
}

/// The parent pid from a `/proc/<pid>/stat` line.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_parent(stat: &str) -> Option<u32> {
    stat.get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_follower_keeps_its_grant_until_a_window_has_passed() {
        let mut follower = Follower::new(8);
        for _ in 0..WINDOW - 1 {
            assert_eq!(follower.observe(1.0), None);
        }
        assert_eq!(follower.observe(1.0), Some(1));
    }

    #[test]
    fn cores_go_back_only_to_the_busiest_recent_interval() {
        let mut follower = Follower::new(8);
        let changes: Vec<_> = [3.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]
            .into_iter()
            .map(|cores| follower.observe(cores))
            .collect();
        assert_eq!(changes, [None, None, None, None, Some(3), Some(1), None]);
        assert_eq!(follower.renewal(), Some(1));
    }

    #[test]
    fn only_a_charge_below_the_grant_is_renewed() {
        let mut follower = Follower::new(4);
        assert_eq!(follower.renewal(), None);
        for _ in 0..WINDOW {
            follower.observe(2.0);
        }
        assert_eq!(follower.renewal(), Some(2));
        follower.observe(8.0);
        assert_eq!(follower.renewal(), None);
    }

    #[test]
    fn a_burst_takes_cores_back_at_once_up_to_the_grant() {
        let mut follower = Follower::new(6);
        for _ in 0..WINDOW {
            follower.observe(0.5);
        }
        assert_eq!(follower.charged, 1);
        assert_eq!(follower.observe(4.0), Some(4));
        assert_eq!(follower.observe(12.0), Some(6));
        assert_eq!(follower.observe(12.0), None);
    }

    #[test]
    fn a_core_and_a_little_is_one_core() {
        let mut follower = Follower::new(4);
        for _ in 0..WINDOW - 1 {
            follower.observe(1.05);
        }
        assert_eq!(follower.observe(1.05), Some(1));
        assert_eq!(follower.observe(1.5), Some(2));
    }

    #[test]
    fn an_idle_test_is_charged_no_core() {
        let mut follower = Follower::new(4);
        for _ in 0..WINDOW - 1 {
            follower.observe(0.0);
        }
        assert_eq!(follower.observe(f64::NAN), Some(0));
        assert_eq!(follower.renewal(), Some(0));
    }

    #[test]
    fn a_test_waiting_on_a_lock_gives_back_every_core_and_takes_them_on_waking() {
        let mut follower = Follower::new(4);
        for _ in 0..WINDOW - 1 {
            assert_eq!(follower.observe(0.05), None);
        }
        assert_eq!(follower.observe(0.1), Some(0));
        assert_eq!(follower.observe(0.3), Some(1));
        assert_eq!(follower.observe(3.0), Some(3));
    }

    #[test]
    fn stat_lines_are_read_past_a_command_name_with_spaces() {
        let stat =
            "4242 (my (odd) test) S 17 4242 17 0 -1 4194304 100 0 0 0 250 50 7 3 20 0 9 0 1 2 3";
        assert_eq!(parse_stat_ticks(stat), Some(250 + 50 + 7 + 3));
        assert_eq!(parse_stat_parent(stat), Some(17));
        assert_eq!(parse_stat_ticks("4242 (cut short) S 17"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_cpu_of_a_test_includes_what_it_starts() {
        // The busy loop runs in a grandchild, which is what a build a test
        // starts looks like.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "timeout 1 sh -c 'while :; do :; done'; true"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let used = tree_cpu(child.id());
        child.wait().unwrap();
        assert!(
            used.is_some_and(|used| used >= Duration::from_millis(200)),
            "{used:?}"
        );
    }
}
