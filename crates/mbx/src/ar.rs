//! Native archive timestamp determinism.
//!
//! Apple's `ar` and `ranlib` stamp the current time into an archive's symbol
//! table and member headers. Re-running them over unchanged objects therefore
//! produces different bytes for the same content, and a build script that
//! hands Cargo such an archive hands mbx a changed input: the archive's digest
//! moves, so every action downstream of it misses even though nothing was
//! recompiled. CMake-based native dependencies hit this routinely because they
//! invoke `/usr/bin/ar` directly rather than going through the `cc` crate,
//! which already sets `ZERO_AR_DATE` for the implementations it knows about.
//!
//! `ZERO_AR_DATE=1` makes those tools write zeros instead, which is the
//! toolchain's own supported way to ask for a reproducible archive. mbx sets it
//! for the build scripts it runs, subject to [`ArDeterminism`].
//!
//! This only normalizes the timestamp fields. An archive whose *member
//! payloads* differ between builds is a different problem with a different
//! cause, and nothing here addresses it -- see the `archive-stability`
//! benchmark for telling the two apart.

use std::ffi::OsStr;

/// The environment variable Apple's archive tools read.
pub(crate) const ZERO_AR_DATE: &str = "ZERO_AR_DATE";

/// Cargo sets this for every build script it runs.
pub(crate) const PROFILE: &str = "PROFILE";

/// When mbx normalizes native archive timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ArDeterminism {
    /// Normalize for every profile except `release`.
    ///
    /// The cache misses this prevents are worst in the edit-build loop, where
    /// fresh targets are common and a moved archive digest costs a wave of
    /// downstream recompilation. A release build is also the one whose exact
    /// output bytes someone may be signing, publishing, or comparing against a
    /// previous artifact, so the default leaves those exactly as the host
    /// toolchain produced them rather than quietly changing them.
    #[default]
    Auto,
    /// Normalize for every profile, including `release`.
    Always,
    /// Never normalize; leave the toolchain's own behavior alone.
    Off,
}

impl ArDeterminism {
    /// Parse a configured value, falling back to the default when unrecognized.
    ///
    /// Configuration already constrains this to the documented choices; an
    /// unknown value here means some other caller, and the default is the safe
    /// reading of one.
    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "always" => Self::Always,
            "off" => Self::Off,
            _ => Self::Auto,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        }
    }
}

/// Whether mbx should set `ZERO_AR_DATE` for a build script.
///
/// `profile` is Cargo's `PROFILE` for the build script, and `already_set` is
/// whether the environment already carries `ZERO_AR_DATE`. An explicit setting
/// from the user wins outright: they have said what they want the archive tools
/// to do, and mbx overriding that would make their own configuration
/// unpredictable.
pub(crate) fn normalizes(mode: ArDeterminism, profile: Option<&str>, already_set: bool) -> bool {
    if already_set {
        return false;
    }
    match mode {
        ArDeterminism::Off => false,
        ArDeterminism::Always => true,
        ArDeterminism::Auto => profile != Some("release"),
    }
}

/// The `ZERO_AR_DATE` a build script will actually see.
///
/// This is what belongs in a build script's cache key, not whether mbx chose
/// to set it. A cached result carries whatever archives the run that produced
/// it happened to make, so a key that ignores the policy hands back timestamped
/// archives after the policy is turned on -- and normalized ones after it is
/// turned off -- until the store is cleared. Keying on the value the script
/// sees makes each policy its own entry, so changing the setting takes effect
/// on the next build rather than whenever the cache next misses for some other
/// reason. An inherited value is reported as-is because that is what the script
/// will read, whether or not mbx was the one to put it there.
pub(crate) fn effective_zero_ar_date(
    mode: ArDeterminism,
    profile: Option<&str>,
    inherited: Option<&OsStr>,
) -> Option<String> {
    match inherited {
        Some(value) => Some(key_for(value)),
        None => normalizes(mode, profile, false).then(|| key_for(OsStr::new("1"))),
    }
}

