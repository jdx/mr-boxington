// filetime deprecates these for std::fs::set_times, which needs Rust 1.99; the MSRV is 1.91.
#![allow(deprecated)]

use super::*;
use mbx_cache_core::{ActionPrediction, CacheFileNode, LocalActionCache};

fn store_object(store: &Path, contents: &[u8]) -> CacheDigest {
    let digest = CacheDigest::blake3(contents);
    LocalCas::new(store).store_bytes(&digest, contents).unwrap();
    digest
}

/// Backdate an object so eviction order is deterministic.
fn age(store: &Path, digest: &CacheDigest, age: Duration) {
    let path = LocalCas::new(store).path_for(digest).unwrap();
    let when = SystemTime::now() - age;
    let time = filetime::FileTime::from_system_time(when);
    crate::filetime_compat::set_file_times(path, time, time).unwrap();
}

/// Publish an action result whose output tree holds `outputs`.
fn store_result(store: &Path, name: &str, outputs: &[CacheDigest]) -> CacheDigest {
    let directory = CacheDirectory {
        directories: Vec::new(),
        files: outputs
            .iter()
            .enumerate()
            .map(|(index, digest)| CacheFileNode {
                digest: digest.clone(),
                executable: false,
                mode: 0o644,
                name: format!("output-{index}"),
            })
            .collect(),
        symlinks: Vec::new(),
        version: 1,
    };
    let encoded = serde_json::to_vec(&directory).unwrap();
    let output_root = store_object(store, &encoded);
    let action = store_object(store, name.as_bytes());
    LocalActionCache::new(store)
        .store(&RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: Some(output_root),
        })
        .unwrap();
    action
}

fn prediction(label: impl AsRef<[u8]>) -> ActionPrediction {
    let invocation = CacheDigest::blake3(label.as_ref());
    ActionPrediction {
        action: CacheDigest::blake3(invocation.hash.as_bytes()),
        invocation,
        adapter: "rustc".into(),
        payload: "{}".into(),
    }
}

/// Record a checkout of `identity` and the manifest that roots `actions`.
///
/// The agent only accepts predictions over its socket, so the manifest is
/// written here instead. The predictions come from the public type rather
/// than hand-rolled JSON, leaving only the two wrapper fields to drift --
/// and `mbx_cache_core`'s own tests write a manifest through the agent and
/// read it back with the same accessor this uses, so drift shows up there.
fn record_build(store: &Path, identity: &str, workspace_root: &Path, actions: &[CacheDigest]) {
    record_build_in_group(store, identity, workspace_root, actions, None);
}

fn record_build_in_group(
    store: &Path,
    identity: &str,
    workspace_root: &Path,
    actions: &[CacheDigest],
    group: Option<&str>,
) {
    record_checkout(
        store,
        identity,
        workspace_root,
        &workspace_root.join("target"),
    )
    .unwrap();
    let predictions = actions
        .iter()
        .enumerate()
        .map(|(index, action)| ActionPrediction {
            invocation: CacheDigest::blake3(format!("{identity}-{index}").as_bytes()),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        })
        .collect::<Vec<_>>();
    let manifest = serde_json::json!({
        "version": 1,
        "task": identity,
        "predictions": &predictions,
    });
    let path = store
        .join("task-manifests")
        .join("v1")
        .join(format!("{identity}.json"));
    write_atomic(&path, &serde_json::to_vec(&manifest).unwrap()).unwrap();
    let run = CacheDigest::blake3(format!("run-{identity}-{group:?}-{actions:?}").as_bytes()).hash;
    record_build_receipt(store, &run, identity, workspace_root, group, predictions).unwrap();
}

#[test]
fn gc_drops_old_receipts_of_deleted_workspaces_only() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let live = directory.path().join("live");
    let gone = directory.path().join("gone");
    let fresh = directory.path().join("fresh");
    std::fs::create_dir_all(&live).unwrap();
    let identity = "b".repeat(64);
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"invocation"),
        action: CacheDigest::blake3(b"action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    for workspace in [&live, &gone, &fresh] {
        record_build_receipt(
            &store,
            &CacheDigest::blake3(b"run").hash,
            &identity,
            workspace,
            None,
            vec![prediction.clone()],
        )
        .unwrap();
    }
    // Backdate all but the one that just built, as if from yesterday.
    let backdate = |workspace: &Path, version: u8| {
        let path = latest_receipt_path(&store, workspace);
        let mut receipt: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        receipt["completed_nanos"] = 1_000_000_000u64.into();
        receipt["version"] = version.into();
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let long_ago = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        crate::filetime_compat::set_file_times(&path, long_ago, long_ago).unwrap();
    };
    backdate(&live, 1);
    backdate(&gone, 1);
    let unsupported = directory.path().join("unsupported");
    record_build_receipt(
        &store,
        &CacheDigest::blake3(b"run").hash,
        &identity,
        &unsupported,
        None,
        vec![prediction],
    )
    .unwrap();
    backdate(&unsupported, 99);
    // An identical rebuild leaves the receipt old but refreshes the record.
    let rebuilt = directory.path().join("rebuilt");
    record_build_receipt(
        &store,
        &CacheDigest::blake3(b"run").hash,
        &identity,
        &rebuilt,
        None,
        vec![ActionPrediction {
            invocation: CacheDigest::blake3(b"invocation"),
            action: CacheDigest::blake3(b"action"),
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    )
    .unwrap();
    // Only the date inside is old, as after an identical rebuild, which
    // touches the file instead of rewriting it.
    let path = latest_receipt_path(&store, &rebuilt);
    let mut receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    receipt["completed_nanos"] = 1_000_000_000u64.into();
    std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let stray = store.join("build-receipts/v1/checkouts/notes.json");
    std::fs::copy(latest_receipt_path(&store, &gone), &stray).unwrap();

    gc(&store, u64::MAX).unwrap();
    gc(&store, u64::MAX).unwrap();

    assert!(latest_receipt_path(&store, &live).exists());
    assert!(!latest_receipt_path(&store, &gone).exists());
    assert!(
        latest_receipt_path(&store, &fresh).exists(),
        "a receipt still within the export grace stays"
    );
    assert!(
        latest_receipt_path(&store, &rebuilt).exists(),
        "a receipt touched by a recent identical build stays"
    );
    assert!(
        latest_receipt_path(&store, &gone)
            .parent()
            .unwrap()
            .exists()
    );
    assert!(
        latest_receipt_path(&store, &unsupported).exists(),
        "a record of another version is left alone"
    );
}

#[test]
fn an_identical_receipt_is_left_standing() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let identity = "a".repeat(64);
    let workspace = Path::new("/workspace/app");
    let predictions = vec![ActionPrediction {
        invocation: CacheDigest::blake3(b"invocation"),
        action: CacheDigest::blake3(b"action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    }];
    let run = |name: &str| CacheDigest::blake3(name.as_bytes()).hash;
    record_build_receipt(
        store,
        &run("first"),
        &identity,
        workspace,
        None,
        predictions.clone(),
    )
    .unwrap();
    let path = latest_receipt_path(store, workspace);
    let written = std::fs::metadata(&path).unwrap();

    // Same predictions: only the timestamp would differ, so nothing is written.
    record_build_receipt(
        store,
        &run("second"),
        &identity,
        workspace,
        None,
        predictions.clone(),
    )
    .unwrap();
    let kept = std::fs::metadata(&path).unwrap();
    // The file is touched so pruning can tell when the checkout last built.
    assert!(kept.modified().unwrap() >= written.modified().unwrap());
    assert_eq!(kept.len(), written.len());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(kept.ino(), written.ino(), "the receipt was replaced");
    }

    // A different prediction set replaces it.
    let mut more = predictions;
    more.push(ActionPrediction {
        invocation: CacheDigest::blake3(b"other invocation"),
        action: CacheDigest::blake3(b"other action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    });
    record_build_receipt(
        store,
        &run("third"),
        &identity,
        workspace,
        None,
        more.clone(),
    )
    .unwrap();
    let receipt = read_build_receipt(&path).unwrap();
    assert_eq!(receipt.predictions, more);
}

#[test]
fn reports_an_empty_store() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(stats(directory.path()).unwrap(), StoreStats::default());
}

#[test]
fn lists_largest_entries_in_descending_order() {
    let directory = tempfile::tempdir().unwrap();
    store_object(directory.path(), b"small");
    store_object(directory.path(), b"a much larger object");

    let entries = largest(directory.path(), 1).unwrap();

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, "object");
    assert_eq!(entries[0].bytes, 20);
}

#[test]
fn verification_reports_a_corrupt_object() {
    let directory = tempfile::tempdir().unwrap();
    let digest = store_object(directory.path(), b"original");
    let path = LocalCas::new(directory.path()).path_for(&digest).unwrap();
    std::fs::write(&path, b"corrupt!").unwrap();

    let outcome = verify(directory.path()).unwrap();

    assert_eq!(outcome.checked_objects, 1);
    assert_eq!(outcome.problems, vec![path]);
}

#[test]
fn verification_reports_a_result_whose_objects_are_gone() {
    let directory = tempfile::tempdir().unwrap();
    let output = store_object(directory.path(), b"output");
    let action = store_result(directory.path(), "compile", std::slice::from_ref(&output));
    let result_path = LocalActionCache::new(directory.path())
        .path_for(&action)
        .unwrap();
    let cas = LocalCas::new(directory.path());
    std::fs::remove_file(cas.path_for(&action).unwrap()).unwrap();

    let outcome = verify(directory.path()).unwrap();

    assert_eq!(outcome.checked_action_results, 1);
    assert!(
        outcome.problems.contains(&result_path),
        "a result pointing at a missing object is a problem: {:?}",
        outcome.problems
    );
}

#[test]
fn inspection_ignores_in_progress_staging_paths() {
    let directory = tempfile::tempdir().unwrap();
    let action = store_result(directory.path(), "compile", &[]);
    let cas_path = LocalCas::new(directory.path()).path_for(&action).unwrap();
    let result_path = LocalActionCache::new(directory.path())
        .path_for(&action)
        .unwrap();
    let staging_file = tempfile::NamedTempFile::new_in(cas_path.parent().unwrap()).unwrap();
    std::fs::write(staging_file.path(), vec![b'x'; 1_024]).unwrap();
    let staging_directory = tempfile::tempdir_in(result_path.parent().unwrap()).unwrap();
    std::fs::write(
        staging_directory.path().join("result.json"),
        vec![b'x'; 2_048],
    )
    .unwrap();

    let entries = largest(directory.path(), 10).unwrap();
    let outcome = verify(directory.path()).unwrap();

    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .all(|entry| entry.path != staging_file.path())
    );
    assert!(
        entries
            .iter()
            .all(|entry| !entry.path.starts_with(staging_directory.path()))
    );
    assert_eq!(outcome.checked_objects, 2);
    assert_eq!(outcome.checked_action_results, 1);
    assert!(outcome.problems.is_empty());
}

#[test]
fn attributes_reachable_cache_bytes_to_a_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(directory.path(), b"artifact");
    let action = store_result(directory.path(), "compile", &[output]);
    record_build(directory.path(), &"a".repeat(64), &workspace, &[action]);

    let projects = projects(directory.path()).unwrap();

    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].workspace_root, workspace);
    assert_eq!(projects[0].identities, 1);
    assert!(projects[0].action_bytes > 0);
    assert!(projects[0].live);
}

/// Publish an action whose output tree nests `deep` one directory down beside
/// `shared` at the top.
fn store_nested_result(store: &Path, shared: &CacheDigest, deep: &CacheDigest) -> CacheDigest {
    let file = |digest: &CacheDigest, name: &str| CacheFileNode {
        digest: digest.clone(),
        executable: false,
        mode: 0o644,
        name: name.into(),
    };
    let child = store_object(
        store,
        &serde_json::to_vec(&CacheDirectory {
            directories: Vec::new(),
            files: vec![file(deep, "deep")],
            symlinks: Vec::new(),
            version: 1,
        })
        .unwrap(),
    );
    let output_root = store_object(
        store,
        &serde_json::to_vec(&CacheDirectory {
            directories: vec![mbx_cache_core::CacheDirectoryNode {
                digest: child,
                mode: 0o755,
                name: "nested".into(),
            }],
            files: vec![file(shared, "shared")],
            symlinks: Vec::new(),
            version: 1,
        })
        .unwrap(),
    );
    let action = store_object(store, b"nested");
    LocalActionCache::new(store)
        .store(&RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: Some(output_root),
        })
        .unwrap();
    action
}

#[test]
fn a_workspace_counts_each_reachable_object_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let whole = store.join("whole");
    let partial = store.join("partial");
    std::fs::create_dir_all(&whole).unwrap();
    std::fs::create_dir_all(&partial).unwrap();
    let shared = store_object(store, &[1; 1_000]);
    let deep = store_object(store, &[2; 10_000]);
    let nested = store_nested_result(store, &shared, &deep);
    let flat = store_result(store, "flat", std::slice::from_ref(&shared));
    // Two identities in one workspace reach `shared` through both actions.
    record_build(store, &"a".repeat(64), &whole, &[nested]);
    record_build(store, &"b".repeat(64), &whole, std::slice::from_ref(&flat));
    record_build(
        store,
        &"c".repeat(64),
        &partial,
        std::slice::from_ref(&flat),
    );
    let cas = LocalCas::new(store);
    let size = |path: PathBuf| std::fs::metadata(path).unwrap().len();
    let flat_output_root = LocalActionCache::new(store)
        .find(&flat)
        .unwrap()
        .unwrap()
        .output_root
        .unwrap();
    let flat_bytes = size(LocalActionCache::new(store).path_for(&flat).unwrap())
        + [&flat, &flat_output_root, &shared]
            .into_iter()
            .map(|digest| size(cas.path_for(digest).unwrap()))
            .sum::<u64>();

    let projects = projects(store).unwrap();
    let bytes = |workspace: &Path| {
        projects
            .iter()
            .find(|project| project.workspace_root == workspace)
            .unwrap()
            .action_bytes
    };

    assert_eq!(bytes(&whole), stats(store).unwrap().total_bytes());
    assert_eq!(bytes(&partial), flat_bytes);
}

#[test]
fn live_cache_bytes_leave_out_workspaces_that_are_gone() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let live = store.join("live");
    let gone = store.join("gone");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&gone).unwrap();
    let output = store_object(store, b"artifact");
    let action = store_result(store, "compile", &[output]);
    record_build(store, &"a".repeat(64), &live, std::slice::from_ref(&action));
    record_build(store, &"b".repeat(64), &gone, &[action]);
    std::fs::remove_dir(&gone).unwrap();

    let live_bytes = projects(store)
        .unwrap()
        .into_iter()
        .find(|project| project.workspace_root == live)
        .unwrap()
        .action_bytes;

    assert_eq!(live_project_cache_bytes(store).unwrap(), vec![live_bytes]);
}

#[test]
fn project_usage_excludes_expired_claims() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let action = store_result(directory.path(), "compile", &[]);
    let identity = "a".repeat(64);
    record_build(directory.path(), &identity, &workspace, &[action]);
    let stale = CheckoutRecord {
        version: CHECKOUT_RECORD_VERSION,
        workspace_root: workspace.clone(),
        target_dir: workspace.join("target"),
        updated_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - CHECKOUT_RETENTION.as_secs()
            - 1,
        volume: None,
    };
    write_atomic(
        &checkout_record_path(directory.path(), &identity, &workspace),
        &serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();

    let projects = projects(directory.path()).unwrap();

    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].workspace_root, workspace);
    assert_eq!(projects[0].identities, 0);
    assert_eq!(projects[0].action_bytes, 0);
    assert!(!projects[0].live);
}

#[cfg(unix)]
#[test]
fn project_usage_follows_a_recorded_target_symlink() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    let actual_target = directory.path().join("managed-target");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&actual_target).unwrap();
    std::fs::write(actual_target.join("artifact"), b"compiled").unwrap();
    symlink(&actual_target, workspace.join("target")).unwrap();
    record_build(directory.path(), &"a".repeat(64), &workspace, &[]);

    let projects = projects(directory.path()).unwrap();

    assert_eq!(projects[0].target_bytes, 8);
}

#[test]
fn a_checkout_with_no_target_directory_of_its_own_reports_none() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/main.c"), vec![0_u8; 4096]).unwrap();
    record_checkout(directory.path(), &"a".repeat(64), &workspace, &workspace).unwrap();

    let projects = projects(directory.path()).unwrap();

    assert_eq!(
        projects[0].target_bytes, 0,
        "a source tree is not build output, however large it is"
    );
}

#[test]
fn target_sizes_are_cached_by_recorded_path() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("artifact"), b"first").unwrap();
    let mut cache = BTreeMap::new();

    assert_eq!(cached_tree_bytes(&mut cache, &target), 5);
    std::fs::write(target.join("artifact"), b"changed after the walk").unwrap();
    assert_eq!(cached_tree_bytes(&mut cache, &target), 5);
}

#[test]
fn removes_only_the_requested_workspaces_checkout_claims() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    record_build(directory.path(), &"a".repeat(64), &first, &[]);
    record_build(directory.path(), &"b".repeat(64), &second, &[]);

    let outcome = remove_project(directory.path(), &first).unwrap();

    assert_eq!(outcome.removed_checkout_records, 1);
    let remaining = projects(directory.path()).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].workspace_root, second);
}

#[test]
fn exports_and_imports_the_last_builds_complete_closure() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    let identity = "a".repeat(64);
    record_build(
        source.path(),
        &identity,
        &workspace,
        std::slice::from_ref(&action),
    );
    let archive = source.path().join("build.tar");

    let exported = export_checkout(source.path(), &workspace, &archive).unwrap();
    let imported = import_archive(destination.path(), &archive).unwrap();

    assert_eq!(exported.actions, 1);
    assert_eq!(imported.actions, 1);
    assert_eq!(exported.objects, 3);
    assert_eq!(imported.objects, 3);
    assert!(
        LocalCas::new(destination.path())
            .find(&output)
            .unwrap()
            .is_some()
    );
    assert!(
        LocalActionCache::new(destination.path())
            .find(&action)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        task_manifest_actions(destination.path(), &identity).unwrap(),
        vec![action]
    );
}

#[test]
fn exports_and_imports_named_attachment_objects() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let action = store_result(source.path(), "compile action", &[]);
    record_build(source.path(), &"7".repeat(64), &workspace, &[action]);
    let attachment = store_object(source.path(), b"Cargo scheduler state");
    let additions = ExportAdditions {
        attachments: BTreeMap::from([("cargo-state-v1".into(), attachment.clone())]),
        objects: BTreeSet::from([attachment.clone()]),
    };
    let archive = source.path().join("build.tar");

    let exported = export_checkout_with(source.path(), &workspace, &archive, additions).unwrap();
    let imported = import_archive_with_attachments(destination.path(), &archive).unwrap();

    assert_eq!(exported.actions, 1);
    assert_eq!(
        imported.attachments.get("cargo-state-v1"),
        Some(&attachment)
    );
    assert!(
        LocalCas::new(destination.path())
            .find(&attachment)
            .unwrap()
            .is_some()
    );
}

