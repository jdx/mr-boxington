//! Read the parts of the compiler a build uses into memory at its start.
//!
//! A CI runner boots with almost none of the Rust toolchain in the page cache,
//! and the first compilations of a build then stall on the disk while they
//! page in the compiler driver, LLVM and the standard library's metadata. The
//! parts a build touches are much the same from one build to the next, so the
//! first build with a toolchain records them in a page map, and later builds
//! read exactly those byte ranges on a background thread from the moment the
//! build starts.
//!
//! Everything here is best effort: nothing fails, delays or warns about the
//! build. Decisions are logged at debug level only.
//!
//! The page map is a small JSON file under `<cache_dir>/compiler-pages`, named
//! for the toolchain's `librustc_driver-*.so` and its size. It travels in
//! caches, so it is read as untrusted input. Its format is shared with a
//! separate reader and must not change without bumping [`MAP_VERSION`].

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use mbx_cache_core::{
    CacheDigest, ManifestPutOutcome, RemoteActionManifest, RemoteCacheClient, RemoteCacheMode,
    TaskActionManifest,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The page map format this build reads and writes.
const MAP_VERSION: u32 = 1;
/// Directory under `cache_dir` holding page maps.
const MAP_DIR: &str = "compiler-pages";
/// Name of the request file in the session directory.
const REQUEST_FILE: &str = "compiler-sysroot";
/// Resident runs this many pages apart or closer become one range.
const MERGE_GAP_PAGES: u64 = 32;
/// The largest single read, and the most a stop request waits for.
const CHUNK_BYTES: usize = 1 << 20;
/// A page map larger than this is not read.
const MAX_MAP_BYTES: u64 = 4 << 20;
/// How often the warm thread looks for the shim's answer.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const MIB: u64 = 1 << 20;
/// A toolchain already this resident, in percent of its planned bytes, is not read.
const ALREADY_RESIDENT_PERCENT: u64 = 90;
/// A toolchain counts as cold below this share, in percent, of its scanned bytes.
const COLD_PERCENT: u64 = 25;
/// A build that paged in less of the toolchain than this did not really compile.
const RECORD_MIN_BYTES: u64 = 32 * MIB;
/// A map grows only when a build needed at least this much it did not plan.
const GROWTH_MIN_BYTES: u64 = 8 * MIB;
/// Reads smaller than this go unmentioned in the build summary.
const NOTE_MIN_BYTES: u64 = MIB;

/// The on-disk page map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PageMap {
    version: u32,
    driver: String,
    files: Vec<MapFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MapFile {
    /// Relative to the sysroot, with `/` separators.
    path: String,
    size: u64,
    /// `[offset, length]` in bytes, page-aligned, sorted and disjoint.
    ranges: Vec<(u64, u64)>,
}

/// One scanned toolchain file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolchainFile {
    /// Relative to the sysroot, with `/` separators.
    relative: String,
    path: PathBuf,
    size: u64,
}

/// The toolchain a build uses: its identity and the files worth reading.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Toolchain {
    /// File name of `lib/librustc_driver-*.so`.
    driver: String,
    driver_size: u64,
    files: Vec<ToolchainFile>,
}

impl Toolchain {
    fn map_name(&self) -> String {
        map_name(&self.driver, self.driver_size)
    }

    fn scanned_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

fn map_name(driver: &str, size: u64) -> String {
    format!("{driver}-{size}.json")
}

/// Which pages of each toolchain file are in memory, indexed like
/// [`Toolchain::files`]. An empty vector means unknown, read as none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Snapshot(Vec<Vec<bool>>);

impl Snapshot {
    fn take(toolchain: &Toolchain, residency: &impl Residency, page: u64) -> Self {
        Self(
            toolchain
                .files
                .iter()
                .map(|file| {
                    residency
                        .pages(&file.path, file.size, page)
                        .unwrap_or_default()
                })
                .collect(),
        )
    }

    fn resident(&self, file: usize, page: u64) -> bool {
        self.0
            .get(file)
            .and_then(|pages| pages.get(usize::try_from(page).ok()?))
            .copied()
            .unwrap_or(false)
    }

    fn resident_bytes(&self, toolchain: &Toolchain, page: u64) -> u64 {
        toolchain
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                (0..page_count(file.size, page))
                    .filter(|number| self.resident(index, *number))
                    .map(|number| page_bytes(number, file.size, page))
                    .sum::<u64>()
            })
            .sum()
    }
}

/// The residency query, a seam so the rest is testable without a page cache.
trait Residency {
    /// One entry per page of the file's first `size` bytes, or `None` when
    /// the file cannot be queried.
    fn pages(&self, path: &Path, size: u64, page: u64) -> Option<Vec<bool>>;
}

/// The planned ranges of one toolchain file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedFile {
    /// Index into [`Toolchain::files`].
    file: usize,
    ranges: Vec<(u64, u64)>,
}

fn page_count(size: u64, page: u64) -> u64 {
    size.div_ceil(page)
}

/// Bytes of the file inside page `number`; the last page may be partial.
fn page_bytes(number: u64, size: u64, page: u64) -> u64 {
    size.saturating_sub(number * page).min(page)
}

/// The ranges covering a file's resident pages, merging runs at most
/// [`MERGE_GAP_PAGES`] apart.
fn ranges_from_pages(pages: &[bool], page: u64, size: u64) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for (number, resident) in (0u64..).zip(pages) {
        if !resident || number * page >= size {
            continue;
        }
        match runs.last_mut() {
            Some((_, end)) if number - *end <= MERGE_GAP_PAGES => *end = number + 1,
            _ => runs.push((number, number + 1)),
        }
    }
    runs.into_iter()
        .map(|(start, end)| {
            let offset = start * page;
            (offset, (end * page).min(size) - offset)
        })
        .collect()
}

