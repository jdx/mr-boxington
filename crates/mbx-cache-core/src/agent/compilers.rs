//! Which compilers earlier builds of a task recorded each kind of compilation
//! with.
//!
//! A prediction is found by an invocation digest that includes the compiler,
//! so after a toolchain change nothing in the manifest matches and every
//! compilation goes without a lookup. The manifest alone cannot say that is
//! why: one manifest holds every command a workspace runs, and a build of a
//! kind it has never recorded -- the first Clippy run after `cargo test`, say
//! -- matches nothing either. What tells them apart is whether this kind of
//! compilation was recorded before, and with which compiler.
//!
//! The shim reports a compilation's kind and compiler through the reserved
//! debug envelope when it records a prediction and when it finds none, which
//! keeps the request enum and the manifest format unchanged. The record is a
//! local file beside the task manifests, in `task-manifests/compilers/v1`, so
//! it travels with a restored store. What a session reports is only written
//! when its task run commits, alongside the predictions it describes: a build
//! stopped before then leaves no claim that it recorded anything. Losing a
//! concurrent update costs at most one summary note.

use super::validate_task_identity;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Debug target for a compilation whose prediction was recorded. The message
/// is a JSON [`CompilationRecord`].
pub const COMPILATION_RECORDED: &str = "mbx::compilation-recorded";
/// Debug target for a compilation that found no prediction to look up with.
/// The message is a JSON [`CompilationRecord`].
pub const COMPILATION_UNCONSULTED: &str = "mbx::compilation-unconsulted";

const RECORD_VERSION: u8 = 1;
/// Compilers kept per kind, most recent first. More than one lets a workspace
/// built with two toolchains in turn keep both without a false note.
const MAX_COMPILERS_PER_KIND: usize = 4;
/// Kinds kept per task, most recent first. A workspace has a few dozen: driver,
/// unit kind, emitted outputs, and profile.
const MAX_KINDS: usize = 256;
const MAX_FIELD_BYTES: usize = 256;
/// Tasks one session tracks. A session builds one workspace; the bound only
/// keeps a misbehaving client from making the agent read records without end.
const MAX_TASKS: usize = 64;
/// How many uncommitted runs one session stages records for.
const MAX_RUNS: usize = 64;
/// How many pairs of compilers one session's summary counts changes between.
/// A real session has one or two; the rest are not counted.
const MAX_CHANGES: usize = 8;
/// How many kind and compiler pairs a run stages, or a task keeps pending or
/// remembers writing: as many as its file can hold.
const MAX_PAIRS: usize = MAX_KINDS * MAX_COMPILERS_PER_KIND;

/// A kind or compiler fit to persist and print: bounded, and plain text.
fn valid_field(field: &str) -> bool {
    !field.is_empty()
        && field.len() <= MAX_FIELD_BYTES
        && !field
            .chars()
            .any(|c| c.is_control() || is_invisible_format(c))
}

/// Characters that print nothing themselves but change how the text around
/// them is shown: direction overrides and isolates, and zero-width marks. A
/// summary prints labels as they are, so none may be in one.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// One compilation, as the shim reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompilationRecord {
    /// Task identity whose manifest the compilation's prediction belongs to.
    pub task: String,
    /// Compiler-independent description of what was compiled.
    pub kind: String,
    /// The compiler, as a summary should name it.
    pub compiler: String,
}

