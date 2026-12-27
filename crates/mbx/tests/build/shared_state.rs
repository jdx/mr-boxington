//! Shared incremental state: with `shared_incremental`, a workspace unit's
//! result carries a record naming its packed rustc state, and a unit that
//! misses on a runner with no state of its own starts from the state its
//! previous result carried.
use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The mode, on outside CI. `CARGO_INCREMENTAL=0` keeps the eager plan in
/// charge, as on a CI runner that sets it for the whole job.
const SHARED: [(&str, &str); 2] = [("MBX_SHARED_INCREMENTAL", "1"), ("CARGO_INCREMENTAL", "0")];

/// The same builds with the mode off. Said outright: a local build that says
/// nothing stores a workspace unit's first compilation under the key a result
/// compiled with state has, see `baseline_state.rs`.
const PLAIN: [(&str, &str); 2] = [("MBX_SHARED_INCREMENTAL", "0"), ("CARGO_INCREMENTAL", "0")];

/// A library, a library above it, and a binary running both.
fn write_shared_project(directory: &Path) {
    write_dependent_project(directory);
    std::fs::write(
        directory.join("above/src/main.rs"),
        "fn main() { println!(\"{}\", above::doubled()); }\n",
    )
    .unwrap();
}

fn edit_base(project: &Path, value: u32) {
    std::fs::write(
        project.join("base/src/lib.rs"),
        format!(
            "#![doc = include_str!(\"../../README.md\")]\npub fn value() -> u32 {{ {value} }}\n"
        ),
    )
    .unwrap();
}

/// A module [`edit_base`] does not change, so that there is an object for the
/// next compilation to reuse.
fn add_unedited_module(project: &Path) {
    let source = project.join("base/src/lib.rs");
    let mut text = std::fs::read_to_string(&source).unwrap();
    text.push_str("pub mod unedited { pub fn value() -> u32 { 7 } }\n");
    std::fs::write(source, text).unwrap();
}

/// How many objects in the newest session of `krate` are older than the session
/// itself: rustc links a reused object from the imported state, and writes a
/// rebuilt one after creating its session. Equal times could be either, so they
/// do not count.
pub(super) fn reused_objects(store: &Path, krate: &str) -> usize {
    let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
    let prefix = format!("{krate}-");
    let locks = find_files(&store.join("incremental"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "lock")
            && path.parent().is_some_and(|parent| {
                parent
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
    });
    let lock = locks
        .iter()
        .max_by_key(|path| modified(path))
        .expect("a session lock");
    let session = lock.file_stem().unwrap().to_string_lossy().into_owned();
    let objects = find_files(lock.parent().unwrap(), |path| {
        path.extension().is_some_and(|extension| extension == "o")
            && path.parent().is_some_and(|parent| {
                parent
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&session))
            })
    });
    objects
        .iter()
        .filter(|object| modified(object) < modified(lock))
        .count()
}

fn run_above(project: &Path) -> String {
    let binary = format!("target/debug/above{}", std::env::consts::EXE_SUFFIX);
    let output = Command::new(project.join(binary))
        .output()
        .expect("the built binary should run");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A fresh runner restoring only the store: no target directory and no
/// private incremental state.
pub(super) fn fresh_runner(project: &Path, store: &Path) {
    wipe_target(project);
    forget_private_state(store);
}

/// Remove the private incremental state `store` keeps, as a runner that
/// restored only the cache would have none.
fn forget_private_state(store: &Path) {
    let state = store.join("incremental");
    if state.exists() {
        make_writable(&state);
        std::fs::remove_dir_all(state).unwrap();
    }
}

/// The lines of `stderr` that warn.
fn warnings(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains("warn"))
        .collect()
}

/// The state records in `store` stored by builds at `root`.
fn state_records_at(store: &Path, root: &Path) -> Vec<serde_json::Value> {
    let root = root.canonicalize().unwrap();
    state_records(store)
        .into_iter()
        .filter(|record| {
            record["workspace_root"]
                .as_str()
                .and_then(|recorded| Path::new(recorded).canonicalize().ok())
                .is_some_and(|recorded| recorded == root)
        })
        .collect()
}

/// Stores hold read-only directories; make `root` removable.
fn make_writable(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        if metadata.is_symlink() {
            continue;
        }
        let mut permissions = metadata.permissions();
        #[cfg(unix)]
        permissions.set_mode(permissions.mode() | 0o200);
        #[cfg(windows)]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap() {
                pending.push(entry.unwrap().path());
            }
        }
    }
}

/// What Cargo asks rustc about itself before it builds anything. Every platform
/// counts these as bypasses; Windows also reports each as a compiler
/// invocation, because the wrapper cannot become the compiler there.
const CARGO_PROBES: [&str; 2] = ["compiler-query", "standard-input"];

/// The compiler runs a build made for its units: every invocation that was not
/// bypassed, and every bypass that was not one of Cargo's probes.
fn compiler_invocations(stats: &serde_json::Value) -> u64 {
    let ran: u64 = stats["compiler"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(outcome, _)| outcome.as_str() != "bypass")
        .map(|(_, outcome)| outcome["invocations"].as_u64().unwrap_or(0))
        .sum();
    let bypassed: u64 = stats["bypasses"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(kind, _)| !CARGO_PROBES.contains(&kind.as_str()))
        .map(|(_, count)| count.as_u64().unwrap_or(0))
        .sum();
    ran + bypassed
}

/// The `incremental_state` of every compilation of `krate` that had some,
/// across the store's sessions, in the order they ran.
fn incremental_states_of(store: &Path, krate: &str) -> Vec<serde_json::Value> {
    let streams = find_files(&store.join("actions/sessions/v1"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "jsonl")
    });
    let mut states = Vec::new();
    for stream in streams {
        for line in std::fs::read_to_string(stream).unwrap().lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event["type"] == "action"
                && !event["incremental_state"].is_null()
                && event["crate_name"] == krate
            {
                states.push((
                    event["ts_ms"].as_u64().unwrap_or(0),
                    event["incremental_state"].clone(),
                ));
            }
        }
    }
    states.sort_by_key(|(time, _)| *time);
    states.into_iter().map(|(_, state)| state).collect()
}

/// Run `mbx` in `project` against `store`, returning its stdout.
fn mbx_in(project: &Path, store: &Path, arguments: &[&str]) -> String {
    let output = mbx_command()
        .current_dir(project)
        .args(arguments)
        .env("MBX_CACHE_DIR", store)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "{arguments:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Every state record in `store`'s objects: the `state.json` a result's
/// reserved directory holds.
fn state_records(store: &Path) -> Vec<serde_json::Value> {
    let objects = store.join("actions/cas");
    if !objects.exists() {
        return Vec::new();
    }
    find_files(&objects, |path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.len() < 65_536)
    })
    .into_iter()
    .filter_map(|path| serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).ok()?).ok())
    .filter(|record| record["format"] == "mbx-incremental-archive")
    .collect()
}