/// One entry per page of a `size`-byte file, set where `ranges` touch it.
fn pages_from_ranges(ranges: &[(u64, u64)], page: u64, size: u64) -> Vec<bool> {
    let count = usize::try_from(page_count(size, page)).unwrap_or(0);
    let mut pages = vec![false; count];
    for &(offset, length) in ranges {
        let end = offset.saturating_add(length).min(size);
        if offset >= end {
            continue;
        }
        for number in offset / page..end.div_ceil(page) {
            if let Some(entry) = usize::try_from(number)
                .ok()
                .and_then(|number| pages.get_mut(number))
            {
                *entry = true;
            }
        }
    }
    pages
}

/// Whether a map path is relative and made only of normal components.
fn valid_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// Parse a page map, or `None` for anything unreadable or of another version.
fn parse_map(bytes: &[u8]) -> Option<PageMap> {
    if u64::try_from(bytes.len()).ok()? > MAX_MAP_BYTES {
        return None;
    }
    let map: PageMap = serde_json::from_slice(bytes).ok()?;
    (map.version == MAP_VERSION).then_some(map)
}

fn read_map(path: &Path) -> Option<PageMap> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_MAP_BYTES + 1).read_to_end(&mut bytes).ok()?;
    parse_map(&bytes)
}

/// The map's ranges for files the toolchain has now, at the size it recorded.
///
/// Only scanned files qualify, so a map cannot name a file outside the
/// sysroot, a symlink, or anything the scan skipped. Ranges are clamped to
/// the file, then sorted and merged.
///
/// A map that leaves nothing to read is no map. Treated as one it would stop
/// the remote from being asked, count as already in memory, and let the
/// build grow it without the checks a first recording gets.
fn plan(map: &PageMap, toolchain: &Toolchain) -> Option<Vec<PlannedFile>> {
    if map.version != MAP_VERSION || map.driver != toolchain.driver {
        return None;
    }
    let index = toolchain
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| (file.relative.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    let mut planned: BTreeMap<usize, Vec<(u64, u64)>> = BTreeMap::new();
    for entry in &map.files {
        if !valid_relative(&entry.path) {
            continue;
        }
        let Some(&file) = index.get(entry.path.as_str()) else {
            continue;
        };
        if entry.size != toolchain.files[file].size {
            continue;
        }
        planned.entry(file).or_default().extend(&entry.ranges);
    }
    let planned = planned
        .into_iter()
        .filter_map(|(file, ranges)| {
            let ranges = union_ranges(&ranges, toolchain.files[file].size);
            (!ranges.is_empty()).then_some(PlannedFile { file, ranges })
        })
        .collect::<Vec<_>>();
    (!planned.is_empty()).then_some(planned)
}

/// `[offset, length]` ranges clamped to a `size`-byte file, sorted, with
/// overlapping and touching ranges merged.
fn union_ranges(ranges: &[(u64, u64)], size: u64) -> Vec<(u64, u64)> {
    let mut spans = ranges
        .iter()
        .map(|&(offset, length)| (offset, offset.saturating_add(length).min(size)))
        .filter(|(start, end)| start < end)
        .collect::<Vec<_>>();
    spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
        .into_iter()
        .map(|(start, end)| (start, end - start))
        .collect()
}

/// Planned bytes, and how many of them `snapshot` already has in memory.
fn planned_bytes(
    planned: &[PlannedFile],
    toolchain: &Toolchain,
    snapshot: &Snapshot,
    page: u64,
) -> (u64, u64) {
    let mut total = 0;
    let mut resident = 0;
    for entry in planned {
        let size = toolchain.files[entry.file].size;
        let pages = pages_from_ranges(&entry.ranges, page, size);
        for (number, _) in (0u64..).zip(&pages).filter(|(_, planned)| **planned) {
            let bytes = page_bytes(number, size, page);
            total += bytes;
            if snapshot.resident(entry.file, number) {
                resident += bytes;
            }
        }
    }
    (total, resident)
}

/// What to do with a map before the build needs the compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarmDecision {
    /// Enough of the planned bytes are in memory already.
    AlreadyResident,
    /// Reading the rest could push the build's own memory out.
    LowMemory,
    Read,
}

fn decide_warm(planned: u64, resident: u64, available: Option<u64>) -> WarmDecision {
    if planned == 0
        || resident.saturating_mul(100) >= planned.saturating_mul(ALREADY_RESIDENT_PERCENT)
    {
        return WarmDecision::AlreadyResident;
    }
    let missing = planned - resident;
    match available {
        Some(available) if available >= missing.saturating_mul(2) => WarmDecision::Read,
        _ => WarmDecision::LowMemory,
    }
}

/// Read order: the standard library's metadata is needed first, then the
/// driver, then the rest, with LLVM, needed only once code generation starts,
/// last.
fn read_rank(relative: &str, driver: &str) -> u8 {
    if relative.starts_with("lib/rustlib/") {
        0
    } else if relative.strip_prefix("lib/") == Some(driver) {
        1
    } else if relative.starts_with("lib/libLLVM") {
        3
    } else {
        2
    }
}

fn read_order(planned: &[PlannedFile], toolchain: &Toolchain) -> Vec<usize> {
    let mut order = (0..planned.len()).collect::<Vec<_>>();
    order.sort_by_key(|&entry| {
        let relative = &toolchain.files[planned[entry].file].relative;
        (read_rank(relative, &toolchain.driver), relative.clone())
    });
    order
}