/// Spell one `ZERO_AR_DATE` value for a cache key.
///
/// Taken as an `OsStr` and tagged rather than passed through as a `String`,
/// because the decision to leave an inherited value alone is made with
/// `var_os`: a value that is not UTF-8 still reaches the build script, so
/// reading it back with `var` and dropping it would key that build as though
/// mbx had supplied its own "1", and the two would share an entry while their
/// archives disagree. The tags keep a byte spelling from colliding with the
/// text that happens to look like it.
fn key_for(value: &OsStr) -> String {
    use std::fmt::Write as _;

    match value.to_str() {
        Some(text) => format!("text:{text}"),
        None => {
            let mut key = String::from("bytes:");
            for byte in value.as_encoded_bytes() {
                let _ = write!(key, "{byte:02x}");
            }
            key
        }
    }
}

/// The file beside a build script's `OUT_DIR` that says what its archives'
/// member dates are, for [`crate::target_seed`] to read.
pub(crate) const DATE_RECORD: &str = ".mbx-archive-dates";

/// Prefix for temporary copies written beside an archive by
/// [`rewrite_member_dates`], so [`archives_in`] recognizes and sweeps any left
/// behind by an interrupted rewrite.
const TEMP_PREFIX: &str = ".mbx-ar-";

/// Where the table of long member names lies in an archive held in memory, if
/// it is one and has such a table.
pub(crate) fn long_names(bytes: &[u8]) -> Option<std::ops::Range<usize>> {
    const HEADER: usize = 60;
    let mut offset = 8usize;
    if !bytes.starts_with(b"!<arch>\n") {
        return None;
    }
    // Only symbol tables come before it.
    loop {
        let header = bytes.get(offset..offset.checked_add(HEADER)?)?;
        let size: usize = std::str::from_utf8(&header[48..58])
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let start = offset + HEADER;
        let end = start.checked_add(size)?;
        match header[..16].trim_ascii_end() {
            b"//" => return (end <= bytes.len()).then_some(start..end),
            b"/" | b"/SYM64/" => offset = end.checked_add(size & 1)?,
            _ => return None,
        }
    }
}

const ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const HEADER_LENGTH: u64 = 60;
const DATE_OFFSET: u64 = 16;
const DATE_LENGTH: usize = 12;
/// What `lib /Brepro` writes in every member's date field.
const BREPRO_DATE: &[u8; DATE_LENGTH] = b"-1          ";

/// The `CARGO_CFG_TARGET_ENV` of an MSVC target, whose `lib.exe` ignores
/// `ZERO_AR_DATE`.
pub(crate) fn is_msvc_target(target_env: Option<&str>) -> bool {
    target_env == Some("msvc")
}

/// Whether mbx rewrites the member dates of a build script's archives.
///
/// The same policy as `ZERO_AR_DATE` ([`normalizes`]), for the targets whose
/// archiver does not read that variable.
pub(crate) fn rewrites_dates(
    mode: ArDeterminism,
    profile: Option<&str>,
    zero_ar_date_set: bool,
    target_env: Option<&str>,
) -> bool {
    is_msvc_target(target_env) && normalizes(mode, profile, zero_ar_date_set)
}