/// The object names, `<hash>-<size>`, of the packed state the records in
/// `store` name.
fn named_packed_state(store: &Path) -> Vec<String> {
    let mut names: Vec<String> = state_records(store)
        .iter()
        .filter_map(|record| {
            let packed = record["packed_state"].as_object()?;
            Some(format!(
                "{}-{}",
                packed["hash"].as_str()?,
                packed["size"].as_u64()?
            ))
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The objects in `store` holding packed state its records name.
fn packed_state_objects(store: &Path) -> Vec<PathBuf> {
    let named = named_packed_state(store);
    find_files(&store.join("actions/cas"), |path| {
        file_name_is(path, |name| named.iter().any(|named| named == name))
    })
}

/// Private incremental state files a build left in `store`.
fn private_state_files(store: &Path) -> usize {
    let state = store.join("incremental");
    if !state.exists() {
        return 0;
    }
    find_files(&state, |path| {
        file_name_is(path, |name| {
            name == "query-cache.bin" || name == "dep-graph.bin"
        })
    })
    .len()
}

/// The stats of a build compiling `count` units, each started from fetched
/// state.
fn assert_restored(stats: &serde_json::Value, count: u64) {
    assert_eq!(
        stats["shared_state_restored_compilations"].as_u64(),
        Some(count),
        "{stats}"
    );
    if count > 0 {
        assert!(
            stats["shared_state_fetched_bytes"].as_u64().unwrap() > 0,
            "{stats}"
        );
        assert!(
            stats["shared_state_unpacked_bytes"].as_u64().unwrap() > 0,
            "{stats}"
        );
    }
}

#[test]
fn shared_incremental_stores_state_with_results_and_a_hit_writes_none() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let (seed, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    // base, the above library, and the above binary, each stored with its
    // state rather than kept private.
    assert!(seed["stored_bytes"].as_u64().unwrap() > 0, "{seed}");
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(3),
        "{seed}"
    );
    assert!(
        seed["shared_state_packed_bytes"].as_u64().unwrap() > 0,
        "{seed}"
    );
    assert_restored(&seed, 0);
    let records = state_records(store.path());
    assert_eq!(records.len(), 3, "{records:#?}");
    assert_eq!(packed_state_objects(store.path()).len(), 3);

    fresh_runner(project.path(), store.path());
    let (restored, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("restored.json"),
        &SHARED,
    );
    assert_eq!(restored["hits"].as_u64(), Some(3), "{restored}");
    assert_eq!(restored["misses"].as_u64(), Some(0), "{restored}");
    assert_eq!(compiler_invocations(&restored), 0, "{restored}");
    assert_eq!(compiled_incrementally(&restored), 0, "{restored}");
    assert_eq!(
        restored["shared_state_packed_units"].as_u64(),
        Some(0),
        "{restored}"
    );
    assert_restored(&restored, 0);
    assert_eq!(
        private_state_files(store.path()),
        0,
        "a hit restores outputs, not state"
    );
    assert_eq!(run_above(project.path()), "0");
}

/// rustc's state keeps a value used only while compiling, which the outputs do
/// not. Such state is not stored in the cache; state holding only values its
/// outputs hold too still is.
#[test]
fn shared_incremental_stores_no_state_showing_a_value_the_outputs_do_not() {
    const SHOWN: &str = "environment-canary-in-the-library";
    const HIDDEN: &str = "environment-canary-only-in-state";
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_project(project.path());
    std::fs::write(
        project.path().join("src/lib.rs"),
        "pub fn value() -> &'static str { env!(\"MBX_TEST_SHOWN\") }\n",
    )
    .unwrap();
    std::fs::write(
        project.path().join("src/main.rs"),
        "const UNUSED: &str = env!(\"MBX_TEST_HIDDEN\");\nfn main() { fixture::value(); }\n",
    )
    .unwrap();
    let settings = [
        SHARED[0],
        SHARED[1],
        ("MBX_TEST_SHOWN", SHOWN),
        ("MBX_TEST_HIDDEN", HIDDEN),
    ];
    let seed = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &settings,
    )
    .0;
    let holds = |bytes: &[u8], value: &str| {
        bytes
            .windows(value.len())
            .any(|window| window == value.as_bytes())
    };

    // The binary's own state does hold the value, so there was one to keep out.
    let private = find_files(&store.path().join("incremental"), |path| {
        file_name_is(path, |name| name == "query-cache.bin")
    });
    assert!(
        private
            .iter()
            .any(|path| holds(&std::fs::read(path).unwrap(), HIDDEN)),
        "{private:?}"
    );
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(1),
        "{seed}"
    );
    let packed = packed_state_objects(store.path());
    assert_eq!(packed.len(), 1, "{packed:?}");
    let state = zstd::stream::decode_all(std::fs::File::open(&packed[0]).unwrap()).unwrap();
    assert!(holds(&state, SHOWN), "the library keeps its state");
    assert!(!holds(&state, HIDDEN));
}

/// A result carrying state is keyed apart, so neither kind of build restores
/// the other's results, and a build with the mode off keys its results as
/// before.
#[test]
fn shared_incremental_and_plain_builds_do_not_restore_each_other() {
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());

    let plain = tempfile::tempdir().unwrap();
    let seed = build_with(
        project.path(),
        plain.path(),
        &reports.path().join("plain-seed.json"),
        &PLAIN,
    )
    .0;
    // A cold store has no predictions, so these compile unconsulted.
    assert_eq!(seed["hits"].as_u64(), Some(0), "{seed}");
    assert_eq!(compiler_invocations(&seed), 3, "{seed}");
    assert!(state_records(plain.path()).is_empty());
    fresh_runner(project.path(), plain.path());
    let off = build_with(
        project.path(),
        plain.path(),
        &reports.path().join("plain-off.json"),
        &[("MBX_SHARED_INCREMENTAL", "0"), ("CARGO_INCREMENTAL", "0")],
    )
    .0;
    assert_eq!(off["hits"].as_u64(), Some(3), "{off}");
    fresh_runner(project.path(), plain.path());
    let shared_on_plain = build_with(
        project.path(),
        plain.path(),
        &reports.path().join("shared-on-plain.json"),
        &SHARED,
    )
    .0;
    assert_eq!(
        shared_on_plain["hits"].as_u64(),
        Some(0),
        "{shared_on_plain}"
    );
    assert_eq!(
        shared_on_plain["shared_state_packed_units"].as_u64(),
        Some(3),
        "{shared_on_plain}"
    );

    let shared = tempfile::tempdir().unwrap();
    fresh_runner(project.path(), shared.path());
    build_with(
        project.path(),
        shared.path(),
        &reports.path().join("shared-seed.json"),
        &SHARED,
    );
    fresh_runner(project.path(), shared.path());
    let plain_on_shared = build_with(
        project.path(),
        shared.path(),
        &reports.path().join("plain-on-shared.json"),
        &PLAIN,
    )
    .0;
    assert_eq!(
        plain_on_shared["hits"].as_u64(),
        Some(0),
        "{plain_on_shared}"
    );
    assert_eq!(
        plain_on_shared["misses"].as_u64(),
        Some(3),
        "{plain_on_shared}"
    );
    assert_eq!(run_above(project.path()), "0");
}