#[test]
fn reports_the_targets_represented_by_a_group() {
    let store = tempfile::tempdir().unwrap();
    let first = store.path().join("first");
    let second = store.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let action = store_result(store.path(), "compile action", &[]);
    record_build_in_group(
        store.path(),
        &"6".repeat(64),
        &first,
        std::slice::from_ref(&action),
        Some("ci-job"),
    );
    record_build_in_group(
        store.path(),
        &"5".repeat(64),
        &second,
        &[action],
        Some("ci-job"),
    );

    assert_eq!(
        group_workspace_targets(store.path(), "ci-job").unwrap(),
        vec![
            WorkspaceTarget {
                workspace_root: first.clone(),
                target_dir: first.join("target"),
            },
            WorkspaceTarget {
                workspace_root: second.clone(),
                target_dir: second.join("target"),
            },
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn imports_sparse_files_emitted_by_the_exporter() {
    use std::io::{Seek, Write};

    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut contents = vec![0; 8 * 1024 * 1024];
    *contents.last_mut().unwrap() = 1;
    let output = CacheDigest::blake3(&contents);
    let output_path = LocalCas::new(source.path()).path_for(&output).unwrap();
    std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
    let mut sparse = std::fs::File::create(&output_path).unwrap();
    sparse.set_len(contents.len() as u64).unwrap();
    sparse.seek(std::io::SeekFrom::End(-1)).unwrap();
    sparse.write_all(&[1]).unwrap();
    drop(sparse);
    let action = store_result(
        source.path(),
        "sparse output",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"9".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let archive = source.path().join("sparse.tar");

    export_checkout(source.path(), &workspace, &archive).unwrap();
    let mut tar = tar::Archive::new(std::fs::File::open(&archive).unwrap());
    assert!(
        tar.entries()
            .unwrap()
            .any(|entry| entry.unwrap().header().entry_type().is_gnu_sparse()),
        "test fixture must exercise a GNU sparse tar entry"
    );
    import_archive(destination.path(), &archive).unwrap();

    assert_eq!(
        std::fs::read(LocalCas::new(destination.path()).path_for(&output).unwrap()).unwrap(),
        contents
    );
}

#[test]
fn export_refuses_an_incomplete_build_closure() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(source.path(), &"b".repeat(64), &workspace, &[action]);
    std::fs::remove_file(LocalCas::new(source.path()).path_for(&output).unwrap()).unwrap();
    let archive = source.path().join("incomplete.tar");

    let error = export_checkout(source.path(), &workspace, &archive).unwrap_err();

    assert!(
        error.to_string().contains("cache object is missing"),
        "{error:?}"
    );
    assert!(!archive.exists());
}

/// Replace the body of each named CAS object in `archive`, keeping its length
/// so that only the content digest is wrong.
fn corrupt_archive_objects(archive: &Path, targets: &[CacheDigest]) {
    use std::io::Read as _;

    let names = targets
        .iter()
        .map(|digest| {
            Path::new(CAS_DIR)
                .join(&digest.algorithm)
                .join(&digest.hash[..2])
                .join(format!("{}-{}", digest.hash, digest.size))
        })
        .collect::<BTreeSet<_>>();
    let mut members = Vec::new();
    {
        let mut source = tar::Archive::new(std::fs::File::open(archive).unwrap());
        for entry in source.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().into_owned();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            if names.contains(&path) {
                body = vec![b'x'; body.len()];
            }
            members.push((path, body));
        }
    }
    let mut builder = tar::Builder::new(std::fs::File::create(archive).unwrap());
    for (path, body) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, &path, body.as_slice())
            .unwrap();
    }
    builder.finish().unwrap();
}

/// Export one action whose output tree holds `outputs`, and return the archive.
fn export_outputs(source: &Path, outputs: &[CacheDigest]) -> PathBuf {
    let workspace = source.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let action = store_result(source, "compile action", outputs);
    record_build(
        source,
        &"c".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let archive = source.join("build.tar");
    export_checkout(source, &workspace, &archive).unwrap();
    archive
}

#[test]
fn exports_and_imports_a_directory_bundle() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    let identity = "d".repeat(64);
    record_build(
        source.path(),
        &identity,
        &workspace,
        std::slice::from_ref(&action),
    );
    let bundle = source.path().join("bundle");

    let exported = export_checkout_as(
        source.path(),
        &workspace,
        &bundle,
        ExportAdditions::default(),
        ExportForm::Directory,
    )
    .unwrap();
    assert!(bundle.join(EXPORT_MANIFEST).is_file());
    let imported = import_archive(destination.path(), &bundle).unwrap();

    assert_eq!(exported.objects, 3);
    assert_eq!(imported.objects, 3);
    assert!(
        LocalCas::new(destination.path())
            .find(&output)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        task_manifest_actions(destination.path(), &identity).unwrap(),
        vec![action]
    );
    // The bundle is consumed: its objects were moved, not copied.
    assert!(!bundle.exists(), "a directory bundle is removed on success");
}

#[test]
fn a_directory_export_replaces_only_an_empty_directory_or_a_bundle() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"e".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let bundle = source.path().join("bundle");
    let export = || {
        export_checkout_as(
            source.path(),
            &workspace,
            &bundle,
            ExportAdditions::default(),
            ExportForm::Directory,
        )
    };

    std::fs::create_dir(&bundle).unwrap();
    export().unwrap();
    assert!(bundle.join(EXPORT_MANIFEST).is_file());

    // An earlier bundle goes, with the objects only it held. So does one that
    // lost its manifest, or a job could never save over a broken restore.
    let stale = LocalCas::new(&bundle)
        .path_for(&CacheDigest::blake3(b"old run"))
        .unwrap();
    let add_stale = || {
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, b"old run").unwrap();
    };
    for manifest in [true, false] {
        add_stale();
        if !manifest {
            std::fs::remove_file(bundle.join(EXPORT_MANIFEST)).unwrap();
        }
        export().unwrap();
        assert!(!stale.exists());
        assert!(bundle.join(EXPORT_MANIFEST).is_file());
    }

    // One unrelated file is enough to leave all of it alone, wherever it is.
    add_stale();
    for name in [
        "notes.txt",
        "cas/notes.txt",
        "cas/v1/notes.txt",
        "cas/v1/blake3/notes.txt",
        "cas/v1/blake3/00/notes.txt",
        "cas/v2/notes",
        "cas/v1/blake3/zz/notes",
        "cas/v1/blake3/00/11/notes",
        "action-results/notes.json",
        "action-results/v1/blake3/00/notes.json",
        "photos/2026/cat.jpg",
    ] {
        let unrelated = bundle.join(name);
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(&unrelated, b"not a bundle").unwrap();
        let error = export().unwrap_err();
        assert!(error.to_string().contains("not part of"), "{error:?}");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"not a bundle");
        assert!(stale.exists());
        // Take away whatever it added, which may be a directory.
        std::fs::remove_file(&unrelated).unwrap();
        for parent in unrelated.ancestors().skip(1) {
            if std::fs::remove_dir(parent).is_err() {
                break;
            }
        }
    }
    export().unwrap();

    // The right name on the wrong kind of entry is no bundle either.
    std::fs::remove_dir_all(&bundle).unwrap();
    std::fs::create_dir(&bundle).unwrap();
    for name in ["cas", "action-results"] {
        std::fs::write(bundle.join(name), b"not a bundle").unwrap();
        assert!(export().is_err());
        assert_eq!(std::fs::read(bundle.join(name)).unwrap(), b"not a bundle");
        std::fs::remove_file(bundle.join(name)).unwrap();
    }
    std::fs::create_dir(bundle.join(EXPORT_MANIFEST)).unwrap();
    assert!(export().is_err());

    std::fs::remove_dir_all(&bundle).unwrap();
    std::fs::write(&bundle, b"a file").unwrap();
    let error = export().unwrap_err();
    assert!(error.to_string().contains("not a directory"), "{error:?}");
    assert_eq!(std::fs::read(&bundle).unwrap(), b"a file");
}

#[cfg(unix)]
#[test]
fn a_directory_export_refuses_a_link_even_with_a_trailing_slash() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    let link = directory.path().join("link");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    for spelling in ["link", "link/", "link/."] {
        let destination = directory.path().join(spelling);
        let error =
            write_directory_export(directory.path(), &destination, directory.path(), b"{}", &[])
                .unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error:?}");
        assert!(link.is_symlink() && target.is_dir(), "{spelling}");
    }
}

/// The destination is checked before the bundle is copied, which can take a
/// while, so publishing has to notice what was written there since.
#[test]
fn publishing_an_export_keeps_what_arrived_while_it_was_copied() {
    let directory = tempfile::tempdir().unwrap();
    let staged = directory.path().join("staged");
    let destination = directory.path().join("bundle");
    for bundle in [&staged, &destination] {
        std::fs::create_dir(bundle).unwrap();
        std::fs::write(bundle.join(EXPORT_MANIFEST), b"{}").unwrap();
    }
    let notes = destination.join("notes.txt");
    std::fs::write(&notes, b"not a bundle").unwrap();

    let error = publish_directory(&staged, &destination, directory.path()).unwrap_err();

    assert!(error.to_string().contains("holds notes.txt"), "{error:?}");
    assert_eq!(std::fs::read(&notes).unwrap(), b"not a bundle");
    // The folder it was moved to is not left behind.
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn import_refuses_a_directory_bundle_holding_a_symlink() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"f".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let bundle = source.path().join("bundle");
    export_checkout_as(
        source.path(),
        &workspace,
        &bundle,
        ExportAdditions::default(),
        ExportForm::Directory,
    )
    .unwrap();
    let secret = source.path().join("outside-the-bundle");
    std::fs::write(&secret, b"not part of any export").unwrap();
    std::os::unix::fs::symlink(&secret, bundle.join(CAS_DIR).join("blake3").join("link")).unwrap();

    let error = import_archive(destination.path(), &bundle).unwrap_err();

    assert!(error.to_string().contains("non-file entry"), "{error:?}");
    assert!(bundle.exists(), "a refused bundle is left alone");
}

#[cfg(unix)]
#[test]
fn import_refuses_a_directory_bundle_holding_a_hard_link() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"0".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let bundle = source.path().join("bundle");
    export_checkout_as(
        source.path(),
        &workspace,
        &bundle,
        ExportAdditions::default(),
        ExportForm::Directory,
    )
    .unwrap();
    let staged = bundle
        .join(CAS_DIR)
        .join(&output.algorithm)
        .join(&output.hash[..2])
        .join(format!("{}-{}", output.hash, output.size));
    let alias = source.path().join("alias");
    std::fs::hard_link(&staged, &alias).unwrap();

    let error = import_archive(destination.path(), &bundle).unwrap_err();

    assert!(error.to_string().contains("hard link"), "{error:?}");
}

#[test]
fn a_failed_directory_export_keeps_the_previous_bundle() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"1".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let bundle = source.path().join("bundle");
    export_checkout_as(
        source.path(),
        &workspace,
        &bundle,
        ExportAdditions::default(),
        ExportForm::Directory,
    )
    .unwrap();
    // Break the closure so the next export fails before it publishes.
    std::fs::remove_file(LocalCas::new(source.path()).path_for(&output).unwrap()).unwrap();

    let error = export_checkout_as(
        source.path(),
        &workspace,
        &bundle,
        ExportAdditions::default(),
        ExportForm::Directory,
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("cache object is missing"),
        "{error:?}"
    );
    assert!(
        bundle.join(EXPORT_MANIFEST).is_file(),
        "a failed export must leave the previous bundle in place"
    );
}

#[test]
fn import_rejects_an_object_whose_contents_were_tampered_with() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let archive = export_outputs(source.path(), std::slice::from_ref(&output));
    corrupt_archive_objects(&archive, std::slice::from_ref(&output));

    let error = import_archive(destination.path(), &archive).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("cache export is incomplete or corrupt"),
        "{error:?}"
    );
    assert!(
        format!("{error:?}").contains("failed digest verification"),
        "{error:?}"
    );
    // Nothing may be published from a closure that failed to verify.
    assert_eq!(stats(destination.path()).unwrap(), StoreStats::default());
}

#[test]
fn import_rejects_an_object_whose_length_changed() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let archive = export_outputs(source.path(), std::slice::from_ref(&output));
    // Truncating changes the length, which the walk catches before hashing.
    let staged = Path::new(CAS_DIR)
        .join(&output.algorithm)
        .join(&output.hash[..2])
        .join(format!("{}-{}", output.hash, output.size));
    let mut members = Vec::new();
    {
        use std::io::Read as _;
        let mut reader = tar::Archive::new(std::fs::File::open(&archive).unwrap());
        for entry in reader.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().into_owned();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            if path == staged {
                body.truncate(1);
            }
            members.push((path, body));
        }
    }
    let mut builder = tar::Builder::new(std::fs::File::create(&archive).unwrap());
    for (path, body) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, &path, body.as_slice())
            .unwrap();
    }
    builder.finish().unwrap();

    let error = import_archive(destination.path(), &archive).unwrap_err();

    assert!(
        format!("{error:?}").contains("failed digest verification"),
        "{error:?}"
    );
    assert_eq!(stats(destination.path()).unwrap(), StoreStats::default());
}

#[test]
fn import_names_the_same_corrupt_object_every_run() {
    let source = tempfile::tempdir().unwrap();
    let first = store_object(source.path(), b"first compiled artifact");
    let second = store_object(source.path(), b"second compiled artifact");
    let archive = export_outputs(source.path(), &[first.clone(), second.clone()]);
    corrupt_archive_objects(&archive, &[first.clone(), second.clone()]);
    // Staged objects share a prefix, so the lowest path is the lowest hash.
    let (lower, higher) = if first.hash < second.hash {
        (&first, &second)
    } else {
        (&second, &first)
    };

    let messages = (0..2)
        .map(|_| {
            let destination = tempfile::tempdir().unwrap();
            format!(
                "{:?}",
                import_archive(destination.path(), &archive).unwrap_err()
            )
        })
        .collect::<Vec<_>>();

    // Staging directories are named randomly, so the object named in the
    // message is the claim under test, not the message itself.
    for message in &messages {
        assert!(message.contains(&lower.hash), "{message:?}");
        assert!(!message.contains(&higher.hash), "{message:?}");
    }
}

#[test]
fn inspection_ignores_abandoned_import_staging() {
    let directory = tempfile::tempdir().unwrap();
    let live = store_object(directory.path(), b"live object");
    let abandoned = directory
        .path()
        .join(IMPORT_STAGING_DIR)
        .join("import-killed");
    let staged = abandoned.join(CAS_DIR).join("blake3").join("ab");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(
        staged.join(format!("{}-11", "a".repeat(64))),
        b"stale bytes",
    )
    .unwrap();

    let stats = stats(directory.path()).unwrap();
    let outcome = verify(directory.path()).unwrap();
    let entries = largest(directory.path(), 10).unwrap();

    assert_eq!(stats.objects, 1);
    assert_eq!(stats.object_bytes, live.size);
    assert_eq!(outcome.checked_objects, 1);
    assert!(outcome.problems.is_empty(), "{outcome:?}");
    assert_eq!(entries.len(), 1);
}

#[test]
fn gc_prunes_abandoned_import_staging() {
    let directory = tempfile::tempdir().unwrap();
    store_object(directory.path(), b"live object");
    let root = directory.path().join(IMPORT_STAGING_DIR);
    let killed = root.join("import-killed");
    let running = root.join("import-running");
    for staging in [&killed, &running] {
        std::fs::create_dir_all(staging.join(CAS_DIR)).unwrap();
        std::fs::write(staging.join(CAS_DIR).join("blob"), b"staged bytes").unwrap();
    }
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - IMPORT_STAGING_RETENTION - Duration::from_secs(60),
    );
    crate::filetime_compat::set_file_times(&killed, stale, stale).unwrap();

    gc(directory.path(), u64::MAX).unwrap();

    assert!(!killed.exists(), "an abandoned staging tree must be swept");
    assert!(running.exists(), "a fresh staging tree must be left alone");
}

#[test]
fn gc_prunes_abandoned_remote_downloads_and_previews_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let root = store.join(REMOTE_STAGING_DIR);
    let blob = root.join(".tmp-blob");
    let pack = root.join(".tmp-pack");
    let empty_pack = root.join(".tmp-empty");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::create_dir(&empty_pack).unwrap();
    std::fs::write(&blob, b"blob").unwrap();
    std::fs::write(pack.join("0"), b"first").unwrap();
    std::fs::write(pack.join("1"), b"second").unwrap();
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - REMOTE_STAGING_RETENTION - Duration::from_secs(60),
    );
    for path in [&blob, &pack, &pack.join("0"), &pack.join("1"), &empty_pack] {
        crate::filetime_compat::set_file_times(path, stale, stale).unwrap();
    }

    let preview = gc_dry_run(store, u64::MAX).unwrap();
    assert_eq!(
        preview,
        GcOutcome {
            removed_bytes: 15,
            ..GcOutcome::default()
        }
    );
    assert!(blob.is_file() && pack.join("0").is_file() && pack.join("1").is_file());
    assert!(empty_pack.is_dir());

    assert_eq!(gc(store, u64::MAX).unwrap(), preview);
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
    assert_eq!(gc(store, u64::MAX).unwrap().removed_bytes, 0);
}

#[test]
fn gc_preserves_fresh_and_unrecognized_remote_downloads() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let root = store.join(REMOTE_STAGING_DIR);
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - REMOTE_STAGING_RETENTION - Duration::from_secs(60),
    );
    let future =
        filetime::FileTime::from_system_time(SystemTime::now() + Duration::from_secs(3600));
    let fresh_pack = root.join(".tmp-fresh-pack");
    let fresh_member = root.join(".tmp-fresh-member");
    let unknown_member = root.join(".tmp-unknown-member");
    let nested = root.join(".tmp-nested");
    std::fs::create_dir_all(nested.join("0")).unwrap();
    for pack in [&fresh_pack, &fresh_member, &unknown_member] {
        std::fs::create_dir(pack).unwrap();
        std::fs::write(pack.join("0"), b"member").unwrap();
    }
    std::fs::write(unknown_member.join("unrecognized"), b"data").unwrap();
    for name in [".tmp-fresh", ".tmp-future", "unrecognized"] {
        std::fs::write(root.join(name), b"data").unwrap();
    }
    for path in [
        fresh_pack.join("0"),
        fresh_member,
        unknown_member.clone(),
        unknown_member.join("0"),
        unknown_member.join("unrecognized"),
        nested.clone(),
        nested.join("0"),
        root.join("unrecognized"),
    ] {
        crate::filetime_compat::set_file_times(path, stale, stale).unwrap();
    }
    crate::filetime_compat::set_file_times(root.join(".tmp-future"), future, future).unwrap();

    assert_eq!(gc(store, u64::MAX).unwrap().removed_bytes, 0);
    for name in [
        ".tmp-fresh",
        ".tmp-future",
        "unrecognized",
        ".tmp-fresh-pack/0",
        ".tmp-fresh-member/0",
        ".tmp-unknown-member/0",
        ".tmp-unknown-member/unrecognized",
        ".tmp-nested/0",
    ] {
        assert!(root.join(name).exists(), "{name} must survive GC");
    }
}