/// How the warm ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarmState {
    /// There was no usable map, so nothing was read.
    NoMap,
    AlreadyResident,
    LowMemory,
    /// Every planned range was read or found resident.
    Finished,
    /// The build ended first.
    Interrupted,
}

/// What reading the planned ranges did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReadOutcome {
    bytes: u64,
    complete: bool,
}

/// Read the planned ranges, skipping ranges `before` has entirely in memory,
/// and stop between chunks once `stop` is set.
fn read_planned(
    planned: &[PlannedFile],
    toolchain: &Toolchain,
    before: &Snapshot,
    page: u64,
    stop: &AtomicBool,
    mut read_at: impl FnMut(&ToolchainFile, &mut [u8], u64) -> Option<usize>,
) -> ReadOutcome {
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut outcome = ReadOutcome::default();
    for entry in read_order(planned, toolchain) {
        let entry = &planned[entry];
        let file = &toolchain.files[entry.file];
        'ranges: for &(offset, length) in &entry.ranges {
            let end = offset + length;
            if (offset / page..end.div_ceil(page)).all(|number| before.resident(entry.file, number))
            {
                continue;
            }
            let mut position = offset;
            while position < end {
                if stop.load(Ordering::Relaxed) {
                    return outcome;
                }
                let want = usize::try_from(end - position)
                    .unwrap_or(CHUNK_BYTES)
                    .min(CHUNK_BYTES);
                match read_at(file, &mut buffer[..want], position) {
                    Some(read) if read > 0 => {
                        position += read as u64;
                        outcome.bytes += read as u64;
                    }
                    // A file that shrank or failed has nothing more to give.
                    _ => break 'ranges,
                }
            }
        }
    }
    outcome.complete = true;
    outcome
}

/// What the end of a build writes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordDecision {
    Nothing(String),
    Write { map: PageMap, reason: String },
}

/// Learn from the pages the build brought into memory.
///
/// Without a map, a build that started with a cold toolchain and paged in a
/// good part of it records everything resident at its end. With one, a build
/// whose warm completed and that still needed [`GROWTH_MIN_BYTES`] outside the
/// plan adds those pages to it.
fn decide_record(
    toolchain: &Toolchain,
    planned: Option<&[PlannedFile]>,
    state: WarmState,
    before: &Snapshot,
    after: &Snapshot,
    page: u64,
) -> RecordDecision {
    let size_of = |file: usize| toolchain.files[file].size;
    let new_bytes = |exclude: &dyn Fn(usize, u64) -> bool| -> u64 {
        (0..toolchain.files.len())
            .map(|file| {
                (0..page_count(size_of(file), page))
                    .filter(|&number| {
                        after.resident(file, number)
                            && !before.resident(file, number)
                            && !exclude(file, number)
                    })
                    .map(|number| page_bytes(number, size_of(file), page))
                    .sum::<u64>()
            })
            .sum()
    };
    let build_map = |pages: &dyn Fn(usize) -> Vec<bool>| -> PageMap {
        let files = toolchain
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| {
                let ranges = ranges_from_pages(&pages(index), page, file.size);
                (!ranges.is_empty()).then(|| MapFile {
                    path: file.relative.clone(),
                    size: file.size,
                    ranges,
                })
            })
            .collect();
        PageMap {
            version: MAP_VERSION,
            driver: toolchain.driver.clone(),
            files,
        }
    };
    let described = |verb: &str, bytes: u64, map: &PageMap| {
        let ranges = map
            .files
            .iter()
            .map(|file| file.ranges.len())
            .sum::<usize>();
        format!("{verb} {} MiB in {ranges} ranges", bytes / MIB)
    };
    match (planned, state) {
        (None, _) => {
            let before_bytes = before.resident_bytes(toolchain, page);
            let scanned = toolchain.scanned_bytes();
            if before_bytes.saturating_mul(100) >= scanned.saturating_mul(COLD_PERCENT) {
                return RecordDecision::Nothing(format!(
                    "no map recorded: {} MiB of {} MiB was already in memory when the build started",
                    before_bytes / MIB,
                    scanned / MIB
                ));
            }
            let compiled = new_bytes(&|_, _| false);
            if compiled < RECORD_MIN_BYTES {
                return RecordDecision::Nothing(format!(
                    "no map recorded: the build paged in only {} MiB of the compiler",
                    compiled / MIB
                ));
            }
            let map = build_map(&|file| after.0.get(file).cloned().unwrap_or_default());
            let reason = described("recorded", compiled, &map);
            RecordDecision::Write { map, reason }
        }
        (Some(planned), WarmState::Finished | WarmState::AlreadyResident) => {
            let planned_pages = planned
                .iter()
                .map(|entry| {
                    (
                        entry.file,
                        pages_from_ranges(&entry.ranges, page, size_of(entry.file)),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let in_plan = |file: usize, number: u64| {
                planned_pages
                    .get(&file)
                    .and_then(|pages| pages.get(usize::try_from(number).ok()?))
                    .copied()
                    .unwrap_or(false)
            };
            let extra = new_bytes(&in_plan);
            if extra < GROWTH_MIN_BYTES {
                return RecordDecision::Nothing(format!(
                    "map kept: the build needed {} MiB outside it",
                    extra / MIB
                ));
            }
            let map = build_map(&|file| {
                (0..page_count(size_of(file), page))
                    .map(|number| {
                        in_plan(file, number)
                            || (after.resident(file, number) && !before.resident(file, number))
                    })
                    .collect()
            });
            let reason = described("grew by", extra, &map);
            RecordDecision::Write { map, reason }
        }
        (Some(_), state) => RecordDecision::Nothing(format!("map kept: the warm ended {state:?}")),
    }
}

/// The toolchain's identity: its one `lib/librustc_driver-*.so`.
fn driver(sysroot: &Path) -> Option<(String, u64)> {
    let mut found = None;
    for entry in std::fs::read_dir(sysroot.join("lib")).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with("librustc_driver-") && name.ends_with(".so")) {
            continue;
        }
        let metadata = entry.metadata().ok()?;
        if !metadata.is_file() || found.is_some() {
            return None;
        }
        found = Some((name.to_string(), metadata.len()));
    }
    found
}