#[test]
fn shared_incremental_compiles_an_edit_from_the_state_its_previous_result_carried() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    fresh_runner(project.path(), store.path());
    edit_base(project.path(), 21);
    let (edited, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("edited.json"),
        &SHARED,
    );
    assert_eq!(edited["hits"].as_u64(), Some(0), "{edited}");
    assert_restored(&edited, 3);
    assert!(
        !stderr.contains("incremental state from earlier"),
        "{stderr}"
    );
    for krate in ["base", "above"] {
        let states = incremental_states_of(store.path(), krate);
        assert_eq!(
            states.last().unwrap()["source"],
            "fetched",
            "{krate} should start from the fetched state: {states:?}"
        );
    }
    assert_eq!(run_above(project.path()), "42");
    assert_eq!(
        edited["shared_state_packed_units"].as_u64(),
        Some(3),
        "{edited}"
    );

    // A unit that kept state of its own uses it and fetches nothing.
    wipe_target(project.path());
    edit_base(project.path(), 7);
    let kept = build_with(
        project.path(),
        store.path(),
        &reports.path().join("kept.json"),
        &SHARED,
    )
    .0;
    assert_eq!(kept["hits"].as_u64(), Some(0), "{kept}");
    assert_eq!(
        kept["shared_state_packed_units"].as_u64(),
        Some(3),
        "{kept}"
    );
    assert_restored(&kept, 0);
    assert_eq!(
        incremental_states_of(store.path(), "base").last().unwrap()["source"],
        "existing"
    );
    assert_eq!(run_above(project.path()), "14");

    // What that build stored restores on the next fresh runner.
    fresh_runner(project.path(), store.path());
    let again = build_with(
        project.path(),
        store.path(),
        &reports.path().join("again.json"),
        &SHARED,
    )
    .0;
    assert_eq!(again["hits"].as_u64(), Some(3), "{again}");
    assert_eq!(compiler_invocations(&again), 0, "{again}");
    assert_eq!(run_above(project.path()), "14");
}

/// The state record is part of the result and the packed state goes with it,
/// so an imported bundle hands a fresh store's edit its state.
#[test]
fn a_cache_export_carries_incremental_state() {
    let store = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    let bundle = reports.path().join("bundle.tar");
    mbx_in(
        project.path(),
        store.path(),
        &["cache", "export", bundle.to_str().unwrap()],
    );
    mbx_in(
        project.path(),
        other.path(),
        &["cache", "import", bundle.to_str().unwrap()],
    );
    assert_eq!(state_records(other.path()).len(), 3);
    assert_eq!(packed_state_objects(other.path()).len(), 3);

    fresh_runner(project.path(), other.path());
    edit_base(project.path(), 21);
    let edited = build_with(
        project.path(),
        other.path(),
        &reports.path().join("edited.json"),
        &SHARED,
    )
    .0;
    assert_restored(&edited, 3);
    assert_eq!(run_above(project.path()), "42");
}

/// A packed state object whose bytes no longer match its name is not used:
/// the build says so once and compiles that unit without it. The others
/// still start from theirs.
///
/// The store itself reports the damaged object, once for each one it finds,
/// so this damages one.
#[test]
fn damaged_packed_state_warns_once_and_the_build_passes() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    let objects = packed_state_objects(store.path());
    assert_eq!(objects.len(), 3);
    let damaged = &objects[0];
    make_writable(damaged);
    let mut bytes = std::fs::read(damaged).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::write(damaged, bytes).unwrap();
    fresh_runner(project.path(), store.path());
    edit_base(project.path(), 21);
    let (edited, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("edited.json"),
        &SHARED,
    );
    let warnings: Vec<&str> = stderr
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains("warn"))
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    let name = damaged.file_name().unwrap().to_str().unwrap();
    assert!(
        warnings[0].contains(name.split('-').next().unwrap()),
        "{stderr}"
    );
    assert_restored(&edited, 2);
    assert_eq!(
        edited["shared_state_packed_units"].as_u64(),
        Some(3),
        "{edited}"
    );
    assert_eq!(run_above(project.path()), "42");
}

/// The objects in `store` that are small JSON records `keep` accepts.
fn json_objects(store: &Path, keep: impl Fn(&serde_json::Value) -> bool) -> Vec<PathBuf> {
    find_files(&store.join("actions/cas"), |path| {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.len() < 65_536)
    })
    .into_iter()
    .filter(|path| {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|value| keep(&value))
    })
    .collect()
}

/// Whether `value` is a tree directory with an entry named `name` in `kind`,
/// `files` or `directories`.
fn lists(value: &serde_json::Value, kind: &str, name: &str) -> bool {
    value[kind]
        .as_array()
        .is_some_and(|entries| entries.iter().any(|entry| entry["name"] == name))
}

/// Picks the store objects one eviction case removes.
type StoredObjectFilter = fn(&serde_json::Value) -> bool;

/// A previous result whose output tree, state directory or state record has
/// gone from the store, as eviction or expiry leaves it, offers no state. That
/// is not damage: the unit compiles in the mode from nothing, attaches new
/// state, and nothing is said.
#[test]
fn an_evicted_tree_or_state_record_is_absent_state_and_says_nothing() {
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let evictions: [(&str, StoredObjectFilter); 3] = [
        ("output tree", |value| {
            lists(value, "directories", ".mbx-incremental-state")
        }),
        ("state directory", |value| {
            lists(value, "files", "state.json") && value["files"].as_array().unwrap().len() == 1
        }),
        ("state record", |value| {
            value["format"] == "mbx-incremental-archive"
        }),
    ];
    for (label, evicted) in evictions {
        let store = tempfile::tempdir().unwrap();
        // The last store's target link, now dangling. Windows removes a link
        // to a directory as a directory.
        let target = project.path().join("target");
        if std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_symlink()) {
            #[cfg(windows)]
            std::fs::remove_dir(&target).unwrap();
            #[cfg(not(windows))]
            std::fs::remove_file(&target).unwrap();
        }
        edit_base(project.path(), 1);
        build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{label}-seed.json")),
            &SHARED,
        );
        let objects = json_objects(store.path(), evicted);
        assert_eq!(objects.len(), 3, "{label}: {objects:?}");
        make_writable(&store.path().join("actions/cas"));
        for object in objects {
            std::fs::remove_file(object).unwrap();
        }
        fresh_runner(project.path(), store.path());
        edit_base(project.path(), 21);
        let (edited, stderr) = build_with(
            project.path(),
            store.path(),
            &reports.path().join(format!("{label}-edited.json")),
            &SHARED,
        );
        assert!(warnings(&stderr).is_empty(), "{label}: {stderr}");
        assert_eq!(edited["hits"].as_u64(), Some(0), "{label}: {edited}");
        assert_restored(&edited, 0);
        assert_eq!(
            edited["shared_state_packed_units"].as_u64(),
            Some(3),
            "{label}: {edited}"
        );
        assert_eq!(run_above(project.path()), "42", "{label}");
    }
}

