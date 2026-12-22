//! What the processes this one started have cost, on Windows.
//!
//! Unix adds a child's peak memory and CPU time to its parent's rusage when
//! the child is reaped. Windows keeps neither for a parent, but a job object
//! keeps both for every process that was ever in it, exited ones and the ones
//! they started included.

use log::debug;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::process::Child;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOBOBJECTINFOCLASS, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject,
};

/// A job object that limits nothing and only keeps count.
pub(crate) struct JobUsage {
    job: OwnedHandle,
    /// A process could not be added, so the counts leave something out.
    incomplete: AtomicBool,
}

impl JobUsage {
    /// The one job of this process. `None` if Windows would not make one.
    pub(crate) fn current() -> Option<&'static Self> {
        static CURRENT: OnceLock<Option<JobUsage>> = OnceLock::new();
        CURRENT.get_or_init(Self::new).as_ref()
    }

    fn new() -> Option<Self> {
        // SAFETY: both arguments are optional, and a null handle is checked
        // for before it is owned.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            debug!(
                "compiler use is not measured: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        // SAFETY: `handle` was just created and nothing else owns it.
        let job = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
        // Without this, a test that starts a process outside its job would be
        // refused. Jobs further out still decide whether it may leave theirs.
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        // SAFETY: `limits` is the structure this class names, passed with its
        // own size.
        let set = unsafe {
            SetInformationJobObject(
                job.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if set == 0 {
            debug!(
                "compiler use is not measured: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(Self {
            job,
            incomplete: AtomicBool::new(false),
        })
    }

    /// Count `child` and whatever it starts from now on. rustc starts its
    /// linker only at the end of a compile, long after this.
    pub(crate) fn add(&self, child: &Child) {
        // SAFETY: both handles stay open for the call.
        let added = unsafe {
            AssignProcessToJobObject(
                self.job.as_raw_handle().cast(),
                child.as_raw_handle().cast(),
            )
        };
        if added == 0 {
            self.incomplete.store(true, Ordering::Relaxed);
            debug!(
                "compiler use is not measured: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    /// The most memory any one of the processes committed.
    pub(crate) fn peak_process_bytes(&self) -> Option<u64> {
        let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            self.query(JobObjectExtendedLimitInformation)?;
        Some(limits.PeakProcessMemoryUsed as u64).filter(|bytes| *bytes > 0)
    }

    /// CPU time, user and kernel, of all the processes together.
    pub(crate) fn cpu_time(&self) -> Option<Duration> {
        let accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
            self.query(JobObjectBasicAccountingInformation)?;
        // Both are counted in units of 100 ns.
        let ticks = u64::try_from(accounting.TotalUserTime + accounting.TotalKernelTime).ok()?;
        Some(Duration::from_nanos(ticks.saturating_mul(100)))
    }

    /// `T` must be the plain structure that `class` fills in.
    fn query<T: Default>(&self, class: JOBOBJECTINFOCLASS) -> Option<T> {
        if self.incomplete.load(Ordering::Relaxed) {
            return None;
        }
        let mut information = T::default();
        // SAFETY: `information` is writable for the size given, and the
        // returned length is optional.
        let queried = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle().cast(),
                class,
                (&raw mut information).cast(),
                size_of::<T>() as u32,
                std::ptr::null_mut(),
            )
        };
        (queried != 0).then_some(information)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exited_grandchild_is_still_counted() {
        let usage = JobUsage::new().unwrap();
        assert_eq!(usage.cpu_time(), Some(Duration::ZERO));
        // cmd waits for PowerShell, which holds 256 MiB the way a linker
        // started by a compiler would, then uses two seconds of CPU, far more
        // than cmd does itself. `set /p` holds cmd until it is in the job, so
        // that PowerShell cannot start outside it.
        let mut child = std::process::Command::new("cmd")
            .args([
                "/e:on",
                "/c",
                "set /p go= & powershell -NoProfile -NonInteractive -Command $block = New-Object byte[] 268435456; $me = [Diagnostics.Process]::GetCurrentProcess(); while ($me.TotalProcessorTime.TotalSeconds -lt 2) { $me.Refresh() }",
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        usage.add(&child);
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"go\r\n").unwrap();
        assert!(child.wait().unwrap().success());
        let peak = usage.peak_process_bytes().unwrap();
        assert!(peak >= 256 * 1024 * 1024, "{peak}");
        let cpu = usage.cpu_time().unwrap();
        assert!(cpu >= Duration::from_secs(1), "{cpu:?}");
    }
}
