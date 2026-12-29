//! Actionable explanations for conservative cache bypasses.

use crate::config::{CliSettings, Config};
use crate::events::{ActionOutcome, SessionEvent};
use jdx_err::{Context, Result};
use mbx_cache_core::ActionDiagnostic;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

/// Run Cargo with a private bypass trace and explain its contents afterwards.
pub fn run(config: &Config, arguments: &[String]) -> Result<ExitCode> {
    let directory = crate::util::private_temp_dir("mbx-explain-")?;
    let log = directory.path().join("bypasses.tsv");
    let status = crate::cli::cargo_with_bypass_log(config, arguments, Some(&log))?;
    finish(&log, status)
}

pub(crate) fn run_with_settings(
    config: &Config,
    settings: &CliSettings,
    arguments: &[String],
) -> Result<ExitCode> {
    let directory = crate::util::private_temp_dir("mbx-explain-")?;
    let log = directory.path().join("bypasses.tsv");
    let status =
        crate::cli::cargo_with_settings_and_bypass_log(config, settings, arguments, Some(&log))?;
    finish(&log, status)
}

/// Replay a recorded build and explain its misses against earlier
/// recordings of each compilation unit.
///
/// `build` names the recorded build to explain instead of this workspace's
/// newest one, and `against` names the builds to compare it with instead of
/// this store's earlier recordings. Either may be a session ID, a session
/// file, or a directory of session files, such as one copied from CI.
pub(crate) fn last(
    config: &Config,
    build: Option<&Path>,
    against: Option<&Path>,
) -> Result<ExitCode> {
    let store = config.store_dir();
    let (target, baselines) = match build {
        Some(build) => {
            let mut sessions = load_sessions(&store, build)?;
            let target = sessions
                .pop()
                .expect("load_sessions never returns an empty list");
            let baselines = match against {
                Some(_) => Baselines::default(),
                None => {
                    let mut earlier = recorded_sessions(&store)?;
                    earlier.retain(|session| session.id < target.id);
                    Baselines::collect(&earlier, &target)
                }
            };
            (target, baselines)
        }
        None => last_recorded(config)?,
    };
    let baselines = match against {
        Some(against) => {
            let mut sessions = load_sessions(&store, against)?;
            sessions.retain(|session| session.id != target.id);
            if sessions.is_empty() {
                jdx_err::bail!(
                    "{} holds no recorded build other than the one being explained",
                    against.display()
                );
            }
            Baselines::explicit(&sessions, &target)
        }
        None => baselines,
    };
    display_last(&target, &baselines, build.is_some(), against);
    Ok(ExitCode::SUCCESS)
}

/// The newest recorded build for the workspace containing the current
/// directory, and what earlier builds of the same project recorded for
/// comparison.
pub(crate) fn last_recorded(config: &Config) -> Result<(RecordedSession, Baselines)> {
    let cwd = std::env::current_dir()?;
    let mut sessions = recorded_sessions(&config.store_dir())?;
    let Some(target_index) = select_recorded_session(&sessions, &cwd) else {
        jdx_err::bail!(
            "no recorded build was found for {} or a workspace that contains it; run a build with session events enabled first",
            cwd.display()
        );
    };

    // Only earlier builds can explain this one.
    sessions.truncate(target_index + 1);
    let target = sessions.pop().expect("the target session was just found");
    let baselines = Baselines::collect(&sessions, &target);
    Ok((target, baselines))
}

/// Choose the deepest recorded workspace containing `cwd`, preferring its
/// newest session when several sessions belong to that workspace.
///
/// A build records the workspace root Cargo reported, so the recordings are
/// the authority on which workspace a directory belongs to. Guessing the root
/// from lockfiles instead cannot tell a checkout nested inside another
/// project's directory from a workspace member that is its own repository,
/// and the nested checkout's builds were never found. A directory with no
/// recording of its own falls back to the nearest enclosing one, which is why
/// both reports print the workspace they read.
fn select_recorded_session(sessions: &[RecordedSession], cwd: &Path) -> Option<usize> {
    // A recording keeps the spelling its build was given, which may go
    // through a symbolic link; compare resolved paths so that spelling does
    // not hide the checkout's own builds. A path that no longer resolves is
    // compared as it was written.
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let cwd = resolve(cwd);
    let mut resolved = std::collections::HashMap::new();
    sessions
        .iter()
        .enumerate()
        .filter_map(|(index, session)| {
            let workspace = resolved
                .entry(session.workspace.as_path())
                .or_insert_with(|| resolve(&session.workspace))
                .clone();
            cwd.starts_with(&workspace).then_some((index, workspace))
        })
        .max_by(|(left_index, left), (right_index, right)| {
            left.components()
                .count()
                .cmp(&right.components().count())
                .then_with(|| left_index.cmp(right_index))
        })
        .map(|(index, _)| index)
}

pub(crate) struct RecordedSession {
    /// The session's ID: its file name without `.jsonl`, which sorts in the
    /// order the builds started.
    pub(crate) id: String,
    pub(crate) workspace: std::path::PathBuf,
    /// What that build called the project, when it recorded one.
    pub(crate) identity: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) events: Vec<SessionEvent>,
}

type RecordedKeys = BTreeMap<(String, String), Recording>;

/// One earlier recording of a compilation unit, and the build it came from.
pub(crate) struct Recording {
    diagnostic: ActionDiagnostic,
    /// Index into [`Baselines::sources`].
    source: usize,
}

/// A build that recorded at least one baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaselineSource {
    pub(crate) id: String,
    pub(crate) workspace: std::path::PathBuf,
    pub(crate) command: Vec<String>,
}

/// What an earlier build recorded for the same compilation unit.
///
/// Misses worth explaining are usually cross-checkout ones: the build that
/// published the key ran in another worktree, and in a cold store its
/// compilations are recorded as unconsulted rather than as hits. Restricting
/// the comparison to hits from this workspace left exactly that case with
/// nothing to compare against, which is the case `mbx` exists to make rare.
///
/// This workspace still wins when it has its own recording of the unit: the
/// nearest neighbour is the better explanation when a local edit is what
/// changed the key.
///
/// Another workspace counts only when it built the same project. A unit is
/// identified by its crate name and a digest of its normalized source path and
/// unit arguments, which every package's `build_script_build` at
/// `${workspace}/build.rs` answers to -- so without this, an unrelated
/// repository could be offered as the explanation for a miss. Recordings from
/// before the identity was written carry none, and a missing identity is not a
/// match. Builds named with `--against` are exempt: the reader chose them.
#[derive(Default)]
pub(crate) struct Baselines {
    here: RecordedKeys,
    elsewhere: RecordedKeys,
    sources: Vec<BaselineSource>,
    /// How many builds were named with `--against`, whether or not they
    /// recorded anything this build can be compared with.
    named: usize,
    /// Whether the newest recording wins whichever checkout made it, as it
    /// does for builds the reader named.
    newest_wins: bool,
    /// Whether a session this drew on stopped recording before it finished.
    pub(crate) truncated: bool,
}

impl Baselines {
    pub(crate) fn collect(sessions: &[RecordedSession], target: &RecordedSession) -> Self {
        Self::collect_matching(sessions, target, |session| {
            session.identity.is_some() && session.identity == target.identity
        })
    }

    /// Baselines from builds the reader named, whatever project they record.
    fn explicit(sessions: &[RecordedSession], target: &RecordedSession) -> Self {
        let mut baselines = Self::collect_matching(sessions, target, |_| true);
        baselines.named = sessions.len();
        baselines.newest_wins = true;
        baselines
    }

    fn collect_matching(
        sessions: &[RecordedSession],
        target: &RecordedSession,
        same_project: impl Fn(&RecordedSession) -> bool,
    ) -> Self {
        let mut baselines = Self::default();
        let mut truncated = false;
        for session in sessions {
            let here = session.workspace == target.workspace;
            if !here && !same_project(session) {
                continue;
            }
            let source = baselines.sources.len();
            let mut recorded_any = false;
            for event in &session.events {
                if let SessionEvent::Action {
                    outcome,
                    crate_name: Some(crate_name),
                    diagnostic: Some(diagnostic),
                    ..
                } = event
                    && matches!(
                        outcome,
                        ActionOutcome::Hit | ActionOutcome::Miss | ActionOutcome::Unconsulted
                    )
                    && let Some(unit) = compilation_unit(diagnostic)
                {
                    let recorded = if here {
                        &mut baselines.here
                    } else {
                        &mut baselines.elsewhere
                    };
                    recorded.insert(
                        (crate_name.clone(), unit),
                        Recording {
                            diagnostic: diagnostic.clone(),
                            source,
                        },
                    );
                    recorded_any = true;
                }
            }
            truncated |= is_truncated(session);
            if recorded_any {
                baselines.sources.push(BaselineSource {
                    id: session.id.clone(),
                    workspace: session.workspace.clone(),
                    command: session.command.clone(),
                });
            }
        }
        baselines.truncated = truncated;
        baselines
    }

    /// This unit's baseline, and whether it comes from another checkout.
    ///
    /// Sources are numbered in build order, so with `newest_wins` the higher
    /// source is the newer recording.
    fn chosen(&self, key: &(String, String)) -> Option<(&Recording, bool)> {
        match (self.here.get(key), self.elsewhere.get(key)) {
            (Some(here), Some(elsewhere)) if self.newest_wins && elsewhere.source > here.source => {
                Some((elsewhere, true))
            }
            (Some(here), _) => Some((here, false)),
            (None, Some(elsewhere)) => Some((elsewhere, true)),
            (None, None) => None,
        }
    }

    fn recording(&self, key: &(String, String)) -> Option<&Recording> {
        self.chosen(key).map(|(recording, _)| recording)
    }

    fn get(&self, key: &(String, String)) -> Option<&ActionDiagnostic> {
        self.recording(key).map(|recording| &recording.diagnostic)
    }

    /// The build that recorded this unit's baseline.
    fn source(&self, key: &(String, String)) -> Option<&BaselineSource> {
        self.recording(key)
            .and_then(|recording| self.sources.get(recording.source))
    }

    /// Whether the baseline for this unit comes from another checkout rather
    /// than from this workspace.
    fn is_other_checkout(&self, key: &(String, String)) -> bool {
        self.chosen(key).is_some_and(|(_, elsewhere)| elsewhere)
    }
}

/// Recorded builds named by a session ID, a session file, or a directory of
/// session files, oldest first.
fn load_sessions(store: &Path, spec: &Path) -> Result<Vec<RecordedSession>> {
    let mut files = Vec::new();
    if spec.is_dir() {
        for entry in std::fs::read_dir(spec)
            .wrap_err_with(|| format!("failed to read {}", spec.display()))?
        {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                files.push(path);
            }
        }
        files.sort();
    } else if spec.is_file() {
        files.push(spec.to_path_buf());
    } else if let Some(id) = spec
        .to_str()
        .filter(|id| !id.is_empty() && !id.contains(['/', '\\']) && !id.starts_with('.'))
    {
        let path = crate::events::session_paths(store, id).events;
        if !path.is_file() {
            jdx_err::bail!(
                "no recorded build {id} was found in {}; name a session ID, a session file, or a directory of session files",
                store.join(crate::events::SESSIONS_DIR).display()
            );
        }
        files.push(path);
    } else {
        jdx_err::bail!("{} does not exist", spec.display());
    }
    let mut sessions = Vec::new();
    for file in &files {
        if let Some(session) = read_session(file)? {
            sessions.push(session);
        }
    }
    if sessions.is_empty() {
        jdx_err::bail!("{} holds no recorded build", spec.display());
    }
    // File names may have changed in transit; the recorded IDs order the
    // builds as they ran.
    sessions.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(sessions)
}