/// State packed at another checkout path is no use here. Each step runs on a
/// fresh runner, restoring only the store. The first build at the new path
/// says so once, compiles those units without state, and stores results whose
/// records name no state. The next build there finds that absent state, says
/// nothing, and attaches state of its own, which the build after it starts
/// from.
#[test]
fn state_from_another_checkout_path_warns_once_and_is_not_used() {
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();

    // 1. A build at the first root attaches state.
    write_shared_project(first.path());
    let (seed, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &SHARED,
    );
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(3),
        "{seed}"
    );
    assert_restored(&seed, 0);
    let there = state_records_at(store.path(), first.path());
    assert_eq!(there.len(), 3, "{there:#?}");
    assert!(
        there
            .iter()
            .all(|record| record["packed_state"].is_object()),
        "{there:#?}"
    );

    // 2. At the second root with changed sources, the fetched state is
    // another root's: one warning, no state used or attached, and records
    // that name none.
    write_shared_project(second.path());
    forget_private_state(store.path());
    edit_base(second.path(), 21);
    let (moved, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("moved.json"),
        &SHARED,
    );
    assert_eq!(
        stderr.matches("packed in another checkout path").count(),
        1,
        "{stderr}"
    );
    assert_eq!(warnings(&stderr).len(), 1, "{stderr}");
    assert_eq!(moved["hits"].as_u64(), Some(0), "{moved}");
    assert_restored(&moved, 0);
    assert_eq!(
        moved["shared_state_packed_units"].as_u64(),
        Some(0),
        "{moved}"
    );
    assert_eq!(run_above(second.path()), "42");
    // Records naming no state are identical, so the store holds one.
    let here = state_records_at(store.path(), second.path());
    assert!(!here.is_empty(), "{here:#?}");
    assert!(
        here.iter().all(|record| record["packed_state"].is_null()),
        "{here:#?}"
    );

    // 3. Changed again on a fresh runner: those records name no state, so
    // the build says nothing, compiles in the mode from nothing, and
    // attaches state.
    fresh_runner(second.path(), store.path());
    edit_base(second.path(), 7);
    let (empty, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("empty.json"),
        &SHARED,
    );
    assert!(warnings(&stderr).is_empty(), "{stderr}");
    assert_eq!(empty["hits"].as_u64(), Some(0), "{empty}");
    assert_restored(&empty, 0);
    assert_eq!(
        empty["shared_state_packed_units"].as_u64(),
        Some(3),
        "{empty}"
    );
    for krate in ["base", "above"] {
        let states = incremental_states_of(store.path(), krate);
        assert_eq!(
            states.last().unwrap()["source"],
            "cold",
            "{krate} should start from nothing: {states:?}"
        );
    }
    assert_eq!(run_above(second.path()), "14");

    // 4. Changed again on a fresh runner: the build starts from the state
    // the last one carried.
    fresh_runner(second.path(), store.path());
    edit_base(second.path(), 5);
    let (carried, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("carried.json"),
        &SHARED,
    );
    assert!(warnings(&stderr).is_empty(), "{stderr}");
    assert_eq!(carried["hits"].as_u64(), Some(0), "{carried}");
    assert_restored(&carried, 3);
    assert_eq!(run_above(second.path()), "10");
}

/// CI turns the mode on unless the setting turns it off.
/// Whether this rustc can be remapped: `-Zremap-cwd-prefix` carries state
/// only where rustc leaves a finished session untouched.
fn rustc_remaps_carried_state() -> bool {
    let output = Command::new("rustc").arg("-vV").output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let release = text
        .lines()
        .find_map(|line| line.strip_prefix("release: "))
        .unwrap();
    let mut numbers = release.split(['.', '-']);
    let prerelease = release.ends_with("-nightly") || release.ends_with("-dev");
    let major: u32 = numbers.next().unwrap().parse().unwrap();
    let minor: u32 = numbers.next().unwrap().parse().unwrap();
    (major, minor) > (1, 100) || ((major, minor) == (1, 100) && !prerelease)
}

#[test]
fn shared_incremental_any_path_carries_state_to_another_checkout() {
    if !rustc_remaps_carried_state() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let anywhere = [
        SHARED[0],
        SHARED[1],
        ("MBX_SHARED_INCREMENTAL_ANY_PATH", "1"),
    ];
    write_shared_project(first.path());
    add_unedited_module(first.path());
    let (seed, _) = build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &anywhere,
    );
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(3),
        "{seed}"
    );

    write_shared_project(second.path());
    forget_private_state(store.path());
    edit_base(second.path(), 21);
    add_unedited_module(second.path());
    let (moved, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("moved.json"),
        &anywhere,
    );
    assert!(warnings(&stderr).is_empty(), "{stderr}");
    assert_restored(&moved, 3);
    for krate in ["base", "above"] {
        let states = incremental_states_of(store.path(), krate);
        assert_eq!(
            states.last().unwrap()["source"],
            "fetched",
            "{krate} should start from the other checkout's state: {states:?}"
        );
    }
    assert_eq!(run_above(second.path()), "42");
    assert!(
        reused_objects(store.path(), "base") > 0,
        "rustc should reuse the unedited module's object"
    );
    // A program's native link is where macOS builds name the output directory
    // another way, which would change what rustc hashes for each checkout.
    // Linux programs rebuild across checkouts for some other reason.
    if cfg!(target_os = "macos") {
        assert!(
            reused_objects(store.path(), "above") > 0,
            "rustc should reuse the program's objects"
        );
    }
    // Cargo passed an absolute `--out-dir`, and the dep-info says so whatever
    // rustc itself was given.
    let mut directories = vec![second.path().join("target")];
    let mut outputs = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                directories.push(path);
            } else if name.starts_with("base-") && name.ends_with(".d") {
                let text = std::fs::read_to_string(path).unwrap();
                outputs.extend(
                    text.lines()
                        // `# env-dep:` comments can hold a colon too.
                        .filter(|line| !line.starts_with('#'))
                        .filter_map(|line| Some(line.split_once(": ")?.0.to_string())),
                );
            }
        }
    }
    assert!(
        !outputs.is_empty() && outputs.iter().all(|path| Path::new(path).is_absolute()),
        "{outputs:#?}"
    );

    // Without the setting the same store's results have other keys, and its
    // state is not this build's to use.
    fresh_runner(second.path(), store.path());
    let (plain, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("plain.json"),
        &SHARED,
    );
    assert_eq!(plain["hits"].as_u64(), Some(0), "{plain}");
    assert_restored(&plain, 0);
    assert!(warnings(&stderr).is_empty(), "{stderr}");
}