/// The archives below `directory`: regular files that begin with the `ar`
/// magic. A thin archive has another magic and is left alone.
pub(crate) fn archives_in(directory: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    use std::io::Read;

    let mut pending = vec![directory.to_path_buf()];
    let mut found = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                if entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(TEMP_PREFIX.as_bytes())
                {
                    let _ = std::fs::remove_file(entry.path());
                    continue;
                }
                let mut magic = [0; 8];
                let mut file = std::fs::File::open(entry.path())?;
                if file.read_exact(&mut magic).is_ok() && &magic == ARCHIVE_MAGIC {
                    found.push(entry.path());
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The offsets of every member header's date field, reading only the headers.
fn date_offsets(file: &mut std::fs::File) -> std::io::Result<Vec<(u64, bool)>> {
    use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};

    let length = file.metadata()?.len();
    let invalid = |what: &str| Error::new(ErrorKind::InvalidData, format!("archive {what}"));
    let mut position = ARCHIVE_MAGIC.len() as u64;
    let mut offsets = Vec::new();
    while position < length {
        if position + HEADER_LENGTH > length {
            return Err(invalid("ends inside a member header"));
        }
        file.seek(SeekFrom::Start(position))?;
        let mut header = [0; HEADER_LENGTH as usize];
        file.read_exact(&mut header)?;
        if &header[58..60] != b"`\n" {
            return Err(invalid("has a malformed member header"));
        }
        let size: u64 = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|size| size.trim().parse().ok())
            .ok_or_else(|| invalid("has an unreadable member size"))?;
        let date = &header[DATE_OFFSET as usize..DATE_OFFSET as usize + DATE_LENGTH];
        offsets.push((position + DATE_OFFSET, date == BREPRO_DATE));
        position = position
            .checked_add(HEADER_LENGTH + size + (size & 1))
            .ok_or_else(|| invalid("has an oversized member"))?;
    }
    Ok(offsets)
}

/// Whether every member of the archive at `path` carries the date
/// `lib /Brepro` writes.
pub(crate) fn dates_are_reproducible(path: &std::path::Path) -> std::io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    Ok(date_offsets(&mut file)?.iter().all(|(_, done)| *done))
}

/// Write `lib /Brepro`'s date into every member of the archive at `path`.
/// Returns whether anything changed.
///
/// The file is replaced through a copy and a rename, never written in place:
/// it may be a hard link to a file in the store, whose bytes must stay as
/// they were published.
pub(crate) fn rewrite_member_dates(path: &std::path::Path) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom, Write};

    let mut file = std::fs::File::open(path)?;
    let pending: Vec<u64> = date_offsets(&mut file)?
        .into_iter()
        .filter_map(|(offset, done)| (!done).then_some(offset))
        .collect();
    drop(file);
    if pending.is_empty() {
        return Ok(false);
    }
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("archive has no parent directory"))?;
    let temporary = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(directory)?
        .into_temp_path();
    // `copy` keeps the permissions of the original.
    std::fs::copy(path, &temporary)?;
    let mut copy = std::fs::OpenOptions::new().write(true).open(&temporary)?;
    for offset in pending {
        copy.seek(SeekFrom::Start(offset))?;
        copy.write_all(BREPRO_DATE)?;
    }
    copy.sync_all()?;
    drop(copy);
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(true)
}

/// Rewrite every archive below `out_dir`; the paths of the archives found,
/// relative to it.
pub(crate) fn rewrite_out_dir(out_dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for archive in archives_in(out_dir)? {
        rewrite_member_dates(&archive)?;
        names.push(relative_name(out_dir, &archive));
    }
    Ok(names)
}

pub(crate) fn relative_name(root: &std::path::Path, path: &std::path::Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// What a build script's archives carry, as [`DATE_RECORD`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateState {
    /// Rewritten to the date `lib /Brepro` writes.
    Rewritten,
    /// Left as the archive tool made them.
    Kept,
    /// A script is running, or died after it started: whatever is in
    /// `OUT_DIR` may or may not have been rewritten. The archives named are
    /// the ones an earlier run rewrote, kept so that history survives a
    /// failed run. Never trusted for seeding.
    Pending,
}

/// The record file for a run whose `OUT_DIR` is `out_dir`.
pub(crate) fn record_path(out_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    Some(out_dir.parent()?.join(DATE_RECORD))
}