/// One recorded build, or `None` when the file holds no session start.
fn read_session(path: &Path) -> Result<Option<RecordedSession>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", printable_path(path)));
        }
    };
    let mut events = crate::events::parse_events(&contents);
    events.iter_mut().for_each(escape_controls);
    let Some((recorded_id, workspace, command, identity)) =
        events.iter().find_map(|event| match event {
            SessionEvent::SessionStarted {
                session,
                workspace_root,
                command,
                identity,
                ..
            } => Some((
                session.clone(),
                workspace_root.clone(),
                command.clone(),
                identity.clone(),
            )),
            _ => None,
        })
    else {
        return Ok(None);
    };
    // The recorded ID survives a copy under another name, which a CI artifact
    // often is; the file name stands in only for a stream that lacks one.
    let id = if recorded_id.is_empty() {
        path.file_stem()
            .map(|stem| printable(&stem.to_string_lossy()).into_owned())
            .unwrap_or_default()
    } else {
        recorded_id
    };
    Ok(Some(RecordedSession {
        id,
        workspace,
        identity,
        command,
        events,
    }))
}

/// Escape control characters in the recorded text a report prints.
///
/// A session file may come from another machine, and JSON can spell a terminal
/// escape sequence or a line break, which would let the file rewrite what the
/// report shows. Every recording goes through this, and [`printable`] keeps
/// different names different, so names still match across events and builds
/// exactly when the recorded ones do. The workspace is left as recorded, since
/// it is resolved as a path; [`printable_path`] prints it.
fn escape_controls(event: &mut SessionEvent) {
    let escape = |text: &mut String| {
        if let Cow::Owned(escaped) = printable(text) {
            *text = escaped;
        }
    };
    match event {
        SessionEvent::SessionStarted {
            session, command, ..
        } => {
            escape(session);
            command.iter_mut().for_each(escape);
        }
        SessionEvent::Action {
            outcome,
            crate_name,
            diagnostic,
            metadata,
            ..
        } => {
            metadata.private_dependencies.iter_mut().for_each(escape);
            if let Some(state) = &mut metadata.incremental_state {
                escape(&mut state.source);
            }
            if let ActionOutcome::Bypass { reason } = outcome {
                escape(reason);
            }
            if let Some(crate_name) = crate_name {
                escape(crate_name);
            }
            if let Some(diagnostic) = diagnostic {
                for names in [&mut diagnostic.components, &mut diagnostic.inputs] {
                    if names.keys().any(|name| needs_escaping(name)) {
                        *names = std::mem::take(names)
                            .into_iter()
                            .map(|(name, digest)| (printable(&name).into_owned(), digest))
                            .collect();
                    }
                }
            }
        }
        SessionEvent::WrapperTiming { timing, .. } => {
            escape(&mut timing.adapter);
            timing.unit.iter_mut().for_each(escape);
        }
        _ => {}
    }
}

/// `text` with its control characters written as `\u{..}` escapes.
///
/// Different texts stay different: one that already spells such an escape has
/// its backslashes doubled, so it cannot come out as another's escaped form.
/// Any other text, a Windows path included, is returned as it is.
fn printable(text: &str) -> Cow<'_, str> {
    if !needs_escaping(text) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str(r"\\"),
            _ if character.is_control() => escaped.extend(character.escape_unicode()),
            _ => escaped.push(character),
        }
    }
    Cow::Owned(escaped)
}

fn needs_escaping(text: &str) -> bool {
    text.contains(char::is_control) || text.contains(r"\u{")
}

/// A recorded path as a report prints it.
pub(crate) fn printable_path(path: &Path) -> String {
    printable(&path.to_string_lossy()).into_owned()
}

fn recorded_sessions(store: &Path) -> Result<Vec<RecordedSession>> {
    let mut sessions = Vec::new();
    for id in crate::events::session_ids(store) {
        let path = crate::events::session_paths(store, &id).events;
        if let Some(session) = read_session(&path)? {
            sessions.push(session);
        }
    }
    Ok(sessions)
}

/// Whether this session stopped recording rows before the build ended.
pub(crate) fn is_truncated(session: &RecordedSession) -> bool {
    session
        .events
        .iter()
        .any(|event| matches!(event, SessionEvent::Truncated { .. }))
}

/// One argument as the platform's shell reads it back as the same word, so a
/// copied command keeps its argument boundaries.
///
/// Windows shells do not understand POSIX single quotes: Command Prompt keeps
/// them in the word, and both it and PowerShell accept double quotes.
fn shell_word(argument: &str, windows: bool) -> Cow<'_, str> {
    let plain = |character: char| {
        character.is_ascii_alphanumeric()
            || "_@%+=:,./-".contains(character)
            || (windows && character == '\\')
    };
    if !argument.is_empty() && argument.chars().all(plain) {
        Cow::Borrowed(argument)
    } else if windows {
        Cow::Owned(format!("\"{}\"", argument.replace('"', "\\\"")))
    } else {
        Cow::Owned(format!("'{}'", argument.replace('\'', "'\\''")))
    }
}

/// A recorded Cargo command as it would be typed.
fn command_line(command: &[String]) -> String {
    if command.is_empty() {
        "cargo".to_string()
    } else {
        format!(
            "cargo {}",
            command
                .iter()
                .map(|argument| shell_word(argument, cfg!(windows)))
                .collect::<Vec<_>>()
                .join(" ")
        )
    }
}

fn display_last(
    session: &RecordedSession,
    baselines: &Baselines,
    named: bool,
    against: Option<&Path>,
) {
    let command = command_line(&session.command);
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for event in &session.events {
        if let SessionEvent::Action { outcome, .. } = event {
            *counts.entry(outcome.label()).or_default() += 1;
        }
    }
    let summary = counts
        .iter()
        .map(|(outcome, count)| format!("{count} {outcome}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut header = format!(
        "cache explanation: {} recorded build\n  build: {}\n  workspace: {}\n  command: {command}\n  results: {summary}",
        if named { "a" } else { "last" },
        session.id,
        printable_path(&session.workspace)
    );
    if let Some(against) = against {
        let _ = write!(
            header,
            "\n  against: {} ({} recorded {})",
            against.display(),
            baselines.named,
            if baselines.named == 1 {
                "build"
            } else {
                "builds"
            },
        );
    }
    crate::session::note(&header);
    // A large workspace reaches the per-session cap partway through a build,
    // and the counts above then describe the rows that fit rather than the
    // build. Saying so is the difference between a partial answer and a wrong
    // one: the totals in the build's own summary remain complete.
    if is_truncated(session) {
        crate::session::note(
            "\nthis build's recorded history stopped early: it reached the per-session size limit, so the results above and the misses below cover only the part that was recorded",
        );
        crate::session::note("  raise MBX_EVENTS_MAX_SIZE and build again to record all of it");
    }

    // The lookups match the C adapter's. A header search variable counts as
    // set only while its value is one the adapter bypasses on, and an MSVC
    // variable only while the adapter can decode it.
    let mut names = mbx_cache_cc::BYPASS_ENVIRONMENT.to_vec();
    if cfg!(windows) {
        names.extend(mbx_cache_cc::MSVC_BYPASS_ENVIRONMENT);
    }
    names.extend(mbx_cache_cc::SEARCH_PATH_ENVIRONMENT);
    for line in bypass_hints(&counts, &names, |name| {
        std::env::var_os(name).is_some_and(|value| {
            if mbx_cache_cc::SEARCH_PATH_ENVIRONMENT.contains(&name) {
                mbx_cache_cc::unmodeled_search_path(&value)
            } else {
                value.to_str().is_some() || !mbx_cache_cc::MSVC_BYPASS_ENVIRONMENT.contains(&name)
            }
        })
    }) {
        crate::session::note(&line);
    }

    let explained = explained_compilations(session, baselines);
    // Name the build each comparison is against. One line serves when every
    // crate shares a baseline; otherwise each crate names its own.
    let sources: BTreeSet<&str> = explained
        .iter()
        .filter_map(|compilation| compilation.source.map(|source| source.id.as_str()))
        .collect();
    let shared_source = sources.len() == 1;
    if shared_source
        && let Some(source) = explained.iter().find_map(|compilation| compilation.source)
    {
        crate::session::note(&format!(
            "\ncompared with build {}",
            source_line(source, session)
        ));
    }

    let mut found = false;
    for compilation in explained.iter().filter(|compilation| compilation.looked_up) {
        if !found {
            crate::session::note("\nmissed crates");
            found = true;
        }
        explain_compilation(compilation, baselines, session, shared_source);
    }

    // A compilation runs without a lookup when no earlier build predicted its
    // key, which is how a new set of features, flags, environment values, or a
    // new toolchain first appears. It missed the cache all the same, and it is
    // the shape the most common surprise takes, so it is explained like a miss
    // whenever an earlier recording of the unit exists to compare with.
    let mut unlooked = false;
    for compilation in explained
        .iter()
        .filter(|compilation| !compilation.looked_up)
    {
        if !unlooked {
            crate::session::note(
                "\ncrates compiled without a cache lookup\n  mbx had no key to look up for these, usually because no earlier build predicted one for these arguments; each is compared with the last recording of the same compilation",
            );
            unlooked = true;
        }
        explain_compilation(compilation, baselines, session, shared_source);
    }
    if !found && !unlooked {
        crate::session::note("\nno cache misses were recorded");
    }
    let unmatched = unmatched_compilations(session, baselines);
    if unmatched > 0 {
        let (count, verb) = if unmatched == 1 {
            ("1 compilation".to_string(), "has")
        } else {
            (format!("{unmatched} compilations"), "have")
        };
        crate::session::note(&if against.is_some() {
            format!(
                "\n{count} ran without a cache lookup and {verb} no recording in the builds named with --against"
            )
        } else {
            format!(
                "\n{count} ran without a cache lookup and {verb} no earlier recording to compare with; to compare with a build recorded elsewhere, such as a CI run, pass its session files with --against"
            )
        });
    }
}

/// Compilations that ran without a lookup, recorded their key, and have no
/// baseline: a first build, or a build whose baseline is somewhere else.
fn unmatched_compilations(session: &RecordedSession, baselines: &Baselines) -> usize {
    session
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                SessionEvent::Action {
                    outcome: ActionOutcome::Unconsulted,
                    crate_name: Some(crate_name),
                    diagnostic: Some(diagnostic),
                    metadata,
                    ..
                } if lacked_a_prediction(metadata) && compilation_unit(diagnostic).is_some_and(|unit| {
                    baselines.source(&(crate_name.clone(), unit)).is_none()
                })
            )
        })
        .count()
}

/// One compilation `mbx explain --last` explains.
struct ExplainedCompilation<'a> {
    crate_name: &'a str,
    diagnostic: Option<&'a ActionDiagnostic>,
    /// Whether mbx looked this compilation's key up: a miss, rather than a
    /// compilation that ran with no key to look up.
    looked_up: bool,
    /// The build that recorded this compilation's baseline.
    source: Option<&'a BaselineSource>,
}