#[cfg(unix)]
#[test]
fn gc_skips_symlinks_in_remote_staging() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let outside = tempfile::tempdir().unwrap();
    let blob = outside.path().join(".tmp-blob");
    let root = store.join(REMOTE_STAGING_DIR);
    std::fs::write(&blob, b"outside").unwrap();
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - REMOTE_STAGING_RETENTION - Duration::from_secs(60),
    );
    crate::filetime_compat::set_file_times(&blob, stale, stale).unwrap();
    std::os::unix::fs::symlink(outside.path(), &root).unwrap();
    assert_eq!(gc(store, u64::MAX).unwrap().removed_bytes, 0);
    assert!(blob.is_file());

    std::fs::remove_file(&root).unwrap();
    let pack = root.join(".tmp-pack");
    std::fs::create_dir_all(&pack).unwrap();
    let link = root.join(".tmp-link");
    for path in [&link, &pack.join("0")] {
        std::os::unix::fs::symlink(&blob, path).unwrap();
        filetime::set_symlink_file_times(path, stale, stale).unwrap();
    }
    crate::filetime_compat::set_file_times(&pack, stale, stale).unwrap();
    assert_eq!(gc(store, u64::MAX).unwrap().removed_bytes, 0);
    assert!(blob.is_file() && link.is_symlink() && pack.join("0").is_symlink());
}

#[test]
fn export_refuses_a_corrupted_object_of_the_right_length() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"2".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    // Same length, different bytes: only a content hash catches this, so it is
    // exactly what a length check would wave through.
    let path = LocalCas::new(source.path()).path_for(&output).unwrap();
    std::fs::write(&path, vec![b'x'; output.size as usize]).unwrap();
    let archive = source.path().join("rotted.tar");

    let error = export_checkout(source.path(), &workspace, &archive).unwrap_err();

    assert!(
        format!("{error:?}").contains("failed digest verification"),
        "{error:?}"
    );
    assert!(!archive.exists(), "a corrupt closure must publish nothing");
}

#[test]
fn archive_paths_are_checked_by_component_not_by_spelling() {
    // A directory bundle is walked with the platform's separator, so on
    // Windows these carry backslashes where a tar entry would carry slashes.
    // Both have to pass, and this is the assertion that says so on that CI.
    validate_archive_path(&Path::new(CAS_DIR).join("blake3").join("ab").join("cd-1")).unwrap();
    validate_archive_path(
        &Path::new(ACTION_RESULTS_DIR)
            .join("blake3")
            .join("ab")
            .join("cd-1.json"),
    )
    .unwrap();
    validate_archive_path(Path::new(EXPORT_MANIFEST)).unwrap();

    let _ = validate_archive_path(&Path::new("elsewhere").join("file")).unwrap_err();
    let _ = validate_archive_path(&Path::new("cas").join("v2").join("blob")).unwrap_err();
    // The tree roots themselves are not members.
    let _ = validate_archive_path(Path::new(CAS_DIR)).unwrap_err();
}

#[test]
fn a_finished_import_leaves_no_staging_behind() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(source.path(), b"compiled artifact");
    let action = store_result(
        source.path(),
        "compile action",
        std::slice::from_ref(&output),
    );
    record_build(
        source.path(),
        &"3".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
    );
    let archive = source.path().join("build.tar");
    export_checkout(source.path(), &workspace, &archive).unwrap();

    import_archive(destination.path(), &archive).unwrap();

    // The tree goes with its `TempDir`; the claim has to go with it, or every
    // import would leave one behind where no sweep walks.
    let staging = destination.path().join(IMPORT_STAGING_DIR);
    let leftovers = read_dir_or_empty(&staging).unwrap();
    assert!(
        leftovers.is_empty(),
        "import left {:?} behind",
        leftovers
            .iter()
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    );
}

#[test]
fn gc_reclaims_a_staging_claim_whose_tree_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    store_object(directory.path(), b"live object");
    let root = directory.path().join(IMPORT_STAGING_DIR);
    std::fs::create_dir_all(&root).unwrap();
    let orphan = root.join("import-killed.lock");
    std::fs::write(&orphan, b"").unwrap();
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - IMPORT_STAGING_RETENTION - Duration::from_secs(60),
    );
    crate::filetime_compat::set_file_times(&orphan, stale, stale).unwrap();

    gc(directory.path(), u64::MAX).unwrap();

    assert!(!orphan.exists(), "a claim with no tree must be reclaimed");
}

#[test]
fn gc_leaves_a_locked_import_staging_tree_alone() {
    let directory = tempfile::tempdir().unwrap();
    store_object(directory.path(), b"live object");
    let root = directory.path().join(IMPORT_STAGING_DIR);
    let held = root.join("import-running-long");
    std::fs::create_dir_all(held.join(CAS_DIR)).unwrap();
    std::fs::write(held.join(CAS_DIR).join("blob"), b"staged bytes").unwrap();
    // Old enough to sweep, but still claimed: a slow import on large storage
    // can outlive the retention window.
    let stale = filetime::FileTime::from_system_time(
        SystemTime::now() - IMPORT_STAGING_RETENTION - Duration::from_secs(60),
    );
    crate::filetime_compat::set_file_times(&held, stale, stale).unwrap();
    let _lock = lock_import_staging(&held).unwrap();

    gc(directory.path(), u64::MAX).unwrap();

    assert!(held.exists(), "a claimed staging tree must survive a sweep");
}

#[test]
fn export_requires_a_build_from_the_current_checkout() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("never-built");
    std::fs::create_dir_all(&workspace).unwrap();

    let error =
        export_checkout(source.path(), &workspace, &source.path().join("empty.tar")).unwrap_err();

    assert!(
        error.to_string().contains("no completed mbx build"),
        "{error:?}"
    );
}

#[test]
fn export_uses_only_the_checkouts_most_recent_build() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let old_action = store_result(source.path(), "old build", &[]);
    let old_identity = "c".repeat(64);
    record_build(
        source.path(),
        &old_identity,
        &workspace,
        std::slice::from_ref(&old_action),
    );
    let new_action = store_result(source.path(), "new build", &[]);
    let new_identity = "d".repeat(64);
    record_build(
        source.path(),
        &new_identity,
        &workspace,
        std::slice::from_ref(&new_action),
    );
    let archive = source.path().join("latest.tar");

    export_checkout(source.path(), &workspace, &archive).unwrap();
    import_archive(destination.path(), &archive).unwrap();

    let cache = LocalActionCache::new(destination.path());
    assert!(cache.find(&new_action).unwrap().is_some());
    assert!(cache.find(&old_action).unwrap().is_none());
    assert!(
        !task_manifest_path(destination.path(), &old_identity).exists(),
        "an older build's prediction manifest should not be bundled"
    );
}

#[test]
fn grouped_export_unions_parallel_build_receipts() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let first_workspace = source.path().join("first-workspace");
    let second_workspace = source.path().join("second-workspace");
    std::fs::create_dir_all(&first_workspace).unwrap();
    std::fs::create_dir_all(&second_workspace).unwrap();
    let first_action = store_result(source.path(), "first grouped build", &[]);
    let second_action = store_result(source.path(), "second grouped build", &[]);
    let unrelated_action = store_result(source.path(), "unrelated build", &[]);
    record_build_in_group(
        source.path(),
        &"e".repeat(64),
        &first_workspace,
        std::slice::from_ref(&first_action),
        Some("github-run-42/test"),
    );
    record_build_in_group(
        source.path(),
        &"f".repeat(64),
        &second_workspace,
        std::slice::from_ref(&second_action),
        Some("github-run-42/test"),
    );
    record_build_in_group(
        source.path(),
        &"1".repeat(64),
        &first_workspace,
        std::slice::from_ref(&unrelated_action),
        Some("another-job"),
    );
    let archive = source.path().join("job.tar");

    let exported = export_group(source.path(), "github-run-42/test", &archive).unwrap();
    let imported = import_archive(destination.path(), &archive).unwrap();

    assert_eq!(exported.actions, 2);
    assert_eq!(imported.actions, 2);
    let cache = LocalActionCache::new(destination.path());
    assert!(cache.find(&first_action).unwrap().is_some());
    assert!(cache.find(&second_action).unwrap().is_some());
    assert!(cache.find(&unrelated_action).unwrap().is_none());
}

#[test]
fn grouped_export_keeps_each_commands_predictions_and_newest_conflicts() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let identity = "e".repeat(64);
    let prediction = |invocation: &str, action: &str| ActionPrediction {
        invocation: CacheDigest::blake3(invocation.as_bytes()),
        action: store_result(source.path(), action, &[]),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let clippy = prediction("clippy", "clippy result");
    let test = prediction("test", "test result");
    let old_shared = prediction("shared", "old shared result");
    let new_shared = prediction("shared", "new shared result");
    let receipt = |completed_nanos, predictions| BuildReceipt {
        version: 1,
        workspace_root: source.path().join("workspace"),
        identity: identity.clone(),
        completed_nanos,
        group: Some("job".into()),
        restored: None,
        volume: None,
        predictions,
    };
    let archive = source.path().join("job.tar");
    // Deliberately supply reverse completion order.
    let exported = export_receipts(
        source.path(),
        vec![
            receipt(2, vec![test.clone(), new_shared.clone()]),
            receipt(1, vec![clippy.clone(), old_shared.clone()]),
        ],
        &archive,
        ExportAdditions::default(),
        ExportForm::Tar,
    )
    .unwrap();
    import_archive(destination.path(), &archive).unwrap();
    let manifest = read_task_manifest(destination.path(), &identity)
        .unwrap()
        .unwrap();
    assert_eq!(
        manifest.predictions,
        vec![clippy.clone(), test.clone(), new_shared.clone()]
    );
    assert_eq!(manifest.predictions.len(), 3);
    for expected in [clippy, test, new_shared] {
        let actual = manifest
            .predictions
            .iter()
            .find(|p| p.invocation == expected.invocation)
            .unwrap();
        assert_eq!(actual.action, expected.action);
    }
    assert_eq!(exported.actions, 4);
    assert!(
        LocalActionCache::new(destination.path())
            .find(&old_shared.action)
            .unwrap()
            .is_some()
    );
}

#[test]
fn import_prunes_the_oldest_entry_from_a_full_manifest() {
    const TASK_MANIFEST_LIMIT: usize = 16 * 1024;

    let destination = tempfile::tempdir().unwrap();
    let identity = "3".repeat(64);
    let existing = (0..TASK_MANIFEST_LIMIT)
        .map(|index| prediction(index.to_le_bytes()))
        .collect::<Vec<_>>();
    let oldest = existing[0].clone();
    write_task_manifest(
        destination.path(),
        &TaskActionManifest {
            version: 1,
            task: identity.clone(),
            predictions: existing,
        },
    )
    .unwrap();
    let imported = prediction(b"imported invocation");

    merge_imported_manifest(
        destination.path(),
        TaskActionManifest {
            version: 1,
            task: identity.clone(),
            predictions: vec![imported.clone()],
        },
    )
    .unwrap();

    let manifest = read_task_manifest(destination.path(), &identity)
        .unwrap()
        .unwrap();
    assert_eq!(manifest.predictions.len(), TASK_MANIFEST_LIMIT);
    assert_eq!(manifest.predictions.last(), Some(&imported));
    assert!(!manifest.predictions.contains(&oldest));
}

#[test]
fn import_preserves_lru_order_and_existing_values() {
    let destination = tempfile::tempdir().unwrap();
    let identity = "4".repeat(64);
    let oldest = prediction(b"oldest");
    let untouched = prediction(b"untouched");
    let existing_overlap = prediction(b"overlap");
    let imported_oldest = prediction(b"imported oldest");
    let mut imported_overlap = existing_overlap.clone();
    imported_overlap.action = CacheDigest::blake3(b"bundle overlap action");
    let imported_newest = prediction(b"imported newest");
    write_task_manifest(
        destination.path(),
        &TaskActionManifest {
            version: 1,
            task: identity.clone(),
            predictions: vec![oldest.clone(), untouched.clone(), existing_overlap.clone()],
        },
    )
    .unwrap();

    merge_imported_manifest(
        destination.path(),
        TaskActionManifest {
            version: 1,
            task: identity.clone(),
            predictions: vec![
                imported_oldest.clone(),
                imported_overlap,
                imported_newest.clone(),
            ],
        },
    )
    .unwrap();

    let manifest = read_task_manifest(destination.path(), &identity)
        .unwrap()
        .unwrap();
    assert_eq!(
        manifest.predictions,
        vec![
            oldest,
            untouched,
            imported_oldest,
            existing_overlap,
            imported_newest,
        ]
    );
}

#[test]
fn import_waits_for_the_task_manifest_lock() {
    let destination = tempfile::tempdir().unwrap();
    let identity = "5".repeat(64);
    let lock_path = task_manifest_lock_path(destination.path(), &identity);
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let mut held_lock = fslock::LockFile::open(&lock_path).unwrap();
    held_lock.lock().unwrap();
    let destination_path = destination.path().to_path_buf();
    let imported_identity = identity.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let importer = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let result = merge_imported_manifest(
            &destination_path,
            TaskActionManifest {
                version: 1,
                task: imported_identity,
                predictions: vec![prediction(b"blocked import")],
            },
        );
        done_tx.send(result).unwrap();
    });
    started_rx.recv().unwrap();

    assert!(matches!(
        done_rx.recv_timeout(Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    held_lock.unlock().unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    importer.join().unwrap();
}

#[test]
fn equal_timestamp_exports_ignore_receipt_enumeration_order() {
    let source = tempfile::tempdir().unwrap();
    let identity = "e".repeat(64);
    let receipts = ["first", "second"].map(|name| BuildReceipt {
        version: 1,
        workspace_root: source.path().to_path_buf(),
        identity: identity.clone(),
        completed_nanos: 1,
        group: Some("job".into()),
        restored: None,
        volume: None,
        predictions: vec![ActionPrediction {
            invocation: CacheDigest::blake3(b"shared invocation"),
            action: store_result(source.path(), name, &[]),
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    });
    let mut predictions = Vec::new();
    for order in [receipts.to_vec(), receipts.into_iter().rev().collect()] {
        let destination = tempfile::tempdir().unwrap();
        let archive = destination.path().join("job.tar");
        export_receipts(
            source.path(),
            order,
            &archive,
            ExportAdditions::default(),
            ExportForm::Tar,
        )
        .unwrap();
        import_archive(destination.path(), &archive).unwrap();
        let manifest = read_task_manifest(destination.path(), &identity)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.predictions.len(), 1);
        predictions.push(manifest.predictions);
    }
    assert_eq!(predictions[0], predictions[1]);
}

#[test]
fn collection_preserves_grouped_receipts_replaced_in_the_task_manifest() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let group = "github-run-42/repeated-task";
    let identity = "2".repeat(64);

    let first_output = store_object(source.path(), b"first compiled artifact");
    let first_action = store_result(
        source.path(),
        "first command action",
        std::slice::from_ref(&first_output),
    );
    record_build_in_group(
        source.path(),
        &identity,
        &workspace,
        std::slice::from_ref(&first_action),
        Some(group),
    );

    // A later Cargo command shares this task identity and replaces the current
    // manifest. Its earlier receipt still belongs to the grouped CI export.
    let second_output = store_object(source.path(), b"second compiled artifact");
    let second_action = store_result(
        source.path(),
        "second command action",
        std::slice::from_ref(&second_output),
    );
    record_build_in_group(
        source.path(),
        &identity,
        &workspace,
        std::slice::from_ref(&second_action),
        Some(group),
    );

    // Make the replaced action older than an unrelated object. Without the
    // receipt root, collection evicts its closure first and export fails with
    // "action result is missing".
    age(source.path(), &first_action, Duration::from_secs(60 * 60));
    age(source.path(), &first_output, Duration::from_secs(60 * 60));
    let spare = store_object(source.path(), b"unrelated spare");
    let before = stats(source.path()).unwrap().total_bytes();

    gc(source.path(), before - 1).unwrap();

    assert!(
        LocalActionCache::new(source.path())
            .find(&first_action)
            .unwrap()
            .is_some(),
        "a grouped receipt must keep a replaced action exportable"
    );
    assert!(
        LocalCas::new(source.path())
            .find(&first_output)
            .unwrap()
            .is_some()
    );
    assert!(
        LocalCas::new(source.path()).find(&spare).unwrap().is_none(),
        "collection should still reclaim objects no receipt needs"
    );

    let archive = source.path().join("job.tar");
    let exported = export_group(source.path(), group, &archive).unwrap();
    let imported = import_archive(destination.path(), &archive).unwrap();
    assert_eq!(exported.actions, 2);
    assert_eq!(imported.actions, 2);
    assert!(
        grouped_receipt_actions(source.path()).unwrap().is_empty(),
        "a successful export should retire the receipts it consumed"
    );

    let first_closure_bytes =
        rooted_action_objects(source.path(), std::iter::once(first_action.clone()))
            .into_iter()
            .map(|path| std::fs::metadata(path).unwrap().len())
            .sum::<u64>();
    gc(
        source.path(),
        stats(source.path())
            .unwrap()
            .total_bytes()
            .saturating_sub(first_closure_bytes),
    )
    .unwrap();
    assert!(
        LocalActionCache::new(source.path())
            .find(&first_action)
            .unwrap()
            .is_none(),
        "retired receipts must stop rooting replaced actions"
    );
}

#[test]
fn failed_group_export_keeps_its_receipts_pending() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let group = "github-run-42/retry";
    let action = store_result(source.path(), "missing action", &[]);
    record_build_in_group(
        source.path(),
        &"3".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
        Some(group),
    );
    let action_path = LocalActionCache::new(source.path())
        .path_for(&action)
        .unwrap();
    std::fs::remove_file(action_path).unwrap();

    let _ = export_group(source.path(), group, &source.path().join("job.tar")).unwrap_err();

    assert_eq!(
        grouped_receipt_actions(source.path()).unwrap(),
        BTreeSet::from([action]),
        "a failed export must leave its receipts available for retry"
    );
}

/// One grouped build of a result with one output, beside an object nothing
/// recorded. Returns the action, its output and the spare.
fn pending_export(store: &Path, group: &str) -> (CacheDigest, CacheDigest, CacheDigest) {
    let workspace = store.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let output = store_object(store, b"an artifact the job has yet to export");
    let action = store_result(store, "pending action", std::slice::from_ref(&output));
    record_build_in_group(
        store,
        &"4".repeat(64),
        &workspace,
        std::slice::from_ref(&action),
        Some(group),
    );
    let spare = store_object(store, b"an object no receipt names");
    (action, output, spare)
}

#[test]
fn a_free_space_sweep_keeps_what_a_group_has_not_exported() {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let group = "github-run-42/short-disk";
    let (action, output, spare) = pending_export(source.path(), group);
    let closure = rooted_action_objects(source.path(), std::iter::once(action.clone()));
    let closure_bytes = closure
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len())
        .sum::<u64>();

    // A disk short by more than the store holds asks for all of it.
    let swept = gc_for_free_space(source.path(), 0, SessionRetention::default()).unwrap();

    assert!(
        LocalCas::new(source.path()).find(&spare).unwrap().is_none(),
        "everything no pending export needs still goes"
    );
    assert_eq!(swept.collected.removed_objects, 1);
    assert_eq!(swept.collected.removed_action_results, 0);
    assert_eq!(swept.kept_export_objects, closure.len() as u64);
    assert_eq!(swept.kept_export_bytes, closure_bytes);
    assert!(
        swept.collected.remaining_bytes >= closure_bytes,
        "what stays is still counted as held by the store"
    );
    assert!(
        LocalCas::new(source.path())
            .find(&output)
            .unwrap()
            .is_some()
    );

    let archive = source.path().join("job.tar");
    let exported = export_group(source.path(), group, &archive).unwrap();
    assert_eq!(exported.actions, 1);
    assert_eq!(
        import_archive(destination.path(), &archive)
            .unwrap()
            .actions,
        1
    );

    // The export retired the receipt, so nothing holds the closure now.
    let swept = gc_for_free_space(source.path(), 0, SessionRetention::default()).unwrap();
    assert_eq!(swept.kept_export_objects, 0);
    assert!(
        LocalActionCache::new(source.path())
            .find(&action)
            .unwrap()
            .is_none(),
        "an exported result is ordinary cache content again"
    );
}