pub(crate) fn write_record(
    out_dir: &std::path::Path,
    state: DateState,
    archives: &[String],
) -> std::io::Result<()> {
    let path = record_path(out_dir)
        .ok_or_else(|| std::io::Error::other("OUT_DIR has no parent directory"))?;
    let mut text = String::from(match state {
        DateState::Rewritten => "rewritten\n",
        DateState::Kept => "kept\n",
        DateState::Pending => "pending\n",
    });
    for archive in archives {
        text.push_str(archive);
        text.push('\n');
    }
    let directory = path.parent().unwrap_or(out_dir);
    let temporary = tempfile::NamedTempFile::new_in(directory)?;
    std::fs::write(temporary.path(), text)?;
    temporary
        .persist(path)
        .map(|_| ())
        .map_err(|error| error.error)
}

/// Mark the record as pending before a script runs, keeping the names of
/// archives an earlier run rewrote.
pub(crate) fn mark_pending(out_dir: &std::path::Path) -> std::io::Result<()> {
    let archives = match read_record(out_dir) {
        Some((DateState::Rewritten | DateState::Pending, archives)) => archives,
        _ => Vec::new(),
    };
    write_record(out_dir, DateState::Pending, &archives)
}

pub(crate) fn remove_record(out_dir: &std::path::Path) {
    if let Some(path) = record_path(out_dir) {
        let _ = std::fs::remove_file(path);
    }
}

/// The record beside `out_dir`: its state and archive names, or `None` when
/// there is none or it is not one mbx wrote.
pub(crate) fn read_record(out_dir: &std::path::Path) -> Option<(DateState, Vec<String>)> {
    let text = std::fs::read_to_string(record_path(out_dir)?).ok()?;
    let mut lines = text.lines();
    let state = match lines.next()? {
        "rewritten" => DateState::Rewritten,
        "kept" => DateState::Kept,
        "pending" => DateState::Pending,
        _ => return None,
    };
    Some((state, lines.map(str::to_owned).collect()))
}

/// Whether an earlier run's rewritten archive is still in `out_dir`, which a
/// run that does not rewrite must not publish as though it had made it.
pub(crate) fn has_rewritten_archive(out_dir: &std::path::Path) -> bool {
    let Some((DateState::Rewritten | DateState::Pending, archives)) = read_record(out_dir) else {
        return false;
    };
    archives.iter().any(|name| {
        let path = out_dir.join(name);
        // Unreadable is treated as still there: the safe answer is not to publish.
        path.exists() && dates_are_reproducible(&path).unwrap_or(true)
    })
}

/// Whether the finished run at `out_dir` carries the dates `expected` says.
///
/// An `OUT_DIR` without archives carries none either way. Otherwise a record
/// must exist and agree, and a "rewritten" one is checked against every
/// archive, since a file may have been replaced since it was written.
pub(crate) fn run_carries(out_dir: &std::path::Path, expected: DateState) -> bool {
    let Ok(archives) = archives_in(out_dir) else {
        return false;
    };
    if archives.is_empty() {
        return true;
    }
    match read_record(out_dir) {
        Some((state, _)) if state == expected => {}
        _ => return false,
    }
    expected == DateState::Kept
        || archives
            .iter()
            .all(|archive| dates_are_reproducible(archive).unwrap_or(false))
}

/// Whether this host's archive tools stamp a timestamp mbx would normalize.
///
/// Answered by running the tools rather than by assuming from the platform:
/// which `ar` and `ranlib` are on `PATH` is a property of the installation, and
/// a toolchain that is already deterministic needs no help. Both archives are
/// built from the same bytes in the same directory and differ only in whether
/// `ZERO_AR_DATE` is set, so a difference between them is the timestamp and
/// nothing else. No delay is needed: the comparison is zeroed-versus-stamped,
/// not one clock reading against a later one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The tools stamp a timestamp, and `ZERO_AR_DATE` suppresses it.
    Stamps,
    /// The tools already produce identical bytes for identical input.
    Deterministic,
    /// The probe could not run; the reason is for a human, not for a decision.
    Unavailable(String),
}