/// Regular files of at least a page under `bin`, `lib` and `libexec`,
/// without following symlinks and without the standard library's sources.
fn scan(sysroot: &Path, page: u64) -> Vec<ToolchainFile> {
    fn walk(directory: &Path, relative: &str, page: u64, files: &mut Vec<ToolchainFile>) {
        if relative == "lib/rustlib/src" {
            return;
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let child = format!("{relative}/{name}");
            if kind.is_dir() {
                walk(&entry.path(), &child, page, files);
            } else if kind.is_file()
                && let Ok(metadata) = entry.metadata()
                && metadata.len() >= page
            {
                files.push(ToolchainFile {
                    relative: child,
                    path: entry.path(),
                    size: metadata.len(),
                });
            }
        }
    }
    let mut files = Vec::new();
    for top in ["bin", "lib", "libexec"] {
        let directory = sysroot.join(top);
        if std::fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
            walk(&directory, top, page, &mut files);
        }
    }
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    files
}

fn load_toolchain(sysroot: &Path, page: u64) -> Option<Toolchain> {
    let (driver, driver_size) = driver(sysroot)?;
    Some(Toolchain {
        driver,
        driver_size,
        files: scan(sysroot, page),
    })
}

/// Write a map atomically: readers see the old one or the new one.
fn write_map(directory: &Path, name: &str, map: &PageMap) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(&serde_json::to_vec(map).map_err(std::io::Error::other)?)?;
    temporary.persist(directory.join(name))?;
    Ok(())
}

/// The adapter of the remote manifest prediction that carries a page map.
///
/// A runner whose only cache is remote starts each job with an empty
/// `cache_dir`, so the map travels as a task action manifest under a synthetic
/// task identity, its one prediction holding the map as adapter-owned payload.
const REMOTE_ADAPTER: &str = "compiler-pages";
/// The most any one remote call may take.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(3);

/// Where a toolchain's page map lives in the remote cache.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteKey {
    /// The synthetic task identity, 64 lowercase hex characters.
    task: String,
    /// The manifest selector for `task`.
    key: CacheDigest,
}

fn remote_key(driver: &str, size: u64) -> Option<RemoteKey> {
    #[derive(Serialize)]
    struct Identity<'a> {
        kind: &'static str,
        driver: &'a str,
        size: u64,
        version: u32,
    }
    let identity = mbx_cache_core::canonical_json(&Identity {
        kind: "compiler_page_map",
        driver,
        size,
        version: MAP_VERSION,
    })
    .ok()?;
    let task = CacheDigest::blake3(&identity).hash;
    let (_, key) = TaskActionManifest::selector(&task).ok()?;
    Some(RemoteKey { task, key })
}

/// The manifest carrying `map`, or `None` when it does not fit in one.
fn encode_manifest(remote: &RemoteKey, map: &PageMap) -> Option<Vec<u8>> {
    let payload = serde_json::to_string(map).ok()?;
    if payload.len() > mbx_cache_core::MAX_ACTION_PREDICTION_PAYLOAD {
        return None;
    }
    let manifest = TaskActionManifest {
        version: 1,
        task: remote.task.clone(),
        predictions: vec![mbx_cache_core::ActionPrediction {
            invocation: remote.key.clone(),
            action: remote.key.clone(),
            adapter: REMOTE_ADAPTER.into(),
            payload,
        }],
    };
    manifest
        .validate()
        .then(|| mbx_cache_core::canonical_json(&manifest).ok())
        .flatten()
}

/// The page map in a remote manifest, held to the same rules as a local file.
fn decode_manifest(remote: &RemoteKey, bytes: &[u8]) -> Option<PageMap> {
    let manifest: TaskActionManifest = serde_json::from_slice(bytes).ok()?;
    if !manifest.validate() || manifest.task != remote.task {
        return None;
    }
    let prediction = manifest
        .predictions
        .iter()
        .find(|prediction| prediction.adapter == REMOTE_ADAPTER)?;
    parse_map(prediction.payload.as_bytes())
}

/// `ours` with the ranges of `theirs` added, for files both record at the
/// same size and files only `theirs` records. A map for another driver adds
/// nothing.
fn merge_maps(ours: &PageMap, theirs: &PageMap) -> PageMap {
    let mut files = BTreeMap::new();
    if theirs.version == ours.version && theirs.driver == ours.driver {
        for file in theirs
            .files
            .iter()
            .filter(|file| valid_relative(&file.path))
        {
            files.insert(file.path.as_str(), file.clone());
        }
    }
    for file in &ours.files {
        match files.get_mut(file.path.as_str()) {
            Some(existing) if existing.size == file.size => {
                existing.ranges.extend(&file.ranges);
            }
            _ => {
                files.insert(file.path.as_str(), file.clone());
            }
        }
    }
    PageMap {
        version: ours.version,
        driver: ours.driver.clone(),
        files: files
            .into_values()
            .map(|mut file| {
                file.ranges = union_ranges(&file.ranges, file.size);
                file
            })
            .filter(|file| !file.ranges.is_empty())
            .collect(),
    }
}