#[test]
fn a_free_space_sweep_keeps_captured_output_used_by_group_export() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let group = "github-run-42/captured-output";
    let (action, _, spare) = pending_export(store, group);
    let stdout = store_object(store, b"the captured standard output");
    let stderr = store_object(store, b"the captured standard error");
    let metadata = store_object(
        store,
        &serde_json::to_vec(&serde_json::json!({ "stdout": stdout, "stderr": stderr })).unwrap(),
    );
    let actions = LocalActionCache::new(store);
    let mut result = actions.find(&action).unwrap().unwrap();
    result.metadata = Some(metadata);
    // Replace the fixture's original result with one that a non-Rust
    // adapter could have stored.
    std::fs::remove_file(actions.path_for(&action).unwrap()).unwrap();
    actions.store(&result).unwrap();

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();
    assert_eq!(swept.collected.removed_objects, 1);
    let cas = LocalCas::new(store);
    assert!(cas.find(&spare).unwrap().is_none());
    assert!(cas.find(&stdout).unwrap().is_some());
    assert!(cas.find(&stderr).unwrap().is_some());
    let archive = store.join("job.tar");
    let exported = export_group(store, group, &archive).unwrap();
    assert_eq!(exported.actions, 1);
}

#[test]
fn a_free_space_sweep_evicts_nothing_when_a_recorded_result_cannot_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let (action, output, spare) = pending_export(store, "github-run-42/locked-record");
    // A record that is there but cannot be read, as one another process has
    // locked is on Windows. A directory in its place fails the read the same
    // way on every platform, whoever runs the tests.
    let record = LocalActionCache::new(store).path_for(&action).unwrap();
    let saved = std::fs::read(&record).unwrap();
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let objects = stats(store).unwrap().objects;

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(swept.export_result_unreadable);
    assert!(!swept.export_run_active);
    assert!(!swept.export_lock_probe_failed);
    assert_eq!(swept.kept_export_objects, objects);
    assert_eq!(swept.collected.removed_objects, 0);
    let cas = LocalCas::new(store);
    assert!(
        cas.find(&output).unwrap().is_some(),
        "the unread record's objects cannot be told from the rest, so all stay"
    );
    assert!(cas.find(&spare).unwrap().is_some());

    // Once the record reads again, only its closure is held.
    std::fs::remove_dir(&record).unwrap();
    std::fs::write(&record, saved).unwrap();
    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(!swept.export_result_unreadable);
    assert_eq!(swept.collected.removed_objects, 1);
    assert!(cas.find(&spare).unwrap().is_none());
    assert!(cas.find(&output).unwrap().is_some());
}

#[test]
fn a_recorded_result_that_is_gone_holds_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let (action, output, spare) = pending_export(store, "github-run-42/missing-record");
    std::fs::remove_file(LocalActionCache::new(store).path_for(&action).unwrap()).unwrap();

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(
        !swept.export_result_unreadable,
        "a missing record is not a failed read"
    );
    let cas = LocalCas::new(store);
    assert!(cas.find(&output).unwrap().is_none());
    assert!(cas.find(&spare).unwrap().is_none());
}

#[test]
fn a_free_space_sweep_takes_results_left_unexported_too_long() {
    for (case, offset_secs) in [
        ("recorded long ago", 60_i64),
        ("dated far in the future", -60),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        let (action, output, _) = pending_export(store, "github-run-42/cancelled");
        let grace = PENDING_EXPORT_GRACE + Duration::from_secs(offset_secs.unsigned_abs());
        let now = if offset_secs > 0 {
            SystemTime::now() + grace
        } else {
            SystemTime::now() - grace
        };

        let swept = collect(
            store,
            0,
            false,
            HashSet::new(),
            SessionRetention::default(),
            PendingExports::KeepRecent { now },
        )
        .unwrap();

        assert_eq!(swept.kept_export_objects, 0, "{case}");
        assert!(
            LocalCas::new(store).find(&output).unwrap().is_none(),
            "{case}: a job that never exported must not hold the disk for good"
        );
        assert!(
            LocalActionCache::new(store)
                .find(&action)
                .unwrap()
                .is_none(),
            "{case}"
        );
    }
}

#[test]
fn a_free_space_sweep_keeps_a_group_just_inside_the_limit() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let (_, output, _) = pending_export(store, "github-run-42/long-job");
    let now = SystemTime::now() + PENDING_EXPORT_GRACE - Duration::from_secs(60);

    let swept = collect(
        store,
        0,
        false,
        HashSet::new(),
        SessionRetention::default(),
        PendingExports::KeepRecent { now },
    )
    .unwrap();

    assert!(swept.kept_export_objects > 0);
    assert!(LocalCas::new(store).find(&output).unwrap().is_some());
}

#[test]
fn a_free_space_sweep_reports_nothing_kept_when_it_evicts_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    pending_export(store, "github-run-42/roomy");

    let swept = gc_for_free_space(store, u64::MAX, SessionRetention::default()).unwrap();

    assert_eq!(
        swept,
        FreeSpaceOutcome {
            collected: GcOutcome {
                remaining_bytes: stats(store).unwrap().total_bytes(),
                ..GcOutcome::default()
            },
            ..FreeSpaceOutcome::default()
        }
    );
}

#[cfg(windows)]
#[test]
fn a_windows_store_can_prepare_the_export_lock_before_an_ungrouped_build() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let path = store.join(EXPORT_RUNS_LOCK);
    assert!(!path.exists());

    prepare_export_run_lock(&store).unwrap();
    assert!(path.is_file());
    let spare = store_object(&store, b"an object from an ungrouped build");
    let sweep = gc_for_free_space(&store, 0, SessionRetention::default()).unwrap();

    assert!(!sweep.export_lock_probe_failed);
    assert_eq!(sweep.collected.removed_objects, 1);
    assert!(
        path.is_file(),
        "a sweep must leave the preallocated lock behind"
    );
    assert!(LocalCas::new(&store).find(&spare).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn first_free_space_sweep_needs_no_file_for_its_export_lock() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let spare = store_object(store, b"an object from before export leases");
    let receipts = store.join("build-receipts");
    assert!(!receipts.exists(), "the store predates export leases");

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(
        !receipts.exists(),
        "a full store cannot allocate a new lock"
    );
    assert!(!swept.export_run_active);
    assert_eq!(swept.collected.removed_objects, 1);
    assert!(LocalCas::new(store).find(&spare).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn a_filesystem_that_rejects_directory_locks_uses_the_regular_lease() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let sweep = ExportRuns::probe_with_directory(store, |_| Ok(ExportDirectory::Unsupported));
    assert!(matches!(sweep, ExportRuns::Idle { .. }));

    let path = store.join(EXPORT_RUNS_LOCK);
    let file = open_export_runs_file(&path, false).unwrap();
    assert!(matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(sweep);

    // Once created, both paths use the same regular lease. They do not
    // depend on a working directory flock.
    let grouped = lease_export_run_with(
        store,
        |path| open_export_runs_file(path, true),
        |_| Ok(None),
    )
    .unwrap();
    // Probe as that filesystem would, not through this machine's working
    // directory locks, so these go through the regular lease alone as well.
    let probe = || ExportRuns::probe_with_directory(store, |_| Ok(ExportDirectory::Unsupported));
    assert!(matches!(probe(), ExportRuns::Active));
    drop(grouped);
    assert!(matches!(probe(), ExportRuns::Idle { .. }));
}

#[cfg(unix)]
#[test]
fn a_readable_existing_export_lock_does_not_require_write_access() {
    use std::fs::TryLockError;
    use std::io::{Error, ErrorKind};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(EXPORT_RUNS_LOCK);
    let original = open_export_runs_file(&path, true).unwrap();
    let reopen =
        || reopen_export_runs_read_only(&path, || Err(Error::from(ErrorKind::PermissionDenied)));

    // Release the build's lock through its lease, which unlocks it. Closing the
    // file alone leaves it held by a child another test is forking.
    let builder = ExportRunLease::single(reopen().unwrap());
    builder.file.lock_shared().unwrap();
    let collector = reopen().unwrap();
    assert!(matches!(
        collector.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    drop(builder);
    collector.try_lock().unwrap();
    assert!(matches!(
        original.try_lock_shared(),
        Err(TryLockError::WouldBlock)
    ));
}

#[cfg(unix)]
#[test]
fn a_full_store_keeps_the_directory_lease_even_if_a_regular_lock_appears() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let output = store_object(
        store,
        b"output from the build that could not create its lock file",
    );
    let lease = lease_export_run_with(
        store,
        |_| Err(std::io::Error::from(std::io::ErrorKind::StorageFull)),
        lock_shared_export_directory,
    )
    .unwrap();

    assert!(!store.join(EXPORT_RUNS_LOCK).exists());
    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();
    assert!(swept.export_run_active);
    assert_eq!(swept.kept_export_objects, 1);
    assert!(LocalCas::new(store).find(&output).unwrap().is_some());

    // Once space is available, another build could create the regular file
    // and release its own lease while the first build is still running.
    drop(lease_export_run(store).unwrap());
    assert!(store.join(EXPORT_RUNS_LOCK).exists());
    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();
    assert!(swept.export_run_active);
    assert_eq!(swept.kept_export_objects, 1);
    assert!(LocalCas::new(store).find(&output).unwrap().is_some());

    drop(lease);
    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();
    assert!(!swept.export_run_active);
    assert_eq!(swept.collected.removed_objects, 1);
}

#[cfg(unix)]
#[test]
fn an_exhausted_quota_keeps_the_directory_lease() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let lease = lease_export_run_with(
        store,
        |_| Err(std::io::Error::from(std::io::ErrorKind::QuotaExceeded)),
        lock_shared_export_directory,
    )
    .unwrap();
    assert!(!store.join(EXPORT_RUNS_LOCK).exists());
    assert!(matches!(ExportRuns::probe(store), ExportRuns::Active));
    drop(lease);
    assert!(matches!(ExportRuns::probe(store), ExportRuns::Idle { .. }));
}

#[cfg(unix)]
#[test]
fn a_directory_access_error_is_not_a_regular_file_fallback() {
    use std::io::{Error, ErrorKind};

    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    open_export_runs_file(&store.join(EXPORT_RUNS_LOCK), true).unwrap();

    let sweep =
        ExportRuns::probe_with_directory(store, |_| Err(Error::from(ErrorKind::PermissionDenied)));
    assert!(matches!(sweep, ExportRuns::ProbeFailed));

    let grouped = lease_export_run_with(
        store,
        |_| panic!("must not open the regular lock without checking the directory"),
        |_| Err(Error::from(ErrorKind::PermissionDenied)),
    );
    assert!(grouped.is_err());
}

#[cfg(unix)]
#[test]
fn a_sweep_observes_regular_only_builds_and_holds_both_locks_when_idle() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let file = open_export_runs_file(&store.join(EXPORT_RUNS_LOCK), true).unwrap();
    file.lock_shared().unwrap();
    assert!(matches!(ExportRuns::probe(store), ExportRuns::Active));
    file.unlock().unwrap();

    let sweep = ExportRuns::probe(store);
    assert!(matches!(sweep, ExportRuns::Idle { .. }));
    assert!(matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let directory = std::fs::File::open(store).unwrap();
    assert!(matches!(
        directory.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(sweep);
    file.try_lock_shared().unwrap();
    directory.try_lock_shared().unwrap();
}

#[test]
fn failed_export_probe_keeps_objects_but_does_not_claim_a_running_build() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let object = store_object(store, b"the lease state is unknown");
    // A directory at the regular lock's path is not openable for a lock.
    std::fs::create_dir_all(store.join(EXPORT_RUNS_LOCK)).unwrap();

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(!swept.export_run_active);
    assert!(swept.export_lock_probe_failed);
    assert_eq!(swept.kept_export_objects, 1);
    assert!(LocalCas::new(store).find(&object).unwrap().is_some());
}

#[test]
fn a_free_space_sweep_leaves_the_store_alone_while_a_grouped_build_runs() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    // What a build has produced so far: no receipt names it until the
    // command finishes.
    let output = store_object(store, b"compiled a moment ago");
    let action = store_result(store, "in-flight action", std::slice::from_ref(&output));
    let objects = stats(store).unwrap().objects;
    let lease = lease_export_run(store).unwrap();

    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(swept.export_run_active);
    assert_eq!(swept.kept_export_objects, objects);
    assert_eq!(swept.collected.removed_objects, 0);
    assert_eq!(swept.collected.removed_action_results, 0);
    assert!(
        LocalActionCache::new(store)
            .find(&action)
            .unwrap()
            .is_some()
    );

    // The build ended without a receipt, as a failed one does.
    drop(lease);
    let swept = gc_for_free_space(store, 0, SessionRetention::default()).unwrap();

    assert!(!swept.export_run_active);
    assert_eq!(swept.kept_export_objects, 0);
    assert!(LocalCas::new(store).find(&output).unwrap().is_none());
}

#[test]
fn a_grouped_build_starts_only_after_a_free_space_sweep_stops_evicting() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().to_path_buf();
    let sweeping = ExportRuns::probe(&store);
    assert!(matches!(sweeping, ExportRuns::Idle { .. }));
    let (started, build) = std::sync::mpsc::channel();
    let builder = std::thread::spawn({
        let store = store.clone();
        move || {
            let lease = lease_export_run(&store).unwrap();
            started.send(()).unwrap();
            lease
        }
    });

    assert!(
        build.recv_timeout(Duration::from_millis(200)).is_err(),
        "a build must not restore results a sweep has already listed for eviction"
    );
    drop(sweeping);
    build.recv_timeout(Duration::from_secs(30)).unwrap();
    let lease = builder.join().unwrap();
    assert!(matches!(ExportRuns::probe(&store), ExportRuns::Active));
    drop(lease);
    assert!(matches!(ExportRuns::probe(&store), ExportRuns::Idle { .. }));
}

#[test]
fn grouped_builds_share_the_lease() {
    let directory = tempfile::tempdir().unwrap();
    let first = lease_export_run(directory.path()).unwrap();
    let second = lease_export_run(directory.path()).unwrap();

    drop(first);

    assert!(
        matches!(ExportRuns::probe(directory.path()), ExportRuns::Active),
        "one build finishing must not expose another still running"
    );
    drop(second);
}

#[test]
fn a_budget_sweep_does_not_wait_on_grouped_builds() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let output = store_object(store, b"compiled a moment ago");
    let _lease = lease_export_run(store).unwrap();

    gc(store, 0).unwrap();

    assert!(LocalCas::new(store).find(&output).unwrap().is_none());
}

#[test]
fn a_budget_sweep_can_still_evict_what_a_group_has_not_exported() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let (action, output, _) = pending_export(store, "github-run-42/over-budget");

    // `gc.max_size` is a limit the user set for the store itself, so a store
    // that cannot meet it any other way gives these up, last.
    gc(store, 0).unwrap();

    assert!(LocalCas::new(store).find(&output).unwrap().is_none());
    assert!(
        LocalActionCache::new(store)
            .find(&action)
            .unwrap()
            .is_none()
    );
}

#[test]
fn counts_objects_and_results() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    store_object(store, b"first");
    store_object(store, b"second object");

    let stats = stats(store).unwrap();

    assert_eq!(stats.objects, 2);
    assert_eq!(stats.object_bytes, 5 + 13);
    assert_eq!(stats.total_bytes(), 18);
}

#[test]
fn keeps_the_store_under_its_budget_evicting_oldest_first() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let old = store_object(store, b"0123456789");
    let recent = store_object(store, b"abcdefghij");
    age(store, &old, Duration::from_secs(60 * 60));
    age(store, &recent, Duration::from_secs(1));

    let outcome = gc(store, 10).unwrap();

    assert_eq!(outcome.removed_objects, 1);
    assert_eq!(outcome.removed_bytes, 10);
    assert_eq!(outcome.remaining_bytes, 10);
    let cas = LocalCas::new(store);
    assert!(cas.find(&old).unwrap().is_none());
    assert!(cas.find(&recent).unwrap().is_some());
}

#[test]
fn leaves_a_store_within_budget_alone() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    store_object(store, b"kept");

    let outcome = gc(store, 1024).unwrap();

    assert_eq!(
        outcome,
        GcOutcome {
            remaining_bytes: 4,
            ..GcOutcome::default()
        }
    );
    assert_eq!(stats(store).unwrap().objects, 1);
}