/// Every miss, then every compilation that ran without a lookup and has an
/// earlier recording to compare with, in recorded order.
///
/// A compilation without a lookup and without an earlier recording is a
/// first build, which needs no explanation.
fn explained_compilations<'a>(
    session: &'a RecordedSession,
    baselines: &'a Baselines,
) -> Vec<ExplainedCompilation<'a>> {
    session
        .events
        .iter()
        .filter_map(|event| {
            let SessionEvent::Action {
                outcome,
                crate_name,
                diagnostic,
                metadata,
                ..
            } = event
            else {
                return None;
            };
            let crate_name = crate_name.as_deref().unwrap_or("<unknown crate>");
            let key = diagnostic
                .as_ref()
                .and_then(compilation_unit)
                .map(|unit| (crate_name.to_string(), unit));
            let source = key.as_ref().and_then(|key| baselines.source(key));
            match outcome {
                ActionOutcome::Miss => Some(ExplainedCompilation {
                    crate_name,
                    diagnostic: diagnostic.as_ref(),
                    looked_up: true,
                    source,
                }),
                ActionOutcome::Unconsulted if source.is_some() && lacked_a_prediction(metadata) => {
                    Some(ExplainedCompilation {
                        crate_name,
                        diagnostic: diagnostic.as_ref(),
                        looked_up: false,
                        source,
                    })
                }
                _ => None,
            }
        })
        .collect()
}

/// Whether a compilation skipped the lookup because no prediction named its
/// key, the case the comparison explains.
///
/// The other reasons are not a changed key: private incremental state, an
/// eager rebuild, a key mbx would not share, or a prediction that failed.
/// `mbx analyze` accounts for those. Recordings from before mbx kept a reason
/// carry none, and that was the common case then.
fn lacked_a_prediction(metadata: &mbx_cache_core::CompileMetadata) -> bool {
    matches!(
        metadata.skip_reason.as_deref(),
        None | Some("no-prediction")
    )
}

/// A baseline build as a reader can find it again: its ID, its command, and
/// its workspace when that is not the explained build's.
fn source_line(source: &BaselineSource, session: &RecordedSession) -> String {
    let mut line = format!("{}: {}", source.id, command_line(&source.command));
    if source.workspace != session.workspace {
        let _ = write!(line, "\n  in {}", printable_path(&source.workspace));
    }
    line
}

fn explain_compilation(
    compilation: &ExplainedCompilation<'_>,
    baselines: &Baselines,
    session: &RecordedSession,
    shared_source: bool,
) {
    let crate_name = compilation.crate_name;
    let diagnostic = compilation.diagnostic;
    crate::session::note(&format!("\n{crate_name}"));
    if let Some(value) = diagnostic
        && value.components.contains_key("path-specific C object")
    {
        let roots = value
            .components
            .keys()
            .filter_map(|name| name.strip_prefix(RETAINED_ROOT_COMPONENT))
            .collect::<Vec<_>>();
        crate::session::note(&path_specific_note(roots.iter().copied()));
        if value.components.contains_key(UNSHARED_WORKSPACE_COMPONENT)
            && let Some(hint) = share_workspace_root_hint(&roots)
        {
            crate::session::note(hint);
        }
        // The setting skips only objects no other checkout can reuse.
        if roots.is_empty()
            || roots
                .iter()
                .any(|root| crate::cc::CHECKOUT_ROOTS.contains(root))
        {
            crate::session::note(
                "  `mbx settings set cc_store_path_specific false` (or MBX_CC_STORE_PATH_SPECIFIC=0) skips storing these objects in disposable worktrees; existing entries remain readable",
            );
        }
        return;
    }
    if !shared_source && let Some(source) = compilation.source {
        crate::session::note(&format!(
            "  compared with build {}",
            source_line(source, session).replace("\n", "\n  ")
        ));
    }
    let previous = previous_recording(baselines, crate_name, diagnostic);
    match (previous, diagnostic) {
        (Some(previous), Some(current)) => {
            if !compilation.looked_up && previous.action == current.action {
                crate::session::note(
                    "  an earlier build produced this same key, but no prediction named it, so it was not looked up",
                );
                return;
            }
            display_diff(previous, current);
            if compilation_unit(current)
                .is_some_and(|unit| baselines.is_other_checkout(&(crate_name.to_string(), unit)))
            {
                for line in checkout_hint(previous, current) {
                    crate::session::note(&line);
                }
            }
        }
        (None, _) => crate::session::note(if baselines.truncated {
            "  no earlier build recorded key details for this crate; an earlier build stopped recording at the per-session size limit, so its details may be among the rows that were dropped"
        } else {
            "  no earlier build recorded key details for this crate; the cache may be cold, this action may use another adapter, or its history may have expired"
        }),
        (Some(_), None) => crate::session::note(
            "  key details were not recorded for this action; run another rustc compilation before comparing inputs",
        ),
    }
}

/// What to say about bypassed compilations in a recorded build.
///
/// The recording keeps only each bypass's kind, since a full reason carries
/// local paths, so the results line says that a compilation was bypassed but
/// not which option or variable did it. `is_set` answers for the current
/// environment, which is the best guide to the recorded build's when the same
/// shell runs both. For a header search variable it answers whether the value
/// is one the adapter bypasses on, since most values of those are cacheable.
fn bypass_hints(
    counts: &BTreeMap<&str, u64>,
    names: &[&str],
    is_set: impl Fn(&str) -> bool,
) -> Vec<String> {
    const OUTCOMES: [&str; 4] = ["hit", "miss", "unconsulted", "verification"];
    let bypassed: u64 = counts
        .iter()
        .filter(|(label, _)| {
            // Build-script bypasses reach the session but not the log that
            // `mbx explain` reads, so a replay has nothing more to say about them.
            !OUTCOMES.contains(label)
                && !label.starts_with("build-script-")
                && !guidance(label).starts_with("Expected")
        })
        .map(|(_, count)| count)
        .sum();
    if bypassed == 0 {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "\n{bypassed} compilations bypassed the cache, and the results above give only the cause of each; rerun the command above under `mbx explain` (for example `mbx explain build` with the same arguments), from the directory it originally ran in, to name the option, flag, or environment variable behind every bypass\n  the replay reports only compilations that run: if Cargo considers every output fresh, run `mbx clean` first, or pass a new `--target-dir`, which `mbx clean` does not remove"
    )];
    if counts.keys().any(|label| label.starts_with("cc-")) {
        lines[0].push_str(
            "\n  a restored build script runs no C compiler, so set `MBX_BUILD_SCRIPT_EXECUTION=0` to see C compilation bypasses",
        );
    }
    if counts.contains_key("cc-unknown-flag") {
        lines[0].push_str(
            "\n  cc-unknown-flag: session history omits compiler arguments because they can contain local paths. The live `mbx explain` report shows the rejected flag under `cc-unknown-flag`.",
        );
    }
    if counts.contains_key("cc-unsupported-environment") {
        let is_search_path = |name: &str| mbx_cache_cc::SEARCH_PATH_ENVIRONMENT.contains(&name);
        let label = |name: &str| {
            if mbx_cache_cc::MSVC_BYPASS_ENVIRONMENT.contains(&name) {
                format!("{name} (MSVC)")
            } else if is_search_path(name) {
                format!("{name} (lists a directory through `..`, or is not UTF-8)")
            } else {
                name.to_string()
            }
        };
        let set: Vec<_> = names
            .iter()
            .copied()
            .filter(|name| is_set(name))
            .map(label)
            .collect();
        lines.push(if set.is_empty() {
            // The recorded build may have had a variable this environment
            // lacks, so the list is every one that can do it.
            let (search, plain): (Vec<_>, Vec<_>) =
                names.iter().copied().partition(|name| is_search_path(name));
            let plain = plain.into_iter().map(label).collect::<Vec<_>>().join(", ");
            if search.is_empty() {
                format!(
                    "  cc-unsupported-environment: the C compiler ran with one of {plain} set, and none is set in this environment; the recorded build had a different one"
                )
            } else {
                format!(
                    "  cc-unsupported-environment: the C compiler ran with one of {plain} set, or with one of {} listing a directory through `..` or not UTF-8, and none is set that way in this environment; the recorded build had a different one",
                    search.join(", ")
                )
            }
        } else {
            format!(
                "  cc-unsupported-environment: set in this environment, and each makes C compiles uncacheable: {}",
                set.join(", ")
            )
        });
    }
    lines
}

fn compilation_unit(diagnostic: &ActionDiagnostic) -> Option<String> {
    diagnostic
        .components
        .get("compilation unit")
        .map(mbx_cache_core::CacheDigest::key)
}

pub(crate) fn previous_recording<'a>(
    baselines: &'a Baselines,
    crate_name: &str,
    diagnostic: Option<&ActionDiagnostic>,
) -> Option<&'a ActionDiagnostic> {
    let unit = diagnostic.and_then(compilation_unit)?;
    baselines.get(&(crate_name.to_string(), unit))
}

fn display_diff(previous: &ActionDiagnostic, current: &ActionDiagnostic) {
    for line in diff_lines(previous, current) {
        crate::session::note(&line);
    }
}

/// What changed between two recordings of one compilation, as a reader sees it.
///
/// Key details and inputs get a heading each, and only when something under it
/// changed. They were printed under one "inputs changed" heading, which named
/// the wrong thing for a miss caused by an argument or an environment value --
/// the two shapes this command exists to tell apart.
fn diff_lines(previous: &ActionDiagnostic, current: &ActionDiagnostic) -> Vec<String> {
    if previous.action == current.action {
        return vec![
            "  the action key did not change; its cached result was unavailable, evicted, or absent from the configured remote".into(),
        ];
    }
    let components = changed_keys(&previous.components, &current.components);
    let inputs = changed_keys(&previous.inputs, &current.inputs);
    // Cargo's hash for a unit names its files and directories, so it moves
    // these arguments whenever anything it hashes changes. Listing them as
    // causes sent readers after paths; they are reported as the consequence
    // they are, and as the only clue when nothing else changed.
    let (components, unit_hash): (Vec<_>, Vec<_>) = components
        .into_iter()
        .partition(|name| !follows_unit_hash(name));
    let mut lines = Vec::new();
    // A compilation whose own key material is identical did not change; one of
    // the artifacts it consumes did, and the crate that produced that artifact
    // is where the miss actually starts. Saying so keeps a reader from hunting
    // through the arguments of a crate that is only collateral.
    let dependencies = dependencies_behind(&inputs);
    if components.is_empty() && !dependencies.is_empty() {
        let (subject, verb, next) = if dependencies.len() == 1 {
            ("the artifact of", "differs", "that crate")
        } else {
            ("the artifacts of", "differ", "those crates")
        };
        lines.push(format!(
            "  nothing in this compilation changed; it missed because {subject} {} {verb}, so explain {next} first",
            join_names(&dependencies),
        ));
    }
    if !components.is_empty() {
        lines.push("  key details changed since the last recording:".into());
        lines.extend(components.iter().map(|name| {
            if name.starts_with("argument --cfg") {
                format!("    - {name} (a Cargo feature or a --cfg flag)")
            } else {
                format!("    - {name}")
            }
        }));
    }
    if !unit_hash.is_empty() {
        let names = unit_hash
            .iter()
            .map(|name| flag_name(name))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if components.is_empty() && inputs.is_empty() {
            lines.push(format!(
                "  only Cargo's hash for this unit changed ({}); Cargo derives it from the profile, features, RUSTFLAGS, toolchain, and dependencies, so one of those differs from the earlier build even where mbx leaves it out of the key",
                join_names(&names),
            ));
        } else {
            lines.push(format!(
                "  Cargo's hash for this unit moved as a result: {}",
                join_names(&names),
            ));
        }
    }
    if !inputs.is_empty() {
        lines.push("  inputs changed since the last recording:".into());
        lines.extend(inputs.into_iter().map(|path| match dependency_name(&path) {
            Some(name) => format!("    - input {path} (artifact of {name})"),
            None => format!("    - input {path}"),
        }));
    }
    // Two keys that differ with nothing recorded to show for it: the details
    // behind them were dropped or written by another version. Saying nothing at
    // all would read as though the miss had been explained.
    if lines.is_empty() {
        lines.push(
            "  the action key changed, but the recorded details do not say which part did".into(),
        );
    }
    lines
}