impl CompilationRecord {
    fn validate(&self) -> Result<()> {
        validate_task_identity(&self.task)?;
        if !valid_field(&self.kind) || !valid_field(&self.compiler) {
            bail!("invalid compilation record");
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordFile {
    version: u8,
    /// Kinds with the compilers that recorded them, most recent first.
    kinds: Vec<(String, Vec<String>)>,
}

impl RecordFile {
    fn validate(&self) -> bool {
        self.version == RECORD_VERSION
            && self.kinds.len() <= MAX_KINDS
            && self.kinds.iter().all(|(kind, compilers)| {
                valid_field(kind)
                    && compilers.len() <= MAX_COMPILERS_PER_KIND
                    && compilers.iter().all(|compiler| valid_field(compiler))
            })
    }

    /// Put `compiler` first for `kind`, and `kind` first in the file. Returns
    /// whether anything moved.
    fn record(&mut self, kind: &str, compiler: &str) -> bool {
        if self.kinds.first().is_some_and(|(first, compilers)| {
            first == kind && compilers.first().is_some_and(|c| c == compiler)
        }) {
            return false;
        }
        let mut compilers = self
            .kinds
            .iter()
            .position(|(recorded, _)| recorded == kind)
            .map(|index| self.kinds.remove(index).1)
            .unwrap_or_default();
        compilers.retain(|recorded| recorded != compiler);
        compilers.insert(0, compiler.to_string());
        compilers.truncate(MAX_COMPILERS_PER_KIND);
        self.kinds.insert(0, (kind.to_string(), compilers));
        self.kinds.truncate(MAX_KINDS);
        true
    }
}

#[derive(Default)]
struct TaskCompilers {
    /// What earlier builds recorded, as it was when this session first asked.
    /// Never updated by this session, so a compilation that runs after another
    /// of its kind recorded a prediction is still judged against the builds
    /// before this one.
    baseline: BTreeMap<String, Vec<String>>,
    /// Kinds and compilers whose predictions committed but whose write
    /// failed, kept for the task's next commit.
    pending: BTreeSet<(String, String)>,
    /// Kinds and compilers this session has already written.
    written: BTreeSet<(String, String)>,
}

/// The agent's view of recorded compilers, and what it found this session.
pub(super) struct RecordedCompilers {
    directory: PathBuf,
    /// Where the task manifests these records describe are kept.
    manifests: PathBuf,
    tasks: Mutex<BTreeMap<String, TaskCompilers>>,
    /// Kinds and compilers each uncommitted run recorded predictions with.
    /// Kept by run rather than by task, because runs of one task can overlap
    /// and only the one that commits may write what it recorded.
    runs: Mutex<BTreeMap<String, BTreeSet<(String, String)>>>,
    /// Compilations with no prediction whose kind earlier builds recorded only
    /// with other compilers, keyed by the most recent of those and this one.
    changes: Mutex<BTreeMap<(String, String), u64>>,
}

impl RecordedCompilers {
    pub(super) fn new(store: &Path) -> Self {
        Self {
            directory: compiler_record_dir(store),
            manifests: super::task_manifest_dir(store),
            tasks: Mutex::default(),
            runs: Mutex::default(),
            changes: Mutex::default(),
        }
    }

    pub(super) fn changes(&self) -> BTreeMap<(String, String), u64> {
        self.changes.lock().unwrap().clone()
    }

    /// Note that a compilation of this kind in `run` recorded a prediction.
    /// Nothing is written until that run commits.
    pub(super) fn recorded(&self, run: &str, record: CompilationRecord) -> Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(task) = self.task(&mut tasks, &record.task) else {
            return Ok(());
        };
        let pair = (record.kind, record.compiler);
        if task.written.contains(&pair) {
            return Ok(());
        }
        let mut runs = self.runs.lock().unwrap();
        if !runs.contains_key(run) && runs.len() >= MAX_RUNS {
            return Ok(());
        }
        let staged = runs.entry(run.to_string()).or_default();
        if staged.len() < MAX_PAIRS {
            staged.insert(pair);
        }
        Ok(())
    }

    /// Hand what `run` recorded to `task`, once the predictions it describes
    /// are committed. Nothing here can fail, so what cannot be written now is
    /// still written by the task's next [`Self::write_pending`].
    pub(super) fn committed(&self, run: &str, task: &str) {
        let staged = self.runs.lock().unwrap().remove(run).unwrap_or_default();
        if let Some(state) = self.tasks.lock().unwrap().get_mut(task) {
            for pair in staged {
                if state.pending.len() >= MAX_PAIRS {
                    break;
                }
                if !state.written.contains(&pair) {
                    state.pending.insert(pair);
                }
            }
        }
    }

    /// Write what committed runs of `task` recorded. The caller holds the task
    /// manifest's lock. A failed write keeps it for the next call.
    pub(super) fn write_pending(&self, task: &str) -> Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(state) = tasks.get_mut(task) else {
            return Ok(());
        };
        if state.pending.is_empty() {
            return Ok(());
        }
        // A record describes its task's manifest, and is never read without
        // one. A commit that left no manifest has nothing for it to describe,
        // so it is dropped rather than left as a file a sweep must find.
        if !self.has_manifest(task) {
            state.pending.clear();
            return Ok(());
        }
        // Re-read rather than written from the baseline, so a concurrent
        // session's kinds are kept.
        let path = self.path(task);
        let mut file = read(&path).unwrap_or_default();
        file.version = RECORD_VERSION;
        let mut changed = false;
        for (kind, compiler) in &state.pending {
            changed |= file.record(kind, compiler);
        }
        if changed {
            write(&path, &file)?;
        }
        let pending = std::mem::take(&mut state.pending);
        state.written.extend(pending);
        // Only spares rewriting what is already there, so past the file's
        // size it is forgotten rather than grown.
        if state.written.len() > MAX_PAIRS {
            state.written.clear();
        }
        Ok(())
    }

    /// Note that a compilation of this kind found no prediction.
    pub(super) fn unconsulted(&self, record: CompilationRecord) -> Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(task) = self.task(&mut tasks, &record.task) else {
            return Ok(());
        };
        let Some(previous) = task.baseline.get(&record.kind) else {
            // Never built before: a new kind of compilation, not a changed one.
            return Ok(());
        };
        if previous.contains(&record.compiler) {
            // Recorded with this very compiler, so something else changed.
            return Ok(());
        }
        let Some(latest) = previous.first() else {
            return Ok(());
        };
        let mut changes = self.changes.lock().unwrap();
        let pair = (latest.clone(), record.compiler);
        if let Some(count) = changes.get_mut(&pair) {
            *count += 1;
        } else if changes.len() < MAX_CHANGES {
            changes.insert(pair, 1);
        }
        Ok(())
    }