/// The two manifest calls, a seam so fetch and store are testable.
trait ManifestStore {
    async fn get(&self, key: &CacheDigest) -> eyre::Result<Option<RemoteActionManifest>>;
    async fn put(
        &self,
        key: &CacheDigest,
        bytes: &[u8],
        etag: Option<&str>,
    ) -> eyre::Result<ManifestPutOutcome>;
    async fn put_unconditionally(&self, key: &CacheDigest, bytes: &[u8]) -> eyre::Result<()>;
}

impl ManifestStore for RemoteCacheClient {
    async fn get(&self, key: &CacheDigest) -> eyre::Result<Option<RemoteActionManifest>> {
        self.get_action_manifest(key).await
    }

    async fn put(
        &self,
        key: &CacheDigest,
        bytes: &[u8],
        etag: Option<&str>,
    ) -> eyre::Result<ManifestPutOutcome> {
        self.put_action_manifest(key, bytes, etag).await
    }

    async fn put_unconditionally(&self, key: &CacheDigest, bytes: &[u8]) -> eyre::Result<()> {
        self.put_action_manifest_unconditionally(key, || async { Ok(bytes.to_vec()) })
            .await
    }
}

/// Whether this build may read and write the remote page map: only with a
/// remote cache configured, and in the mode the session itself would use.
fn remote_access(url: Option<&str>, mode: Option<RemoteCacheMode>) -> (bool, bool) {
    let mode = mode.filter(|_| url.is_some_and(|url| !url.trim().is_empty()));
    (
        mode.is_some_and(RemoteCacheMode::reads),
        mode.is_some_and(RemoteCacheMode::writes),
    )
}

fn config_remote_access(config: &crate::config::Config) -> (bool, bool) {
    remote_access(
        config.remote.url.as_deref(),
        crate::policy::effective_remote_cache_mode(config.remote.mode, config.remote.trust_writes),
    )
}

/// `future`'s output, or `None` once [`REMOTE_TIMEOUT`] has passed.
async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> Option<T> {
    let result = tokio::time::timeout(REMOTE_TIMEOUT, future).await.ok();
    if result.is_none() {
        log::debug!("compiler warm: the remote cache did not answer {what} in time");
    }
    result
}

/// A client making one attempt per call: the client warns before each retry,
/// and a page map is not worth a warning or a backoff.
async fn connect(config: &crate::config::Config) -> Option<RemoteCacheClient> {
    let mut config = config.clone();
    config.http.retries = 0;
    match bounded("the connection", crate::remote::remote_client(&config)).await? {
        Ok(client) => client,
        Err(error) => {
            log::debug!("compiler warm: no remote cache client: {error:#}");
            None
        }
    }
}

/// A page map read from the remote cache, and the tag to replace it with.
#[derive(Debug, Default)]
struct Fetched {
    map: Option<PageMap>,
    etag: Option<String>,
    /// The read failed or timed out, so what the remote cache holds is unknown.
    unread: bool,
}

impl Fetched {
    fn unread() -> Self {
        Self {
            unread: true,
            ..Self::default()
        }
    }
}

async fn fetch(store: &impl ManifestStore, remote: &RemoteKey) -> Fetched {
    match bounded("a page map read", store.get(&remote.key)).await {
        Some(Ok(Some(manifest))) => {
            let map = decode_manifest(remote, &manifest.bytes);
            if map.is_none() {
                log::debug!("compiler warm: the remote page map is not usable");
            }
            Fetched {
                map,
                etag: Some(manifest.etag),
                unread: false,
            }
        }
        Some(Ok(None)) => {
            log::debug!("compiler warm: the remote cache has no page map");
            Fetched::default()
        }
        Some(Err(error)) => {
            log::debug!("compiler warm: the remote page map was not read: {error:#}");
            Fetched::unread()
        }
        None => Fetched::unread(),
    }
}

/// Fetch on a runtime of the warm thread's own, giving up when the build ends.
fn fetch_blocking(
    config: &crate::config::Config,
    remote: &RemoteKey,
    stop: &AtomicBool,
) -> Fetched {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::debug!("compiler warm: no runtime for the remote cache: {error}");
            return Fetched::default();
        }
    };
    runtime.block_on(async {
        let stopped = async {
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        };
        tokio::select! {
            fetched = async { Some(fetch(&connect(config).await?, remote).await) } => {
                fetched.unwrap_or_default()
            }
            () = stopped => Fetched::default(),
        }
    })
}

/// A map this build recorded, for the remote cache.
#[derive(Debug)]
pub(crate) struct Upload {
    remote: RemoteKey,
    map: PageMap,
    /// The tag of the manifest the warm read, if it read one.
    etag: Option<String>,
    map_dir: PathBuf,
    map_name: String,
}