pub(crate) fn probe() -> Probe {
    match probe_inner() {
        Ok(true) => Probe::Stamps,
        Ok(false) => Probe::Deterministic,
        Err(error) => Probe::Unavailable(error.to_string()),
    }
}

fn run_archive_tool(
    programs: [&OsStr; 2],
    arguments: &[&OsStr],
    directory: &std::path::Path,
    zero: bool,
) -> std::io::Result<()> {
    use std::io;
    use std::process::{Command, Stdio};

    for program in programs {
        let mut command = Command::new(program);
        command
            .args(arguments)
            .current_dir(directory)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if zero {
            command.env(ZERO_AR_DATE, "1");
        } else {
            command.env_remove(ZERO_AR_DATE);
        }
        let status = match command.status() {
            Ok(status) => status,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not run {}: {error}", program.to_string_lossy()),
                ));
            }
        };
        if status.success() {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "{} exited with {status}",
            program.to_string_lossy()
        )));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "neither {} nor {} was found",
            programs[0].to_string_lossy(),
            programs[1].to_string_lossy()
        ),
    ))
}

fn probe_inner() -> std::io::Result<bool> {
    let directory = tempfile::Builder::new().prefix("mbx-ar-probe-").tempdir()?;
    let member = directory.path().join("member");
    // Any file serves. `ranlib` warns that it is not an object and still
    // rewrites the header this probe is reading, so the archive stays valid
    // for the comparison without needing a compiler on the host.
    std::fs::write(&member, b"mbx archive probe")?;

    let mut digests = Vec::new();
    for (name, zero) in [("zeroed.a", true), ("stamped.a", false)] {
        let archive = directory.path().join(name);
        run_archive_tool(
            ["ar".as_ref(), "llvm-ar".as_ref()],
            &["rc".as_ref(), archive.as_os_str(), member.as_os_str()],
            directory.path(),
            zero,
        )?;
        run_archive_tool(
            ["ranlib".as_ref(), "llvm-ranlib".as_ref()],
            &[archive.as_os_str()],
            directory.path(),
            zero,
        )?;
        digests.push(std::fs::read(&archive)?);
    }
    Ok(digests[0] != digests[1])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn missing_archive_tool_uses_the_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-ar");
        let executable = std::env::current_exe().unwrap();
        run_archive_tool(
            [missing.as_os_str(), executable.as_os_str()],
            &["--list".as_ref()],
            directory.path(),
            false,
        )
        .expect("a missing primary executable should use the working fallback");
    }

    #[test]
    fn failing_archive_tool_is_not_hidden_by_a_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let missing = directory.path().join("missing-llvm-ar");
        let error = run_archive_tool(
            [executable.as_os_str(), missing.as_os_str()],
            &["--mbx-invalid-probe-option".as_ref()],
            directory.path(),
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("exited with"));
        assert!(
            error
                .to_string()
                .contains(executable.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn an_explicit_setting_from_the_user_is_never_overridden() {
        for mode in [
            ArDeterminism::Auto,
            ArDeterminism::Always,
            ArDeterminism::Off,
        ] {
            assert!(!normalizes(mode, Some("debug"), true));
            assert!(!normalizes(mode, Some("release"), true));
        }
    }

    #[test]
    fn auto_leaves_release_archives_as_the_toolchain_made_them() {
        assert!(!normalizes(ArDeterminism::Auto, Some("release"), false));
        assert!(normalizes(ArDeterminism::Auto, Some("debug"), false));
        assert!(normalizes(ArDeterminism::Auto, Some("bench"), false));
    }

    #[test]
    fn a_missing_profile_is_treated_as_a_non_release_build() {
        // Cargo always sets PROFILE, so this is a build script reached some
        // other way. Normalizing is the behavior that keeps the cache honest.
        assert!(normalizes(ArDeterminism::Auto, None, false));
    }

    #[test]
    fn always_and_off_ignore_the_profile() {
        assert!(normalizes(ArDeterminism::Always, Some("release"), false));
        assert!(normalizes(ArDeterminism::Always, Some("debug"), false));
        assert!(!normalizes(ArDeterminism::Off, Some("release"), false));
        assert!(!normalizes(ArDeterminism::Off, Some("debug"), false));
    }

    #[test]
    fn unrecognized_settings_parse_to_the_default() {
        assert_eq!(ArDeterminism::parse("always"), ArDeterminism::Always);
        assert_eq!(ArDeterminism::parse("off"), ArDeterminism::Off);
        assert_eq!(ArDeterminism::parse("auto"), ArDeterminism::Auto);
        assert_eq!(ArDeterminism::parse("nonsense"), ArDeterminism::Auto);
        assert_eq!(ArDeterminism::default(), ArDeterminism::Auto);
    }

    #[test]
    fn the_key_reflects_what_the_script_will_read() {
        // mbx supplies the value.
        assert_eq!(
            effective_zero_ar_date(ArDeterminism::Auto, Some("debug"), None).as_deref(),
            Some("text:1")
        );
        // Policy declines, so the script sees nothing.
        assert_eq!(
            effective_zero_ar_date(ArDeterminism::Auto, Some("release"), None),
            None
        );
        assert_eq!(
            effective_zero_ar_date(ArDeterminism::Off, Some("debug"), None),
            None
        );
        assert_eq!(
            effective_zero_ar_date(ArDeterminism::Always, Some("release"), None).as_deref(),
            Some("text:1")
        );
    }

    #[test]
    fn an_inherited_value_is_keyed_as_the_script_reads_it() {
        // Including the value, not merely the fact that one was set: two
        // developers with different settings must not share an entry.
        for mode in [
            ArDeterminism::Auto,
            ArDeterminism::Always,
            ArDeterminism::Off,
        ] {
            assert_eq!(
                effective_zero_ar_date(mode, Some("debug"), Some(OsStr::new("0"))).as_deref(),
                Some("text:0")
            );
            assert_eq!(
                effective_zero_ar_date(mode, Some("debug"), Some(OsStr::new("1"))).as_deref(),
                Some("text:1")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_utf8_is_keyed_rather_than_dropped() {
        use std::os::unix::ffi::OsStrExt as _;

        // `apply_ar_determinism` leaves this value alone, so the key has to
        // say so too. Keying it as absent would give this build the same entry
        // as one where mbx supplied its own "1", and restore the wrong
        // archives into it.
        let inherited = OsStr::from_bytes(&[0x31, 0xff]);
        let keyed = effective_zero_ar_date(ArDeterminism::Auto, Some("debug"), Some(inherited));
        assert!(keyed.is_some());
        assert_ne!(
            keyed,
            effective_zero_ar_date(ArDeterminism::Auto, Some("debug"), None)
        );
        assert_ne!(
            keyed,
            effective_zero_ar_date(ArDeterminism::Auto, Some("debug"), Some(OsStr::new("1")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_text_value_cannot_spell_a_byte_value() {
        use std::os::unix::ffi::OsStrExt as _;

        let bytes = effective_zero_ar_date(
            ArDeterminism::Off,
            Some("debug"),
            Some(OsStr::from_bytes(&[0xc3, 0x28])),
        );
        let text =
            effective_zero_ar_date(ArDeterminism::Off, Some("debug"), Some(OsStr::new("c328")));
        assert!(bytes.is_some() && text.is_some());
        assert_ne!(bytes, text);
    }

    #[test]
    fn turning_the_policy_on_or_off_changes_the_key() {
        let on = effective_zero_ar_date(ArDeterminism::Auto, Some("debug"), None);
        let off = effective_zero_ar_date(ArDeterminism::Off, Some("debug"), None);
        assert_ne!(on, off);
    }

    #[test]
    fn every_mode_round_trips_through_its_configured_spelling() {
        for mode in [
            ArDeterminism::Auto,
            ArDeterminism::Always,
            ArDeterminism::Off,
        ] {
            assert_eq!(ArDeterminism::parse(mode.as_str()), mode);
        }
    }

    /// An archive with one member per `(date, payload)`, as `lib.exe` writes it.
    pub(crate) fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = ARCHIVE_MAGIC.to_vec();
        for (index, (date, payload)) in members.iter().enumerate() {
            bytes.extend(format!("{:<16}", format!("m{index}.obj/")).bytes());
            bytes.extend(format!("{date:<12}").bytes());
            bytes.extend(b"            0       ");
            bytes.extend(format!("{:<10}", payload.len()).bytes());
            bytes.extend(b"`\n");
            bytes.extend(*payload);
            if payload.len() % 2 == 1 {
                bytes.push(b'\n');
            }
        }
        bytes
    }

    #[test]
    fn member_dates_become_the_date_lib_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.lib");
        // An odd-sized member makes the next header start after padding.
        std::fs::write(
            &path,
            archive(&[("1700000000", b"abc"), ("1700000001", b"defg"), ("-1", b"")]),
        )
        .unwrap();
        assert!(!dates_are_reproducible(&path).unwrap());
        assert!(rewrite_member_dates(&path).unwrap());
        assert!(dates_are_reproducible(&path).unwrap());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            archive(&[("-1", b"abc"), ("-1", b"defg"), ("-1", b"")])
        );
        assert!(!rewrite_member_dates(&path).unwrap(), "nothing left to do");
    }

    #[test]
    fn a_rewrite_leaves_a_hard_link_to_the_original_alone() {
        let directory = tempfile::tempdir().unwrap();
        let stored = directory.path().join("stored");
        let linked = directory.path().join("linked.lib");
        let original = archive(&[("1700000000", b"payload")]);
        std::fs::write(&stored, &original).unwrap();
        std::fs::hard_link(&stored, &linked).unwrap();
        assert!(rewrite_member_dates(&linked).unwrap());
        assert_eq!(std::fs::read(&stored).unwrap(), original);
        assert!(dates_are_reproducible(&linked).unwrap());
        let leftovers = std::fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(leftovers, 2, "no temporary file is left behind");
    }

    #[test]
    fn a_damaged_archive_is_an_error_and_stays_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a.lib");
        let mut bytes = archive(&[("1700000000", b"abcd")]);
        bytes.truncate(bytes.len() - 2);
        // The member claims more bytes than the file has, which is fine to
        // read headers past, but a cut header is not.
        bytes.truncate(8 + 30);
        std::fs::write(&path, &bytes).unwrap();
        assert!(rewrite_member_dates(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mut bad = archive(&[("1700000000", b"abcd")]);
        bad[8 + 58] = b'x';
        std::fs::write(&path, &bad).unwrap();
        assert!(rewrite_member_dates(&path).is_err());
    }

    #[test]
    fn only_archives_are_found_and_thin_ones_are_not() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("sub")).unwrap();
        std::fs::write(directory.path().join("sub/a.lib"), archive(&[("1", b"x")])).unwrap();
        std::fs::write(directory.path().join("thin.lib"), b"!<thin>\nrest").unwrap();
        std::fs::write(directory.path().join("tiny"), b"x").unwrap();
        std::fs::write(directory.path().join("bindings.rs"), b"fn main() {}").unwrap();
        let found = rewrite_out_dir(directory.path()).unwrap();
        assert_eq!(found, ["sub/a.lib"]);
    }

    #[test]
    fn leftover_rewrite_temp_files_are_ignored_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let sub = directory.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let real = sub.join("a.lib");
        let leftover_top = directory.path().join(format!("{TEMP_PREFIX}deadbeef"));
        let leftover_sub = sub.join(format!("{TEMP_PREFIX}123456"));
        let bytes = archive(&[("1700000000", b"x")]);
        std::fs::write(&real, &bytes).unwrap();
        std::fs::write(&leftover_top, &bytes).unwrap();
        std::fs::write(&leftover_sub, &bytes).unwrap();

        let found = archives_in(directory.path()).unwrap();
        assert_eq!(found, [real]);
        assert!(
            !leftover_top.exists(),
            "top-level leftover temp file should be swept"
        );
        assert!(
            !leftover_sub.exists(),
            "nested leftover temp file should be swept"
        );
    }

    #[test]
    fn only_msvc_targets_under_the_policy_are_rewritten() {
        use ArDeterminism::{Always, Auto, Off};
        let rewrites = |mode, profile, set, env| rewrites_dates(mode, profile, set, env);
        assert!(rewrites(Auto, Some("debug"), false, Some("msvc")));
        assert!(!rewrites(Auto, Some("release"), false, Some("msvc")));
        assert!(rewrites(Always, Some("release"), false, Some("msvc")));
        assert!(!rewrites(Off, Some("debug"), false, Some("msvc")));
        assert!(
            !rewrites(Auto, Some("debug"), true, Some("msvc")),
            "a ZERO_AR_DATE you set wins"
        );
        assert!(!rewrites(Auto, Some("debug"), false, Some("gnu")));
        assert!(!rewrites(Auto, Some("debug"), false, None));
    }

    #[test]
    fn a_run_that_did_not_rewrite_notices_an_earlier_rewritten_archive() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let path = out.join("a.lib");
        std::fs::write(&path, archive(&[("1700000000", b"x")])).unwrap();
        assert!(!has_rewritten_archive(&out), "no record, nothing to notice");
        let names = rewrite_out_dir(&out).unwrap();
        write_record(&out, DateState::Rewritten, &names).unwrap();
        assert!(has_rewritten_archive(&out));
        // The script ran again and `lib.exe` made a new, stamped archive.
        std::fs::write(&path, archive(&[("1700000009", b"x")])).unwrap();
        assert!(!has_rewritten_archive(&out));
    }

    #[test]
    fn a_record_is_trusted_only_when_it_agrees_with_the_archives() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        std::fs::create_dir(&out).unwrap();
        assert!(
            run_carries(&out, DateState::Rewritten),
            "no archives, nothing to carry"
        );
        let path = out.join("a.lib");
        std::fs::write(&path, archive(&[("1700000000", b"x")])).unwrap();
        assert!(
            !run_carries(&out, DateState::Kept),
            "an archive without a record"
        );
        write_record(&out, DateState::Kept, &[]).unwrap();
        assert!(run_carries(&out, DateState::Kept));
        assert!(!run_carries(&out, DateState::Rewritten));
        let names = rewrite_out_dir(&out).unwrap();
        write_record(&out, DateState::Rewritten, &names).unwrap();
        assert!(run_carries(&out, DateState::Rewritten));
        assert!(!run_carries(&out, DateState::Kept));
        // A record that says rewritten does not outlive a replaced archive.
        std::fs::write(&path, archive(&[("1700000000", b"x")])).unwrap();
        assert!(!run_carries(&out, DateState::Rewritten));
        // Nor does one with a state mbx does not know.
        std::fs::write(record_path(&out).unwrap(), "elsewhere\n").unwrap();
        assert_eq!(read_record(&out), None);
    }

    #[test]
    fn a_failed_run_keeps_what_an_earlier_run_rewrote() {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("a.lib"), archive(&[("1700000000", b"x")])).unwrap();
        let names = rewrite_out_dir(&out).unwrap();
        write_record(&out, DateState::Rewritten, &names).unwrap();
        // A script starts and dies, leaving the archive where it was.
        mark_pending(&out).unwrap();
        assert!(has_rewritten_archive(&out));
        assert!(
            !run_carries(&out, DateState::Rewritten),
            "pending is not trusted"
        );
        assert!(!run_carries(&out, DateState::Kept));
        mark_pending(&out).unwrap();
        assert!(
            has_rewritten_archive(&out),
            "a second failed run still knows"
        );
    }
}