    fn task<'a>(
        &self,
        tasks: &'a mut BTreeMap<String, TaskCompilers>,
        task: &str,
    ) -> Option<&'a mut TaskCompilers> {
        if !tasks.contains_key(task) && tasks.len() >= MAX_TASKS {
            return None;
        }
        Some(tasks.entry(task.to_string()).or_insert_with(|| {
            // A record describes its task's manifest. One left behind after
            // the manifest was removed says nothing about why a prediction is
            // missing now.
            TaskCompilers {
                baseline: self
                    .has_manifest(task)
                    .then(|| read(&self.path(task)))
                    .flatten()
                    .map(|file| file.kinds.into_iter().collect())
                    .unwrap_or_default(),
                ..TaskCompilers::default()
            }
        }))
    }

    fn path(&self, task: &str) -> PathBuf {
        self.directory.join(format!("{task}.json"))
    }

    fn has_manifest(&self, task: &str) -> bool {
        self.manifests.join(format!("{task}.bin")).is_file()
            || self.manifests.join(format!("{task}.json")).is_file()
    }
}

/// Where a store keeps these records: beside its task manifests, but outside
/// their directory, so nothing that reads every file there as a manifest
/// meets one.
pub fn compiler_record_dir(store: &Path) -> PathBuf {
    store.join("task-manifests").join("compilers").join("v1")
}

/// The compiler record for `task` in `store`.
pub fn compiler_record_path(store: &Path, task: &str) -> Result<PathBuf> {
    validate_task_identity(task)?;
    Ok(compiler_record_dir(store).join(format!("{task}.json")))
}