/// Store `map`, conditionally on `etag`. A write that loses a race merges
/// the map that won into ours and tries once more, unless the winner cannot
/// be read: a second write would then replace a map nobody merged. Returns
/// what was stored.
async fn store(
    store: &impl ManifestStore,
    remote: &RemoteKey,
    mut map: PageMap,
    mut etag: Option<String>,
) -> Option<PageMap> {
    let mut conditional = true;
    for attempt in 0..2 {
        let Some(bytes) = encode_manifest(remote, &map) else {
            log::debug!("compiler warm: the page map is too large for the remote cache");
            return None;
        };
        let outcome = if conditional {
            bounded(
                "a page map write",
                store.put(&remote.key, &bytes, etag.as_deref()),
            )
            .await?
        } else {
            bounded(
                "a page map write",
                store.put_unconditionally(&remote.key, &bytes),
            )
            .await?
            .map(|()| ManifestPutOutcome::Stored)
        };
        match outcome {
            Ok(ManifestPutOutcome::Stored) => {
                log::debug!("compiler warm: page map stored in the remote cache");
                return Some(map);
            }
            Ok(ManifestPutOutcome::ConditionsUnsupported) => conditional = false,
            Ok(ManifestPutOutcome::PreconditionFailed) => {}
            Err(error) => {
                log::debug!("compiler warm: the page map was not stored: {error:#}");
                return None;
            }
        }
        if attempt == 1 {
            log::debug!("compiler warm: the remote page map changed again; not stored");
            return None;
        }
        let current = fetch(store, remote).await;
        if current.unread {
            log::debug!("compiler warm: the remote page map could not be merged; not stored");
            return None;
        }
        if let Some(theirs) = &current.map {
            map = merge_maps(&map, theirs);
        }
        etag = current.etag;
    }
    None
}

/// Connect and store `upload`, giving up once `limit` has passed in all: the
/// build is over and waits on this, and each call's own bound would let a
/// slow remote cache add up to several of them. A merged map that was stored
/// in time replaces the local one.
async fn publish_within<S: ManifestStore>(
    limit: Duration,
    upload: Upload,
    client: impl std::future::Future<Output = Option<S>>,
) {
    let stored = tokio::time::timeout(limit, async {
        let client = client.await?;
        store(
            &client,
            &upload.remote,
            upload.map.clone(),
            upload.etag.clone(),
        )
        .await
    })
    .await;
    let map = match stored {
        Ok(Some(map)) => map,
        Ok(None) => return,
        Err(_) => {
            log::debug!("compiler warm: the remote cache did not take the page map in time");
            return;
        }
    };
    if map != upload.map
        && let Err(error) = write_map(&upload.map_dir, &upload.map_name, &map)
    {
        log::debug!("compiler warm: the merged map was not written: {error}");
    }
}

/// Read the sysroot a shim wrote; `None` until it is completely written.
fn read_request(request: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(request).ok()?;
    let path = bytes.strip_suffix(b"\n")?;
    if path.is_empty() || path.contains(&b'\n') {
        return None;
    }
    let path = path_from_bytes(path)?;
    path.is_absolute().then_some(path)
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

/// Answer a session's request for the compiler's sysroot from a rustc-wrapper
/// call. The first call that names a compiler claims the file; every later
/// one costs a single failed open. Errors are ignored.
pub(crate) fn answer_request(rustc: &OsStr, arguments: &[OsString]) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let Some(request) = std::env::var_os(crate::session::COMPILER_WARM_REQUEST_ENV)
        .filter(|request| !request.is_empty())
    else {
        return;
    };
    // The compiler itself, or the rustc a workspace wrapper such as
    // clippy-driver is handed; anything else cannot be asked.
    let is_rustc =
        |candidate: &OsStr| Path::new(candidate).file_name() == Some(OsStr::new("rustc"));
    let Some(compiler) = std::iter::once(rustc)
        .chain(arguments.first().map(OsString::as_os_str))
        .find(|candidate| is_rustc(candidate))
    else {
        return;
    };
    answer_request_with(Path::new(&request), || {
        crate::rustc::compiler_sysroot(compiler)
    });
}

/// Claim `request` and write the sysroot to it, newline-terminated so the
/// session can tell a complete answer from one being written.
///
/// A claim that cannot be answered stays claimed and empty: the same compiler
/// would fail the same way on every later call, and asking it can mean
/// running it, so the build goes without a warm instead.
fn answer_request_with(request: &Path, sysroot: impl FnOnce() -> Option<PathBuf>) -> bool {
    use std::io::Write as _;
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(request)
    else {
        return false;
    };
    sysroot().is_some_and(|sysroot| {
        let mut bytes = path_bytes(&sysroot);
        bytes.push(b'\n');
        file.write_all(&bytes).is_ok()
    })
}

/// What the warm thread hands the end of the build.
struct Prepared {
    toolchain: Toolchain,
    before: Snapshot,
    planned: Option<Vec<PlannedFile>>,
    state: WarmState,
    read: ReadOutcome,
    elapsed: Duration,
    /// The tag of the remote manifest the warm read, if it read one.
    etag: Option<String>,
}

/// What a finished warm says in the build summary, and any map it has for the
/// remote cache.
#[derive(Debug)]
pub(crate) struct Report {
    bytes: u64,
    elapsed: Duration,
    upload: Option<Upload>,
}

impl Report {
    /// Store a map this build recorded in the remote cache, taking at most
    /// [`REMOTE_TIMEOUT`] in all. Errors and timeouts are logged at debug
    /// level only.
    pub(crate) async fn publish(&mut self, config: &crate::config::Config) {
        let Some(upload) = self.upload.take() else {
            return;
        };
        publish_within(REMOTE_TIMEOUT, upload, connect(config)).await;
    }

    /// One summary line, for a warm that read enough to mention.
    pub(crate) fn note(&self) -> Option<String> {
        (self.bytes >= NOTE_MIN_BYTES).then(|| {
            format!(
                "mbx[warm]: read {} MiB of the compiler into memory in {:.1}s",
                self.bytes / MIB,
                self.elapsed.as_secs_f64()
            )
        })
    }
}