/// A component that names a flag, spelled as it is passed to rustc.
fn flag_name(component: &str) -> String {
    let flag = component.strip_prefix("argument ").unwrap_or(component);
    for (long, short) in [
        ("--codegen ", "-C "),
        ("--C ", "-C "),
        ("--Z ", "-Z "),
        ("--L", "-L "),
    ] {
        if let Some(rest) = flag.strip_prefix(long) {
            return format!("{short}{rest}");
        }
    }
    flag.to_string()
}

/// Whether a key component moves only because Cargo's hash for the unit did.
///
/// Cargo derives a unit's `-C metadata`, its file-name suffix, its output
/// directory, and the paths of the artifacts it reads from the hashes of the
/// unit and its dependencies. Only the `dependency` search path is Cargo's; a
/// `native` one comes from a build script and is a change of its own.
pub(crate) fn follows_unit_hash(component: &str) -> bool {
    [
        "argument --extern",
        "argument --Ldependency",
        "argument --C metadata",
        "argument --C extra-filename",
        "argument --codegen metadata",
        "argument --codegen extra-filename",
        "argument --out-dir",
    ]
    .iter()
    .any(|prefix| component.starts_with(prefix))
}

/// What to set when a miss is compared with another checkout's build and the
/// difference is one a setting can remove.
///
/// The comparison alone names what changed; this says which setting or
/// environment variable acts on it. It stays quiet when nothing recorded points
/// at a checkout path, since a flag or a variable that truly differs needs no
/// mbx setting.
fn checkout_hint(previous: &ActionDiagnostic, current: &ActionDiagnostic) -> Vec<String> {
    let components = changed_keys(&previous.components, &current.components);
    let inputs = changed_keys(&previous.inputs, &current.inputs);
    let mut lines = Vec::new();
    let mut changed_env: Vec<&str> = Vec::new();
    let mut remap_differs = false;
    for name in &components {
        if let Some(variable) = name.strip_prefix("environment ") {
            changed_env.push(variable);
        } else if name.starts_with("argument --remap-path-prefix") {
            remap_differs = true;
        }
    }
    if changed_env.contains(&"OUT_DIR") {
        lines.push(
            "  hint: OUT_DIR differs between the checkouts; `MBX_SHARE_OUT_DIR=1` (the default) gives rustc a shared build-script output directory, so check that neither checkout sets it to 0 in `.mbx.toml` or the environment".into(),
        );
    }
    if changed_env.contains(&"CARGO_MANIFEST_DIR") {
        lines.push(
            "  hint: this crate reads CARGO_MANIFEST_DIR, so it is keyed to its checkout and recompiles in each one; `MBX_SHARE_WORKSPACE_ROOT=1` (or `share_workspace_root = true`) still lets the crates that depend on it share".into(),
        );
    }
    if remap_differs {
        lines.push(
            "  hint: --remap-path-prefix differs; if it comes from workspace-root sharing rather than a flag you pass, set `MBX_SHARE_WORKSPACE_ROOT` the same way in both checkouts".into(),
        );
    }
    let others: Vec<&str> = changed_env
        .into_iter()
        .filter(|name| !["OUT_DIR", "CARGO_MANIFEST_DIR"].contains(name))
        .collect();
    if !others.is_empty() {
        lines.push(format!(
            "  hint: {} differ{} between the checkouts; if a value holds a checkout path, set it the same in both or unset it",
            others.join(", "),
            if others.len() == 1 { "s" } else { "" },
        ));
    }
    if lines.is_empty() && components.is_empty() && !dependencies_behind(&inputs).is_empty() {
        lines.push(
            "  hint: if that crate is a workspace member whose source did not change, it may record its checkout path; `MBX_SHARE_WORKSPACE_ROOT=1` (or `share_workspace_root = true`) can make both checkouts produce the same bytes. If its source did change, inspect that crate's inputs instead".into(),
        );
    }
    lines
}

/// Render names as a reader would say them out loud.
/// Prefix of the diagnostic components that name the roots a path-specific C
/// object retains, one component per root.
pub(crate) const RETAINED_ROOT_COMPONENT: &str = "path-specific root: ";

/// Marks a path-specific C object compiled while `share_workspace_root` was off
/// and able to change it.
pub(crate) const UNSHARED_WORKSPACE_COMPONENT: &str = "workspace root not shared";

/// The setting that lets other checkouts reuse an object naming the workspace.
///
/// Quiet when the object also names the target directory or an outside package,
/// which mapping the workspace root does not promise to remove.
fn share_workspace_root_hint(roots: &[&str]) -> Option<&'static str> {
    let names = |root| roots.contains(&root);
    (names("workspace") && !names("target") && !names("package")).then_some(
        "  `MBX_SHARE_WORKSPACE_ROOT=1` (or `share_workspace_root = true`) records ${workspace} in place of the checkout path, which can let other checkouts reuse this object; GCC and Clang map debug information only, so an object that keeps a `__FILE__` path under ${workspace} stays tied to its checkout",
    )
}

/// Why a C object that embeds absolute paths missed, and where it can hit.
fn path_specific_note<'a>(roots: impl Iterator<Item = &'a str>) -> String {
    let roots = roots.map(|root| format!("${{{root}}}")).collect::<Vec<_>>();
    if roots.is_empty() {
        return "  this C object embeds absolute paths and is cached only for the same paths; a new checkout cannot reuse another checkout's entry".into();
    }
    format!(
        "  this C object embeds absolute paths under {}; it is reused only where those are the same paths",
        join_names(&roots)
    )
}

pub(crate) fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// The crates whose artifacts account for every changed input, if they do.
pub(crate) fn dependencies_behind(inputs: &[String]) -> Vec<String> {
    let names: Vec<_> = inputs
        .iter()
        .filter_map(|path| dependency_name(path))
        .collect();
    if names.len() == inputs.len() {
        let mut names: Vec<_> = names
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        names.sort();
        names
    } else {
        Vec::new()
    }
}

/// The crate behind a compiler artifact path, as Cargo spells one.
///
/// Cargo names these `lib<crate>-<metadata>.rmeta` (and `.rlib`, and the
/// platform's dynamic library extension), which is enough to recover the crate
/// without consulting the dependency graph. Anything else is a source file, and
/// is left to speak for itself.
pub(crate) fn dependency_name(path: &str) -> Option<String> {
    let file = path.rsplit(['/', '\\']).next()?;
    let (stem, extension) = file.rsplit_once('.')?;
    if !matches!(extension, "rmeta" | "rlib" | "so" | "dylib" | "dll") {
        return None;
    }
    // Exactly one prefix: Cargo writes `libc` as `liblibc-<hash>.rlib`, and
    // stripping repeatedly would send a reader off to explain a crate called
    // `c`. Windows dynamic libraries carry no prefix at all.
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    let (name, metadata) = stem.rsplit_once('-')?;
    (!name.is_empty()
        && !metadata.is_empty()
        && metadata.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then(|| name.to_string())
}

pub(crate) fn changed_keys(
    previous: &BTreeMap<String, mbx_cache_core::CacheDigest>,
    current: &BTreeMap<String, mbx_cache_core::CacheDigest>,
) -> Vec<String> {
    previous
        .keys()
        .chain(current.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|key| previous.get(*key) != current.get(*key))
        .cloned()
        .collect()
}

fn finish(log: &Path, status: ExitCode) -> Result<ExitCode> {
    let records = read_records(log)?;
    display(&records);
    Ok(status)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Records {
    bypasses: BTreeMap<String, BypassGroup>,
    observations: BTreeMap<String, String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BypassGroup {
    records: BTreeMap<(String, Option<String>), u64>,
}

impl Records {
    fn add(&mut self, kind: &str, detail: &str, remediation: Option<&str>) {
        let group = self.bypasses.entry(kind.to_string()).or_default();
        *group
            .records
            .entry((detail.to_string(), remediation.map(str::to_string)))
            .or_default() += 1;
    }

    fn total(&self) -> u64 {
        self.bypasses
            .values()
            .flat_map(|group| group.records.values())
            .copied()
            .sum()
    }
}

fn read_records(path: &Path) -> Result<Records> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Records::default()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
        }
    };
    parse_records(&contents)
}

fn parse_records(contents: &str) -> Result<Records> {
    let mut records = Records::default();
    for (index, line) in contents.lines().enumerate() {
        let mut fields = line.splitn(3, '\t');
        let kind = fields.next().unwrap_or_default();
        let detail = fields
            .next()
            .ok_or_else(|| jdx_err::err!("invalid bypass record on line {}", index + 1))?;
        if kind == "@observation" {
            let observation = fields.next().ok_or_else(|| {
                jdx_err::err!("invalid cacheability observation on line {}", index + 1)
            })?;
            records
                .observations
                .insert(detail.to_string(), observation.to_string());
            continue;
        }
        if kind.is_empty() || detail.is_empty() {
            jdx_err::bail!("invalid bypass record on line {}", index + 1);
        }
        records.add(kind, detail, fields.next());
    }
    Ok(records)
}

fn display(records: &Records) {
    if records.bypasses.is_empty() {
        crate::session::note("\ncache explanation: no compilations bypassed the cache");
    } else {
        crate::session::note(&format!(
            "\ncache explanation: {} compilations bypassed the cache",
            records.total()
        ));
        for (kind, group) in &records.bypasses {
            let count: u64 = group.records.values().sum();
            crate::session::note(&format!("\n{kind} ({count})"));
            let mut sections: BTreeMap<Option<&str>, Vec<(&str, u64)>> = BTreeMap::new();
            for ((detail, remediation), occurrences) in &group.records {
                sections
                    .entry(remediation.as_deref())
                    .or_default()
                    .push((detail, *occurrences));
            }
            for (remediation, details) in sections {
                crate::session::note(remediation.unwrap_or_else(|| guidance(kind)));
                for (detail, occurrences) in details {
                    let suffix = if occurrences > 1 {
                        format!(" ({occurrences} times)")
                    } else {
                        String::new()
                    };
                    crate::session::note(&format!("  - {detail}{suffix}"));
                }
            }
        }
    }
    for observation in records.observations.values() {
        crate::session::note(&format!("\ncacheability warning\n{observation}"));
    }
}