/// A program's debug info has rustc hash where each dependency is, which
/// differs between checkouts unless mbx names them alike.
#[test]
#[cfg(target_os = "linux")]
fn shared_incremental_any_path_reuses_a_programs_objects_in_another_checkout() {
    if !rustc_remaps_carried_state() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let anywhere = [
        SHARED[0],
        SHARED[1],
        ("MBX_SHARED_INCREMENTAL_ANY_PATH", "1"),
    ];
    let write = |project: &Path| {
        write_shared_project(project);
        add_unedited_module(project);
        let main = project.join("above/src/main.rs");
        let mut text = std::fs::read_to_string(&main).unwrap();
        text.push_str("pub mod untouched { pub fn value() -> u32 { 7 } }\n");
        std::fs::write(main, text).unwrap();
    };
    write(first.path());
    build_with(
        first.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &anywhere,
    );

    write(second.path());
    forget_private_state(store.path());
    edit_base(second.path(), 21);
    let (_, stderr) = build_with(
        second.path(),
        store.path(),
        &reports.path().join("moved.json"),
        &anywhere,
    );
    assert!(warnings(&stderr).is_empty(), "{stderr}");
    assert_eq!(run_above(second.path()), "42");
    assert!(
        reused_objects(store.path(), "above") > 0,
        "rustc should reuse the program's unedited module"
    );
    // The names rustc was given are gone with the compiler.
    let externs = store.path().join("incremental/.locks/externs");
    let left: Vec<_> = std::fs::read_dir(externs)
        .expect("the program was compiled against links")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The setting alone, in a local build: only an unedited compile carries its
/// state. Edits stay private, start in another checkout from the state of the
/// result that checkout restored, and pack nothing.
#[test]
fn any_path_alone_carries_only_the_state_of_unedited_compiles() {
    if !rustc_remaps_carried_state() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let build = |project: &Path, name: &str| {
        let (stats, stderr) = build_with(
            project,
            store.path(),
            &reports.path().join(name),
            &[("MBX_SHARED_INCREMENTAL_ANY_PATH", "1")],
        );
        assert!(warnings(&stderr).is_empty(), "{stderr}");
        stats
    };
    let assert_private = |stats: &serde_json::Value| {
        assert_eq!(compiled_incrementally(stats), 3, "{stats}");
        assert_eq!(count(stats, "shared_state_packed_units"), 0, "{stats}");
        assert_eq!(count(stats, "stored_bytes"), 0, "{stats}");
    };
    for checkout in [&first, &second] {
        write_shared_project(checkout.path());
        add_unedited_module(checkout.path());
    }

    let seed = build(first.path(), "seed.json");
    assert_eq!(count(&seed, "shared_state_packed_units"), 3, "{seed}");
    let packed = named_packed_state(store.path());

    let warm = build(second.path(), "warm.json");
    assert_eq!(count(&warm, "hits"), 3, "{warm}");
    assert_restored(&warm, 0);

    // A new file changes the inputs recorded for the crate, so the store's
    // previous result for it is now this private edit.
    std::fs::write(
        first.path().join("base/src/added.rs"),
        "pub fn added() {}\n",
    )
    .unwrap();
    edit_base(first.path(), 5);
    let source = first.path().join("base/src/lib.rs");
    let text = std::fs::read_to_string(&source).unwrap();
    std::fs::write(&source, format!("{text}pub mod added;\n")).unwrap();
    let beside = build(first.path(), "beside.json");
    assert_private(&beside);
    assert_restored(&beside, 0);
    assert_eq!(run_above(first.path()), "10");

    edit_base(second.path(), 21);
    add_unedited_module(second.path());
    let edited = build(second.path(), "edited.json");
    assert_private(&edited);
    assert_restored(&edited, 3);
    for krate in ["base", "above"] {
        let states = incremental_states_of(store.path(), krate);
        assert_eq!(states.last().unwrap()["source"], "fetched", "{states:?}");
    }
    assert_eq!(run_above(second.path()), "42");
    assert!(
        reused_objects(store.path(), "base") > 0,
        "rustc should reuse the unedited module's object"
    );

    edit_base(second.path(), 22);
    add_unedited_module(second.path());
    let again = build(second.path(), "again.json");
    assert_private(&again);
    assert_restored(&again, 0);
    assert_eq!(run_above(second.path()), "44");
    assert_eq!(named_packed_state(store.path()), packed);
}

/// A build with the setting off restores another result, so the one remembered
/// for the next edit no longer holds.
#[test]
fn a_restore_without_any_path_forgets_the_result_remembered_with_it() {
    if !rustc_remaps_carried_state() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(first.path());
    write_shared_project(second.path());
    let build = |project: &Path, any_path: &str| {
        if project.join("target").exists() {
            wipe_target(project);
        }
        let (stats, _) = build_with(
            project,
            store.path(),
            &reports.path().join("stats.json"),
            &[("MBX_SHARED_INCREMENTAL_ANY_PATH", any_path)],
        );
        stats
    };
    // Units whose churn record remembers a restored result.
    let remembered = || {
        find_files(&store.path().join("incremental"), |path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .into_iter()
        .filter_map(|path| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).ok()?).ok()
        })
        .filter(|record| !record["restored"].is_null())
        .count()
    };
    build(first.path(), "1");
    build(first.path(), "0");
    assert_eq!(remembered(), 0);

    let on = build(second.path(), "1");
    assert_eq!(count(&on, "hits"), 3, "{on}");
    assert_eq!(remembered(), 3);
    let off = build(second.path(), "0");
    assert_eq!(count(&off, "hits"), 3, "{off}");
    assert_eq!(remembered(), 0);
}

/// `shared_incremental = false` stores nothing compiled with state, whatever
/// the other setting says.
#[test]
fn any_path_carries_nothing_with_shared_incremental_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let (stats, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("off.json"),
        &[PLAIN[0], ("MBX_SHARED_INCREMENTAL_ANY_PATH", "1")],
    );
    assert_eq!(count(&stats, "shared_state_packed_units"), 0, "{stats}");
    assert_eq!(private_state_files(store.path()), 0);
    assert!(state_records(store.path()).is_empty());
}

/// A crate that reads the variable mbx sets for the flag must see the build's
/// environment, so it compiles again without the remap.
#[test]
fn shared_incremental_any_path_hides_its_bootstrap_variable() {
    if !rustc_remaps_carried_state() {
        return;
    }
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let anywhere = [
        SHARED[0],
        SHARED[1],
        ("MBX_SHARED_INCREMENTAL_ANY_PATH", "1"),
    ];
    write_shared_project(project.path());
    std::fs::write(
        project.path().join("above/src/main.rs"),
        "fn main() { println!(\"{:?}\", option_env!(\"RUSTC_BOOTSTRAP\")); }\n",
    )
    .unwrap();
    // A crate that does not compile while the variable is set.
    std::fs::write(
        project.path().join("base/src/lib.rs"),
        "const _: () = assert!(option_env!(\"RUSTC_BOOTSTRAP\").is_none());\n\
         pub fn value() -> u32 { 0 }\n",
    )
    .unwrap();
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &anywhere,
    );
    assert_eq!(run_above(project.path()), "None");
}

/// Until Cargo has heard of the metadata, a crate whose state cannot be removed
/// can still be compiled again.
#[cfg(unix)]
#[test]
fn shared_incremental_any_path_compiles_again_when_state_cannot_be_removed() {
    // A nightly needs no variable for the flag, so nothing is held back.
    let version = Command::new("rustc").arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    if !rustc_remaps_carried_state() || version.contains("-nightly") || version.contains("-dev") {
        return;
    }
    let environment = [
        SHARED[0],
        SHARED[1],
        ("MBX_SHARED_INCREMENTAL_ANY_PATH", "1"),
    ];
    let Some((compiled, succeeded, stderr)) =
        build_with_state_that_cannot_be_removed("", &environment)
    else {
        return;
    };
    assert_eq!(compiled, "compiled\ncompiled\n", "{stderr}");
    assert!(succeeded, "{stderr}");
}