/// A warm running beside a build. Dropping it stops the thread without
/// learning anything; [`CompilerWarm::finish`] learns from the build.
pub(crate) struct CompilerWarm {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Option<Prepared>>>,
    request: Option<PathBuf>,
    map_dir: PathBuf,
    /// Whether a recorded map goes to the remote cache.
    remote_writes: bool,
}

/// Start warming the compiler for a build, when enabled on this platform.
///
/// `rustc` is the compiler the session gives Cargo, if it chose one; its
/// sysroot is the directory above its `bin`. Otherwise the session asks the
/// build's first rustc-wrapper call through a file in `session_dir`, named by
/// [`CompilerWarm::request_file`], rather than running a rustup proxy that
/// could install a toolchain while Cargo does the same.
pub(crate) fn start(
    config: &crate::config::Config,
    rustc: Option<&Path>,
    session_dir: &Path,
) -> Option<CompilerWarm> {
    if !cfg!(target_os = "linux") || !config.compiler_warm_enabled() {
        return None;
    }
    let sysroot = rustc
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let request = sysroot.is_none().then(|| session_dir.join(REQUEST_FILE));
    let stop = Arc::new(AtomicBool::new(false));
    let map_dir = config.cache_dir.join(MAP_DIR);
    let (remote_reads, remote_writes) = config_remote_access(config);
    let thread = {
        let stop = Arc::clone(&stop);
        let request = request.clone();
        let map_dir = map_dir.clone();
        let remote_config = remote_reads.then(|| config.clone());
        std::thread::Builder::new()
            .name("mbx-compiler-warm".into())
            .spawn(move || {
                let (sysroot, source) = match sysroot {
                    Some(sysroot) => (sysroot, "the compiler mbx selected"),
                    None => (
                        wait_for_sysroot(request.as_deref()?, &stop)?,
                        "the build's first rustc call",
                    ),
                };
                log::debug!("compiler warm: sysroot {} from {source}", sysroot.display());
                warm(&sysroot, &map_dir, &stop, |remote| match &remote_config {
                    Some(config) => fetch_blocking(config, remote, &stop),
                    None => Fetched::default(),
                })
            })
    };
    match thread {
        Ok(thread) => Some(CompilerWarm {
            stop,
            thread: Some(thread),
            request,
            map_dir,
            remote_writes,
        }),
        Err(error) => {
            log::debug!("compiler warm: the thread did not start: {error}");
            None
        }
    }
}