#[test]
fn dry_run_reports_evictions_without_removing_objects() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let digest = store_object(store, b"kept for now");

    let outcome = gc_dry_run(store, 0).unwrap();

    assert_eq!(outcome.removed_objects, 1);
    assert!(LocalCas::new(store).find(&digest).unwrap().is_some());
}

#[test]
fn a_blocked_unrooted_object_does_not_cost_a_rooted_one() {
    let locked = PathBuf::from("locked-unrooted");
    let removable = PathBuf::from("removable-unrooted");
    let protected = PathBuf::from("rooted");
    let objects = [&locked, &removable, &protected]
        .into_iter()
        .map(|path| Entry {
            path: path.clone(),
            size: 10,
            used: SystemTime::UNIX_EPOCH,
        })
        .collect::<Vec<_>>();
    let rooted = HashSet::from([protected.clone()]);
    let mut attempted = Vec::new();

    let outcome = evict_objects(&objects, &rooted, 30, 5, |path| {
        attempted.push(path.to_path_buf());
        Ok(if path == locked {
            Removal::Blocked
        } else {
            Removal::Removed
        })
    })
    .unwrap();

    assert_eq!(attempted, vec![locked, removable]);
    assert_eq!(
        outcome,
        ObjectEvictions {
            removed_objects: 1,
            removed_bytes: 10,
            remaining_bytes: 20,
        },
        "a locked unrooted blob should leave the store over budget before protected objects are evicted"
    );
}

#[test]
fn drops_an_action_result_whose_descriptor_blob_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let action = store_object(store, b"action key");
    let output_root = store_object(store, b"output root blob");
    let result = RemoteActionResult {
        version: 1,
        action: action.clone(),
        metadata: None,
        output_root: Some(output_root.clone()),
    };
    let cache = LocalActionCache::new(store);
    cache.store(&result).unwrap();

    // Evict only the descriptor blob, leaving the output root in place.
    std::fs::remove_file(LocalCas::new(store).find(&action).unwrap().unwrap()).unwrap();

    let outcome = gc(store, u64::MAX).unwrap();

    // Left behind, this entry would report a hit that `store` could never
    // republish, since publication requires the descriptor blob.
    assert_eq!(outcome.removed_action_results, 1);
    assert!(cache.find(&action).unwrap().is_none());
}

#[test]
fn keeps_an_action_result_whose_blob_is_present_but_corrupt() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let action = store_object(store, b"action key");
    LocalActionCache::new(store)
        .store(&RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: None,
            output_root: None,
        })
        .unwrap();
    let path = LocalCas::new(store).path_for(&action).unwrap();
    std::fs::write(&path, b"corrupted!").unwrap();

    let outcome = gc(store, u64::MAX).unwrap();

    // The sweep does not read content, so this result survives and costs a
    // miss on restore. Verifying instead would re-hash the whole store.
    assert_eq!(outcome.removed_action_results, 0);
    assert!(path.exists());
}

#[test]
fn drops_action_results_left_without_their_objects() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let action = store_object(store, b"action key");
    let metadata = store_object(store, b"metadata blob");
    let result = RemoteActionResult {
        version: 1,
        action: action.clone(),
        metadata: Some(metadata),
        output_root: None,
    };
    LocalActionCache::new(store).store(&result).unwrap();

    // A budget of zero evicts every object, orphaning the result.
    let outcome = gc(store, 0).unwrap();

    assert!(outcome.removed_objects >= 1);
    assert_eq!(outcome.removed_action_results, 1);
    assert!(
        LocalActionCache::new(store)
            .find(&action)
            .unwrap()
            .is_none()
    );
}

#[test]
fn evicts_objects_no_live_checkout_needs_before_older_rooted_ones() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let live = directory.path().join("live");
    let deleted = directory.path().join("deleted");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&deleted).unwrap();

    let kept = store_object(&store, b"0123456789");
    let dropped = store_object(&store, b"abcdefghij");
    record_build(
        &store,
        &"a".repeat(64),
        &live,
        &[store_result(
            &store,
            "live action",
            std::slice::from_ref(&kept),
        )],
    );
    record_build(
        &store,
        &"b".repeat(64),
        &deleted,
        &[store_result(
            &store,
            "deleted action",
            std::slice::from_ref(&dropped),
        )],
    );
    // The rooted object is the older one, so plain LRU would take it first.
    // The deleted checkout's action and tree objects are unrooted too, and
    // were written moments ago; `dropped` has to be older than those by more
    // than a slow runner takes to get here, or they go first and satisfy the
    // budget without it.
    age(&store, &kept, Duration::from_secs(2 * 60 * 60));
    age(&store, &dropped, Duration::from_secs(60 * 60));
    std::fs::remove_dir_all(&deleted).unwrap();

    gc(&store, stats(&store).unwrap().total_bytes() - 10).unwrap();

    let cas = LocalCas::new(&store);
    assert!(
        cas.find(&kept).unwrap().is_some(),
        "a live checkout still needs this object"
    );
    assert!(
        cas.find(&dropped).unwrap().is_none(),
        "nothing that still exists needs this object"
    );
}

#[test]
fn evicts_rooted_objects_the_latest_build_did_not_use_before_ones_it_did() {
    // Two checkouts of one lockfile share a manifest identity. The earlier
    // one built with other flags and is gone; the latest one is live, and
    // its compilations re-stored an object the earlier one had written. That
    // object keeps the earlier write's access time, so access time alone
    // ranks it below an object only the earlier build used.
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let earlier = directory.path().join("earlier");
    let latest = directory.path().join("latest");
    std::fs::create_dir_all(&earlier).unwrap();
    std::fs::create_dir_all(&latest).unwrap();
    let identity = "a".repeat(64);

    let only_earlier = store_object(&store, b"0123456789");
    let shared = store_object(&store, b"abcdefghij");
    let earlier_action = store_result(
        &store,
        "earlier action",
        &[only_earlier.clone(), shared.clone()],
    );
    let latest_action = store_result(&store, "latest action", std::slice::from_ref(&shared));
    record_build(
        &store,
        &identity,
        &earlier,
        std::slice::from_ref(&earlier_action),
    );
    // The manifest keeps every invocation either build predicted, so both
    // actions stay rooted while the latest checkout lives.
    record_build(
        &store,
        &identity,
        &latest,
        &[earlier_action, latest_action.clone()],
    );
    record_build_receipt(
        &store,
        &"c".repeat(64),
        &identity,
        &latest,
        None,
        vec![ActionPrediction {
            invocation: CacheDigest::blake3(b"latest invocation"),
            action: latest_action,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    )
    .unwrap();
    // Both written the same day, so no build's use refreshed either.
    age(&store, &shared, Duration::from_secs(2 * 60 * 60));
    age(&store, &only_earlier, Duration::from_secs(60 * 60));
    std::fs::remove_dir_all(&earlier).unwrap();

    gc(&store, stats(&store).unwrap().total_bytes() - 10).unwrap();

    let cas = LocalCas::new(&store);
    assert!(
        cas.find(&shared).unwrap().is_some(),
        "the latest build of a live checkout used this object"
    );
    assert!(
        cas.find(&only_earlier).unwrap().is_none(),
        "only a build that no longer exists used this object"
    );
}

/// Record a checkout whose manifest predicts one compilation per package, each
/// with one output, and return the outputs in the same order.
fn record_packages<const N: usize>(
    store: &Path,
    identity: &str,
    workspace_root: &Path,
    adapter: &str,
    packages: [(&str, &[String]); N],
) -> [CacheDigest; N] {
    record_payloads(
        store,
        identity,
        workspace_root,
        packages.map(|(label, inputs)| {
            let payload = serde_json::json!({ "version": 1, "inputs": inputs });
            (label, adapter, payload)
        }),
    )
}

/// [`record_packages`] with each prediction's adapter and payload spelled out.
fn record_payloads<const N: usize>(
    store: &Path,
    identity: &str,
    workspace_root: &Path,
    predictions: [(&str, &str, serde_json::Value); N],
) -> [CacheDigest; N] {
    let built = predictions.map(|(label, adapter, payload)| {
        let output = store_object(store, format!("{label} output").as_bytes());
        let action = store_result(store, label, std::slice::from_ref(&output));
        let prediction = ActionPrediction {
            invocation: CacheDigest::blake3(label.as_bytes()),
            action,
            adapter: adapter.into(),
            payload: payload.to_string(),
        };
        (output, prediction)
    });
    record_checkout(store, identity, workspace_root, workspace_root).unwrap();
    let manifest = serde_json::json!({
        "version": 1,
        "task": identity,
        "predictions": built.iter().map(|(_, prediction)| prediction).collect::<Vec<_>>(),
    });
    let path = store
        .join(TASK_MANIFESTS_DIR)
        .join(format!("{identity}.json"));
    write_atomic(&path, &serde_json::to_vec(&manifest).unwrap()).unwrap();
    built.map(|(output, _)| output)
}

/// A C compilation's payload: its inputs and the name of its source file.
fn c_payload(source_name: &str, inputs: &[String]) -> serde_json::Value {
    serde_json::json!({ "version": 1, "inputs": inputs, "source_name": source_name })
}

fn registry_inputs(package: &str) -> Vec<String> {
    ["src/lib.rs", "src/other.rs"]
        .map(|file| format!("${{cargo_registry}}/src/index.crates.io-0000/{package}/{file}"))
        .to_vec()
}

fn write_lockfile(workspace_root: &Path, versions: &[(&str, &str)]) {
    let mut lockfile =
        String::from("version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n");
    for (name, version) in versions {
        lockfile.push_str(&format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        ));
    }
    std::fs::create_dir_all(workspace_root).unwrap();
    std::fs::write(workspace_root.join("Cargo.lock"), lockfile).unwrap();
}

/// Mark every output as older than the unrooted spare each test adds, so only
/// rooting can keep one.
fn assert_survivors(store: &Path, outputs: &[(&CacheDigest, bool)]) {
    let cas = LocalCas::new(store);
    for (output, _) in outputs {
        age(store, output, Duration::from_secs(2 * 60 * 60));
    }
    let spare = store_object(store, b"unrooted spare");
    age(store, &spare, Duration::from_secs(60 * 60));
    // Evict everything nothing roots, and nothing more.
    let unrooted: u64 = outputs
        .iter()
        .filter(|(_, survives)| !survives)
        .map(|(output, _)| output.size)
        .sum();
    gc(
        store,
        stats(store).unwrap().total_bytes() - unrooted - spare.size,
    )
    .unwrap();
    for (index, (output, survives)) in outputs.iter().enumerate() {
        assert_eq!(
            cas.find(output).unwrap().is_some(),
            *survives,
            "output {index}"
        );
    }
}

#[test]
fn replaced_registry_versions_stop_being_rooted() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    write_lockfile(&checkout, &[("dep", "2.0.0"), ("other", "1.0.0+meta")]);
    let compacted = mbx_cache_core::prefix_coding::compact_paths(&registry_inputs("dep-1.0.0"));
    let c_inputs = [
        registry_inputs("native-sys-0.1.0")[0].clone(),
        format!(
            "@include-manifest:{}",
            registry_inputs("native-sys-0.1.0")[1]
        ),
        "${target}/debug/build/native-sys/out/config.h".to_string(),
        "/usr/include/stdio.h".to_string(),
    ];
    let record = |label, inputs: &[String]| {
        let payload = serde_json::json!({ "version": 1, "inputs": inputs });
        (label, "rustc", payload)
    };
    let [old, current, metadata, c_old, c_older, local] = record_payloads(
        &store,
        &"a".repeat(64),
        &checkout,
        [
            record("old", &compacted),
            record("current", &registry_inputs("dep-2.0.0")),
            record("metadata", &registry_inputs("other-1.0.0+meta")),
            ("c", "cc-path-binding-v5", c_payload("lib.rs", &c_inputs)),
            (
                "older c",
                "cc-path-binding-v3",
                c_payload("lib.rs", &c_inputs),
            ),
            record("local", &["${workspace}/src/lib.rs".to_string()]),
        ],
    );

    assert_survivors(
        &store,
        &[
            (&old, false),
            (&current, true),
            (&metadata, true),
            (&c_old, false),
            (&c_older, false),
            (&local, true),
        ],
    );
}

#[test]
fn compilations_that_only_touch_a_replaced_version_stay_rooted() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    write_lockfile(&checkout, &[("dep", "2.0.0")]);
    let replaced = registry_inputs("dep-1.0.0")[0].clone();
    let with = |own: &str| [own.to_string(), replaced.clone()];
    let rust = |inputs: &[String]| serde_json::json!({ "version": 1, "inputs": inputs });
    let outputs = record_payloads(
        &store,
        &"a".repeat(64),
        &checkout,
        [
            // A build script that reruns on a file in its own package.
            ("run", "build-script", rust(std::slice::from_ref(&replaced))),
            // A crate that links against a library a replaced package ships.
            (
                "native",
                "rustc",
                rust(&[
                    "${cargo_home}/git/checkouts/app/src/lib.rs".to_string(),
                    format!("@native-directory:{replaced}"),
                ]),
            ),
            ("include", "rustc", rust(&with("${workspace}/src/lib.rs"))),
            (
                "workspace c",
                "cc-path-binding-v5",
                c_payload("shim.c", &with("${workspace}/shim.c")),
            ),
            (
                "generated c",
                "cc-path-binding-v5",
                c_payload("wrap.c", &with("${target}/debug/build/app/out/wrap.c")),
            ),
            (
                "unnamed c",
                "cc-path-binding-v5",
                c_payload("", std::slice::from_ref(&replaced)),
            ),
        ],
    );

    assert_survivors(&store, &outputs.each_ref().map(|output| (output, true)));
}

#[test]
fn a_version_any_live_checkout_locks_stays_rooted() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let updated = directory.path().join("updated");
    let behind = directory.path().join("behind");
    write_lockfile(&updated, &[("dep", "2.0.0")]);
    write_lockfile(&behind, &[("dep", "1.0.0")]);
    let [old] = record_packages(
        &store,
        &"a".repeat(64),
        &updated,
        "rustc",
        [("old", &registry_inputs("dep-1.0.0"))],
    );
    record_checkout(&store, &"b".repeat(64), &behind, &behind).unwrap();

    assert_survivors(&store, &[(&old, true)]);
}

#[test]
fn a_checkout_without_a_readable_lockfile_keeps_its_whole_manifest() {
    for lockfile in [None, Some("not a lockfile [")] {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("store");
        let checkout = directory.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        if let Some(text) = lockfile {
            std::fs::write(checkout.join("Cargo.lock"), text).unwrap();
        }
        let [output] = record_packages(
            &store,
            &"a".repeat(64),
            &checkout,
            "rustc",
            [("dep", &registry_inputs("dep-1.0.0"))],
        );

        assert_survivors(&store, &[(&output, true)]);
    }
}

/// Make `path` a file whose open never returns: a FIFO nobody writes to. It
/// stands in for a lockfile in a folder macOS guards with a prompt that
/// nobody is there to answer, or on a mount that has stopped responding.
#[cfg(unix)]
fn write_lockfile_that_never_opens(workspace_root: &Path) {
    std::fs::create_dir_all(workspace_root).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(workspace_root.join("Cargo.lock"))
        .status()
        .unwrap();
    assert!(made.success());
}

#[cfg(unix)]
#[test]
fn a_lockfile_that_never_opens_does_not_stop_collection() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let stuck = directory.path().join("guarded").join("checkout");
    let readable = directory.path().join("readable");
    write_lockfile_that_never_opens(&stuck);
    write_lockfile(&readable, &[("dep", "2.0.0")]);
    let [kept] = record_packages(
        &store,
        &"a".repeat(64),
        &stuck,
        "rustc",
        [("stuck", &registry_inputs("dep-1.0.0"))],
    );
    let [replaced] = record_packages(
        &store,
        &"b".repeat(64),
        &readable,
        "rustc",
        [("replaced", &registry_inputs("dep-1.0.0"))],
    );

    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        CHECKOUT_READ_LIMIT.set(Some(Duration::from_secs(1)));
        // Nothing is known about what the stuck checkout still wants, so its
        // manifest stays whole; the readable one is judged as usual.
        assert_survivors(&store, &[(&kept, true), (&replaced, false)]);
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("collection finishes without the lockfile");
}

#[test]
fn keeps_rooting_when_a_sibling_worktree_survives() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    // Worktrees of one dependency graph share an identity by design, so the
    // survivor's claim has to keep the whole identity rooted.
    let identity = "c".repeat(64);
    let shared = store_object(&store, b"shared artifact");
    let action = store_result(&store, "shared action", std::slice::from_ref(&shared));
    record_build(&store, &identity, &first, std::slice::from_ref(&action));
    record_build(&store, &identity, &second, &[action]);
    let spare = store_object(&store, b"unrooted spare");
    std::fs::remove_dir_all(&second).unwrap();

    let outcome = gc(&store, stats(&store).unwrap().total_bytes() - 1).unwrap();

    assert_eq!(outcome.removed_checkout_records, 1);
    let cas = LocalCas::new(&store);
    assert!(cas.find(&shared).unwrap().is_some());
    assert!(cas.find(&spare).unwrap().is_none());
}

#[test]
fn roots_objects_nested_in_an_output_tree() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();

    // The leaf artifact, not the descriptor, is where a build's bytes are.
    let artifact = store_object(&store, b"the compiled artifact");
    let action = store_result(&store, "an action", std::slice::from_ref(&artifact));
    record_build(&store, &"d".repeat(64), &checkout, &[action]);
    let spare = store_object(&store, b"unrooted spare");

    gc(&store, stats(&store).unwrap().total_bytes() - 1).unwrap();

    let cas = LocalCas::new(&store);
    assert!(cas.find(&artifact).unwrap().is_some());
    assert!(cas.find(&spare).unwrap().is_none());
}

#[test]
fn treats_a_store_with_no_checkout_records_as_plain_lru() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    // A store written before checkouts were recorded roots nothing, so it
    // has to keep collecting exactly as it did.
    let old = store_object(store, b"0123456789");
    let recent = store_object(store, b"abcdefghij");
    age(store, &old, Duration::from_secs(60 * 60));
    age(store, &recent, Duration::from_secs(1));

    gc(store, 10).unwrap();

    let cas = LocalCas::new(store);
    assert!(cas.find(&old).unwrap().is_none());
    assert!(cas.find(&recent).unwrap().is_some());
}