#[test]
fn shared_incremental_is_on_in_ci_unless_turned_off() {
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());

    let on = tempfile::tempdir().unwrap();
    let (stats, stderr) = build_with(
        project.path(),
        on.path(),
        &reports.path().join("on.json"),
        &[("CI", "true"), ("CARGO_INCREMENTAL", "0")],
    );
    assert_eq!(
        stats["shared_state_packed_units"].as_u64(),
        Some(3),
        "{stats}"
    );
    assert_eq!(state_records(on.path()).len(), 3);
    assert!(
        stderr.contains(
            "mbx[cache]: incremental state: 0 compilations started from this checkout's earlier state, 0 from fetched state"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(", 3 started empty; 3 units packed"),
        "{stderr}"
    );

    let off = tempfile::tempdir().unwrap();
    fresh_runner(project.path(), off.path());
    let (stats, stderr) = build_with(
        project.path(),
        off.path(),
        &reports.path().join("off.json"),
        &[
            ("CI", "true"),
            ("MBX_SHARED_INCREMENTAL", "0"),
            ("CARGO_INCREMENTAL", "0"),
        ],
    );
    assert_eq!(
        stats["shared_state_packed_units"].as_u64(),
        Some(0),
        "{stats}"
    );
    assert_eq!(compiled_incrementally(&stats), 0, "{stats}");
    assert!(state_records(off.path()).is_empty());
    assert!(!stderr.contains("incremental state:"), "{stderr}");
}

/// In CI, asking for eager incremental reuse alone turns the mode on, the same
/// as saying nothing.
#[test]
fn ci_with_only_eager_incremental_set_turns_shared_incremental_on() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let settings = [("CI", "true"), ("MBX_EAGER_INCREMENTAL", "1")];
    let (seed, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &settings,
    );
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(3),
        "{seed}"
    );
    assert_eq!(state_records(store.path()).len(), 3);

    fresh_runner(project.path(), store.path());
    edit_base(project.path(), 21);
    let (edited, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("edited.json"),
        &settings,
    );
    assert_restored(&edited, 3);
    assert_eq!(run_above(project.path()), "42");
}

/// A library a build script links and a binary linking it as well.
pub(super) fn write_converging_project(directory: &Path) {
    std::fs::create_dir_all(directory.join("convlib/src")).unwrap();
    std::fs::create_dir_all(directory.join("app/src")).unwrap();
    std::fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nmembers = [\"convlib\", \"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("convlib/Cargo.toml"),
        "[package]\nname = \"convlib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("convlib/src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nconvlib = { path = \"../convlib\" }\n\n[build-dependencies]\nconvlib = { path = \"../convlib\" }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("app/build.rs"),
        "fn main() { println!(\"cargo:rustc-env=ANSWER={}\", convlib::answer()); }\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("app/src/main.rs"),
        "fn main() { println!(\"{} {}\", env!(\"ANSWER\"), convlib::answer()); }\n",
    )
    .unwrap();
    generate_lockfile(directory);
}

/// Every compiled `libconvlib-*` file with extension `extension`, by name.
pub(super) fn convlib_outputs(project: &Path, extension: &str) -> BTreeMap<String, Vec<u8>> {
    let suffix = format!(".{extension}");
    find_files(&project.join("target"), |path| {
        file_name_is(path, |name| {
            name.starts_with("libconvlib-") && name.ends_with(&suffix)
        })
    })
    .into_iter()
    .map(|path| {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        (name, std::fs::read(path).unwrap())
    })
    .collect()
}

/// Forget every prediction of `krate`'s compilations, in the task manifests
/// and in the flight records they left, so its next build cannot look its
/// result up first. Returns how many manifest predictions went.
pub(super) fn forget_predictions_of(store: &Path, krate: &str) -> usize {
    let mut forgotten = Vec::new();
    for path in find_files(&store.join("actions/task-manifests/v1"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "bin" || extension == "json")
    }) {
        let Some(task) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(mut manifest) =
            mbx_cache_core::read_task_manifest(&store.join("actions"), task).unwrap()
        else {
            continue;
        };
        manifest.predictions.retain(|prediction| {
            let names_crate = serde_json::from_str::<serde_json::Value>(&prediction.payload)
                .ok()
                .is_some_and(|payload| payload["crate_name"] == krate);
            if names_crate {
                forgotten.push(prediction.invocation.hash.clone());
            }
            !names_crate
        });
        mbx_cache_core::write_task_manifest(&store.join("actions"), &manifest).unwrap();
    }
    let flights = store.join("scheduler/inflight");
    if flights.exists() {
        for flight in find_files(&flights, |path| {
            path.extension()
                .is_some_and(|extension| extension == "prediction")
        }) {
            let name = flight.file_name().unwrap().to_str().unwrap().to_string();
            if forgotten
                .iter()
                .any(|hash| name == format!("rustc-{hash}.prediction"))
            {
                std::fs::remove_file(flight).unwrap();
            }
        }
    }
    forgotten.len()
}