pub(crate) fn guidance(kind: &str) -> &'static str {
    match kind {
        "compiler-query" => {
            "Expected: Cargo asks rustc for toolchain information; there is no compilation to cache."
        }
        "standard-input" => {
            "Expected for Cargo probes: source supplied on standard input cannot be rediscovered later."
        }
        "cc-standard-input" => {
            "Expected for build-script probes: source supplied on standard input cannot be rediscovered later."
        }
        "incremental" => {
            "Cargo compiled this incrementally, which mbx cannot cache. `mbx settings set incremental false` (or `MBX_INCREMENTAL=0`) makes it cacheable again; mbx already gives a crate you are editing its own incremental state without giving up the rest of the cache."
        }
        "response-file" => {
            "The invocation uses an `@response-file`; mbx does not model response-file contents yet."
        }
        "unsupported-crate-type" => {
            "This linked artifact type is outside mbx's current cacheability tier. Compilations that link nothing -- what `cargo check` and clippy run -- are cached whatever their crate type, and native test binaries and executables are cached where the linker can be identified. Dynamic libraries and proc macros still link normally."
        }
        "ambiguous-output-name" => {
            "This output is named like a library but is a program, so mbx cannot tell which permissions to restore it with."
        }
        "unportable-native-link" => {
            "This link would embed a path, a timestamp, or a file mbx does not store, so another checkout could not use its result."
        }
        "unsupported-search-path" => {
            "A native search path kind is not a precise compiler input, so mbx cannot safely reuse this action."
        }
        "native-library" => {
            "This linked program or proc macro hands a native library to its linker, whose search mbx does not model. A library compile that names one is cached: a bundled `-l static` archive it resolves is hashed into the key, and dylib, framework, link-arg, plain, and unbundled static flags are keyed as text."
        }
        "missing-native-library" => {
            "A `-l static` library was not found in any `-L` search directory, so there is no archive for mbx to hash. Check the build script's `cargo:rustc-link-search` directive."
        }
        "custom-target-native-library" => {
            "A custom target specification chooses its own static-library file names, so mbx cannot tell which archive a `-l static` flag makes rustc read."
        }
        "unknown-flag" | "unknown-codegen-option" => {
            "The toolchain passed an option this mbx adapter does not model. Check for a newer mbx release before reporting it."
        }
        "unmapped-absolute-path" => {
            "The invocation references an absolute path outside the workspace, target, Cargo, toolchain, and home mappings. Move it under a mapped root or keep this action uncached."
        }
        "host-cpu-unknown" => {
            "`target-cpu=native` compiles for this machine's processor, which rustc did not name, so mbx cannot keep the result apart from another machine's. Naming the processor in `target-cpu` makes it cacheable."
        }
        "live-database" => {
            "SQLx's query macros ask this database about each query while the crate compiles, and a schema change leaves no trace mbx could key. `cargo sqlx prepare` saves the answers, and building with `SQLX_OFFLINE=true` makes the crate cacheable against them."
        }
        "assembled-file" => {
            "The crate's inline assembly names a directive that reads a file, such as `.incbin`, and rustc does not say which. Reading the file with `include_bytes!` or `include_str!` instead makes the crate cacheable."
        }
        "no-dep-info" | "malformed-dep-info" => {
            "mbx needs valid rustc dep-info to discover every input. Inspect the detail below for the rejected output."
        }
        "input-read" | "input-changed" | "input-modified-during-compilation" => {
            "An input was unavailable or changed while rustc ran. Stabilize generated inputs before retrying."
        }
        "cc-not-a-compile" | "cc-non-object-output" | "cc-compiler-query" => {
            "Expected: a build script asked the C compiler to link, preprocess, or describe itself, which is not a cacheable compilation."
        }
        "cc-unknown-flag" | "cc-tool-passthrough" => {
            "A build script passed a C compiler option this mbx adapter does not model. Check for a newer mbx release before reporting it."
        }
        "cc-unsupported-language" => {
            "mbx caches C and C++ compilations; assembly, Objective-C, and precompiled headers still compile normally."
        }
        "cc-embedded-timestamp-macro" => {
            "A source or header expands `__DATE__`, `__TIME__`, or `__TIMESTAMP__`, so its object is not a function of its inputs and cannot be reused."
        }
        "cc-unsupported-environment" => {
            "An environment variable changes the compilation in a way the argv model cannot see: one that redirects the compiler's sub-tools or its dependency output, or a header search variable such as `CPATH` that lists a directory through `..` or is not UTF-8. Unset it, or list the directory without `..`, to make these compilations cacheable."
        }
        "cc-search-path-modified-during-compilation" => {
            "An include directory gained or lost a header while the compiler was running, so what it read cannot be established. Avoid writing headers into a search directory during a build."
        }
        "cc-local-cpu-target" => {
            "A build script compiles for the machine's own processor (`-march=native` or similar), so the object it produces is not a function of anything the cache key names. Name the architecture explicitly to make these compilations cacheable."
        }
        "cc-unsupported-compiler-driver" => {
            "mbx models gcc-style and clang-style drivers. Other compilers, including MSVC, compile normally without caching."
        }
        "cc-unmapped-absolute-path" => {
            "A build script's compilation reads a path outside the mapped and system roots, so mbx cannot key it portably."
        }
        "other" => {
            "The cache adapter failed outside a recognized conservative bypass. The detail below should be included in a bug report."
        }
        _ => {
            "This action cannot be represented safely by the current cache model. The exact reason is shown below."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded_keys<const N: usize>(
        entries: [((String, String), ActionDiagnostic); N],
    ) -> RecordedKeys {
        entries
            .into_iter()
            .map(|(key, diagnostic)| {
                (
                    key,
                    Recording {
                        diagnostic,
                        source: 0,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_path_specific_miss_names_the_roots_the_object_retains() {
        let note = path_specific_note(["cargo_home", "home"].into_iter());
        assert!(
            note.contains("under ${cargo_home} and ${home}; it is reused only where"),
            "{note}"
        );
        // A record that does not say which roots keeps the earlier wording.
        let note = path_specific_note(std::iter::empty());
        assert!(note.contains("a new checkout cannot reuse"), "{note}");
    }

    #[test]
    fn sharing_the_workspace_root_is_suggested_only_where_it_can_help() {
        let hint = share_workspace_root_hint(&["msvc", "windows_sdk", "workspace"]);
        assert!(hint.is_some_and(|hint| hint.contains("MBX_SHARE_WORKSPACE_ROOT=1")));
        for roots in [
            &["msvc"][..],
            &["target", "workspace"],
            &["package", "workspace"],
            &[],
        ] {
            assert_eq!(share_workspace_root_hint(roots), None, "{roots:?}");
        }
    }

    #[test]
    fn groups_repeated_details_by_stable_kind() {
        let records = parse_records(
            "unsupported-crate-type\trustc crate type is not cacheable yet: bin\n\
             unsupported-crate-type\trustc crate type is not cacheable yet: bin\n\
             compiler-query\trustc invocation is a compiler query, not a compilation\n",
        )
        .unwrap();

        assert_eq!(records.total(), 3);
        assert_eq!(
            records.bypasses["unsupported-crate-type"]
                .records
                .values()
                .sum::<u64>(),
            2
        );
        assert!(guidance("incremental").contains("mbx settings set incremental false"));
        assert!(guidance("incremental").contains("MBX_INCREMENTAL=0"));
    }

    /// A kind with nothing specific to say falls back to a sentence that
    /// amounts to "look at the reason below", which is what `mbx explain`
    /// exists to save someone from. Every kind the adapter can report should
    /// therefore say something of its own.
    #[test]
    fn every_reported_kind_says_something_of_its_own() {
        let generic = guidance("a kind nobody wrote guidance for");
        for kind in [
            "compiler-query",
            "standard-input",
            "incremental",
            "response-file",
            "unsupported-crate-type",
            "unsupported-search-path",
            "native-library",
            "missing-native-library",
            "custom-target-native-library",
            "unportable-native-link",
            "ambiguous-output-name",
            "unknown-flag",
            "unknown-codegen-option",
            "unmapped-absolute-path",
            "cc-standard-input",
        ] {
            assert_ne!(guidance(kind), generic, "{kind} has no guidance of its own");
        }
    }

    const NAMES: &[&str] = &["GCC_EXEC_PREFIX", "COMPILER_PATH"];

    #[test]
    fn last_build_points_unknown_cc_flags_to_the_live_report() {
        let counts = BTreeMap::from([("cc-unknown-flag", 94)]);
        let lines = bypass_hints(&counts, NAMES, |_| false);
        assert!(lines[0].contains("MBX_BUILD_SCRIPT_EXECUTION=0"));
        assert!(lines[0].contains("rejected flag under `cc-unknown-flag`"));
    }

    #[test]
    fn last_build_points_a_bypass_at_the_command_that_names_it() {
        let counts = BTreeMap::from([("hit", 7), ("unsupported-crate-type", 3)]);
        let lines = bypass_hints(&counts, NAMES, |_| false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("3 compilations bypassed"), "{lines:?}");
        assert!(lines[0].contains("mbx explain build"), "{lines:?}");
        assert!(
            !lines[0].contains("MBX_BUILD_SCRIPT_EXECUTION"),
            "{lines:?}"
        );

        let counts = BTreeMap::from([
            ("hit", 7),
            ("miss", 1),
            ("unconsulted", 2),
            ("compiler-query", 4),
            ("cc-compiler-query", 1),
            ("standard-input", 1),
            ("cc-standard-input", 1),
        ]);
        assert!(bypass_hints(&counts, NAMES, |_| true).is_empty());
    }

    /// `LIBRARY_PATH` only affects linking, so a reader who finds it set must
    /// not be led to think it is the variable the C adapter refused.
    #[test]
    fn last_build_names_the_environment_variables_that_bypass_cc() {
        let counts = BTreeMap::from([("cc-unsupported-environment", 344)]);
        let lines = bypass_hints(&counts, NAMES, |name| {
            matches!(name, "GCC_EXEC_PREFIX" | "LIBRARY_PATH")
        });
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("MBX_BUILD_SCRIPT_EXECUTION=0"),
            "{lines:?}"
        );
        assert!(lines[1].contains("GCC_EXEC_PREFIX"), "{lines:?}");
        assert!(!lines[1].contains("LIBRARY_PATH"), "{lines:?}");

        let lines = bypass_hints(&counts, NAMES, |name| name == "LIBRARY_PATH");
        assert!(lines[1].contains("none is set"), "{lines:?}");
        assert!(lines[1].contains("COMPILER_PATH"), "{lines:?}");
    }

    /// A header search variable bypasses only for some values, so the build
    /// that was recorded may have had one this environment no longer has.
    #[test]
    fn last_build_keeps_the_search_path_variables_among_the_possible_causes() {
        let counts = BTreeMap::from([("cc-unsupported-environment", 1)]);
        let names = ["COMPILER_PATH", "CPATH", "C_INCLUDE_PATH"];
        let lines = bypass_hints(&counts, &names, |_| false);
        assert!(
            lines[1].contains(
                "one of COMPILER_PATH set, or with one of CPATH, C_INCLUDE_PATH listing a directory through `..`"
            ),
            "{lines:?}"
        );
        assert!(lines[1].contains("none is set that way"), "{lines:?}");

        let lines = bypass_hints(&counts, &names, |name| name == "CPATH");
        assert!(
            lines[1]
                .ends_with("uncacheable: CPATH (lists a directory through `..`, or is not UTF-8)"),
            "{lines:?}"
        );
    }

    #[test]
    fn build_script_bypasses_have_no_replay_detail_to_point_to() {
        let counts = BTreeMap::from([("build-script-always-rerun", 3)]);
        assert!(bypass_hints(&counts, NAMES, |_| false).is_empty());
    }

    #[test]
    fn displayed_arguments_keep_their_boundaries() {
        assert_eq!(shell_word("--features", false), "--features");
        assert_eq!(shell_word("+stable", false), "+stable");
        assert_eq!(shell_word("foo bar", false), "'foo bar'");
        assert_eq!(shell_word("", false), "''");
        assert_eq!(shell_word("it's", false), "'it'\\''s'");
    }

    /// Command Prompt keeps POSIX single quotes in the word, so the Windows
    /// form uses double quotes and leaves a path's backslashes alone.
    #[test]
    fn windows_arguments_use_double_quotes() {
        assert_eq!(
            shell_word(r"C:\build\Cargo.toml", true),
            r"C:\build\Cargo.toml"
        );
        assert_eq!(shell_word("foo bar", true), "\"foo bar\"");
        assert_eq!(shell_word("say \"hi\"", true), "\"say \\\"hi\\\"\"");
        assert_eq!(shell_word("", true), "\"\"");
    }

    #[test]
    fn last_build_names_the_msvc_variables_it_is_given() {
        let counts = BTreeMap::from([("cc-unsupported-environment", 2)]);
        let names = ["COMPILER_PATH", "CL", "_CL_"];
        let lines = bypass_hints(&counts, &names, |name| name == "_CL_");
        assert!(lines[1].ends_with("uncacheable: _CL_ (MSVC)"), "{lines:?}");
    }

    #[test]
    fn rejects_partial_records_instead_of_guessing() {
        let error = parse_records("missing a tab\n").unwrap_err();
        assert!(error.to_string().contains("line 1"));
    }

    #[test]
    fn reads_remediations_and_non_bypass_observations() {
        let records = parse_records(
            "unportable-native-link\tnative link is not reproducible: split-debuginfo=packed\tRemove the reported option.\n\
             @observation\tcc-compiler-override\tCC is already set, so C compiles are invisible.\n",
        )
        .unwrap();

        assert_eq!(records.total(), 1);
        assert!(
            records.bypasses["unportable-native-link"]
                .records
                .keys()
                .any(|(_, remediation)| remediation.as_deref()
                    == Some("Remove the reported option."))
        );
        assert!(records.observations["cc-compiler-override"].contains("invisible"));
    }

    #[test]
    fn one_kind_keeps_distinct_remediations_with_their_details() {
        let records = parse_records(
            "unportable-native-link\tnative link: split-debuginfo=packed\tRemove the option.\n\
             unportable-native-link\tthe linker could not be identified\tConfigure the linker.\n",
        )
        .unwrap();

        let group = &records.bypasses["unportable-native-link"];
        assert_eq!(group.records.len(), 2);
        assert!(group.records.contains_key(&(
            "native link: split-debuginfo=packed".into(),
            Some("Remove the option.".into())
        )));
        assert!(group.records.contains_key(&(
            "the linker could not be identified".into(),
            Some("Configure the linker.".into())
        )));
    }

    #[test]
    fn key_diff_names_changed_added_and_removed_inputs() {
        let digest = |text: &[u8]| mbx_cache_core::CacheDigest::blake3(text);
        let previous = BTreeMap::from([
            ("same".into(), digest(b"same")),
            ("changed".into(), digest(b"old")),
            ("removed".into(), digest(b"removed")),
        ]);
        let current = BTreeMap::from([
            ("same".into(), digest(b"same")),
            ("changed".into(), digest(b"new")),
            ("added".into(), digest(b"added")),
        ]);

        assert_eq!(
            changed_keys(&previous, &current),
            ["added", "changed", "removed"]
        );
    }

    #[test]
    fn a_dependency_artifact_names_the_crate_that_produced_it() {
        assert_eq!(
            dependency_name("${target}/debug/deps/libmanifest_dir-0b9adf9c9981063a.rmeta"),
            Some("manifest_dir".into())
        );
        assert_eq!(
            dependency_name("${target}/debug/deps/serde_derive-4c0f.so"),
            Some("serde_derive".into())
        );
        // Cargo spells crate `libc` as `liblibc-<hash>.rlib`. Stripping the
        // prefix more than once would name a crate that does not exist.
        assert_eq!(
            dependency_name("${target}/debug/deps/liblibc-9f2a.rlib"),
            Some("libc".into())
        );
        assert_eq!(
            dependency_name("${target}/debug/deps/liblibloading-9f2a.rmeta"),
            Some("libloading".into())
        );
        // Source files are not artifacts, and neither is a name with nothing
        // that looks like Cargo's metadata hash on the end.
        assert_eq!(dependency_name("${workspace}/src/lib.rs"), None);
        assert_eq!(dependency_name("${workspace}/data-file.rmeta"), None);
    }

    #[test]
    fn changed_inputs_are_only_blamed_on_dependencies_when_all_of_them_are() {
        let artifacts = [
            "${target}/debug/deps/libone-00ff.rmeta".to_string(),
            "${target}/debug/deps/libtwo-a1b2.rlib".to_string(),
        ];
        assert_eq!(dependencies_behind(&artifacts), ["one", "two"]);

        let mixed = [
            "${target}/debug/deps/libone-00ff.rmeta".to_string(),
            "${workspace}/src/lib.rs".to_string(),
        ];
        assert!(dependencies_behind(&mixed).is_empty());
    }

    fn diagnostic(
        action: &[u8],
        components: &[(&str, &[u8])],
        inputs: &[(&str, &[u8])],
    ) -> ActionDiagnostic {
        ActionDiagnostic {
            action: mbx_cache_core::CacheDigest::blake3(action),
            components: components
                .iter()
                .map(|(name, value)| ((*name).into(), mbx_cache_core::CacheDigest::blake3(value)))
                .collect(),
            inputs: inputs
                .iter()
                .map(|(path, value)| ((*path).into(), mbx_cache_core::CacheDigest::blake3(value)))
                .collect(),
        }
    }

    #[test]
    fn a_key_detail_change_is_not_reported_under_the_input_heading() {
        let previous = diagnostic(b"before", &[("environment OUT_DIR", b"old")], &[]);
        let current = diagnostic(b"after", &[("environment OUT_DIR", b"new")], &[]);

        assert_eq!(
            diff_lines(&previous, &current),
            [
                "  key details changed since the last recording:",
                "    - environment OUT_DIR",
            ]
        );
    }

    #[test]
    fn each_heading_appears_only_when_something_under_it_changed() {
        let previous = diagnostic(
            b"before",
            &[("argument --edition", b"same")],
            &[("x.rs", b"o")],
        );
        let current = diagnostic(
            b"after",
            &[("argument --edition", b"same")],
            &[("x.rs", b"n")],
        );

        let lines = diff_lines(&previous, &current);
        assert!(
            !lines.iter().any(|line| line.contains("key details")),
            "{lines:?}"
        );
        assert_eq!(
            lines.first().unwrap(),
            "  inputs changed since the last recording:"
        );
    }

    #[test]
    fn a_key_that_changed_for_no_recorded_reason_says_so() {
        // Rather than printing a heading with nothing under it, which reads as
        // though the miss had been explained.
        let previous = diagnostic(b"before", &[], &[]);
        let current = diagnostic(b"after", &[], &[]);

        assert_eq!(
            diff_lines(&previous, &current),
            ["  the action key changed, but the recorded details do not say which part did"]
        );
    }

    #[test]
    fn names_read_as_a_sentence() {
        assert_eq!(join_names(&["one".into()]), "one");
        assert_eq!(join_names(&["one".into(), "two".into()]), "one and two");
        assert_eq!(
            join_names(&["one".into(), "two".into(), "three".into()]),
            "one, two and three"
        );
    }

    #[test]
    fn selects_deepest_containing_workspace_then_newest_session() {
        // The enclosing project built last, but the nested checkout's own
        // newest build is the one that ran here.
        let sessions = [
            recorded("/x/bifrost", None, "outer-old"),
            recorded("/x/bifrost/.mj/lane", None, "lane"),
            recorded("/x/bifrost/.mj/lane", None, "lane-new"),
            recorded("/x/bifrost", None, "outer-new"),
        ];
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/x/bifrost/.mj/lane/crate")),
            Some(2)
        );
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/x/bifrost/crates/core")),
            Some(3)
        );
    }

    #[test]
    fn selects_outer_workspace_when_lane_is_unrecorded() {
        let sessions = [recorded("/x/bifrost", None, "outer")];
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/x/bifrost/.mj/lane")),
            Some(0)
        );
    }

    #[test]
    fn selects_workspace_for_member_and_rejects_sibling_prefix() {
        let sessions = [recorded("/x/bifrost", None, "outer")];
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/x/bifrost/member")),
            Some(0)
        );
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/x/bifrost2")),
            None
        );
        assert_eq!(
            select_recorded_session(&sessions, Path::new("/elsewhere")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_recorded_through_a_symlink_still_contains_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let inner = real.join("lanes/inner");
        std::fs::create_dir_all(&inner).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let sessions = [
            recorded(real.to_str().unwrap(), None, "outer"),
            recorded(link.join("lanes/inner").to_str().unwrap(), None, "lane"),
        ];
        assert_eq!(select_recorded_session(&sessions, &inner), Some(1));
    }

    fn recorded(workspace: &str, identity: Option<&str>, action: &str) -> RecordedSession {
        let diagnostic = ActionDiagnostic {
            action: mbx_cache_core::CacheDigest::blake3(action.as_bytes()),
            components: BTreeMap::from([(
                "compilation unit".into(),
                mbx_cache_core::CacheDigest::blake3(b"unit"),
            )]),
            inputs: BTreeMap::new(),
        };
        RecordedSession {
            id: action.into(),
            workspace: workspace.into(),
            identity: identity.map(str::to_string),
            command: vec!["build".into()],
            events: vec![SessionEvent::Action {
                v: 1,
                ts_ms: 0,
                outcome: ActionOutcome::Unconsulted,
                crate_name: Some("build_script_build".into()),
                duration_ns: 0,
                detail: Default::default(),
                diagnostic: Some(diagnostic),
                metadata: Default::default(),
                incremental: None,
            }],
        }
    }

    #[test]
    fn checkout_hint_names_the_setting_for_a_path_difference() {
        let digest = |value: &str| mbx_cache_core::CacheDigest::blake3(value.as_bytes());
        let diagnostic = |components: &[(&str, &str)], inputs: &[(&str, &str)]| ActionDiagnostic {
            action: digest("action"),
            components: components
                .iter()
                .map(|(name, value)| (name.to_string(), digest(value)))
                .collect(),
            inputs: inputs
                .iter()
                .map(|(name, value)| (name.to_string(), digest(value)))
                .collect(),
        };
        let hint = |a: &ActionDiagnostic, b: &ActionDiagnostic| checkout_hint(a, b).join("\n");

        let a = diagnostic(&[("environment CARGO_MANIFEST_DIR", "/a")], &[]);
        let b = diagnostic(&[("environment CARGO_MANIFEST_DIR", "/b")], &[]);
        assert!(hint(&a, &b).contains("MBX_SHARE_WORKSPACE_ROOT=1"));

        let a = diagnostic(&[("environment OUT_DIR", "/a")], &[]);
        let b = diagnostic(&[("environment OUT_DIR", "/b")], &[]);
        assert!(hint(&a, &b).contains("MBX_SHARE_OUT_DIR"));

        let a = diagnostic(&[("environment FOO", "1")], &[]);
        let b = diagnostic(&[("environment FOO", "2")], &[]);
        let text = hint(&a, &b);
        assert!(text.contains("FOO differs"), "{text}");
        assert!(!text.contains("MBX_SHARE"), "{text}");

        let a = diagnostic(&[], &[("${target}/debug/deps/libdep-1.rmeta", "1")]);
        let b = diagnostic(&[], &[("${target}/debug/deps/libdep-1.rmeta", "2")]);
        assert!(hint(&a, &b).contains("workspace member"));

        let a = diagnostic(&[("argument --opt-level", "1")], &[]);
        let b = diagnostic(&[("argument --opt-level", "3")], &[]);
        assert!(hint(&a, &b).is_empty());
    }

    #[test]
    fn only_a_baseline_from_another_checkout_is_other_checkout() {
        let target = recorded("/b", Some("project"), "missed-here");
        let elsewhere = Baselines::collect(&[recorded("/a", Some("project"), "p")], &target);
        let here = Baselines::collect(&[recorded("/b", Some("project"), "p")], &target);
        let key = |b: &Baselines| {
            b.here
                .keys()
                .chain(b.elsewhere.keys())
                .next()
                .cloned()
                .unwrap()
        };
        assert!(elsewhere.is_other_checkout(&key(&elsewhere)));
        assert!(!here.is_other_checkout(&key(&here)));
    }

    #[test]
    fn a_truncated_baseline_session_is_reported_as_such() {
        // The reason a cross-checkout miss has nothing to compare against is
        // worth telling apart: a cold cache is a different problem from a
        // build whose history stopped being written partway through.
        let mut session = recorded("/a", Some("project"), "published");
        session
            .events
            .push(SessionEvent::Truncated { v: 1, ts_ms: 0 });
        let target = recorded("/b", Some("project"), "missed-here");

        assert!(Baselines::collect(&[session], &target).truncated);
        assert!(!Baselines::collect(&[recorded("/a", Some("project"), "p")], &target).truncated);
    }

    #[test]
    fn a_session_that_stopped_recording_is_detected() {
        let mut session = recorded("/a", None, "published");
        assert!(!is_truncated(&session));
        session
            .events
            .push(SessionEvent::Truncated { v: 1, ts_ms: 0 });
        assert!(is_truncated(&session));
    }

    #[test]
    fn another_checkout_of_the_same_project_is_a_baseline() {
        let target = recorded("/b", Some("project"), "missed-here");
        let baselines =
            Baselines::collect(&[recorded("/a", Some("project"), "published")], &target);

        assert_eq!(baselines.here.len(), 0);
        assert_eq!(baselines.elsewhere.len(), 1);
    }

    #[test]
    fn an_unrelated_project_is_never_a_baseline() {
        // Every package's build script is crate `build_script_build` compiled
        // from `${workspace}/build.rs`, so the unit alone cannot tell two
        // repositories apart; without the identity this pairs a miss with a
        // recording that has nothing to do with it.
        let target = recorded("/b", Some("project"), "missed-here");
        for other in [
            recorded("/elsewhere", Some("another project"), "unrelated"),
            recorded("/older", None, "recorded before identities were written"),
        ] {
            let baselines = Baselines::collect(&[other], &target);
            assert!(baselines.here.is_empty() && baselines.elsewhere.is_empty());
        }
    }

    #[test]
    fn a_session_without_an_identity_still_uses_its_own_workspace() {
        let target = recorded("/b", None, "missed-here");
        let baselines = Baselines::collect(&[recorded("/b", None, "published")], &target);

        assert_eq!(baselines.here.len(), 1);
    }

    #[test]
    fn a_baseline_from_another_checkout_is_used_when_this_one_has_none() {
        let diagnostic = |action: &str| ActionDiagnostic {
            action: mbx_cache_core::CacheDigest::blake3(action.as_bytes()),
            components: BTreeMap::from([(
                "compilation unit".into(),
                mbx_cache_core::CacheDigest::blake3(b"unit"),
            )]),
            inputs: BTreeMap::new(),
        };
        let elsewhere = diagnostic("published-in-another-worktree");
        let current = diagnostic("missed-here");
        let key = (
            "shared_name".to_string(),
            compilation_unit(&current).unwrap(),
        );
        let baselines = Baselines {
            here: RecordedKeys::new(),
            elsewhere: recorded_keys([(key, elsewhere)]),
            ..Default::default()
        };

        let matched = previous_recording(&baselines, "shared_name", Some(&current)).unwrap();
        assert_eq!(
            matched.action,
            mbx_cache_core::CacheDigest::blake3(b"published-in-another-worktree")
        );
    }

    #[test]
    fn this_workspace_outranks_another_checkout_as_a_baseline() {
        let diagnostic = |action: &str| ActionDiagnostic {
            action: mbx_cache_core::CacheDigest::blake3(action.as_bytes()),
            components: BTreeMap::from([(
                "compilation unit".into(),
                mbx_cache_core::CacheDigest::blake3(b"unit"),
            )]),
            inputs: BTreeMap::new(),
        };
        let current = diagnostic("missed-here");
        let key = (
            "shared_name".to_string(),
            compilation_unit(&current).unwrap(),
        );
        let baselines = Baselines {
            here: recorded_keys([(key.clone(), diagnostic("here"))]),
            elsewhere: recorded_keys([(key, diagnostic("elsewhere"))]),
            ..Default::default()
        };

        let matched = previous_recording(&baselines, "shared_name", Some(&current)).unwrap();
        assert_eq!(matched.action, mbx_cache_core::CacheDigest::blake3(b"here"));
    }

    #[test]
    fn matches_history_by_compilation_unit_not_only_crate_name() {
        let diagnostic = |unit: &str, action: &str| ActionDiagnostic {
            action: mbx_cache_core::CacheDigest::blake3(action.as_bytes()),
            components: BTreeMap::from([(
                "compilation unit".into(),
                mbx_cache_core::CacheDigest::blake3(unit.as_bytes()),
            )]),
            inputs: BTreeMap::new(),
        };
        let lib = diagnostic("lib-unit", "lib-hit");
        let test = diagnostic("test-unit", "test-hit");
        let current = diagnostic("lib-unit", "lib-miss");
        let baselines = Baselines {
            here: recorded_keys([
                (("shared_name".into(), compilation_unit(&lib).unwrap()), lib),
                (
                    ("shared_name".into(), compilation_unit(&test).unwrap()),
                    test,
                ),
            ]),
            elsewhere: RecordedKeys::new(),
            ..Default::default()
        };

        let matched = previous_recording(&baselines, "shared_name", Some(&current)).unwrap();
        assert_eq!(
            matched.action,
            mbx_cache_core::CacheDigest::blake3(b"lib-hit")
        );
    }

    fn unit_diagnostic(unit: &str, action: &str, components: &[(&str, &str)]) -> ActionDiagnostic {
        let digest = |value: &str| mbx_cache_core::CacheDigest::blake3(value.as_bytes());
        let mut recorded: BTreeMap<String, mbx_cache_core::CacheDigest> = components
            .iter()
            .map(|(name, value)| ((*name).to_string(), digest(value)))
            .collect();
        recorded.insert("compilation unit".into(), digest(unit));
        ActionDiagnostic {
            action: digest(action),
            components: recorded,
            inputs: BTreeMap::new(),
        }
    }

    fn action_event(
        outcome: ActionOutcome,
        crate_name: &str,
        diagnostic: ActionDiagnostic,
        skip_reason: Option<&str>,
    ) -> SessionEvent {
        SessionEvent::Action {
            v: 1,
            ts_ms: 0,
            outcome,
            crate_name: Some(crate_name.into()),
            duration_ns: 0,
            detail: Default::default(),
            diagnostic: Some(diagnostic),
            metadata: Box::new(mbx_cache_core::CompileMetadata {
                skip_reason: skip_reason.map(str::to_string),
                ..Default::default()
            }),
            incremental: None,
        }
    }

    fn build(
        id: &str,
        workspace: &str,
        identity: Option<&str>,
        events: Vec<SessionEvent>,
    ) -> RecordedSession {
        RecordedSession {
            id: id.into(),
            workspace: workspace.into(),
            identity: identity.map(str::to_string),
            command: vec!["build".into(), id.into()],
            events,
        }
    }

    #[test]
    fn compilations_without_a_lookup_are_explained_when_an_earlier_recording_exists() {
        let earlier = build(
            "1",
            "/work",
            Some("project"),
            vec![
                action_event(
                    ActionOutcome::Hit,
                    "featured",
                    unit_diagnostic("featured", "a", &[("argument --cfg", "x")]),
                    None,
                ),
                action_event(
                    ActionOutcome::Hit,
                    "private",
                    unit_diagnostic("private", "b", &[]),
                    None,
                ),
            ],
        );
        let target = build(
            "2",
            "/work",
            Some("project"),
            vec![
                // A new feature set: no prediction, so no lookup.
                action_event(
                    ActionOutcome::Unconsulted,
                    "featured",
                    unit_diagnostic("featured", "c", &[("argument --cfg", "y")]),
                    Some("no-prediction"),
                ),
                // Private incremental state is mbx analyze's to explain.
                action_event(
                    ActionOutcome::Unconsulted,
                    "private",
                    unit_diagnostic("private", "d", &[]),
                    Some("hot-reuse"),
                ),
                // A first build has nothing to compare with.
                action_event(
                    ActionOutcome::Unconsulted,
                    "fresh",
                    unit_diagnostic("fresh", "e", &[]),
                    Some("no-prediction"),
                ),
            ],
        );
        let baselines = Baselines::collect(&[earlier], &target);

        let explained = explained_compilations(&target, &baselines);
        assert_eq!(explained.len(), 1);
        assert_eq!(explained[0].crate_name, "featured");
        assert!(!explained[0].looked_up);
        assert_eq!(explained[0].source.unwrap().id, "1");
        assert_eq!(unmatched_compilations(&target, &baselines), 1);

        let previous = previous_recording(&baselines, "featured", explained[0].diagnostic).unwrap();
        assert_eq!(
            diff_lines(previous, explained[0].diagnostic.unwrap()),
            [
                "  key details changed since the last recording:",
                "    - argument --cfg (a Cargo feature or a --cfg flag)",
            ]
        );
    }

    #[test]
    fn builds_named_with_against_count_whatever_project_recorded_them() {
        let other = build(
            "1",
            "/home/runner/work/repo/repo",
            Some("main-branch-lockfile"),
            vec![action_event(
                ActionOutcome::Hit,
                "engine",
                unit_diagnostic("engine", "a", &[]),
                None,
            )],
        );
        let target = build(
            "2",
            "/home/me/repo",
            Some("changed-lockfile"),
            vec![action_event(
                ActionOutcome::Miss,
                "engine",
                unit_diagnostic("engine", "b", &[]),
                None,
            )],
        );

        // Another checkout with another lockfile is not offered on its own.
        let implicit = Baselines::collect(std::slice::from_ref(&other), &target);
        assert!(
            explained_compilations(&target, &implicit)[0]
                .source
                .is_none()
        );

        // Named explicitly, it is the baseline, and it is another checkout.
        let explicit = Baselines::explicit(&[other], &target);
        let explained = explained_compilations(&target, &explicit);
        let source = explained[0].source.unwrap();
        assert_eq!(source.id, "1");
        assert_eq!(
            source_line(source, &target),
            "1: cargo build 1\n  in /home/runner/work/repo/repo"
        );
        let key = (
            "engine".to_string(),
            compilation_unit(explained[0].diagnostic.unwrap()).unwrap(),
        );
        assert!(explicit.is_other_checkout(&key));
    }

    #[test]
    fn the_newest_named_build_is_the_baseline_for_a_unit() {
        let older = build(
            "1",
            "/work",
            None,
            vec![action_event(
                ActionOutcome::Hit,
                "engine",
                unit_diagnostic("engine", "old", &[]),
                None,
            )],
        );
        let newer = build(
            "2",
            "/work",
            None,
            vec![action_event(
                ActionOutcome::Hit,
                "engine",
                unit_diagnostic("engine", "new", &[]),
                None,
            )],
        );
        let target = build(
            "3",
            "/work",
            None,
            vec![action_event(
                ActionOutcome::Miss,
                "engine",
                unit_diagnostic("engine", "now", &[]),
                None,
            )],
        );

        let baselines = Baselines::explicit(&[older, newer], &target);
        let explained = explained_compilations(&target, &baselines);
        assert_eq!(explained[0].source.unwrap().id, "2");
    }

    #[test]
    fn a_change_only_to_cargos_unit_hash_says_where_that_hash_comes_from() {
        let previous = unit_diagnostic(
            "u",
            "a",
            &[
                ("argument --codegen extra-filename", "1"),
                ("argument --out-dir", "1"),
            ],
        );
        let current = unit_diagnostic(
            "u",
            "b",
            &[
                ("argument --codegen extra-filename", "2"),
                ("argument --out-dir", "2"),
            ],
        );
        let lines = diff_lines(&previous, &current);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with(
                "  only Cargo's hash for this unit changed (--out-dir and -C extra-filename);"
            ),
            "{lines:?}"
        );
    }

    #[test]
    fn cargo_hash_arguments_are_listed_as_a_consequence_not_a_cause() {
        let previous = unit_diagnostic(
            "u",
            "a",
            &[
                ("environment FOO", "1"),
                ("argument --codegen metadata", "1"),
                ("argument --extern", "1"),
            ],
        );
        let current = unit_diagnostic(
            "u",
            "b",
            &[
                ("environment FOO", "2"),
                ("argument --codegen metadata", "2"),
                ("argument --extern", "2"),
            ],
        );
        assert_eq!(
            diff_lines(&previous, &current),
            [
                "  key details changed since the last recording:",
                "    - environment FOO",
                "  Cargo's hash for this unit moved as a result: --extern and -C metadata",
            ]
        );
    }

    #[test]
    fn recorded_control_characters_are_escaped_before_they_are_printed() {
        let hostile = "a\u{1b}[2J\nb\u{9b}c";
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("copied.jsonl");
        let start = SessionEvent::SessionStarted {
            v: 1,
            ts_ms: 0,
            session: hostile.into(),
            pid: 1,
            mbx_version: String::new(),
            workspace_root: hostile.into(),
            command: vec![hostile.into()],
            identity: None,
        };
        let mut miss = action_event(
            ActionOutcome::Miss,
            hostile,
            unit_diagnostic("unit", "action", &[(hostile, "value")]),
            None,
        );
        if let SessionEvent::Action {
            diagnostic: Some(diagnostic),
            ..
        } = &mut miss
        {
            let digest = diagnostic.action.clone();
            diagnostic.inputs.insert(hostile.into(), digest);
        }
        if let SessionEvent::Action { metadata, .. } = &mut miss {
            metadata.private_dependencies = vec![hostile.into()];
            metadata.incremental_state = Some(mbx_cache_core::IncrementalState {
                source: hostile.into(),
                reason: None,
            });
        }
        let mut timing = mbx_cache_core::WrapperTiming::default();
        timing.adapter = hostile.into();
        timing.unit = Some(hostile.into());
        timing.unit_id = Some("unit".into());
        timing.duration_ns = 1_000_000;
        let timing = SessionEvent::WrapperTiming {
            v: 1,
            ts_ms: 0,
            timing,
        };
        let bypass = action_event(
            ActionOutcome::Bypass {
                reason: hostile.into(),
            },
            hostile,
            unit_diagnostic("unit", "action", &[]),
            None,
        );
        let lines =
            [start, miss, bypass, timing].map(|event| serde_json::to_string(&event).unwrap());
        std::fs::write(&file, lines.join("\n")).unwrap();

        let session = read_session(&file).unwrap().unwrap();
        let escaped = r"a\u{1b}[2J\u{a}b\u{9b}c";
        assert_eq!(session.id, escaped);
        assert_eq!(session.command, [escaped]);
        assert_eq!(printable_path(&session.workspace), escaped);
        assert_eq!(session.workspace, Path::new(hostile));
        let SessionEvent::Action {
            crate_name,
            diagnostic: Some(diagnostic),
            ..
        } = &session.events[1]
        else {
            panic!("the miss was not read back");
        };
        assert_eq!(crate_name.as_deref(), Some(escaped));
        assert!(diagnostic.components.contains_key(escaped));
        assert!(diagnostic.inputs.contains_key(escaped));
        let SessionEvent::Action { outcome, .. } = &session.events[2] else {
            panic!("the bypass was not read back");
        };
        assert_eq!(outcome.label(), escaped);
        let SessionEvent::Action { metadata, .. } = &session.events[1] else {
            unreachable!("matched above");
        };
        assert_eq!(metadata.private_dependencies, [escaped]);
        assert_eq!(metadata.incremental_state.as_ref().unwrap().source, escaped);
        let SessionEvent::WrapperTiming { timing, .. } = &session.events[3] else {
            panic!("the timing was not read back");
        };
        assert_eq!(timing.adapter, escaped);
        assert_eq!(timing.unit.as_deref(), Some(escaped));
        // The whole report, whichever field a line comes from.
        let report = crate::analyze::Analysis::of(&session, &Baselines::default()).text();
        assert!(report.contains(escaped), "{report}");
        assert!(
            !report.contains(|character: char| character.is_control() && character != '\n'),
            "{report:?}"
        );
    }

    #[test]
    fn escaping_keeps_different_names_different() {
        let names = ["x\n.rs", r"x\n.rs", r"x\u{a}.rs", r"x\\u{a}.rs", "x\\\n.rs"];
        let printed: BTreeSet<_> = names.iter().map(|name| printable(name)).collect();
        assert_eq!(printed.len(), names.len(), "{printed:?}");
        assert_eq!(printable(r"C:\new\src.rs"), r"C:\new\src.rs");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_name_that_stands_in_for_an_id_is_escaped() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a\u{1b}[2Jb.jsonl");
        let start = SessionEvent::SessionStarted {
            v: 1,
            ts_ms: 0,
            session: String::new(),
            pid: 1,
            mbx_version: String::new(),
            workspace_root: "/work".into(),
            command: Vec::new(),
            identity: None,
        };
        std::fs::write(&file, serde_json::to_string(&start).unwrap()).unwrap();
        assert_eq!(read_session(&file).unwrap().unwrap().id, r"a\u{1b}[2Jb");
    }

    #[test]
    fn sessions_load_from_an_id_a_file_or_a_directory_in_build_order() {
        let store = tempfile::tempdir().unwrap();
        let sessions = store.path().join(crate::events::SESSIONS_DIR);
        std::fs::create_dir_all(&sessions).unwrap();
        let start = |workspace: &str| {
            format!(
                "{}\n",
                serde_json::to_string(&SessionEvent::SessionStarted {
                    v: 1,
                    ts_ms: 0,
                    session: String::new(),
                    pid: 1,
                    mbx_version: String::new(),
                    workspace_root: workspace.into(),
                    command: vec!["build".into()],
                    identity: None,
                })
                .unwrap()
            )
        };
        std::fs::write(sessions.join("200-1-b.jsonl"), start("/b")).unwrap();
        std::fs::write(sessions.join("100-1-a.jsonl"), start("/a")).unwrap();
        std::fs::write(sessions.join("100-1-a.lock"), "").unwrap();

        let by_id = load_sessions(store.path(), Path::new("200-1-b")).unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].workspace, Path::new("/b"));

        let by_file = load_sessions(store.path(), &sessions.join("100-1-a.jsonl")).unwrap();
        assert_eq!(by_file[0].id, "100-1-a");

        let by_directory = load_sessions(store.path(), &sessions).unwrap();
        let ids: Vec<_> = by_directory
            .iter()
            .map(|session| session.id.as_str())
            .collect();
        assert_eq!(ids, ["100-1-a", "200-1-b"]);

        assert!(load_sessions(store.path(), Path::new("300-1-c")).is_err());
        assert!(load_sessions(store.path(), &store.path().join("missing/dir")).is_err());
    }

    #[test]
    fn a_named_build_from_another_checkout_wins_when_it_is_newer() {
        let event = |action: &str| {
            action_event(
                ActionOutcome::Hit,
                "engine",
                unit_diagnostic("engine", action, &[]),
                None,
            )
        };
        let older_here = build("1", "/work", None, vec![event("old")]);
        let newer_elsewhere = build("2", "/runner/work", None, vec![event("new")]);
        let target = build(
            "3",
            "/work",
            None,
            vec![action_event(
                ActionOutcome::Miss,
                "engine",
                unit_diagnostic("engine", "now", &[]),
                None,
            )],
        );
        let key = (
            "engine".to_string(),
            compilation_unit(&unit_diagnostic("engine", "now", &[])).unwrap(),
        );

        // Named builds: the newest recording, whichever checkout made it.
        let explicit = Baselines::explicit(&[older_here, newer_elsewhere], &target);
        assert_eq!(explicit.source(&key).unwrap().id, "2");
        assert!(explicit.is_other_checkout(&key));

        // Implicit baselines still prefer this checkout's own recording.
        let older_here = build("1", "/work", Some("p"), vec![event("old")]);
        let newer_elsewhere = build("2", "/runner/work", Some("p"), vec![event("new")]);
        let target = build("3", "/work", Some("p"), Vec::new());
        let implicit = Baselines::collect(&[older_here, newer_elsewhere], &target);
        assert_eq!(implicit.source(&key).unwrap().id, "1");
        assert!(!implicit.is_other_checkout(&key));
    }

    #[test]
    fn only_a_missing_prediction_is_explained_as_a_changed_key() {
        let earlier = build(
            "1",
            "/work",
            Some("p"),
            vec![
                action_event(
                    ActionOutcome::Hit,
                    "eager",
                    unit_diagnostic("eager", "a", &[]),
                    None,
                ),
                action_event(
                    ActionOutcome::Hit,
                    "older",
                    unit_diagnostic("older", "b", &[]),
                    None,
                ),
            ],
        );
        let target = build(
            "2",
            "/work",
            Some("p"),
            vec![
                action_event(
                    ActionOutcome::Unconsulted,
                    "eager",
                    unit_diagnostic("eager", "c", &[]),
                    Some("eager"),
                ),
                // Recordings from before skip reasons were kept have none.
                action_event(
                    ActionOutcome::Unconsulted,
                    "older",
                    unit_diagnostic("older", "d", &[]),
                    None,
                ),
            ],
        );
        let baselines = Baselines::collect(&[earlier], &target);
        let names: Vec<_> = explained_compilations(&target, &baselines)
            .iter()
            .map(|compilation| compilation.crate_name)
            .collect();
        assert_eq!(names, ["older"]);
    }

    #[test]
    fn a_copied_session_keeps_the_id_it_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let write = |name: &str, session: &str| {
            let path = directory.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                format!(
                    "{}\n",
                    serde_json::to_string(&SessionEvent::SessionStarted {
                        v: 1,
                        ts_ms: 0,
                        session: session.into(),
                        pid: 1,
                        mbx_version: String::new(),
                        workspace_root: "/work".into(),
                        command: Vec::new(),
                        identity: None,
                    })
                    .unwrap()
                ),
            )
            .unwrap();
            path
        };
        let main = write("main/session.jsonl", "100-1-a");
        let pr = write("pr/session.jsonl", "200-1-b");

        let main = load_sessions(directory.path(), &main).unwrap();
        let pr = load_sessions(directory.path(), &pr).unwrap();
        assert_eq!(main[0].id, "100-1-a");
        assert_eq!(pr[0].id, "200-1-b");
    }

    #[test]
    fn a_native_search_path_is_a_change_of_its_own() {
        assert!(follows_unit_hash("argument --Ldependency"));
        assert!(!follows_unit_hash("argument --Lnative"));
        let previous = unit_diagnostic("u", "a", &[("argument --Lnative", "vendor/a")]);
        let current = unit_diagnostic("u", "b", &[("argument --Lnative", "vendor/b")]);
        assert_eq!(
            diff_lines(&previous, &current),
            [
                "  key details changed since the last recording:",
                "    - argument --Lnative",
            ]
        );
    }
}
