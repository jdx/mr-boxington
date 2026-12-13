//! Reads of files inside a checkout, which may never return.
//!
//! A collection visits every checkout that built against the store, and some
//! sit where opening a file can wait without end: a folder macOS guards with a
//! privacy prompt nobody is there to answer, or a mount whose server has gone.
//! A collector waiting there keeps the collector lock, so nothing is collected
//! again until someone kills it.
//!
//! So a read runs on a thread of its own and is given up on after a limit. The
//! caller is told the file could not be read, which each of them already takes
//! to mean that nothing is known about the checkout. The thread is left behind
//! and ends with the process.
//!
//! What was given up on is remembered per thread, which for a collector is the
//! whole sweep: every pass of it reads from the thread that runs it.

use std::cell::RefCell;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::Duration;

/// How long one read may take. A lockfile comes off a local disk in well under
/// a millisecond; this leaves room for a disk that has to wake or a slow mount.
pub const LIMIT: Duration = Duration::from_secs(5);

/// How many reads a thread gives up on before it stops trying any. Each one
/// costs the limit and leaves a thread behind, and a machine can record
/// thousands of checkouts.
const MAX_ABANDONED: usize = 8;

#[derive(Default)]
struct Abandoned {
    /// Directories under which a read never returned.
    directories: Vec<PathBuf>,
    reads: usize,
}

thread_local! {
    static ABANDONED: RefCell<Abandoned> = RefCell::new(Abandoned::default());
}

/// Read `path`, a file directly inside a checkout, within [`LIMIT`].
pub fn read(path: &Path) -> Result<Vec<u8>> {
    #[cfg(test)]
    if let Some(limit) = crate::CHECKOUT_READ_LIMIT.get() {
        return read_within(path, limit);
    }
    read_within(path, LIMIT)
}

/// Read `path`, a file directly inside a checkout, giving up after `limit`.
///
/// Giving up reports [`ErrorKind::TimedOut`], and so does every later read
/// beside that checkout: one folder that does not answer usually holds
/// several checkouts, and each would cost the limit again.
pub fn read_within(path: &Path, limit: Duration) -> Result<Vec<u8>> {
    if ABANDONED.with_borrow(|abandoned| abandoned.covers(path)) {
        return Err(timed_out(path));
    }
    let (sender, receiver) = sync_channel(1);
    let file = path.to_path_buf();
    std::thread::Builder::new()
        .name("checkout-read".into())
        .spawn(move || {
            // Nobody is listening once the read has been given up on.
            let _ = sender.send(std::fs::read(file));
        })?;
    match receiver.recv_timeout(limit) {
        Ok(read) => read,
        Err(RecvTimeoutError::Timeout) => {
            ABANDONED.with_borrow_mut(|abandoned| abandoned.add(path, limit));
            Err(timed_out(path))
        }
        Err(RecvTimeoutError::Disconnected) => Err(Error::other(format!(
            "the read of {} ended without an answer",
            path.display()
        ))),
    }
}

fn timed_out(path: &Path) -> Error {
    Error::new(
        ErrorKind::TimedOut,
        format!("gave up reading {}", path.display()),
    )
}

impl Abandoned {
    fn covers(&self, path: &Path) -> bool {
        self.reads >= MAX_ABANDONED
            || self
                .directories
                .iter()
                .any(|directory| path.starts_with(directory))
    }

    fn add(&mut self, path: &Path, limit: Duration) {
        let directory = beside(path);
        log::warn!(
            "gave up reading {} after {:?}: the folder may be waiting for a permission prompt, \
             or be on a mount that is not answering. Nothing in this collection is judged by \
             the lockfile of a checkout under {}",
            path.display(),
            limit,
            directory.display()
        );
        self.directories.push(directory);
        self.reads += 1;
        if self.reads == MAX_ABANDONED {
            log::warn!(
                "{MAX_ABANDONED} reads of a checkout did not finish, so this collection reads \
                 no more lockfiles"
            );
        }
    }
}

/// The directory holding the checkout that `path` is a file of, which is what
/// stops answering when a guarded folder or a mount does. A checkout at the
/// top of a filesystem speaks only for itself.
fn beside(path: &Path) -> PathBuf {
    let checkout = path.parent().unwrap_or(path);
    match checkout.parent() {
        Some(holder) if holder.parent().is_some() => holder.to_path_buf(),
        _ => checkout.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(100);

    /// A file whose open never returns: a FIFO nobody writes to.
    #[cfg(unix)]
    fn never_opens(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(made.success());
    }

    #[test]
    fn reads_a_file_and_reports_a_missing_one() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("checkout").join("Cargo.lock");
        assert_eq!(
            read_within(&file, SHORT).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "locked").unwrap();
        assert_eq!(read_within(&file, SHORT).unwrap(), b"locked");
    }

    #[cfg(unix)]
    #[test]
    fn gives_up_on_a_read_that_does_not_return_and_on_its_neighbours() {
        let directory = tempfile::tempdir().unwrap();
        let guarded = directory.path().join("guarded");
        let stuck = guarded.join("first").join("Cargo.lock");
        let neighbour = guarded.join("second").join("Cargo.lock");
        let elsewhere = directory
            .path()
            .join("open")
            .join("third")
            .join("Cargo.lock");
        never_opens(&stuck);
        never_opens(&neighbour);
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, "locked").unwrap();

        let started = std::time::Instant::now();
        assert_eq!(
            read_within(&stuck, SHORT).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert!(started.elapsed() >= SHORT);

        // Asked with a limit no test could wait out, so an answer means the
        // neighbour was never opened.
        let hour = Duration::from_secs(60 * 60);
        assert_eq!(
            read_within(&neighbour, hour).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert_eq!(read_within(&elsewhere, hour).unwrap(), b"locked");
        assert_eq!(ABANDONED.with_borrow(|abandoned| abandoned.reads), 1);
    }

    #[cfg(unix)]
    #[test]
    fn stops_reading_after_enough_reads_did_not_return() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..MAX_ABANDONED {
            let stuck = directory
                .path()
                .join(format!("folder-{index}"))
                .join("checkout")
                .join("Cargo.lock");
            never_opens(&stuck);
            assert_eq!(
                read_within(&stuck, Duration::from_millis(10))
                    .unwrap_err()
                    .kind(),
                ErrorKind::TimedOut
            );
        }
        let readable = directory.path().join("open").join("checkout");
        std::fs::create_dir_all(&readable).unwrap();
        std::fs::write(readable.join("Cargo.lock"), "locked").unwrap();
        assert_eq!(
            read_within(&readable.join("Cargo.lock"), SHORT)
                .unwrap_err()
                .kind(),
            ErrorKind::TimedOut
        );
    }

    #[test]
    fn a_checkout_at_the_top_of_a_filesystem_speaks_for_itself() {
        let root = Path::new(std::path::MAIN_SEPARATOR_STR);
        assert_eq!(
            beside(&root.join("work").join("Cargo.lock")),
            root.join("work")
        );
        assert_eq!(
            beside(&root.join("home").join("work").join("Cargo.lock")),
            root.join("home")
        );
    }
}