#[test]
fn drops_checkout_records_whose_worktree_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let discarded_parent = directory.path().join("temporary");
    let gone = discarded_parent.join("codex/worktree");
    std::fs::create_dir_all(&gone).unwrap();
    record_checkout(&store, &"e".repeat(64), &gone, &gone.join("target")).unwrap();

    assert_eq!(stats(&store).unwrap().live_checkouts, 1);
    // Codex and temporary-worktree managers discard the checkout together
    // with its parent hierarchy. The surviving temp directory is the nearest
    // ancestor that can corroborate the deletion.
    std::fs::remove_dir_all(&discarded_parent).unwrap();
    let after = stats(&store).unwrap();
    assert_eq!(after.stale_checkouts, 1);
    assert_eq!(after.live_checkouts, 0);

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_checkout_records, 1);
    assert_eq!(stats(&store).unwrap(), StoreStats::default());
}

#[test]
fn keeps_a_checkout_recorded_while_its_worktree_exists() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let live = directory.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    record_checkout(&store, &"f".repeat(64), &live, &live.join("target")).unwrap();

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_checkout_records, 0);
    assert_eq!(stats(&store).unwrap().live_checkouts, 1);
}

fn write_manifest_aged(store: &Path, identity: &str, bytes: usize, age: Duration) -> PathBuf {
    let path = task_manifest_path(store, identity);
    let lock = task_manifest_lock_path(store, identity);
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&path, vec![b'x'; bytes]).unwrap();
    std::fs::write(&lock, b"").unwrap();
    let at = filetime::FileTime::from_system_time(SystemTime::now() - age);
    crate::filetime_compat::set_file_mtime(&path, at).unwrap();
    crate::filetime_compat::set_file_mtime(&lock, at).unwrap();
    path
}

#[test]
fn drops_manifests_and_locks_no_checkout_claims() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let live = directory.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let claimed = "1".repeat(64);
    let unclaimed = "2".repeat(64);
    record_checkout(&store, &claimed, &live, &live.join("target")).unwrap();
    let old = Duration::from_secs(3 * 24 * 60 * 60);
    let kept = write_manifest_aged(&store, &claimed, 10, old);
    let dropped = write_manifest_aged(&store, &unclaimed, 100, old);
    // Compiler records: one per manifest, one a stopped build left without a
    // manifest, and one a running build is still writing.
    let records = [
        (&claimed, old),
        (&unclaimed, old),
        (&"4".repeat(64), old),
        (&"5".repeat(64), Duration::from_secs(60)),
    ]
    .map(|(identity, age)| {
        let path = mbx_cache_core::compiler_record_path(&store, identity).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        crate::filetime_compat::set_file_mtime(
            &path,
            filetime::FileTime::from_system_time(SystemTime::now() - age),
        )
        .unwrap();
        path
    });
    // Left behind by a manifest that is already gone.
    let orphan_lock = task_manifest_lock_path(&store, &"3".repeat(64));
    std::fs::write(&orphan_lock, b"").unwrap();
    crate::filetime_compat::set_file_mtime(
        &orphan_lock,
        filetime::FileTime::from_system_time(SystemTime::now() - old),
    )
    .unwrap();

    let dry = gc_dry_run(&store, u64::MAX).unwrap();
    assert_eq!(dry.removed_task_manifests, 1);
    assert_eq!(dry.removed_bytes, 100);
    assert!(dropped.exists());

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_task_manifests, 1);
    assert_eq!(outcome.removed_bytes, 100);
    assert!(kept.exists());
    assert!(task_manifest_lock_path(&store, &claimed).exists());
    assert!(!dropped.exists());
    assert!(!task_manifest_lock_path(&store, &unclaimed).exists());
    assert!(!orphan_lock.exists());
    // A compiler record goes with its manifest, or once idle without one.
    assert!(records[0].exists());
    assert!(!records[1].exists());
    assert!(!records[2].exists());
    assert!(records[3].exists());
}

#[test]
fn keeps_a_recent_unclaimed_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let identity = "4".repeat(64);
    let path = write_manifest_aged(store, &identity, 10, Duration::from_secs(60));

    let outcome = gc(store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_task_manifests, 0);
    assert!(path.exists());
    assert!(task_manifest_lock_path(store, &identity).exists());
}

#[test]
fn keeps_an_unclaimed_manifest_another_process_has_locked() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let identity = "5".repeat(64);
    let path = write_manifest_aged(store, &identity, 10, Duration::from_secs(3 * 24 * 60 * 60));
    let mut held = fslock::LockFile::open(&task_manifest_lock_path(store, &identity)).unwrap();
    held.lock().unwrap();

    assert_eq!(
        gc_dry_run(store, u64::MAX).unwrap().removed_task_manifests,
        0
    );
    let outcome = gc(store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_task_manifests, 0);
    assert!(path.exists());
}

#[test]
fn keeps_a_compiler_record_whose_task_another_process_has_locked() {
    // A build writes its record under the manifest's lock, so a sweep that
    // found an old record waits on the build rather than removing the record
    // the build is replacing.
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let identity = "6".repeat(64);
    let path = mbx_cache_core::compiler_record_path(store, &identity).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{}").unwrap();
    crate::filetime_compat::set_file_mtime(
        &path,
        filetime::FileTime::from_system_time(
            SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
        ),
    )
    .unwrap();
    let lock_path = task_manifest_lock_path(store, &identity);
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let mut held = fslock::LockFile::open(&lock_path).unwrap();
    held.lock().unwrap();

    gc(store, u64::MAX).unwrap();
    assert!(path.exists());

    held.unlock().unwrap();
    gc(store, u64::MAX).unwrap();
    assert!(!path.exists());
    // Kept, since a build may be waiting on it, until it too is idle.
    assert!(lock_path.exists());
    crate::filetime_compat::set_file_mtime(
        &lock_path,
        filetime::FileTime::from_system_time(
            SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60),
        ),
    )
    .unwrap();
    gc(store, u64::MAX).unwrap();
    assert!(!lock_path.exists());
}

#[test]
fn a_dry_run_does_not_create_task_manifest_locks() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let identity = "6".repeat(64);
    let path = write_manifest_aged(store, &identity, 10, Duration::from_secs(3 * 24 * 60 * 60));
    std::fs::remove_file(task_manifest_lock_path(store, &identity)).unwrap();

    assert_eq!(
        gc_dry_run(store, u64::MAX).unwrap().removed_task_manifests,
        1
    );
    assert!(path.exists());
    assert!(!task_manifest_lock_path(store, &identity).exists());
}

#[test]
fn ignores_what_it_did_not_write_beside_the_task_manifests() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let root = store.join("task-manifests/v1");
    std::fs::create_dir_all(&root).unwrap();
    let stray = root.join("notes.json");
    std::fs::write(&stray, b"mine").unwrap();
    crate::filetime_compat::set_file_mtime(
        &stray,
        filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(10 * 86_400)),
    )
    .unwrap();

    assert_eq!(gc(store, u64::MAX).unwrap().removed_task_manifests, 0);
    assert!(stray.exists());
}

#[test]
fn forgets_a_claim_no_build_has_renewed() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();

    // The checkout is still there, but this identity names a command line
    // against a lockfile that has since moved on, so nothing renews it.
    let identity = "2".repeat(64);
    let orphan = store_object(&store, b"what that command built");
    record_build(
        &store,
        &identity,
        &checkout,
        &[store_result(
            &store,
            "stale action",
            std::slice::from_ref(&orphan),
        )],
    );
    let stale = CheckoutRecord {
        version: CHECKOUT_RECORD_VERSION,
        workspace_root: checkout.clone(),
        target_dir: checkout.join("target"),
        updated_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - CHECKOUT_RETENTION.as_secs()
            - 1,
        volume: None,
    };
    write_atomic(
        &checkout_record_path(&store, &identity, &checkout),
        &serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    // The orphan must sort strictly oldest. One second was enough to beat
    // coarse filesystem timestamps, but it also raced the wall clock: the
    // descriptor and output tree above were written before `age` reads "now",
    // so a runner that stalls past the margin between those two moments makes
    // them the oldest objects instead, and collection under a barely-reduced
    // budget evicts one of them and leaves the orphan alone. An hour outruns
    // any plausible stall.
    age(&store, &orphan, Duration::from_secs(60 * 60));

    assert_eq!(stats(&store).unwrap().stale_checkouts, 1);
    gc(&store, stats(&store).unwrap().total_bytes() - 1).unwrap();

    assert!(
        LocalCas::new(&store).find(&orphan).unwrap().is_none(),
        "an expired claim roots nothing"
    );
}

#[test]
fn ignores_what_it_did_not_write_beside_the_checkout_records() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("project");
    std::fs::create_dir_all(&checkout).unwrap();
    record_checkout(&store, &"3".repeat(64), &checkout, &checkout.join("target")).unwrap();

    // A plain file whose name reads like an identity used to fail the scan,
    // and with it every sweep and every `cache stats`.
    let intruder = store.join(CHECKOUTS_DIR).join("4".repeat(64));
    std::fs::write(&intruder, b"not a directory of records").unwrap();
    std::fs::write(store.join(CHECKOUTS_DIR).join("notes.txt"), b"nor this").unwrap();

    assert_eq!(stats(&store).unwrap().live_checkouts, 1);
    assert_eq!(gc(&store, u64::MAX).unwrap().removed_checkout_records, 0);
    assert!(intruder.exists(), "and nothing of theirs is deleted either");
}

#[test]
fn corroborates_a_removed_checkout_through_its_nearest_existing_ancestor() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    std::fs::create_dir_all(&store).unwrap();

    // A checkout that is gone from a parent on the store's filesystem is worth
    // believing: that is what deleting a worktree looks like.
    let parent = directory.path().join("worktrees");
    std::fs::create_dir_all(&parent).unwrap();
    assert!(!checkout_is_live_on(&store, &parent.join("removed")));

    // Worktree managers remove their empty parent hierarchy too. The nearest
    // remaining ancestor still corroborates that this checkout was deleted.
    assert!(!checkout_is_live_on(
        &store,
        &directory.path().join("gone/deeper/still")
    ));

    // And anything still on disk is live whatever its parent says.
    assert!(checkout_is_live_on(&store, directory.path()));
}

#[cfg(target_os = "linux")]
#[test]
fn keeps_a_missing_checkout_beneath_a_different_filesystem() {
    let directory = tempfile::tempdir().unwrap();
    assert!(checkout_is_live_on(
        directory.path(),
        Path::new("/proc/mbx-checkout-that-does-not-exist")
    ));
}

/// Tests run on whatever filesystem holds the temporary directory, and some,
/// such as tmpfs, have no identifier to record.
fn named_volume(path: &Path) -> Option<String> {
    let id = volume::volume_id(path);
    if id.is_none() {
        eprintln!("skipped: {} is on a volume without an ID", path.display());
    }
    id
}

#[test]
fn believes_a_missing_checkout_only_on_the_volume_it_was_recorded_on() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let removed = directory.path().join("gone/deeper/still");

    // The parent that is left is on some other volume, as `/Volumes` is once
    // a drive is unplugged. That the store is on it too proves nothing.
    assert!(recorded_checkout_is_live(&store, &removed, Some("another")));
    assert!(!recorded_checkout_is_live(&store, &removed, None));

    let Some(volume) = named_volume(directory.path()) else {
        return;
    };
    assert!(!recorded_checkout_is_live(&store, &removed, Some(&volume)));
    // Where the store is has no say once the record names a volume.
    assert!(!recorded_checkout_is_live(
        Path::new("/proc/no-store-here"),
        &removed,
        Some(&volume)
    ));
    assert!(recorded_checkout_is_live(
        &store,
        directory.path(),
        Some("another")
    ));
}

/// Runs only with the temporary directory on Btrfs and its tools installed.
#[cfg(target_os = "linux")]
#[test]
fn finds_a_checkout_deleted_along_with_its_btrfs_subvolume() {
    let directory = tempfile::tempdir().unwrap();
    let subvolume = directory.path().join("subvolume");
    let created = std::process::Command::new("btrfs")
        .args(["subvolume", "create"])
        .arg(&subvolume)
        .output();
    if !created.is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: cannot create a Btrfs subvolume");
        return;
    }
    let store = directory.path().join("store");
    let checkout = subvolume.join("project");
    std::fs::create_dir_all(&checkout).unwrap();
    let volume = checkout_volume(&store, &checkout);
    assert!(volume.is_some());

    std::fs::remove_dir_all(&subvolume).unwrap();
    assert!(!recorded_checkout_is_live(
        &store,
        &checkout,
        volume.as_deref()
    ));
}

#[test]
fn records_no_volume_for_a_checkout_beside_the_store() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("project");
    std::fs::create_dir_all(&checkout).unwrap();
    let identity = "5".repeat(64);
    // The store does not exist yet, as before a first build.
    assert_eq!(checkout_volume(&store, &checkout), None);
    record_checkout(&store, &identity, &checkout, &checkout.join("target")).unwrap();

    // An older mbx sharing the store refuses a record with a field it does not
    // know, so the usual setup must not write one.
    let record = std::fs::read(checkout_record_path(&store, &identity, &checkout)).unwrap();
    let record = serde_json::from_slice::<serde_json::Value>(&record).unwrap();
    assert!(record.get("volume").is_none(), "{record}");
}

#[test]
fn sweeps_a_checkout_by_the_volume_its_record_names() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let identity = "6".repeat(64);
    let record = |name: &str, volume: Option<String>| {
        let workspace_root = directory.path().join(name);
        let path = checkout_record_path(&store, &identity, &workspace_root);
        let record = CheckoutRecord {
            version: CHECKOUT_RECORD_VERSION,
            target_dir: workspace_root.join("target"),
            workspace_root,
            updated_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            volume,
        };
        write_atomic(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        path
    };
    let unmounted = record("unmounted", Some("another".into()));
    assert_eq!(
        checkout_volumes(&store),
        BTreeMap::from([(
            directory.path().join("unmounted"),
            Some("another".to_owned())
        )])
    );
    let deleted = named_volume(directory.path()).map(|volume| record("deleted", Some(volume)));

    let found = stats(&store).unwrap();
    assert_eq!(found.live_checkouts, 1);
    assert_eq!(found.stale_checkouts, u64::from(deleted.is_some()));
    gc(&store, u64::MAX).unwrap();
    assert!(unmounted.exists());
    assert!(deleted.is_none_or(|path| !path.exists()));
}

#[test]
fn takes_the_volume_of_a_checkout_from_its_newest_record() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let workspace_root = directory.path().join("project");
    let record = |identity: &str, updated_secs: u64, volume: Option<&str>| {
        let record = CheckoutRecord {
            version: CHECKOUT_RECORD_VERSION,
            target_dir: workspace_root.join("target"),
            workspace_root: workspace_root.clone(),
            updated_secs,
            volume: volume.map(str::to_owned),
        };
        let path = checkout_record_path(&store, &identity.repeat(64), &workspace_root);
        write_atomic(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    };
    let volume = || checkout_volumes(&store).remove(&workspace_root);
    record("1", 10, Some("old"));
    record("2", 20, Some("new"));
    record("3", 5, Some("oldest"));
    assert_eq!(volume(), Some(Some("new".to_owned())));
    // Moved onto the volume of the store, which a record leaves unsaid.
    record("0", 30, None);
    assert_eq!(volume(), Some(None));
}

/// The store goes on tmpfs, so that a checkout in the temporary directory is on
/// another volume.
#[cfg(target_os = "linux")]
#[test]
fn leaves_the_volume_out_of_group_receipts() {
    let checkout = tempfile::tempdir().unwrap();
    let Ok(store) = tempfile::tempdir_in("/dev/shm") else {
        eprintln!("skipped: no /dev/shm");
        return;
    };
    let volume = checkout_volume(store.path(), checkout.path());
    if volume.is_none() {
        eprintln!("skipped: no second volume with an ID");
        return;
    }
    let (run, identity) = ("a".repeat(64), "b".repeat(64));
    record_build_receipt(
        store.path(),
        &run,
        &identity,
        checkout.path(),
        Some("job"),
        Vec::new(),
    )
    .unwrap();
    let latest = read_build_receipt(&latest_receipt_path(store.path(), checkout.path())).unwrap();
    assert_eq!(latest.volume, volume);
    let group = std::fs::read(group_receipt_path(store.path(), "job", &run)).unwrap();
    let group = serde_json::from_slice::<serde_json::Value>(&group).unwrap();
    assert!(group.get("volume").is_none(), "{group}");
}

#[test]
fn sweeps_only_once_within_the_interval() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    store_object(store, b"kept");

    assert!(
        sweep_if_due(store, u64::MAX, Duration::from_secs(3600))
            .unwrap()
            .is_some()
    );
    assert!(
        sweep_if_due(store, u64::MAX, Duration::from_secs(3600))
            .unwrap()
            .is_none(),
        "the interval has not passed"
    );
    assert!(
        sweep_if_due(store, u64::MAX, Duration::ZERO)
            .unwrap()
            .is_some(),
        "a zero interval always sweeps"
    );
}

#[test]
fn concurrent_callers_claim_only_one_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(directory.path().to_path_buf());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let callers = (0..8)
        .map(|_| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                claim_sweep(&store, Duration::from_secs(3600)).unwrap()
            })
        })
        .collect::<Vec<_>>();

    let claimed = callers
        .into_iter()
        .map(|caller| caller.join().unwrap())
        .filter(|claimed| *claimed)
        .count();

    assert_eq!(claimed, 1);
}

#[test]
fn claiming_existing_stamp_updates_its_mtime() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let stamp = store.join(SWEEP_STAMP);
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    let file = std::fs::File::create(&stamp).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600 * 2))
        .unwrap();
    let before = std::fs::metadata(&stamp).unwrap().modified().unwrap();

    assert!(claim_sweep(store, Duration::from_secs(3600)).unwrap());

    let after = std::fs::metadata(&stamp).unwrap().modified().unwrap();
    assert!(after > before, "claiming a due stamp refreshes its mtime");
    assert!(
        !claim_sweep(store, Duration::from_secs(3600)).unwrap(),
        "repeated claims inside the interval are throttled"
    );
}

#[test]
fn does_not_count_its_own_bookkeeping_against_the_budget() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let checkout = directory.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    record_checkout(&store, &"1".repeat(64), &checkout, &checkout.join("target")).unwrap();
    sweep_if_due(&store, u64::MAX, Duration::ZERO).unwrap();

    // Checkout records and the sweep stamp live outside the collected
    // trees; counting them would make the budget mean something else.
    assert_eq!(stats(&store).unwrap().total_bytes(), 0);
}

/// Write a session event stream as though a build had left it behind.
fn write_session(store: &Path, id: &str, age: Duration) {
    let paths = crate::events::session_paths(store, id);
    std::fs::create_dir_all(paths.events.parent().unwrap()).unwrap();
    std::fs::write(
        &paths.events,
        "{\"type\":\"truncated\",\"v\":1,\"ts_ms\":1}\n",
    )
    .unwrap();
    let when = SystemTime::now() - age;
    let time = filetime::FileTime::from_system_time(when);
    crate::filetime_compat::set_file_times(&paths.events, time, time).unwrap();
}

