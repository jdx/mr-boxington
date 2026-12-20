use super::*;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[test]
fn the_sentence_names_each_cache_its_size_age_and_whom_to_run_gc_as() {
    let now = SystemTime::now();
    let neighbor = |owner: &str, path: &str, bytes: u64, ago: Duration| Neighbor {
        owner: owner.to_owned(),
        path: PathBuf::from(path),
        bytes,
        collected: now - ago,
    };
    assert_eq!(describe(&[], now), None);
    assert_eq!(
        describe(
            &[
                neighbor("e2e", "/home/e2e/.cache/mbx", 427 << 30, 9 * DAY),
                neighbor("e2e", "/srv/e2e-targets", 20 << 30, 9 * DAY),
                neighbor(
                    "ci",
                    "/home/ci/.cache/mbx\u{1b}[2J",
                    1 << 30,
                    Duration::from_secs(3 * 60 * 60)
                ),
            ],
            now
        )
        .unwrap(),
        "other accounts' mbx caches on this disk: \
         e2e's at /home/e2e/.cache/mbx (427.0 GiB when it last collected, 9 days ago), \
         e2e's at /srv/e2e-targets (20.0 GiB when it last collected, 9 days ago), \
         ci's at /home/ci/.cache/mbx?[2J (1.0 GiB when it last collected, 3 hours ago); \
         only their own account or root can collect them, with `mbx gc` run as e2e or ci"
    );
}

#[cfg(unix)]
#[test]
fn a_holding_names_its_cache_by_an_absolute_path() {
    let holding = Holding::at(Path::new("cache"), 1).unwrap();
    assert!(holding.path.is_absolute(), "{}", holding.path.display());
    assert!(holding.path.ends_with("cache"));
}

#[cfg(unix)]
mod unix_records {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A shared directory like the real one, in a scratch directory.
    fn shared() -> (tempfile::TempDir, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("mbx-caches");
        (scratch, root)
    }

    fn me() -> u32 {
        // SAFETY: `getuid` takes nothing and cannot fail.
        unsafe { libc::getuid() }
    }

    #[test]
    fn a_recorded_cache_is_named_to_other_accounts_on_its_disk() {
        let (scratch, root) = shared();
        let cache = scratch.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        record(&root, &[Holding::at(&cache, 427 << 30).unwrap()]);

        let mode = std::fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o7777,
            0o1777,
            "every account may add, none remove another's"
        );

        // Another account looking at the same disk.
        let found = unix::neighbors_of(&root, scratch.path(), me().wrapping_add(1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].owner, unix::owner(me()));
        assert_eq!(found[0].path, cache);
        assert_eq!(found[0].bytes, 427 << 30);
        assert!(found[0].collected.elapsed().unwrap() < Duration::from_secs(60));

        assert!(
            neighbors(&root, scratch.path()).is_empty(),
            "an account's own caches are not its neighbors"
        );
    }

    #[test]
    fn a_cache_on_another_disk_or_holding_nothing_is_not_named() {
        let (scratch, root) = shared();
        let cache = scratch.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let elsewhere = Holding {
            path: PathBuf::from("/elsewhere"),
            device: device(scratch.path()).unwrap().wrapping_add(1),
            bytes: 1 << 30,
        };
        record(&root, &[Holding::at(&cache, 0).unwrap(), elsewhere]);
        assert!(unix::neighbors_of(&root, scratch.path(), me().wrapping_add(1)).is_empty());
    }

    #[test]
    fn a_record_naming_an_account_that_does_not_own_it_is_ignored() {
        let (scratch, root) = shared();
        let cache = scratch.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        record(&root, &[Holding::at(&cache, 1).unwrap()]);
        let forged = serde_json::json!({
            "version": 1,
            "uid": me().wrapping_add(7),
            "collected_unix_secs": 1,
            "holdings": [{"path": "/home/victim/.cache/mbx", "device": device(scratch.path()).unwrap(), "bytes": 1u64 << 40}],
        });
        std::fs::write(root.join("forged.json"), forged.to_string()).unwrap();

        let found = unix::neighbors_of(&root, scratch.path(), me().wrapping_add(1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, cache);
    }

    #[test]
    fn a_shared_directory_anyone_could_empty_or_a_link_to_one_is_not_used() {
        let (scratch, root) = shared();
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        let cache = scratch.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        record(&root, &[Holding::at(&cache, 1).unwrap()]);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "not sticky");

        let real = scratch.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        record(&link, &[Holding::at(&cache, 1).unwrap()]);
        assert_eq!(
            std::fs::read_dir(&real).unwrap().count(),
            0,
            "through a link"
        );
    }

    #[test]
    fn a_record_of_a_cache_that_is_gone_is_forgotten_and_a_new_one_replaces_the_old() {
        let (scratch, root) = shared();
        let gone = scratch.path().join("gone");
        std::fs::create_dir_all(&gone).unwrap();
        record(&root, &[Holding::at(&gone, 1).unwrap()]);
        std::fs::remove_dir(&gone).unwrap();

        let kept = scratch.path().join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        record(&root, &[Holding::at(&kept, 1).unwrap()]);
        record(&root, &[Holding::at(&kept, 2).unwrap()]);

        let found = unix::neighbors_of(&root, scratch.path(), me().wrapping_add(1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].path.clone(), found[0].bytes), (kept, 2));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn a_record_from_a_time_no_clock_can_hold_is_ignored() {
        let (scratch, root) = shared();
        let cache = scratch.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        record(&root, &[Holding::at(&cache, 1 << 30).unwrap()]);
        let written = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .unwrap();
        let mut forged: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&written).unwrap()).unwrap();
        forged["collected_unix_secs"] = serde_json::json!(u64::MAX);
        std::fs::write(&written, serde_json::to_vec(&forged).unwrap()).unwrap();

        let found = unix::neighbors_of(&root, scratch.path(), me().wrapping_add(1));

        assert!(found.is_empty(), "{found:?}");
    }
}