/// The `(crate_name, unit_kind, outcome)` of every compilation the latest
/// session recorded.
pub(super) fn latest_session_actions(store: &Path) -> Vec<(String, String, String)> {
    let mut streams = find_files(&store.join("actions/sessions/v1"), |path| {
        path.extension()
            .is_some_and(|extension| extension == "jsonl")
    });
    streams.sort();
    std::fs::read_to_string(streams.pop().expect("a build should record a session"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["type"] == "action")
        .filter_map(|event| {
            Some((
                event["crate_name"].as_str()?.to_string(),
                event["unit_kind"].as_str().unwrap_or_default().to_string(),
                event["outcome"]["kind"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// A unit that compiles without looking its result up first -- as one whose
/// prediction a CI runner lacks does -- compiles incrementally, and its rlib
/// then differs byte for byte from the one the store kept for the same key.
/// The outputs converge on the stored result, so the build script and the
/// binary linking the library still hit.
#[test]
fn a_compile_beside_a_stored_result_converges_so_dependents_hit() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_converging_project(project.path());
    let settings = [("CI", "true"), ("CARGO_INCREMENTAL", "0")];
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("first.json"),
        &settings,
    );
    let stored_rlibs = convlib_outputs(project.path(), "rlib");
    let stored_rmetas = convlib_outputs(project.path(), "rmeta");
    assert!(!stored_rlibs.is_empty());

    // A fresh checkout at the same path, on a runner whose cache lacks the
    // library's predictions but still holds its results.
    fresh_runner(project.path(), store.path());
    assert!(forget_predictions_of(store.path(), "convlib") > 0);
    build_with(
        project.path(),
        store.path(),
        &reports.path().join("second.json"),
        &settings,
    );

    let actions = latest_session_actions(store.path());
    let outcomes_of = |krate: &str, kind: &str| {
        actions
            .iter()
            .filter(|(name, unit_kind, _)| name == krate && unit_kind == kind)
            .map(|(_, _, outcome)| outcome.clone())
            .collect::<Vec<_>>()
    };
    let convlib = outcomes_of("convlib", "lib");
    assert!(!convlib.is_empty(), "{actions:?}");
    assert!(
        convlib.iter().all(|outcome| outcome != "hit"),
        "the library should compile without its prediction: {actions:?}"
    );
    assert_eq!(convlib_outputs(project.path(), "rlib"), stored_rlibs);
    assert_eq!(convlib_outputs(project.path(), "rmeta"), stored_rmetas);
    assert_eq!(
        outcomes_of("build_script_build", "build-script"),
        ["hit"],
        "{actions:?}"
    );
    assert_eq!(outcomes_of("app", "bin"), ["hit"], "{actions:?}");

    let output = Command::new(
        project
            .path()
            .join(format!("target/debug/app{}", std::env::consts::EXE_SUFFIX)),
    )
    .output()
    .expect("the built binary should run");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42 42");
}

/// Turning the mode off in CI while asking for eager reuse is eager reuse as
/// released: units keep private state, their results stay private, and no
/// state record is stored.
#[test]
fn ci_with_shared_incremental_off_and_eager_on_keeps_released_eager_reuse() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let settings = [
        ("CI", "true"),
        ("MBX_SHARED_INCREMENTAL", "0"),
        ("MBX_EAGER_INCREMENTAL", "1"),
    ];
    let (seed, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &settings,
    );
    assert_eq!(compiled_incrementally(&seed), 3, "{seed}");
    assert_eq!(seed["stored_bytes"].as_u64(), Some(0), "{seed}");
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(0),
        "{seed}"
    );
    assert!(state_records(store.path()).is_empty());
    assert!(private_state_files(store.path()) > 0);
    assert!(
        stderr.contains(", 0 from fetched state (0 B fetched"),
        "{stderr}"
    );
    assert!(
        stderr.contains(", 3 started empty; 0 units packed"),
        "{stderr}"
    );

    // A runner that kept the cache directory, as a persistent CI volume does,
    // starts the edited crates from the state this checkout kept. Nothing is
    // fetched or packed, and the summary still says the state was used.
    wipe_target(project.path());
    edit_base(project.path(), 7);
    let (kept, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("kept.json"),
        &settings,
    );
    let existing = kept["private_state_existing_compilations"]
        .as_u64()
        .unwrap();
    assert!(existing > 0, "{kept}");
    assert_eq!(
        kept["shared_state_restored_compilations"].as_u64(),
        Some(0),
        "{kept}"
    );
    assert!(
        stderr.contains(&format!(
            "mbx[cache]: incremental state: {existing} compilations started from this checkout's earlier state, 0 from fetched state"
        )),
        "{stderr}"
    );

    // Nothing was stored, so a fresh runner compiles everything again.
    fresh_runner(project.path(), store.path());
    let (again, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("again.json"),
        &settings,
    );
    assert_eq!(again["hits"].as_u64(), Some(0), "{again}");
    assert_eq!(compiled_incrementally(&again), 3, "{again}");
    assert_restored(&again, 0);
}

/// The mode covers workspace units the eager plan compiles. A registry
/// dependency and a `--release` build are keyed and stored as without it, so
/// a build without the mode hits their results, and nothing carries state.
#[test]
fn registry_dependencies_and_release_builds_carry_no_state() {
    let project = tempfile::tempdir().unwrap();
    let dependency = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let package = dependency
        .path()
        .join("registry/src/fixture/external-0.1.0");
    write_named_project(&package, "external");
    write_project(project.path());
    let manifest = project.path().join("Cargo.toml");
    let mut contents = std::fs::read_to_string(&manifest).unwrap();
    contents.push_str(&format!(
        "\n[dependencies]\nexternal = {{ path = {:?} }}\n",
        package.to_str().unwrap()
    ));
    std::fs::write(manifest, contents).unwrap();
    generate_lockfile(project.path());
    let home = ("CARGO_HOME", dependency.path().to_str().unwrap());
    let shared = [SHARED[0], SHARED[1], home];
    let plain = [PLAIN[0], PLAIN[1], home];

    let store = tempfile::tempdir().unwrap();
    let (seed, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("seed.json"),
        &shared,
    );
    // Only the workspace crate carries state.
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(1),
        "{seed}"
    );
    assert_eq!(state_records(store.path()).len(), 1);
    fresh_runner(project.path(), store.path());
    let (without, _) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("without.json"),
        &plain,
    );
    assert_eq!(without["hits"].as_u64(), Some(1), "{without}");
    assert_eq!(without["misses"].as_u64(), Some(1), "{without}");

    let store = tempfile::tempdir().unwrap();
    wipe_target(project.path());
    let release = |name: &str, settings: &[(&str, &str)]| {
        cargo_with(
            project.path(),
            store.path(),
            &reports.path().join(name),
            &["build", "--offline", "--release"],
            settings,
        )
        .0
    };
    let seed = release("release-seed.json", &shared);
    assert_eq!(seed["hits"].as_u64(), Some(0), "{seed}");
    assert!(seed["stored_bytes"].as_u64().unwrap() > 0, "{seed}");
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(0),
        "{seed}"
    );
    assert_eq!(compiled_incrementally(&seed), 0, "{seed}");
    assert!(state_records(store.path()).is_empty());
    fresh_runner(project.path(), store.path());
    let without = release("release-without.json", &plain);
    assert_eq!(without["hits"].as_u64(), Some(2), "{without}");
    assert_eq!(without["misses"].as_u64(), Some(0), "{without}");
}

/// Verification compiles without incremental state, so it turns the mode off
/// and stores results under the keys a build without the mode uses.
#[test]
fn verification_turns_shared_incremental_off() {
    let store = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());
    let mut verifying = SHARED.to_vec();
    verifying.push(("MBX_VERIFY", "1"));
    let (verified, stderr) = build_with(
        project.path(),
        store.path(),
        &reports.path().join("verify.json"),
        &verifying,
    );
    assert_eq!(compiled_incrementally(&verified), 0, "{verified}");
    assert_eq!(
        verified["shared_state_packed_units"].as_u64(),
        Some(0),
        "{verified}"
    );
    assert_eq!(count(&verified, "divergences"), 0, "{verified}\n{stderr}");
    assert!(state_records(store.path()).is_empty());

    fresh_runner(project.path(), store.path());
    let plain = build_with(
        project.path(),
        store.path(),
        &reports.path().join("plain.json"),
        &PLAIN,
    )
    .0;
    assert_eq!(plain["hits"].as_u64(), Some(3), "{plain}");
}

/// Enough of an S3 bucket on loopback for mbx's remote cache: objects read
/// with GET and written with PUT, honoring the conditional write headers.
struct Bucket {
    endpoint: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    writes: Arc<AtomicUsize>,
}