fn session_count(store: &Path) -> usize {
    crate::events::session_ids(store).len()
}

#[test]
fn collection_drops_session_streams_past_their_retention() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    write_session(
        &store,
        "100-1-aaaa",
        SESSION_RETENTION + Duration::from_secs(60),
    );
    write_session(&store, "200-1-bbbb", Duration::from_secs(60));

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_session_streams, 1);
    assert!(outcome.removed_bytes > 0);
    // A stream's bytes are history, not cache content, so they are never part
    // of what the budget is measured against.
    assert_eq!(outcome.remaining_bytes, 0);
    assert_eq!(session_count(&store), 1);
}

#[test]
fn collection_keeps_only_the_newest_streams_however_new_they_are() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    // Ids sort oldest-first because they begin with a start time; pad so they
    // sort as numbers of the same width do.
    for index in 0..MAX_SESSIONS + 5 {
        write_session(
            &store,
            &format!("{index:06}-1-aaaa"),
            Duration::from_secs(1),
        );
    }

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_session_streams, 5);
    assert_eq!(session_count(&store), MAX_SESSIONS);
    // The five oldest went, not five arbitrary ones.
    let remaining = crate::events::session_ids(&store);
    assert_eq!(remaining.first().unwrap(), "000005-1-aaaa");
}

#[test]
fn collection_leaves_a_stream_a_build_is_still_writing() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    let writer = crate::events::EventWriter::new(&store);
    writer.started(Path::new("/workspace"), &["build".into()]);
    let live = writer.id().to_string();
    // Old enough to be swept, were anything but the lock protecting it.
    let paths = crate::events::session_paths(&store, &live);
    let when = SystemTime::now() - (SESSION_RETENTION + Duration::from_secs(60));
    let time = filetime::FileTime::from_system_time(when);
    crate::filetime_compat::set_file_times(&paths.events, time, time).unwrap();

    let outcome = gc(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_session_streams, 0);
    assert!(paths.events.exists(), "a running build keeps its stream");

    // Once the build is gone, the same sweep collects it.
    drop(writer);
    let outcome = gc(&store, u64::MAX).unwrap();
    assert_eq!(outcome.removed_session_streams, 1);
    assert!(!paths.events.exists());
    assert!(
        !paths.lock.exists(),
        "the lock goes with the stream it named"
    );
}

#[test]
fn a_dry_run_reports_the_streams_it_would_drop_and_keeps_them() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    write_session(
        &store,
        "100-1-aaaa",
        SESSION_RETENTION + Duration::from_secs(60),
    );

    let outcome = gc_dry_run(&store, u64::MAX).unwrap();

    assert_eq!(outcome.removed_session_streams, 1);
    assert_eq!(session_count(&store), 1, "a dry run removes nothing");
}

#[test]
fn collection_removes_a_lock_whose_stream_never_appeared() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    // A lock is taken before the stream it names is created, so a failure in
    // between leaves one no listing of streams would reach.
    let paths = crate::events::session_paths(&store, "100-1-aaaa");
    std::fs::create_dir_all(paths.lock.parent().unwrap()).unwrap();
    std::fs::write(&paths.lock, b"").unwrap();

    gc(&store, u64::MAX).unwrap();

    assert!(!paths.lock.exists(), "an orphaned lock should be collected");
}

#[test]
fn collection_leaves_the_lock_of_a_stream_that_is_still_there() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    write_session(&store, "100-1-aaaa", Duration::from_secs(60));
    let paths = crate::events::session_paths(&store, "100-1-aaaa");
    std::fs::write(&paths.lock, b"").unwrap();

    gc(&store, u64::MAX).unwrap();

    // The stream is neither stale nor surplus, so neither it nor its lock is
    // any of collection's business.
    assert!(paths.events.exists());
    assert!(paths.lock.exists());
}

#[test]
fn a_due_sweep_is_reported_without_being_claimed() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let interval = Duration::from_secs(3600);

    assert!(sweep_is_due(store, interval), "nothing has swept yet");
    assert!(
        sweep_is_due(store, interval),
        "asking did not stamp the store"
    );
    assert!(claim_sweep(store, interval).unwrap());
    assert!(
        !sweep_is_due(store, interval),
        "the claim is what stamps it"
    );
    assert!(sweep_is_due(store, Duration::ZERO));
}

#[test]
fn import_keeps_intact_conflicting_results_and_imports_other_actions() {
    for form in [ExportForm::Directory, ExportForm::Tar] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let workspace = source.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let output = store_object(source.path(), b"new artifact");
        let conflict = store_result(source.path(), "same action", std::slice::from_ref(&output));
        let other = store_result(source.path(), "other action", std::slice::from_ref(&output));
        let identical = store_result(source.path(), "identical action", &[]);
        let repair = store_result(
            source.path(),
            "damaged action",
            std::slice::from_ref(&output),
        );
        let identity = "d".repeat(64);
        record_build(
            source.path(),
            &identity,
            &workspace,
            &[
                conflict.clone(),
                other.clone(),
                identical.clone(),
                repair.clone(),
            ],
        );

        let old_output = store_object(destination.path(), b"old artifact");
        assert_eq!(
            store_result(
                destination.path(),
                "same action",
                std::slice::from_ref(&old_output)
            ),
            conflict
        );
        assert_eq!(
            store_result(destination.path(), "identical action", &[]),
            identical
        );
        let torn_output = store_object(destination.path(), b"torn artifact");
        assert_eq!(
            store_result(
                destination.path(),
                "damaged action",
                std::slice::from_ref(&torn_output)
            ),
            repair
        );
        let destination_cas = LocalCas::new(destination.path());
        std::fs::remove_file(destination_cas.path_for(&torn_output).unwrap()).unwrap();
        let actions = LocalActionCache::new(destination.path());
        let existing_path = actions.path_for(&conflict).unwrap();
        let existing_bytes = std::fs::read(&existing_path).unwrap();
        let bundle = source.path().join("bundle");
        export_checkout_as(
            source.path(),
            &workspace,
            &bundle,
            ExportAdditions::default(),
            form,
        )
        .unwrap();

        let imported = import_archive(destination.path(), &bundle).unwrap();

        assert_eq!(imported.actions, 4);
        assert_eq!(std::fs::read(&existing_path).unwrap(), existing_bytes);
        assert!(destination_cas.find(&old_output).unwrap().is_some());
        assert!(destination_cas.find(&output).unwrap().is_some());
        let source_actions = LocalActionCache::new(source.path());
        for action in [&other, &identical, &repair] {
            assert_eq!(
                actions.find(action).unwrap(),
                source_actions.find(action).unwrap()
            );
        }
        assert_eq!(
            task_manifest_actions(destination.path(), &identity)
                .unwrap()
                .len(),
            4
        );
        if form == ExportForm::Directory {
            assert!(
                !bundle.exists(),
                "successful import consumes the directory bundle"
            );
        }
    }
}

#[test]
fn import_repairs_missing_captured_streams_and_can_export_again() {
    for form in [ExportForm::Directory, ExportForm::Tar] {
        for (stream, truncate) in [("stdout", false), ("stderr", false), ("stdout", true)] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            let workspace = source.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let with_streams = |store: &Path, stdout: &[u8], stderr: &[u8]| {
                let action = store_result(store, "compile with streams", &[]);
                let stdout = store_object(store, stdout);
                let stderr = store_object(store, stderr);
                let metadata = store_object(
                    store,
                    &serde_json::to_vec(&serde_json::json!({
                        "version": 1, "kind": "rustc", "stdout": stdout, "stderr": stderr,
                    }))
                    .unwrap(),
                );
                let actions = LocalActionCache::new(store);
                let mut result = actions.find(&action).unwrap().unwrap();
                result.metadata = Some(metadata);
                std::fs::remove_file(actions.path_for(&action).unwrap()).unwrap();
                actions.store(&result).unwrap();
                (result, stdout, stderr)
            };
            let (imported, _, _) = with_streams(source.path(), b"new stdout", b"new stderr");
            let (existing, stdout, stderr) =
                with_streams(destination.path(), b"old stdout", b"old stderr");
            assert_ne!(existing, imported);
            let cas = LocalCas::new(destination.path());
            let damaged = if stream == "stdout" { stdout } else { stderr };
            let path = cas.path_for(&damaged).unwrap();
            if truncate {
                std::fs::write(path, b"short").unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
            assert!(
                cas.find(existing.metadata.as_ref().unwrap())
                    .unwrap()
                    .is_some()
            );
            let identity = "e".repeat(64);
            record_build(
                source.path(),
                &identity,
                &workspace,
                std::slice::from_ref(&imported.action),
            );
            record_build(
                destination.path(),
                &identity,
                &workspace,
                std::slice::from_ref(&existing.action),
            );
            let bundle = source.path().join("bundle");
            export_checkout_as(
                source.path(),
                &workspace,
                &bundle,
                ExportAdditions::default(),
                form,
            )
            .unwrap();

            import_archive(destination.path(), &bundle).unwrap();

            assert_eq!(
                LocalActionCache::new(destination.path())
                    .find(&imported.action)
                    .unwrap(),
                Some(imported)
            );
            let exported = export_checkout(
                destination.path(),
                &workspace,
                &destination.path().join("re-export.tar"),
            )
            .unwrap();
            assert_eq!(exported.actions, 1);
        }
    }
}

mod action_record_locking {
    use super::*;
    use std::io::{self, BufRead, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    struct Holder {
        child: Child,
        events: Receiver<String>,
    }

    impl Holder {
        fn start(path: &Path, replacement: &Path) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "tests::action_record_locking::record_lock_helper",
                    "--exact",
                    "--nocapture",
                ])
                .env("MBX_ACTION_SLOT_TEST_PATH", path)
                .env("MBX_ACTION_SLOT_TEST_REPLACEMENT", replacement)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let stderr = child.stderr.take().unwrap();
            let (tx, events) = mpsc::channel();
            std::thread::spawn(move || {
                for line in io::BufReader::new(stderr).lines() {
                    if tx.send(line.unwrap()).is_err() {
                        break;
                    }
                }
            });
            let holder = Self { child, events };
            holder.expect("locked");
            holder
        }

        fn expect(&self, event: &str) {
            assert_eq!(
                self.events.recv_timeout(Duration::from_secs(20)).unwrap(),
                event
            );
        }

        fn command(&mut self, command: &str) {
            writeln!(self.child.stdin.as_mut().unwrap(), "{command}").unwrap();
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn record_lock_helper() {
        let Some(path) = std::env::var_os("MBX_ACTION_SLOT_TEST_PATH") else {
            return;
        };
        let mut slot = Some(ActionSlot::claim(&path).unwrap());
        eprintln!("locked");
        for command in io::stdin().lock().lines() {
            match command.unwrap().as_str() {
                "replace" => {
                    let replacement = std::env::var_os("MBX_ACTION_SLOT_TEST_REPLACEMENT").unwrap();
                    let mut temporary =
                        tempfile::NamedTempFile::new_in(Path::new(&path).parent().unwrap())
                            .unwrap();
                    temporary
                        .write_all(&std::fs::read(replacement).unwrap())
                        .unwrap();
                    slot.take().unwrap().replace(temporary).unwrap();
                    slot = Some(ActionSlot::claim(&path).unwrap());
                    eprintln!("replaced");
                }
                "release" => {
                    drop(slot.take());
                    eprintln!("released");
                    return;
                }
                other => panic!("unexpected command: {other}"),
            }
        }
    }

    // Windows mandatory locks prevent the initial read under this artificial
    // holder; production GC never claims an intact record.
    #[cfg(unix)]
    #[test]
    fn gc_does_not_claim_an_intact_record() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        let action = store_object(store, b"action");
        let result = RemoteActionResult {
            version: 1,
            action,
            metadata: None,
            output_root: None,
        };
        let path = LocalActionCache::new(store).store(&result).unwrap();
        let mut holder = Holder::start(&path, &path);
        ACTION_RECORD_CLAIMS.with(|count| count.set(0));
        let swept = gc(store, u64::MAX).unwrap();
        assert_eq!(swept.removed_action_results, 0);
        // No claim means this record did not take the Blocked branch either.
        ACTION_RECORD_CLAIMS.with(|count| assert_eq!(count.get(), 0));
        holder.command("release");
        holder.expect("released");
        assert_eq!(
            LocalActionCache::new(store).find(&result.action).unwrap(),
            Some(result)
        );
    }

    /// A writer can repair a record between collection's lock-free read, which
    /// found it dangling, and collection's claim. The check repeated under the
    /// lock must see the repair and keep the record.
    #[test]
    fn gc_keeps_a_record_repaired_after_it_was_found_dangling() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        let action = store_object(store, b"action");
        let dangling = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: Some(CacheDigest::blake3(b"missing metadata")),
            output_root: None,
        };
        let intact = RemoteActionResult {
            metadata: None,
            ..dangling.clone()
        };
        let path = LocalActionCache::new(store).path_for(&action).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, mbx_cache_core::canonical_json(&dangling).unwrap()).unwrap();
        let repaired = mbx_cache_core::canonical_json(&intact).unwrap();
        AFTER_DANGLING_READ.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |found: &Path| {
                let mut temporary =
                    tempfile::NamedTempFile::new_in(found.parent().unwrap()).unwrap();
                temporary.write_all(&repaired).unwrap();
                temporary.persist(found).unwrap();
            }));
        });
        let swept = gc(store, u64::MAX);
        AFTER_DANGLING_READ.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(swept.unwrap().removed_action_results, 0);
        assert_eq!(
            LocalActionCache::new(store).find(&action).unwrap(),
            Some(intact)
        );
    }

    #[test]
    fn gc_keeps_a_record_whose_missing_tree_file_was_restored_after_the_filter() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        let contents = [7_u8; 4096];
        let file = store_object(store, &contents);
        let action = store_result(store, "repaired tree", std::slice::from_ref(&file));
        age(store, &file, Duration::from_secs(3600));
        let cache = LocalActionCache::new(store);
        let record = cache.path_for(&action).unwrap();
        let before = stats(store).unwrap();
        let cas = LocalCas::new(store);
        let missing_path = cas.path_for(&file).unwrap();
        let repaired = std::rc::Rc::new(std::cell::Cell::new(false));
        let repaired_in_hook = repaired.clone();
        AFTER_DANGLING_READ.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |found: &Path| {
                assert_eq!(found, record);
                assert!(!missing_path.exists());
                cas.store_bytes(&file, &contents).unwrap();
                repaired_in_hook.set(true);
            }));
        });
        let swept = gc(store, before.total_bytes() - 4096);
        AFTER_DANGLING_READ.with(|hook| *hook.borrow_mut() = None);
        assert!(repaired.get());
        let swept = swept.unwrap();
        assert_eq!(swept.removed_objects, 1);
        assert_eq!(swept.removed_action_results, 0);
        assert!(cache.find(&action).unwrap().is_some());
    }

    #[test]
    fn gc_skips_a_record_under_repair_and_keeps_its_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path();
        let action = store_object(store, b"action");
        let missing = CacheDigest::blake3(b"missing metadata");
        let dangling = RemoteActionResult {
            version: 1,
            action: action.clone(),
            metadata: Some(missing),
            output_root: None,
        };
        let intact = RemoteActionResult {
            metadata: None,
            ..dangling.clone()
        };
        let path = LocalActionCache::new(store).path_for(&action).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, mbx_cache_core::canonical_json(&dangling).unwrap()).unwrap();
        let replacement = store.join("replacement");
        std::fs::write(
            &replacement,
            mbx_cache_core::canonical_json(&intact).unwrap(),
        )
        .unwrap();

        let mut holder = Holder::start(&path, &replacement);
        assert!(ActionSlot::try_claim(&path).unwrap().is_none());
        let (swept_tx, swept_rx) = mpsc::channel();
        let sweep_store = store.to_path_buf();
        let sweep = std::thread::spawn(move || {
            swept_tx.send(gc(&sweep_store, u64::MAX)).unwrap();
        });
        let swept = swept_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("GC waited for the record lock")
            .unwrap();
        sweep.join().unwrap();
        assert_eq!(swept.removed_action_results, 0);
        assert!(path.exists());
        holder.command("replace");
        holder.expect("replaced");
        holder.command("release");
        holder.expect("released");
        let swept = gc(store, u64::MAX).unwrap();
        assert_eq!(swept.removed_action_results, 0);
        assert_eq!(
            LocalActionCache::new(store).find(&action).unwrap(),
            Some(intact)
        );

        std::fs::write(&path, mbx_cache_core::canonical_json(&dangling).unwrap()).unwrap();
        let preview = gc_dry_run(store, u64::MAX).unwrap();
        assert_eq!(preview.removed_action_results, 1);
        assert!(path.exists());
        let swept = gc(store, u64::MAX).unwrap();
        assert_eq!(swept.removed_action_results, 1);
        assert!(!path.exists());
    }
}

#[test]
fn recording_a_sweep_refreshes_the_existing_marker_without_truncating_it() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path();
    let stamp = store.join(SWEEP_STAMP);
    std::fs::create_dir_all(stamp.parent().unwrap()).unwrap();
    std::fs::write(&stamp, b"preserved marker contents").unwrap();
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .open(&stamp)
        .unwrap();
    opened.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert!(sweep_is_due(store, Duration::from_secs(3600)));

    record_sweep(store).unwrap();

    assert!(!sweep_is_due(store, Duration::from_secs(3600)));
    assert_eq!(std::fs::read(&stamp).unwrap(), b"preserved marker contents");
    assert_eq!(
        opened.metadata().unwrap().modified().unwrap(),
        std::fs::metadata(stamp).unwrap().modified().unwrap()
    );
}

#[test]
fn drops_an_action_result_whose_output_tree_lost_a_file() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let big = store_object(store, &[7_u8; 4096]);
    let small = store_object(store, b"small output");
    let broken = store_result(store, "broken", &[big.clone(), small.clone()]);
    let kept = store_result(store, "kept", std::slice::from_ref(&small));
    age(store, &big, Duration::from_secs(3600));
    let cache = LocalActionCache::new(store);
    let before = stats(store).unwrap();

    // The budget forces out the oldest object, one file inside `broken`'s tree.
    // The tree object itself survives, so only walking the tree can notice.
    let outcome = gc(store, before.total_bytes() - 4096).unwrap();

    assert_eq!(outcome.removed_objects, 1);
    assert_eq!(outcome.removed_action_results, 1);
    assert!(cache.find(&broken).unwrap().is_none());
    assert!(cache.find(&kept).unwrap().is_some());
}