/// Read a record from a shim. Its `task` is the run the shim was given; the
/// agent passes that on as the run and resolves `task` to the run's task.
pub(super) fn parse(message: &str) -> Result<CompilationRecord> {
    let record: CompilationRecord = serde_json::from_str(message)?;
    record.validate()?;
    Ok(record)
}

/// A missing, unreadable, or foreign record is no record: the worst that
/// costs is a note the summary does not print.
fn read(path: &Path) -> Option<RecordFile> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice::<RecordFile>(&bytes)
        .ok()
        .filter(RecordFile::validate)
}

fn write(path: &Path, file: &RecordFile) -> Result<()> {
    let directory = path.parent().expect("compiler record has a parent");
    fs::create_dir_all(directory)?;
    let mut temporary = crate::shared_tempfile_builder().tempfile_in(directory)?;
    serde_json::to_writer(temporary.as_file_mut(), file)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BETA: &str = "rustc 1.101.0-beta.6 (0b4f4a3e1 2026-11-30)";
    const STABLE: &str = "rustc 1.100.1 (5a2b1c9d0 2026-11-20)";
    const TEST: &str = "rustc;lib;dep-info,link;0123456789abcdef";
    const CHECK: &str = "rustc;lib;dep-info,metadata;0123456789abcdef";

    fn message(kind: &str, compiler: &str) -> String {
        serde_json::to_string(&CompilationRecord {
            task: TASK.into(),
            kind: kind.into(),
            compiler: compiler.into(),
        })
        .unwrap()
    }

    /// What the agent does when a run commits: its manifest is written first,
    /// then the compilers that recorded it.
    fn commit(compilers: &RecordedCompilers, run: &str, task: &str) -> Result<()> {
        fs::create_dir_all(&compilers.manifests).unwrap();
        fs::write(compilers.manifests.join(format!("{task}.json")), b"{}").unwrap();
        compilers.committed(run, task);
        compilers.write_pending(task)
    }

    fn record(kind: &str, compiler: &str) -> CompilationRecord {
        parse(&message(kind, compiler)).unwrap()
    }

    /// One mbx session against `manifests`: record what it compiled, then
    /// report what it could not look up.
    fn session(
        manifests: &Path,
        recorded: &[(&str, &str)],
        unconsulted: &[(&str, &str)],
    ) -> BTreeMap<(String, String), u64> {
        let compilers = RecordedCompilers::new(manifests);
        for (kind, compiler) in unconsulted {
            compilers.unconsulted(record(kind, compiler)).unwrap();
        }
        for (kind, compiler) in recorded {
            compilers.recorded(TASK, record(kind, compiler)).unwrap();
        }
        commit(&compilers, TASK, TASK).unwrap();
        compilers.changes()
    }

    #[test]
    fn a_kind_first_built_with_this_compiler_is_not_a_change() {
        // `test` then `clippy` with one toolchain: Clippy's check units match
        // nothing in the manifest, but they were never recorded at all.
        let directory = tempfile::tempdir().unwrap();
        assert!(session(directory.path(), &[(TEST, BETA)], &[(TEST, BETA)]).is_empty());
        assert!(session(directory.path(), &[(CHECK, BETA)], &[(CHECK, BETA)]).is_empty());
    }

    #[test]
    fn a_kind_recorded_only_with_another_compiler_is_a_change() {
        let directory = tempfile::tempdir().unwrap();
        session(directory.path(), &[(TEST, BETA), (CHECK, BETA)], &[]);
        // `test` with the new toolchain: its kinds were recorded with beta.
        let changes = session(
            directory.path(),
            &[(TEST, STABLE)],
            &[(TEST, STABLE), (TEST, STABLE)],
        );
        assert_eq!(
            changes,
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 2)])
        );
        // `clippy` with the new toolchain: `test` has just recorded its own
        // kinds with it, but Clippy's were still only recorded with beta.
        let changes = session(directory.path(), &[(CHECK, STABLE)], &[(CHECK, STABLE)]);
        assert_eq!(
            changes,
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 1)])
        );
    }

    #[test]
    fn a_session_is_judged_against_the_builds_before_it() {
        // Early units record predictions with the new compiler before later
        // ones of the same kind find nothing; those are still a change.
        let directory = tempfile::tempdir().unwrap();
        session(directory.path(), &[(TEST, BETA)], &[]);
        let compilers = RecordedCompilers::new(directory.path());
        compilers.unconsulted(record(TEST, STABLE)).unwrap();
        compilers.recorded(TASK, record(TEST, STABLE)).unwrap();
        commit(&compilers, TASK, TASK).unwrap();
        compilers.unconsulted(record(TEST, STABLE)).unwrap();
        assert_eq!(
            compilers.changes(),
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 2)])
        );
    }

    #[test]
    fn a_run_that_never_committed_recorded_nothing() {
        // A build stopped before its manifest was committed left no
        // predictions, so it must leave no claim that it recorded any.
        let directory = tempfile::tempdir().unwrap();
        let stopped = RecordedCompilers::new(directory.path());
        stopped.recorded(TASK, record(TEST, BETA)).unwrap();
        drop(stopped);
        assert!(session(directory.path(), &[], &[(TEST, STABLE)]).is_empty());
    }

    #[test]
    fn only_the_run_that_commits_writes_its_records() {
        // Two overlapping runs of one task: the one that commits must not
        // write what the other, which never commits, recorded.
        let directory = tempfile::tempdir().unwrap();
        let compilers = RecordedCompilers::new(directory.path());
        compilers.recorded("stopped", record(TEST, BETA)).unwrap();
        compilers.recorded("finished", record(CHECK, BETA)).unwrap();
        commit(&compilers, "finished", TASK).unwrap();
        assert_eq!(
            session(directory.path(), &[], &[(TEST, STABLE), (CHECK, STABLE)]),
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 1)])
        );
    }

    #[test]
    fn a_failed_write_is_retried_at_the_next_commit() {
        let directory = tempfile::tempdir().unwrap();
        let records = compiler_record_dir(directory.path());
        fs::create_dir_all(records.parent().unwrap()).unwrap();
        // A file where the directory belongs makes the write fail.
        fs::write(&records, b"").unwrap();
        let compilers = RecordedCompilers::new(directory.path());
        compilers.recorded("first", record(TEST, BETA)).unwrap();
        assert!(commit(&compilers, "first", TASK).is_err());
        fs::remove_file(&records).unwrap();
        // The next run of the task records nothing, and still writes it.
        commit(&compilers, "second", TASK).unwrap();
        assert_eq!(
            session(directory.path(), &[], &[(TEST, STABLE)]),
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 1)])
        );
    }

    #[test]
    fn a_committed_run_not_yet_written_is_written_by_the_next() {
        // The task lock could not be taken after the first run committed.
        let directory = tempfile::tempdir().unwrap();
        let compilers = RecordedCompilers::new(directory.path());
        compilers.recorded("first", record(TEST, BETA)).unwrap();
        compilers.committed("first", TASK);
        commit(&compilers, "second", TASK).unwrap();
        assert_eq!(
            session(directory.path(), &[], &[(TEST, STABLE)]),
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 1)])
        );
    }

    #[test]
    fn a_record_whose_manifest_is_gone_is_no_evidence() {
        let directory = tempfile::tempdir().unwrap();
        session(directory.path(), &[(TEST, BETA)], &[]);
        fs::remove_file(
            super::super::task_manifest_dir(directory.path()).join(format!("{TASK}.json")),
        )
        .unwrap();
        let compilers = RecordedCompilers::new(directory.path());
        compilers.unconsulted(record(TEST, STABLE)).unwrap();
        assert!(compilers.changes().is_empty());
    }

    #[test]
    fn toolchains_used_in_turn_are_both_remembered() {
        let directory = tempfile::tempdir().unwrap();
        session(directory.path(), &[(TEST, BETA)], &[]);
        session(directory.path(), &[(TEST, STABLE)], &[]);
        assert!(session(directory.path(), &[], &[(TEST, BETA)]).is_empty());
        assert!(session(directory.path(), &[], &[(TEST, STABLE)]).is_empty());
    }

    #[test]
    fn records_are_bounded() {
        let mut file = RecordFile {
            version: RECORD_VERSION,
            ..RecordFile::default()
        };
        for index in 0..MAX_KINDS + 3 {
            assert!(file.record(&format!("kind-{index}"), BETA));
        }
        for index in 0..MAX_COMPILERS_PER_KIND + 3 {
            file.record("kind", &format!("rustc {index}"));
        }
        assert!(!file.record("kind", &format!("rustc {}", MAX_COMPILERS_PER_KIND + 2)));
        assert!(file.validate());
        assert_eq!(file.kinds.len(), MAX_KINDS);
        // However many compilers a client names, the summary counts a few.
        let directory = tempfile::tempdir().unwrap();
        session(directory.path(), &[(TEST, BETA)], &[]);
        let compilers = RecordedCompilers::new(directory.path());
        for index in 0..MAX_CHANGES + 3 {
            compilers
                .unconsulted(record(TEST, &format!("rustc {index}")))
                .unwrap();
        }
        compilers.unconsulted(record(TEST, "rustc 0")).unwrap();
        let changes = compilers.changes();
        assert_eq!(changes.len(), MAX_CHANGES);
        assert_eq!(changes[&(BETA.to_string(), "rustc 0".to_string())], 2);
        assert_eq!(file.kinds[0].1.len(), MAX_COMPILERS_PER_KIND);
    }

    #[test]
    fn invalid_records_are_refused() {
        assert!(parse("not json").is_err());
        let traversal = serde_json::to_string(&CompilationRecord {
            task: "../escape".into(),
            kind: TEST.into(),
            compiler: BETA.into(),
        })
        .unwrap();
        assert!(parse(&traversal).is_err());
        assert!(parse(&message(TEST, "")).is_err());
        // Printed in the summary, so plain text only.
        assert!(parse(&message(TEST, "rustc \u{1b}[2J1.100.1")).is_err());
        // Nor anything that changes how the text around it is shown.
        assert!(parse(&message(TEST, "rustc \u{202e}1.001.1")).is_err());
        assert!(parse(&message(TEST, "rustc 1.100.1\u{2066}")).is_err());
        assert!(parse(&message("rustc;lib\u{200b};link", BETA)).is_err());
        assert!(parse(&message(TEST, "rustc 1.100.1-ñ (日本 2026)")).is_ok());
    }

    #[test]
    fn a_commit_that_left_no_manifest_writes_no_record() {
        let directory = tempfile::tempdir().unwrap();
        let compilers = RecordedCompilers::new(directory.path());
        compilers.recorded(TASK, record(TEST, BETA)).unwrap();
        compilers.committed(TASK, TASK);
        compilers.write_pending(TASK).unwrap();
        assert!(!compilers.path(TASK).exists());
        // Nor is it kept for a later commit that does leave one.
        commit(&compilers, "later", TASK).unwrap();
        assert!(!compilers.path(TASK).exists());
    }

    #[test]
    fn an_unreadable_record_is_no_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = compiler_record_dir(directory.path()).join(format!("{TASK}.json"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{\"version\":99,\"kinds\":[]}").unwrap();
        assert!(session(directory.path(), &[], &[(TEST, STABLE)]).is_empty());
        // And the next recording replaces it.
        session(directory.path(), &[(TEST, BETA)], &[]);
        assert_eq!(
            session(directory.path(), &[], &[(TEST, STABLE)]),
            BTreeMap::from([((BETA.to_string(), STABLE.to_string()), 1)])
        );
    }
}