impl Bucket {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let objects = Arc::new(Mutex::new(BTreeMap::new()));
        let writes = Arc::new(AtomicUsize::new(0));
        let (served, counted) = (objects.clone(), writes.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (objects, writes) = (served.clone(), counted.clone());
                std::thread::spawn(move || serve(stream, &objects, &writes));
            }
        });
        Self {
            endpoint: format!("http://{address}"),
            objects,
            writes,
        }
    }

    /// Settings reaching this bucket in `mode`, with `extra` on top.
    fn settings<'a>(
        &'a self,
        mode: &'a str,
        extra: &[(&'a str, &'a str)],
    ) -> Vec<(&'a str, &'a str)> {
        let mut settings = vec![
            ("MBX_REMOTE_URL", "s3://fixture/cache"),
            ("MBX_REMOTE_NAMESPACE", "fixture/shared-state"),
            ("MBX_REMOTE_S3_ENDPOINT", self.endpoint.as_str()),
            ("MBX_REMOTE_S3_REGION", "us-east-1"),
            ("MBX_REMOTE_S3_FORCE_PATH_STYLE", "true"),
            ("MBX_REMOTE_MODE", mode),
            ("MBX_REMOTE_TRUST_WRITES", "true"),
            ("AWS_ACCESS_KEY_ID", "fixture"),
            ("AWS_SECRET_ACCESS_KEY", "fixture"),
        ];
        settings.extend_from_slice(extra);
        settings
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Whether the bucket holds an object whose key ends in one of `names`'
    /// hashes.
    fn holds(&self, name: &str) -> bool {
        let hash = name.split('-').next().unwrap();
        self.objects
            .lock()
            .unwrap()
            .keys()
            .any(|key| key.contains(hash))
    }
}

fn serve(stream: TcpStream, objects: &Mutex<BTreeMap<String, Vec<u8>>>, writes: &AtomicUsize) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
        let mut words = request.split_whitespace();
        let method = words.next().unwrap_or_default().to_string();
        let key = words
            .next()
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap()
            .to_string();
        let mut length = 0;
        let mut if_none_match = None;
        let mut if_match = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let value = value.trim().to_string();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.parse().unwrap(),
                    "if-none-match" => if_none_match = Some(value),
                    "if-match" => if_match = Some(value),
                    _ => {}
                }
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let tag = |bytes: &[u8]| {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut hasher);
            format!("\"{:016x}\"", hasher.finish())
        };
        let error = |code: &str| {
            format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{code}</Message></Error>")
                .into_bytes()
        };
        let (status, etag, payload) = {
            let mut objects = objects.lock().unwrap();
            match method.as_str() {
                "GET" => match objects.get(&key) {
                    Some(bytes) => ("200 OK", Some(tag(bytes)), bytes.clone()),
                    None => ("404 Not Found", None, error("NoSuchKey")),
                },
                "PUT" => {
                    let current = objects.get(&key).map(|bytes| tag(bytes));
                    let refused = (if_none_match.as_deref() == Some("*") && current.is_some())
                        || if_match.is_some_and(|wanted| current.as_ref() != Some(&wanted));
                    if refused {
                        ("412 Precondition Failed", None, error("PreconditionFailed"))
                    } else {
                        writes.fetch_add(1, Ordering::SeqCst);
                        let etag = tag(&body);
                        objects.insert(key, body);
                        ("200 OK", Some(etag), Vec::new())
                    }
                }
                // No `Last-Modified`, so no blob looks old enough to rewrite.
                "HEAD" => match objects.get(&key) {
                    Some(bytes) => ("200 OK", Some(tag(bytes)), Vec::new()),
                    None => ("404 Not Found", None, Vec::new()),
                },
                _ => ("405 Method Not Allowed", None, error("MethodNotAllowed")),
            }
        };
        let mut response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", payload.len());
        if let Some(etag) = etag {
            response.push_str(&format!("ETag: {etag}\r\n"));
        }
        response.push_str("\r\n");
        if writer.write_all(response.as_bytes()).is_err() || writer.write_all(&payload).is_err() {
            return;
        }
    }
}

/// A fresh runner with an empty store fetches the previous result, its state
/// record and its packed state from the remote, and compiles the edit from
/// that state. A read-only remote serves it the same and is left unchanged.
#[test]
fn a_fresh_store_fetches_incremental_state_from_the_remote() {
    let bucket = Bucket::start();
    let project = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    write_shared_project(project.path());

    let seeded = tempfile::tempdir().unwrap();
    let (seed, stderr) = build_with(
        project.path(),
        seeded.path(),
        &reports.path().join("seed.json"),
        &bucket.settings("read-write", &SHARED),
    );
    assert_eq!(
        seed["shared_state_packed_units"].as_u64(),
        Some(3),
        "{seed}\n{stderr}"
    );
    let packed = named_packed_state(seeded.path());
    assert_eq!(packed.len(), 3);
    assert!(
        packed.iter().all(|name| bucket.holds(name)),
        "the packed state is uploaded: {packed:?}\n{stderr}"
    );

    // A read-only remote.
    let reader = tempfile::tempdir().unwrap();
    fresh_runner(project.path(), reader.path());
    edit_base(project.path(), 21);
    let before = bucket.writes();
    let (read, stderr) = build_with(
        project.path(),
        reader.path(),
        &reports.path().join("read.json"),
        &bucket.settings("read-only", &SHARED),
    );
    assert_restored(&read, 3);
    assert!(
        !stderr.contains("incremental state from earlier"),
        "{stderr}"
    );
    assert_eq!(bucket.writes(), before, "a read-only remote is not written");
    let states = incremental_states_of(reader.path(), "base");
    assert_eq!(states.last().unwrap()["source"], "fetched", "{states:?}");
    assert_eq!(run_above(project.path()), "42");

    // The same read in CI starts from the state too, but packs none: nothing
    // it packed could be published.
    let job = tempfile::tempdir().unwrap();
    fresh_runner(project.path(), job.path());
    edit_base(project.path(), 30);
    let mut settings = bucket.settings("read-only", &SHARED);
    settings.push(("CI", "true"));
    let (in_ci, stderr) = build_with(
        project.path(),
        job.path(),
        &reports.path().join("ci.json"),
        &settings,
    );
    assert_restored(&in_ci, 3);
    assert_eq!(
        in_ci["shared_state_packed_units"].as_u64(),
        Some(0),
        "{in_ci}\n{stderr}"
    );
    assert!(!stderr.contains("incremental state was not"), "{stderr}");
    assert_eq!(bucket.writes(), before, "a read-only remote is not written");
    assert_eq!(run_above(project.path()), "60");

    // The job's own next edit starts from the state it kept privately.
    edit_base(project.path(), 31);
    build_with(
        project.path(),
        job.path(),
        &reports.path().join("ci-again.json"),
        &settings,
    );
    let states = incremental_states_of(job.path(), "base");
    assert_eq!(states.last().unwrap()["source"], "existing", "{states:?}");
    assert_eq!(run_above(project.path()), "62");

    // A read-write remote takes what the edit packed.
    let writer = tempfile::tempdir().unwrap();
    fresh_runner(project.path(), writer.path());
    edit_base(project.path(), 7);
    let (written, stderr) = build_with(
        project.path(),
        writer.path(),
        &reports.path().join("written.json"),
        &bucket.settings("read-write", &SHARED),
    );
    assert_restored(&written, 3);
    assert_eq!(run_above(project.path()), "14");
    let packed = named_packed_state(writer.path());
    assert!(
        packed.iter().all(|name| bucket.holds(name)),
        "the new packed state is uploaded: {packed:?}\n{stderr}"
    );
}