#[test]
fn drops_an_action_result_whose_nested_file_was_evicted() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let shared = store_object(store, b"shared output");
    let deep = store_object(store, &[9_u8; 4096]);
    let action = store_nested_result(store, &shared, &deep);
    age(store, &deep, Duration::from_secs(3600));
    let before = stats(store).unwrap();

    let outcome = gc(store, before.total_bytes() - 4096).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(
        LocalActionCache::new(store)
            .find(&action)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_dry_run_counts_results_whose_output_tree_would_lose_a_file() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path();
    let big = store_object(store, &[7_u8; 4096]);
    let broken = store_result(store, "broken", std::slice::from_ref(&big));
    age(store, &big, Duration::from_secs(3600));
    let before = stats(store).unwrap();

    let outcome = gc_dry_run(store, before.total_bytes() - 4096).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(
        LocalActionCache::new(store)
            .find(&broken)
            .unwrap()
            .is_some()
    );
}

/// Publish a rustc result whose action descriptor names `version`.
fn store_rustc_result(store: &Path, version: &str, output: &[u8]) -> (CacheDigest, CacheDigest) {
    let descriptor = serde_json::json!({
        "kind": "rustc",
        "compiler": { "rustc_version": version },
        "arguments": [output],
    });
    let output = store_object(store, output);
    let action = store_result(
        store,
        &descriptor.to_string(),
        std::slice::from_ref(&output),
    );
    (action, output)
}

fn age_result(store: &Path, action: &CacheDigest, age: Duration) {
    let path = LocalActionCache::new(store).path_for(action).unwrap();
    let time = filetime::FileTime::from_system_time(SystemTime::now() - age);
    crate::filetime_compat::set_file_times(path, time, time).unwrap();
}

const DAY: Duration = Duration::from_secs(86_400);

#[test]
fn a_compiler_version_unused_past_the_window_is_collected() {
    let dir = tempfile::tempdir().unwrap();
    let (old, old_output) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old output");
    let (new, new_output) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new output");
    age_result(dir.path(), &old, 100 * DAY);

    let outcome = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(outcome.removed_objects >= 1);
    let cas = LocalCas::new(dir.path());
    assert!(read_action_result(dir.path(), &old).is_none());
    assert!(!cas.path_for(&old_output).unwrap().exists());
    assert!(read_action_result(dir.path(), &new).is_some());
    assert!(cas.path_for(&new_output).unwrap().exists());
}

#[test]
fn a_recently_used_compiler_version_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old output");
    let (new, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new output");
    age_result(dir.path(), &old, 10 * DAY);
    age_result(dir.path(), &new, 100 * DAY);

    // The older version was used 10 days ago, so it is in use. The newer
    // one has been idle past the window and is not the most recently used.
    let outcome = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(read_action_result(dir.path(), &old).is_some());
    assert!(read_action_result(dir.path(), &new).is_none());
}

#[test]
fn one_recent_result_keeps_the_whole_version() {
    let dir = tempfile::tempdir().unwrap();
    let (a, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"a");
    let (b, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"b");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"c");
    age_result(dir.path(), &a, 200 * DAY);
    age_result(dir.path(), &b, DAY);

    let outcome = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert_eq!(outcome.removed_action_results, 0);
    assert!(read_action_result(dir.path(), &a).is_some());
}

#[test]
fn the_newest_version_survives_even_when_everything_is_idle() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old");
    let (new, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new");
    age_result(dir.path(), &old, 300 * DAY);
    age_result(dir.path(), &new, 200 * DAY);

    gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert!(read_action_result(dir.path(), &old).is_none());
    assert!(read_action_result(dir.path(), &new).is_some());
}

#[test]
fn an_object_shared_with_a_kept_version_is_not_collected() {
    let dir = tempfile::tempdir().unwrap();
    let (old, shared) = store_rustc_result(dir.path(), "rustc 1.80.0", b"shared output");
    let (new, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"shared output");
    age_result(dir.path(), &old, 100 * DAY);

    gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert!(read_action_result(dir.path(), &new).is_some());
    assert!(
        LocalCas::new(dir.path())
            .path_for(&shared)
            .unwrap()
            .exists()
    );
}

fn named(release: &str) -> CompilerSelection {
    CompilerSelection {
        max_age: None,
        release: Some(release.to_owned()),
    }
}

#[test]
fn a_named_compiler_is_removed_even_when_it_is_the_newest_and_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0 (abc 2026-01-01)", b"old");
    let (new, _) = store_rustc_result(dir.path(), "rustc 1.90.0 (def 2026-06-01)", b"new");
    age_result(dir.path(), &old, DAY);

    let outcome = gc_compilers(dir.path(), &named("1.90.0"), false).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(read_action_result(dir.path(), &new).is_none());
    assert!(read_action_result(dir.path(), &old).is_some());
}

#[test]
fn a_named_compiler_keeps_objects_another_version_reaches() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"shared output");
    let (new, shared) = store_rustc_result(dir.path(), "rustc 1.90.0", b"shared output");

    gc_compilers(dir.path(), &named("1.80.0"), false).unwrap();

    assert!(read_action_result(dir.path(), &old).is_none());
    assert!(read_action_result(dir.path(), &new).is_some());
    assert!(
        LocalCas::new(dir.path())
            .path_for(&shared)
            .unwrap()
            .exists()
    );
}

#[test]
fn a_named_compiler_matches_the_release_or_the_whole_version_line() {
    let line = "rustc 1.99.0-nightly (abc123def 2026-09-01); commit-hash: abc; LLVM version: 22";
    assert!(names_compiler("1.99.0-nightly", line));
    assert!(names_compiler("rustc 1.99.0-nightly", line));
    assert!(names_compiler(
        "1.99.0-nightly (abc123def 2026-09-01)",
        line
    ));
    assert!(!names_compiler("1.99.0-nightly (other 2026-09-02)", line));
    assert!(!names_compiler("1.99", line));
    assert!(!names_compiler("", line));
}

#[test]
fn a_named_compiler_dry_run_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old");

    let outcome = gc_compilers(dir.path(), &named("1.80.0"), true).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(read_action_result(dir.path(), &old).is_some());
}

#[test]
fn results_without_a_rustc_version_are_never_collected() {
    let dir = tempfile::tempdir().unwrap();
    let output = store_object(dir.path(), b"object");
    let other = store_result(dir.path(), "not a descriptor", &[output]);
    age_result(dir.path(), &other, 400 * DAY);
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old");
    let (new, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new");
    age_result(dir.path(), &old, 300 * DAY);
    let _ = new;

    gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert!(read_action_result(dir.path(), &other).is_some());
}

#[test]
fn a_dry_run_reports_the_stale_version_without_removing_it() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new");
    age_result(dir.path(), &old, 100 * DAY);

    let outcome = gc_stale_compilers(dir.path(), 90 * DAY, true).unwrap();

    assert_eq!(outcome.removed_action_results, 1);
    assert!(read_action_result(dir.path(), &old).is_some());
}

#[test]
fn sweeps_do_not_refresh_the_use_time_of_an_idle_version() {
    let dir = tempfile::tempdir().unwrap();
    let (idle, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"idle");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"current");
    age_result(dir.path(), &idle, 30 * DAY);
    let path = LocalActionCache::new(dir.path()).path_for(&idle).unwrap();
    let atime = |path: &Path| crate::filetime_compat::accessed(&std::fs::metadata(path).unwrap());
    let before = atime(&path);

    // Neither pass is allowed to count as a use, even where reads update atime.
    gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();
    gc(dir.path(), u64::MAX).unwrap();

    assert_eq!(atime(&path), before);
}

#[test]
fn a_dry_run_counts_the_stale_pass_and_the_budget_sweep_once() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old output");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new output");
    age_result(dir.path(), &old, 100 * DAY);
    let before = stats(dir.path()).unwrap().total_bytes();

    let preview = gc_dry_run_after_stale(dir.path(), u64::MAX, 90 * DAY).unwrap();
    assert_eq!(preview.removed_action_results, 1);
    assert_eq!(preview.remaining_bytes, before - preview.removed_bytes);

    // Over budget as well: the objects the first plan removed are not
    // removed again by the second.
    let tight = gc_dry_run_after_stale(dir.path(), 0, 90 * DAY).unwrap();
    let stale = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();
    let budget = gc(dir.path(), 0).unwrap();
    assert_eq!(
        tight.removed_bytes,
        stale.removed_bytes + budget.removed_bytes
    );
    assert_eq!(
        tight.removed_objects,
        stale.removed_objects + budget.removed_objects
    );
}

#[test]
fn a_pending_grouped_export_keeps_its_stale_version() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (old, old_output) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old output");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new output");
    age_result(dir.path(), &old, 100 * DAY);
    record_build_in_group(
        dir.path(),
        &"a".repeat(64),
        workspace.path(),
        std::slice::from_ref(&old),
        Some("ci-job"),
    );

    let outcome = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();

    assert_eq!(outcome.removed_action_results, 0);
    assert!(read_action_result(dir.path(), &old).is_some());
    assert!(
        LocalCas::new(dir.path())
            .path_for(&old_output)
            .unwrap()
            .exists()
    );
}

#[test]
fn a_dry_run_after_stale_does_not_walk_trees_a_real_run_would_skip() {
    let dir = tempfile::tempdir().unwrap();
    let (old, _) = store_rustc_result(dir.path(), "rustc 1.80.0", b"old output");
    let (_, _) = store_rustc_result(dir.path(), "rustc 1.90.0", b"new output");
    age_result(dir.path(), &old, 100 * DAY);
    // A surviving result whose output file is gone, as an interrupted
    // collection leaves behind.
    let lost = store_object(dir.path(), b"lost output");
    let broken = store_result(dir.path(), "broken", std::slice::from_ref(&lost));
    std::fs::remove_file(LocalCas::new(dir.path()).path_for(&lost).unwrap()).unwrap();

    let preview = gc_dry_run_after_stale(dir.path(), u64::MAX, 90 * DAY).unwrap();
    let stale = gc_stale_compilers(dir.path(), 90 * DAY, false).unwrap();
    let real = gc(dir.path(), u64::MAX).unwrap();

    assert_eq!(preview.removed_action_results, 1);
    assert_eq!(
        preview.removed_action_results,
        stale.removed_action_results + real.removed_action_results
    );
    assert!(read_action_result(dir.path(), &broken).is_some());
}

#[test]
fn a_grouped_receipt_carries_restored_actions_the_build_did_not_recompile() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let identity = "e".repeat(64);
    let group = "github-run-42/test";
    let prediction = |invocation: &str, action: &str| ActionPrediction {
        invocation: CacheDigest::blake3(invocation.as_bytes()),
        action: store_result(source.path(), action, &[]),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let fresh = prediction("dependency", "fresh dependency");
    let edited_before = prediction("root", "root before the edit");
    let edited_after = prediction("root", "root after the edit");
    let mut missing = prediction("missing", "missing result");
    missing.action = CacheDigest::blake3(b"never stored");
    let restored = TaskActionManifest {
        version: 1,
        task: identity.clone(),
        predictions: vec![fresh.clone(), edited_before.clone(), missing],
    };
    let other = TaskActionManifest {
        version: 1,
        task: "f".repeat(64),
        predictions: vec![prediction("other", "another command")],
    };
    record_restored_predictions(source.path(), &workspace, &[restored, other]).unwrap();

    record_build_receipt(
        source.path(),
        &CacheDigest::blake3(b"run").hash,
        &identity,
        &workspace,
        Some(group),
        vec![edited_after.clone()],
    )
    .unwrap();

    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(
        receipt.predictions,
        vec![fresh.clone(), edited_after.clone()]
    );
    let archive = source.path().join("job.tar");
    let exported = export_group(source.path(), group, &archive).unwrap();
    assert_eq!(exported.actions, 2);
    assert!(
        !restored_predictions_path(source.path(), &workspace).exists(),
        "a group export retires the restored record"
    );

    // A build that is not exported with a group never carries them.
    record_restored_predictions(
        source.path(),
        &workspace,
        &[TaskActionManifest {
            version: 1,
            task: identity.clone(),
            predictions: vec![fresh],
        }],
    )
    .unwrap();
    record_build_receipt(
        source.path(),
        &CacheDigest::blake3(b"ungrouped").hash,
        &identity,
        &workspace,
        None,
        vec![edited_after.clone()],
    )
    .unwrap();
    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(receipt.predictions, vec![edited_after]);
}

fn restored_fixture(
    store: &Path,
    workspace: &Path,
    identity: &str,
    predictions: Vec<ActionPrediction>,
) {
    record_restored_predictions(
        store,
        workspace,
        &[TaskActionManifest {
            version: 1,
            task: identity.to_owned(),
            predictions,
        }],
    )
    .unwrap();
}

fn grouped_receipt(
    store: &Path,
    workspace: &Path,
    identity: &str,
    group: &str,
    run: &str,
    predictions: Vec<ActionPrediction>,
) {
    record_build_receipt(
        store,
        &CacheDigest::blake3(run.as_bytes()).hash,
        identity,
        workspace,
        Some(group),
        predictions,
    )
    .unwrap();
}

fn stored_prediction(store: &Path, invocation: &str, action: &str) -> ActionPrediction {
    ActionPrediction {
        invocation: CacheDigest::blake3(invocation.as_bytes()),
        action: store_result(store, action, &[]),
        adapter: "rustc".into(),
        payload: "{}".into(),
    }
}

#[test]
fn a_fresh_build_after_an_edit_does_not_bring_back_the_restored_action() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let identity = "e".repeat(64);
    let dependency = stored_prediction(source.path(), "dependency", "dependency");
    let before = stored_prediction(source.path(), "root", "root before");
    let after = stored_prediction(source.path(), "root", "root after");
    restored_fixture(
        source.path(),
        &workspace,
        &identity,
        vec![dependency.clone(), before],
    );
    let group = "github-run-42/test";
    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        group,
        "edit",
        vec![after.clone()],
    );
    // The same build again is now fresh and records nothing.
    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        group,
        "fresh",
        Vec::new(),
    );

    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(receipt.predictions, vec![dependency, after]);
}

#[test]
fn exporting_an_older_group_keeps_a_newer_restore() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let identity = "e".repeat(64);
    let old = stored_prediction(source.path(), "old", "old restore");
    let new = stored_prediction(source.path(), "new", "new restore");
    restored_fixture(source.path(), &workspace, &identity, vec![old.clone()]);
    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        "older",
        "older",
        Vec::new(),
    );
    // A later job restores another bundle before the older group is exported.
    restored_fixture(source.path(), &workspace, &identity, vec![new.clone()]);

    export_group(source.path(), "older", &source.path().join("older.tar")).unwrap();

    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        "newer",
        "newer",
        Vec::new(),
    );
    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(receipt.predictions, vec![new]);
    let exported = export_group(source.path(), "newer", &source.path().join("newer.tar")).unwrap();
    assert_eq!(exported.actions, 1);
    assert!(!restored_predictions_path(source.path(), &workspace).exists());
}

#[test]
fn restored_predictions_over_the_limit_give_way_oldest_first() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let identity = "e".repeat(64);
    let limit = 16 * 1024;
    // One stored result stands in for every restored action: only the
    // predictions' count matters to the bound.
    let action = store_result(source.path(), "shared result", &[]);
    let restored = (0..limit)
        .map(|index| ActionPrediction {
            invocation: CacheDigest::blake3(format!("restored-{index}").as_bytes()),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        })
        .collect::<Vec<_>>();
    restored_fixture(source.path(), &workspace, &identity, restored.clone());
    let current = stored_prediction(source.path(), "current", "current");

    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        "job",
        "run",
        vec![current.clone()],
    );

    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(receipt.predictions.len(), limit);
    assert_eq!(receipt.predictions.last(), Some(&current));
    assert_eq!(receipt.predictions[0], restored[1], "the oldest went first");
}

#[test]
fn a_cleared_restore_is_not_carried_into_later_receipts() {
    let source = tempfile::tempdir().unwrap();
    let workspace = source.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let identity = "e".repeat(64);
    let restored = stored_prediction(source.path(), "restored", "restored");
    let current = stored_prediction(source.path(), "current", "current");
    assert!(!restored_predictions_pending(source.path()));
    restored_fixture(source.path(), &workspace, &identity, vec![restored]);
    assert!(restored_predictions_pending(source.path()));

    clear_restored_predictions(source.path(), &workspace).unwrap();
    clear_restored_predictions(source.path(), &workspace).unwrap();

    assert!(!restored_predictions_pending(source.path()));
    grouped_receipt(
        source.path(),
        &workspace,
        &identity,
        "job",
        "run",
        vec![current.clone()],
    );
    let receipt = read_build_receipt(&latest_receipt_path(source.path(), &workspace)).unwrap();
    assert_eq!(receipt.predictions, vec![current]);
}

#[test]
fn configured_session_limits_and_live_lock_apply_to_real_and_dry_gc() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("store");
    write_session(&store, "100-1-aaaa", Duration::from_secs(3 * 86_400));
    write_session(&store, "200-1-bbbb", Duration::from_secs(2 * 86_400));
    write_session(&store, "300-1-cccc", Duration::from_secs(60));
    let writer = crate::events::EventWriter::new(&store);
    writer.started(Path::new("/workspace"), &["build".into()]);
    let live = crate::events::session_paths(&store, writer.id());
    let old = SystemTime::now() - Duration::from_secs(4 * 86_400);
    let time = filetime::FileTime::from_system_time(old);
    crate::filetime_compat::set_file_times(&live.events, time, time).unwrap();

    let age_only = SessionRetention {
        max_age: Some(Duration::from_secs(86_400)),
        max_sessions: None,
    };
    assert_eq!(
        gc_dry_run_with_sessions(&store, u64::MAX, age_only)
            .unwrap()
            .removed_session_streams,
        2
    );
    assert_eq!(session_count(&store), 4);
    let count_only = SessionRetention {
        max_age: None,
        max_sessions: Some(1),
    };
    assert_eq!(
        gc_dry_run_with_sessions(&store, u64::MAX, count_only)
            .unwrap()
            .removed_session_streams,
        2
    );
    assert_eq!(
        gc_with_sessions(&store, u64::MAX, count_only)
            .unwrap()
            .removed_session_streams,
        2
    );
    assert!(live.events.exists());
    assert_eq!(session_count(&store), 2);
    let unlimited = SessionRetention {
        max_age: None,
        max_sessions: None,
    };
    assert_eq!(
        gc_with_sessions(&store, u64::MAX, unlimited)
            .unwrap()
            .removed_session_streams,
        0
    );
    drop(writer);
    assert_eq!(
        gc_with_sessions(&store, u64::MAX, age_only)
            .unwrap()
            .removed_session_streams,
        1
    );
}