fn wait_for_sysroot(request: &Path, stop: &AtomicBool) -> Option<PathBuf> {
    loop {
        if let Some(sysroot) = read_request(request) {
            return Some(sysroot);
        }
        if stop.load(Ordering::Relaxed) {
            log::debug!("compiler warm: the build ended before it named its compiler");
            return None;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The warm thread's work once the sysroot is known. Without a usable local
/// map, `fetch` asks the remote cache for one, which is kept locally too.
fn warm(
    sysroot: &Path,
    map_dir: &Path,
    stop: &AtomicBool,
    fetch: impl FnOnce(&RemoteKey) -> Fetched,
) -> Option<Prepared> {
    let page = page_size();
    let Some(toolchain) = load_toolchain(sysroot, page) else {
        log::debug!(
            "compiler warm: {} has no single lib/librustc_driver-*.so",
            sysroot.display()
        );
        return None;
    };
    let before = Snapshot::take(&toolchain, &platform::Mincore, page);
    let mut etag = None;
    let planned = read_map(&map_dir.join(toolchain.map_name()))
        .and_then(|map| plan(&map, &toolchain))
        .or_else(|| {
            let fetched = fetch(&remote_key(&toolchain.driver, toolchain.driver_size)?);
            etag = fetched.etag;
            let map = fetched.map?;
            let planned = plan(&map, &toolchain)?;
            match write_map(map_dir, &toolchain.map_name(), &map) {
                Ok(()) => log::debug!("compiler warm: map read from the remote cache"),
                Err(error) => log::debug!("compiler warm: the remote map was not kept: {error}"),
            }
            Some(planned)
        });
    let mut prepared = Prepared {
        toolchain,
        before,
        planned: None,
        state: WarmState::NoMap,
        read: ReadOutcome::default(),
        elapsed: Duration::ZERO,
        etag,
    };
    let Some(planned) = planned else {
        log::debug!(
            "compiler warm: no map for {}; this build may record one",
            prepared.toolchain.map_name()
        );
        return Some(prepared);
    };
    let (planned_total, resident) =
        planned_bytes(&planned, &prepared.toolchain, &prepared.before, page);
    // The smaller of the host's figure and any cgroup's headroom: in a
    // container with a memory limit, the host's free memory is not ours.
    let available = crate::util::memory_available_bytes();
    prepared.state = match decide_warm(planned_total, resident, available) {
        WarmDecision::AlreadyResident => {
            log::debug!(
                "compiler warm: already resident ({} of {} MiB planned)",
                resident / MIB,
                planned_total / MIB
            );
            WarmState::AlreadyResident
        }
        WarmDecision::LowMemory => {
            log::debug!(
                "compiler warm: low memory ({} MiB available for {} MiB to read)",
                available.unwrap_or(0) / MIB,
                (planned_total - resident) / MIB
            );
            WarmState::LowMemory
        }
        WarmDecision::Read => {
            let started = Instant::now();
            prepared.read = read_planned(
                &planned,
                &prepared.toolchain,
                &prepared.before,
                page,
                stop,
                platform::read_at,
            );
            prepared.elapsed = started.elapsed();
            log::debug!(
                "compiler warm: read {} MiB of {} MiB planned in {:.1}s{}",
                prepared.read.bytes / MIB,
                planned_total / MIB,
                prepared.elapsed.as_secs_f64(),
                if prepared.read.complete {
                    ""
                } else {
                    " before the build ended"
                }
            );
            if prepared.read.complete {
                WarmState::Finished
            } else {
                WarmState::Interrupted
            }
        }
    };
    prepared.planned = Some(planned);
    Some(prepared)
}

impl CompilerWarm {
    /// The file the build's rustc-wrapper calls should answer, if the session
    /// needs to ask.
    pub(crate) fn request_file(&self) -> Option<&Path> {
        self.request.as_deref()
    }

    fn stop(&mut self) -> Option<Prepared> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take()?.join().ok().flatten()
    }

    /// Stop the warm once the build has ended and learn which parts of the
    /// compiler it used. A map it records is kept for
    /// [`Report::publish`] when the remote cache takes writes.
    pub(crate) fn finish(mut self) -> Option<Report> {
        let prepared = self.stop()?;
        let page = page_size();
        let after = Snapshot::take(&prepared.toolchain, &platform::Mincore, page);
        let mut upload = None;
        match decide_record(
            &prepared.toolchain,
            prepared.planned.as_deref(),
            prepared.state,
            &prepared.before,
            &after,
            page,
        ) {
            RecordDecision::Nothing(reason) => log::debug!("compiler warm: {reason}"),
            RecordDecision::Write { map, reason } => {
                let map_name = prepared.toolchain.map_name();
                match write_map(&self.map_dir, &map_name, &map) {
                    Ok(()) => log::debug!("compiler warm: map {reason}"),
                    Err(error) => log::debug!("compiler warm: the map was not written: {error}"),
                }
                let remote = remote_key(&prepared.toolchain.driver, prepared.toolchain.driver_size);
                upload = remote.filter(|_| self.remote_writes).map(|remote| Upload {
                    remote,
                    map,
                    etag: prepared.etag.clone(),
                    map_dir: self.map_dir.clone(),
                    map_name,
                });
            }
        }
        Some(Report {
            bytes: prepared.read.bytes,
            elapsed: prepared.elapsed,
            upload,
        })
    }
}

impl Drop for CompilerWarm {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn page_size() -> u64 {
    platform::page_size()
        .filter(|page| *page > 0)
        .unwrap_or(4096)
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{Residency, ToolchainFile};
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
    use std::os::unix::io::AsRawFd as _;
    use std::path::Path;

    pub(super) fn page_size() -> Option<u64> {
        // SAFETY: sysconf has no preconditions.
        u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()
    }

    /// Residency from `mincore` over a read-only shared mapping. Mapping a
    /// file does not read it, so the query itself pages nothing in.
    pub(super) struct Mincore;

    impl Residency for Mincore {
        fn pages(&self, path: &Path, size: u64, page: u64) -> Option<Vec<bool>> {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .ok()?;
            if size == 0 || file.metadata().ok()?.len() < size {
                return None;
            }
            let length = usize::try_from(size).ok()?;
            let count = usize::try_from(size.div_ceil(page)).ok()?;
            // SAFETY: a fresh read-only mapping of an open file, unmapped below
            // and never dereferenced.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if address == libc::MAP_FAILED {
                return None;
            }
            let mut vector = vec![0u8; count];
            // SAFETY: `address` maps `length` bytes, and `vector` holds one
            // byte per page of them.
            let result = unsafe { libc::mincore(address, length, vector.as_mut_ptr()) };
            // SAFETY: unmaps exactly the mapping made above.
            unsafe { libc::munmap(address, length) };
            (result == 0).then(|| vector.into_iter().map(|byte| byte & 1 == 1).collect())
        }
    }

    pub(super) fn read_at(file: &ToolchainFile, buffer: &mut [u8], offset: u64) -> Option<usize> {
        thread_local! {
            static OPEN: std::cell::RefCell<Option<(std::path::PathBuf, std::fs::File)>> =
                const { std::cell::RefCell::new(None) };
        }
        OPEN.with_borrow_mut(|open| {
            if open.as_ref().is_none_or(|(path, _)| *path != file.path) {
                let handle = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&file.path)
                    .ok()?;
                let metadata = handle.metadata().ok()?;
                if !metadata.is_file() || metadata.len() != file.size {
                    return None;
                }
                // No readahead around the planned ranges: pages the warm
                // brought in beyond them would look to the end of the build
                // like pages the build needed, and grow the map every time.
                // SAFETY: advice on an open descriptor; failure is harmless.
                unsafe { libc::posix_fadvise(handle.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
                *open = Some((file.path.clone(), handle));
            }
            let (_, handle) = open.as_ref()?;
            handle.read_at(buffer, offset).ok()
        })
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::{Residency, ToolchainFile};
    use std::path::Path;

    pub(super) fn page_size() -> Option<u64> {
        None
    }

    pub(super) struct Mincore;

    impl Residency for Mincore {
        fn pages(&self, _path: &Path, _size: u64, _page: u64) -> Option<Vec<bool>> {
            None
        }
    }

    pub(super) fn read_at(
        _file: &ToolchainFile,
        _buffer: &mut [u8],
        _offset: u64,
    ) -> Option<usize> {
        None
    }
}

#[cfg(test)]
#[path = "compiler_warm_tests.rs"]
mod tests;
