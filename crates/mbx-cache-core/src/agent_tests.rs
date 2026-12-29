use super::*;
use crate::PinnedFile;
use crate::{
    ACTION_PROMISE_MEDIA_TYPE, ACTION_RESULT_BATCH_MEDIA_TYPE, ACTION_RESULT_MEDIA_TYPE,
    BLOB_PACK_BLOBS_HEADER, MAX_ACTION_PREDICTION_PAYLOAD,
};
use crate::{CacheDirectoryNode, CacheFileNode};
use std::time::Duration;

#[test]
fn overlap_timer_counts_concurrent_runs_once() {
    let timer = OverlapTimer::default();
    let outer = Instant::now();
    let first = timer.start();
    std::thread::sleep(Duration::from_millis(100));
    let second = timer.start();
    std::thread::sleep(Duration::from_millis(100));
    drop(first);
    std::thread::sleep(Duration::from_millis(100));
    drop(second);
    let elapsed = duration_ns(outer);

    // Summing the two runs would give at least 400 ms: more than the time
    // that passed, by the 100 ms they overlapped.
    assert!(timer.total_ns() >= 300_000_000);
    assert!(timer.total_ns() <= elapsed);
}

#[test]
fn overlap_timer_reports_a_run_still_active() {
    let timer = OverlapTimer::default();
    let outer = Instant::now();
    let first = timer.start();
    let second = timer.start();
    std::thread::sleep(Duration::from_millis(50));
    drop(first);
    // One run is still open, so the time so far is part of the reading.
    let open = timer.total_ns();
    assert!(open >= 50_000_000);
    std::thread::sleep(Duration::from_millis(50));
    drop(second);
    let elapsed = duration_ns(outer);
    // Reading did not commit the open interval, so it is counted once.
    let total = timer.total_ns();
    assert!(total >= 100_000_000);
    assert!(total >= open);
    assert!(total <= elapsed);
    assert_eq!(timer.total_ns(), total);
}

#[test]
fn overlap_timer_leaves_out_time_with_no_run() {
    let timer = OverlapTimer::default();
    let outer = Instant::now();
    drop(timer.start());
    std::thread::sleep(Duration::from_millis(100));
    let run = timer.start();
    std::thread::sleep(Duration::from_millis(50));
    drop(run);
    let elapsed = duration_ns(outer);

    assert!(timer.total_ns() >= 50_000_000);
    assert!(timer.total_ns() <= elapsed - 100_000_000);
}

#[test]
fn directory_queue_counts_only_unique_unseen_nodes() {
    let shared = CacheDigest::blake3(b"shared");
    let first = CacheDigest::blake3(b"first");
    let second = CacheDigest::blake3(b"second");
    let overflow = CacheDigest::blake3(b"overflow");
    let seen = BTreeMap::from([(shared.clone(), ())]);
    let mut pending = BTreeMap::new();

    assert!(queue_prefetch_directory(&seen, &mut pending, shared, 3));
    assert!(pending.is_empty());
    assert!(queue_prefetch_directory(
        &seen,
        &mut pending,
        first.clone(),
        3
    ));
    assert!(queue_prefetch_directory(&seen, &mut pending, first, 3));
    assert!(queue_prefetch_directory(&seen, &mut pending, second, 3));
    assert!(!queue_prefetch_directory(&seen, &mut pending, overflow, 3));
    assert_eq!(pending.len(), 2);
}

async fn handshake(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), version: &str) {
    let request = AgentRequest::Hello {
        protocol: AGENT_PROTOCOL_VERSION,
        client_version: version.to_string(),
    };
    let mut encoded = serde_json::to_vec(&request).unwrap();
    encoded.push(b'\n');
    stream.write_all(&encoded).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = String::new();
    BufReader::new(stream)
        .read_line(&mut response)
        .await
        .unwrap();
    assert!(matches!(
        serde_json::from_str(&response).unwrap(),
        AgentResponse::Hello { .. }
    ));
}

#[tokio::test]
async fn rejects_a_request_that_never_ends_its_line() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move { agent.handle_connection(server).await });

    handshake(&mut client, "test-version").await;
    // Never send a newline: the agent must give up rather than buffer
    // whatever a peer is willing to write.
    let filler = vec![b'x'; 64 * 1024];
    let mut written = 0usize;
    while written <= MAX_REQUEST_BYTES {
        if client.write_all(&filler).await.is_err() {
            break;
        }
        written += filler.len();
    }

    let error = task.await.unwrap().err().unwrap();
    assert!(
        error.to_string().contains("exceeded"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn counts_compilations_it_could_not_look_up() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    for _ in 0..3 {
        agent.respond(AgentRequest::RecordUnconsulted).await;
    }

    let stats = agent.stats();
    assert_eq!(stats.unconsulted, 3);
    // Not a miss: nothing was looked up, and a hit rate computed over these
    // would be a rate over lookups that never happened.
    assert_eq!(stats.lookups, 0);
    assert_eq!(stats.hits, 0);
}

#[tokio::test]
async fn records_compiler_time_by_outcome_and_crate() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for (outcome, crate_name, duration_ns) in [
        ("miss", Some("slow_crate"), 17),
        ("miss", Some("slow_crate"), 5),
        ("bypass", Some("linked_bin"), 11),
        ("verification", Some("not_uncached"), 7),
    ] {
        let response = agent
            .respond(AgentRequest::RecordCompilerInvocation {
                outcome: outcome.into(),
                crate_name: crate_name.map(str::to_string),
                duration_ns,
                metadata: None,
            })
            .await;
        assert!(matches!(
            response,
            AgentResponse::CompilerInvocationRecorded
        ));
    }

    let stats = agent.stats();
    assert_eq!(stats.compiler["miss"].invocations, 2);
    assert_eq!(stats.compiler["miss"].duration_ns, 22);
    assert_eq!(stats.compiler["bypass"].duration_ns, 11);
    assert_eq!(stats.slow_compilations["slow_crate"], 22);
    assert_eq!(stats.slow_compilations["linked_bin"], 11);
    assert!(!stats.slow_compilations.contains_key("not_uncached"));
}

#[tokio::test]
async fn a_stalled_progress_printer_cannot_block_cache_requests() {
    let directory = tempfile::tempdir().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_progress_reporter(move |_| {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        });
    let progress = || AgentRequest::RecordDebug {
        target: "mbx::scheduler-progress".into(),
        message: "still waiting".into(),
    };
    assert!(matches!(
        agent.respond(progress()).await,
        AgentResponse::DebugRecorded
    ));
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    for _ in 0..100 {
        assert!(matches!(
            agent.respond(progress()).await,
            AgentResponse::DebugRecorded
        ));
    }
    assert!(matches!(
        agent.respond(AgentRequest::RecordUnconsulted).await,
        AgentResponse::UnconsultedRecorded
    ));
    assert!(
        entered_rx.try_recv().is_err(),
        "one outstanding printer only"
    );
    release_tx.send(()).unwrap();
}

#[tokio::test]
async fn scheduler_progress_does_not_consume_or_depend_on_the_diagnostic_budget() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for index in 0..MAX_DIAGNOSTICS + 10 {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordDebug {
                    target: "mbx::scheduler-progress".into(),
                    message: format!("still waiting {index} minutes; queue position 2 of 3"),
                })
                .await,
            AgentResponse::DebugRecorded
        ));
    }
    assert!(agent.diagnostics.lock().unwrap().is_empty());
    for index in 0..MAX_DIAGNOSTICS {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordWarning {
                    message: format!("cache warning {index}"),
                })
                .await,
            AgentResponse::WarningRecorded
        ));
    }
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordDebug {
                target: "mbx::scheduler-progress".into(),
                message: "still waiting after warning budget was filled".into(),
            })
            .await,
        AgentResponse::DebugRecorded
    ));
    assert_eq!(agent.diagnostics.lock().unwrap().len(), MAX_DIAGNOSTICS);
    for message in [
        String::new(),
        "bad\nmessage".into(),
        "x".repeat(MAX_DIAGNOSTIC_BYTES + 1),
    ] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordDebug {
                    target: "mbx::scheduler-progress".into(),
                    message,
                })
                .await,
            AgentResponse::Error { .. }
        ));
    }
}

#[tokio::test]
async fn surfaces_each_shim_diagnostic_once_per_severity() {
    struct Collected(Mutex<Vec<(DiagnosticLevel, String)>>);
    impl AgentEventObserver for Collected {
        fn event(&self, event: AgentEvent) {
            let diagnostic = match event {
                AgentEvent::Warning { message } => (DiagnosticLevel::Warning, message),
                AgentEvent::Error { message } => (DiagnosticLevel::Error, message),
                _ => return,
            };
            self.0.lock().unwrap().push(diagnostic);
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(Collected(Mutex::new(Vec::new())));
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());

    for _ in 0..3 {
        let response = agent
            .respond(AgentRequest::RecordWarning {
                message: "same diagnostic text".into(),
            })
            .await;
        assert!(matches!(response, AgentResponse::WarningRecorded));
    }
    for _ in 0..3 {
        let response = agent
            .respond(AgentRequest::RecordError {
                message: "same diagnostic text".into(),
            })
            .await;
        assert!(matches!(response, AgentResponse::ErrorRecorded));
    }
    // A different message is its own warning diagnostic, not a repeat.
    agent
        .respond(AgentRequest::RecordWarning {
            message: "verification was not recorded".into(),
        })
        .await;

    assert_eq!(
        *observer.0.lock().unwrap(),
        vec![
            (DiagnosticLevel::Warning, "same diagnostic text".to_string()),
            (DiagnosticLevel::Error, "same diagnostic text".to_string()),
            (
                DiagnosticLevel::Warning,
                "verification was not recorded".to_string()
            ),
        ]
    );
}

#[tokio::test]
async fn rejects_malformed_shim_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for message in [
        String::new(),
        "two\nlines".into(),
        "wide".repeat(MAX_DIAGNOSTIC_BYTES),
    ] {
        let response = agent.respond(AgentRequest::RecordWarning { message }).await;
        assert!(matches!(response, AgentResponse::Error { .. }));
    }
    for message in [
        String::new(),
        "two\nlines".into(),
        "wide".repeat(MAX_DIAGNOSTIC_BYTES),
    ] {
        let response = agent.respond(AgentRequest::RecordError { message }).await;
        assert!(matches!(response, AgentResponse::Error { .. }));
    }
}

#[tokio::test]
async fn a_fatal_diagnostic_over_the_shared_cap_is_rejected() {
    struct Counter(AtomicU64);
    impl AgentEventObserver for Counter {
        fn event(&self, event: AgentEvent) {
            if matches!(event, AgentEvent::Warning { .. } | AgentEvent::Error { .. }) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(Counter(AtomicU64::new(0)));
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());

    for index in 0..MAX_DIAGNOSTICS {
        let response = agent
            .respond(AgentRequest::RecordWarning {
                message: format!("unique warning {index}"),
            })
            .await;
        assert!(matches!(response, AgentResponse::WarningRecorded));
    }
    // A duplicate warning remains acknowledged after the cap, while a new
    // fatal reason receives an error response so its caller can print it.
    let response = agent
        .respond(AgentRequest::RecordWarning {
            message: "unique warning 0".into(),
        })
        .await;
    assert!(matches!(response, AgentResponse::WarningRecorded));
    let response = agent
        .respond(AgentRequest::RecordError {
            message: "fatal reason after cap".into(),
        })
        .await;
    assert!(matches!(response, AgentResponse::Error { .. }));

    assert_eq!(
        observer.0.load(Ordering::Relaxed),
        u64::try_from(MAX_DIAGNOSTICS).unwrap()
    );
}

#[tokio::test]
async fn stops_surfacing_shim_warnings_at_the_cap() {
    struct Counter(AtomicU64);
    impl AgentEventObserver for Counter {
        fn event(&self, event: AgentEvent) {
            if matches!(event, AgentEvent::Warning { .. }) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(Counter(AtomicU64::new(0)));
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());

    for index in 0..MAX_DIAGNOSTICS + 10 {
        let response = agent
            .respond(AgentRequest::RecordWarning {
                message: format!("unique failure {index}"),
            })
            .await;
        if index < MAX_DIAGNOSTICS {
            assert!(matches!(response, AgentResponse::WarningRecorded));
        } else {
            assert!(matches!(response, AgentResponse::Error { .. }));
        }
    }

    // A message already surfaced remains acknowledged even after the cap.
    let response = agent
        .respond(AgentRequest::RecordWarning {
            message: "unique failure 0".into(),
        })
        .await;
    assert!(matches!(response, AgentResponse::WarningRecorded));

    assert_eq!(
        observer.0.load(Ordering::Relaxed),
        u64::try_from(MAX_DIAGNOSTICS).unwrap()
    );
}

#[tokio::test]
async fn counts_bypasses_by_reason() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    for kind in [
        "unsupported-crate-type",
        "unsupported-crate-type",
        "incremental",
    ] {
        agent
            .respond(AgentRequest::RecordBypass { kind: kind.into() })
            .await;
    }

    let stats = agent.stats();
    assert_eq!(stats.bypasses.get("unsupported-crate-type"), Some(&2));
    assert_eq!(stats.bypasses.get("incremental"), Some(&1));
}

/// Outcomes are a closed set because they name the categories a build summary
/// adds up; an unrecognized one would appear as its own line and count as
/// nothing.
#[tokio::test]
async fn compiler_invocations_are_counted_by_known_outcomes() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    for outcome in ["miss", "incremental-miss", "incremental-unconsulted"] {
        agent
            .respond(AgentRequest::RecordCompilerInvocation {
                outcome: outcome.into(),
                crate_name: Some("demo".into()),
                duration_ns: 10,
                metadata: None,
            })
            .await;
    }
    let rejected = agent
        .respond(AgentRequest::RecordCompilerInvocation {
            outcome: "invented".into(),
            crate_name: None,
            duration_ns: 0,
            metadata: None,
        })
        .await;

    let stats = agent.stats();
    // The incremental miss joins the plain one: both asked and both compiled.
    assert_eq!(stats.compiler.get("miss").map(|it| it.invocations), Some(2));
    assert_eq!(
        stats.compiler.get("unconsulted").map(|it| it.invocations),
        Some(1)
    );
    assert_eq!(stats.incremental_compilations, 2);
    assert!(matches!(rejected, AgentResponse::Error { .. }));
}

#[tokio::test]
async fn handshake_and_blob_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    std::fs::write(&source, b"cached object").unwrap();
    let digest = CacheDigest::blake3(b"cached object");
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let server_agent = agent.clone();
    let task = tokio::spawn(async move { server_agent.handle_connection(server).await });

    handshake(&mut client, "test-version").await;
    let request = AgentRequest::StoreBlob {
        digest: digest.clone(),
        source,
        link: false,
    };
    let mut encoded = serde_json::to_vec(&request).unwrap();
    encoded.push(b'\n');
    client.write_all(&encoded).await.unwrap();
    let mut response = String::new();
    BufReader::new(&mut client)
        .read_line(&mut response)
        .await
        .unwrap();
    assert!(matches!(
        serde_json::from_str(&response).unwrap(),
        AgentResponse::Stored { .. }
    ));
    drop(client);
    task.await.unwrap().unwrap();
    let stats = agent.stats();
    assert_eq!(stats.stores, 1);
    assert_eq!(stats.stored_bytes, digest.size);
    // The time a store spends writing the CAS is what the summary's "CAS
    // write" figure reports; a build that only stores must not report none.
    assert!(stats.local_cas_write_duration_ns > 0);
    assert_eq!(
        AgentStats {
            stores: 0,
            stored_bytes: 0,
            local_cas_write_duration_ns: 0,
            ..stats
        },
        AgentStats::default()
    );
}

/// Only a store the shim marked as a compiler output may share the output's
/// file. Where the filesystem clones, neither does.
#[cfg(unix)]
#[test]
fn the_agent_links_only_outputs_the_shim_marks() {
    use std::os::unix::fs::MetadataExt as _;
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut connection = ConnectionUploads::default();
    let mut store = |name: &str, bytes: &[u8], link: bool| {
        let source = directory.path().join(name);
        std::fs::write(&source, bytes).unwrap();
        let digest = CacheDigest::blake3(bytes);
        let AgentResponse::Stored { path } = runtime
            .block_on(agent.store_blob(&digest, &source, link, &mut connection))
            .unwrap()
        else {
            panic!("not stored");
        };
        let source = std::fs::metadata(&source).unwrap();
        let stored = std::fs::metadata(&path).unwrap();
        (
            source.ino() == stored.ino(),
            source.permissions().readonly(),
        )
    };

    assert_eq!(store("staged", b"staging file", false), (false, false));
    let (shared, read_only) = store("output", b"compiler output", true);
    assert_eq!(
        shared, read_only,
        "a linked output is read-only, and only it"
    );
    let probe = directory.path().join("probe");
    std::fs::write(&probe, b"probe").unwrap();
    if !crate::shared_file::try_clone(&probe, &directory.path().join("probe-clone")).unwrap() {
        assert!(shared, "a filesystem that cannot clone links");
    }
}

/// A blob torn by a crash between its rename and the bytes reaching disk sits
/// under a valid name with the wrong content. Nothing restores from it, and
/// nothing fails on it either: it is a miss, and the compilation that follows
/// republishes over it.
#[test]
fn a_torn_blob_is_a_miss_that_republishing_repairs() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let digest = CacheDigest::blake3(b"cached object");
    let path = agent.cas.store_bytes(&digest, b"cached object").unwrap();
    std::fs::write(&path, b"torn").unwrap();

    assert_eq!(agent.find_verified_blob(&digest).unwrap(), None);
    assert!(!agent.verified_blobs.lock().unwrap().contains_key(&digest));
    assert!(
        agent.cas.find(&digest).is_err(),
        "the bytes on disk stay wrong until republished"
    );

    let source = directory.path().join("source");
    std::fs::write(&source, b"cached object").unwrap();
    let mut connection = ConnectionUploads::default();
    let response = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(agent.store_blob(&digest, &source, false, &mut connection))
        .unwrap();
    assert!(matches!(response, AgentResponse::Stored { .. }));
    assert_eq!(
        agent.find_verified_blob(&digest).unwrap(),
        Some(path.clone())
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"cached object");
}

/// A pending action whose blobs are all intact is a hit; one whose blob is
/// torn is a miss for that blob, never an error and never a hit.
#[tokio::test]
async fn a_lookup_of_a_torn_blob_reports_a_miss_not_an_error() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let intact = CacheDigest::blake3(b"intact object");
    let torn = CacheDigest::blake3(b"torn object");
    let intact_path = agent.cas.store_bytes(&intact, b"intact object").unwrap();
    let torn_path = agent.cas.store_bytes(&torn, b"torn object").unwrap();
    std::fs::write(&torn_path, b"torn").unwrap();

    let response = agent
        .find_blobs(vec![intact.clone(), torn.clone()])
        .await
        .unwrap();
    match response {
        AgentResponse::Blobs { paths } => assert_eq!(paths, vec![Some(intact_path), None]),
        other => panic!("unexpected response {other:?}"),
    }
}

/// Blobs verified side by side still answer in request order, whether a
/// digest was already remembered, is repeated, or is not stored at all, and
/// every one found is remembered for the next lookup.
#[tokio::test]
async fn a_wide_blob_lookup_answers_in_request_order() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let stored = (0..40)
        .map(|index| {
            let bytes = format!("object {index}").into_bytes();
            let digest = CacheDigest::blake3(&bytes);
            let path = agent.cas.store_bytes(&digest, &bytes).unwrap();
            (digest, path)
        })
        .collect::<Vec<_>>();
    assert!(agent.find_verified_blob(&stored[7].0).unwrap().is_some());
    let absent = CacheDigest::blake3(b"never stored");

    let mut digests = stored
        .iter()
        .map(|(digest, _)| digest.clone())
        .collect::<Vec<_>>();
    digests.insert(3, absent.clone());
    digests.push(stored[0].0.clone());
    let mut expected = stored
        .iter()
        .map(|(_, path)| Some(path.clone()))
        .collect::<Vec<_>>();
    expected.insert(3, None);
    expected.push(Some(stored[0].1.clone()));

    match agent.find_blobs(digests).await.unwrap() {
        AgentResponse::Blobs { paths } => assert_eq!(paths, expected),
        other => panic!("unexpected response {other:?}"),
    }
    let remembered = agent.verified_blobs.lock().unwrap();
    assert!(
        stored
            .iter()
            .all(|(digest, _)| remembered.contains_key(digest))
    );
    assert!(!remembered.contains_key(&absent));
}

/// A remembered blob is revalidated by file identity rather than by rehashing
/// it, so an overwrite that preserves the length is still caught: writing the
/// file moves its modification time. The modification time is set explicitly
/// here so the test does not depend on the filesystem's timestamp resolution.
#[test]
fn remembered_blobs_reject_same_size_corruption() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let digest = CacheDigest::blake3(b"cached object");
    let path = agent.cas.store_bytes(&digest, b"cached object").unwrap();
    assert_eq!(
        agent.find_verified_blob(&digest).unwrap(),
        Some(path.clone())
    );

    let corrupted = b"broken object";
    assert_eq!(corrupted.len() as u64, digest.size);
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    std::io::Write::write_all(&mut file, corrupted).unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    drop(file);

    assert_eq!(agent.find_verified_blob(&digest).unwrap(), None);
    assert!(!agent.verified_blobs.lock().unwrap().contains_key(&digest));
}

#[test]
fn remembered_blobs_reject_truncation() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let digest = CacheDigest::blake3(b"cached object");
    let path = agent.cas.store_bytes(&digest, b"cached object").unwrap();
    assert_eq!(
        agent.find_verified_blob(&digest).unwrap(),
        Some(path.clone())
    );

    std::fs::write(&path, b"torn").unwrap();

    assert_eq!(agent.find_verified_blob(&digest).unwrap(), None);
    assert!(!agent.verified_blobs.lock().unwrap().contains_key(&digest));
}

#[test]
fn remembered_blobs_notice_eviction() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let digest = CacheDigest::blake3(b"cached object");
    let path = agent.cas.store_bytes(&digest, b"cached object").unwrap();
    assert_eq!(
        agent.find_verified_blob(&digest).unwrap(),
        Some(path.clone())
    );

    std::fs::remove_file(&path).unwrap();

    assert_eq!(agent.find_verified_blob(&digest).unwrap(), None);
    assert!(!agent.verified_blobs.lock().unwrap().contains_key(&digest));
}

#[derive(Default)]
struct RecordingObserver {
    events: Mutex<Vec<AgentEvent>>,
}

impl AgentEventObserver for RecordingObserver {
    fn event(&self, event: AgentEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[test]
fn diagnostic_and_action_events_are_emitted_as_one_pair() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let barrier = Arc::new(std::sync::Barrier::new(9));
    let threads = (0..8)
        .map(|index| {
            let agent = agent.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let crate_name = format!("unit-{index}");
                barrier.wait();
                agent.emit_action(
                    Some(AgentEvent::ActionDiagnostic {
                        outcome: "miss".into(),
                        crate_name: Some(crate_name.clone()),
                        diagnostic: ActionDiagnostic {
                            action: CacheDigest::blake3(crate_name.as_bytes()),
                            components: BTreeMap::new(),
                            inputs: BTreeMap::new(),
                        },
                    }),
                    AgentEvent::CompilerInvocation {
                        outcome: "miss".into(),
                        crate_name: Some(crate_name),
                        duration_ns: 1,
                        incremental: false,
                        metadata: None,
                    },
                );
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }

    let events = observer.events.lock().unwrap();
    assert_eq!(events.len(), 16);
    for pair in events.as_chunks::<2>().0 {
        assert!(matches!(
            pair,
            [
                AgentEvent::ActionDiagnostic {
                    crate_name: Some(diagnostic_crate),
                    ..
                },
                AgentEvent::CompilerInvocation {
                    crate_name: Some(action_crate),
                    ..
                }
            ] if diagnostic_crate == action_crate
        ));
    }
}

#[tokio::test]
async fn reports_each_accounted_decision_to_an_observer() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let diagnostic = ActionDiagnostic {
        action: CacheDigest::blake3(b"action"),
        components: BTreeMap::new(),
        inputs: BTreeMap::new(),
    };

    agent
        .respond(AgentRequest::RecordBypass {
            kind: "incremental".into(),
        })
        .await;
    agent.respond(AgentRequest::RecordUnconsulted).await;
    agent
        .handle_requests([
            AgentRequest::RecordWarning {
                message: format!(
                    "{ACTION_DIAGNOSTIC_PREFIX}{}",
                    serde_json::json!({
                        "outcome": "miss",
                        "crate_name": "serde",
                        "diagnostic": diagnostic,
                    })
                ),
            },
            AgentRequest::RecordCompilerInvocation {
                outcome: "miss".into(),
                crate_name: Some("serde".into()),
                duration_ns: 42,
                metadata: None,
            },
        ])
        .await;
    agent
        .respond(AgentRequest::RecordActionVerification {
            matched: false,
            restore: RestoreStats::default(),
            metadata: None,
        })
        .await;

    let events = observer.events.lock().unwrap();
    assert!(matches!(
        events.as_slice(),
        [
            AgentEvent::Bypass { kind },
            AgentEvent::Unconsulted,
            AgentEvent::ActionDiagnostic {
                outcome: diagnostic_outcome,
                crate_name: Some(diagnostic_crate),
                diagnostic: observed,
            },
            AgentEvent::CompilerInvocation {
                outcome,
                crate_name: Some(crate_name),
                duration_ns: 42,
                ..
            },
            AgentEvent::Verification { matched: false, .. },
        ] if kind == "incremental"
            && diagnostic_outcome == "miss"
            && diagnostic_crate == "serde"
            && observed == &diagnostic
            && outcome == "miss"
            && crate_name == "serde"
    ));
}

/// A bypass reason and the compiler run it caused arrive as one event, so the
/// reason is recorded with the crate and the time it cost. A reason sent without
/// a compile is still reported, once its connection ends.
#[tokio::test]
async fn a_bypass_reported_with_its_compile_names_the_crate_and_time() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());

    agent
        .handle_requests([
            AgentRequest::RecordBypass {
                kind: "native-library".into(),
            },
            AgentRequest::RecordDebug {
                target: "mbx::session".into(),
                message: "rustc cache bypassed".into(),
            },
            AgentRequest::RecordCompilerInvocation {
                outcome: "bypass".into(),
                crate_name: Some("ring".into()),
                duration_ns: 42,
                metadata: None,
            },
        ])
        .await;
    agent
        .handle_requests([AgentRequest::RecordBypass {
            kind: "rustdoc".into(),
        }])
        .await;
    agent
        .handle_requests([AgentRequest::RecordCompilerInvocation {
            outcome: "bypass".into(),
            crate_name: Some("build_script_build".into()),
            duration_ns: 7,
            metadata: None,
        }])
        .await;

    let events = observer.events.lock().unwrap();
    assert!(
        matches!(
            events.as_slice(),
            [
                AgentEvent::BypassedCompilation {
                    kind,
                    crate_name: Some(crate_name),
                    duration_ns: 42,
                    ..
                },
                AgentEvent::Bypass { kind: unclaimed },
                AgentEvent::CompilerInvocation {
                    outcome,
                    duration_ns: 7,
                    ..
                },
            ] if kind == "native-library"
                && crate_name == "ring"
                && unclaimed == "rustdoc"
                && outcome == "bypass"
        ),
        "{events:?}"
    );
    let stats = agent.stats();
    assert_eq!(stats.bypasses.get("native-library"), Some(&1));
    assert_eq!(stats.bypasses.get("rustdoc"), Some(&1));
    assert_eq!(
        stats.compiler.get("bypass").map(|stats| stats.invocations),
        Some(2)
    );
}

/// A shim reports its bypass reason before the compiler runs. If the shim
/// dies before the compile finishes, its connection closes with the reason
/// still held, and the reason is reported then rather than lost.
#[tokio::test]
async fn a_bypass_held_by_an_interrupted_connection_is_still_reported() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let task = tokio::spawn(async move { agent.handle_connection(server).await });

    handshake(&mut client, "test-version").await;
    let mut encoded = serde_json::to_vec(&AgentRequest::RecordBypass {
        kind: "native-library".into(),
    })
    .unwrap();
    encoded.push(b'\n');
    client.write_all(&encoded).await.unwrap();
    let mut response = String::new();
    BufReader::new(&mut client)
        .read_line(&mut response)
        .await
        .unwrap();
    assert!(observer.events.lock().unwrap().is_empty());
    drop(client);
    task.await.unwrap().unwrap();

    let events = observer.events.lock().unwrap();
    assert!(
        matches!(events.as_slice(), [AgentEvent::Bypass { kind }] if kind == "native-library"),
        "{events:?}"
    );
}

/// A cold store records every compilation it publishes as unconsulted, so its
/// diagnostics are the only record of the keys a later checkout looks up. They
/// were dropped at this boundary, leaving a cross-checkout miss with nothing to
/// be compared against.
/// The adapter reports one outcome; the agent keeps the two facts in it apart.
#[tokio::test]
async fn an_incremental_outcome_records_its_lookup_and_its_state_separately() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    for outcome in ["incremental-miss", "incremental-unconsulted"] {
        agent
            .respond(AgentRequest::RecordCompilerInvocation {
                outcome: outcome.into(),
                crate_name: Some("serde".into()),
                duration_ns: 42,
                metadata: None,
            })
            .await;
    }

    let stats = agent.stats();
    assert_eq!(stats.incremental_compilations, 2);
    assert_eq!(
        stats.compiler.get("miss").map(|stats| stats.invocations),
        Some(1)
    );
    assert_eq!(
        stats
            .compiler
            .get("unconsulted")
            .map(|stats| stats.invocations),
        Some(1)
    );
    // The word that carried both facts is not an outcome any more.
    assert!(!stats.compiler.contains_key("incremental"));
}

/// The diagnostic and the invocation it belongs to are paired by outcome, so
/// both have to be normalized or the ledger row arrives without its key details
/// and `mbx explain` has nothing to compare.
#[tokio::test]
async fn an_incremental_miss_keeps_the_diagnostic_it_was_sent_with() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let diagnostic = ActionDiagnostic {
        action: CacheDigest::blake3(b"action"),
        components: BTreeMap::new(),
        inputs: BTreeMap::new(),
    };

    agent
        .handle_requests([
            AgentRequest::RecordWarning {
                message: format!(
                    "{ACTION_DIAGNOSTIC_PREFIX}{}",
                    serde_json::json!({
                        "outcome": "incremental-miss",
                        "crate_name": "serde",
                        "diagnostic": diagnostic,
                    })
                ),
            },
            AgentRequest::RecordCompilerInvocation {
                outcome: "incremental-miss".into(),
                crate_name: Some("serde".into()),
                duration_ns: 42,
                metadata: None,
            },
        ])
        .await;

    let events = observer.events.lock().unwrap();
    assert!(
        matches!(
            events.as_slice(),
            [
                AgentEvent::ActionDiagnostic {
                    outcome: diagnostic_outcome,
                    diagnostic: observed,
                    ..
                },
                AgentEvent::CompilerInvocation { outcome, .. },
            ] if diagnostic_outcome == "miss" && outcome == "miss" && observed == &diagnostic
        ),
        "{events:?}"
    );
}

/// The TUI's per-unit column reports what the cache did, so an incremental
/// compilation lands under its lookup rather than a label of its own.
#[tokio::test]
async fn a_unit_outcome_is_recorded_as_what_its_lookup_did() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    agent
        .respond(AgentRequest::RecordDebug {
            target: "mbx::unit-outcome".into(),
            message: serde_json::to_string(&("lib:serde", "incremental-miss")).unwrap(),
        })
        .await;

    let stats = agent.stats();
    assert_eq!(
        stats.unit_outcomes.get("lib:serde"),
        Some(&BTreeSet::from(["miss".to_string()]))
    );
}

#[tokio::test]
async fn an_unconsulted_compilation_keeps_its_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let diagnostic = ActionDiagnostic {
        action: CacheDigest::blake3(b"published-while-cold"),
        components: BTreeMap::new(),
        inputs: BTreeMap::new(),
    };

    agent
        .handle_requests([
            AgentRequest::RecordWarning {
                message: format!(
                    "{ACTION_DIAGNOSTIC_PREFIX}{}",
                    serde_json::json!({
                        "outcome": "unconsulted",
                        "crate_name": "serde",
                        "diagnostic": diagnostic,
                    })
                ),
            },
            AgentRequest::RecordCompilerInvocation {
                outcome: "unconsulted".into(),
                crate_name: Some("serde".into()),
                duration_ns: 42,
                metadata: None,
            },
        ])
        .await;

    let events = observer.events.lock().unwrap();
    assert!(
        matches!(
            events.as_slice(),
            [
                AgentEvent::ActionDiagnostic {
                    outcome: diagnostic_outcome,
                    crate_name: Some(diagnostic_crate),
                    diagnostic: observed,
                },
                AgentEvent::CompilerInvocation { outcome, .. },
            ] if diagnostic_outcome == "unconsulted"
                && diagnostic_crate == "serde"
                && observed == &diagnostic
                && outcome == "unconsulted"
        ),
        "{events:?}"
    );
}

/// Outcomes that describe no action key stay out: a bypass has no key to
/// record, and accepting one would attach it to the next invocation that asks.
#[tokio::test]
async fn a_diagnostic_for_an_unkeyed_outcome_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());
    let diagnostic = ActionDiagnostic {
        action: CacheDigest::blake3(b"bypassed"),
        components: BTreeMap::new(),
        inputs: BTreeMap::new(),
    };

    agent
        .handle_requests([
            AgentRequest::RecordWarning {
                message: format!(
                    "{ACTION_DIAGNOSTIC_PREFIX}{}",
                    serde_json::json!({
                        "outcome": "bypass",
                        "crate_name": "serde",
                        "diagnostic": diagnostic,
                    })
                ),
            },
            AgentRequest::RecordCompilerInvocation {
                outcome: "bypass".into(),
                crate_name: Some("serde".into()),
                duration_ns: 42,
                metadata: None,
            },
        ])
        .await;

    let events = observer.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ActionDiagnostic { .. })),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_rejected_hit_reports_no_event() {
    let directory = tempfile::tempdir().unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version")
        .with_observer(observer.clone());

    // A hit for an action the store never had is an error, and an error is not
    // an outcome an observer should see.
    let diagnostic = ActionDiagnostic {
        action: CacheDigest::blake3(b"absent"),
        components: BTreeMap::new(),
        inputs: BTreeMap::new(),
    };
    let responses = agent
        .handle_requests([
            AgentRequest::RecordWarning {
                message: format!(
                    "{ACTION_DIAGNOSTIC_PREFIX}{}",
                    serde_json::json!({
                        "outcome": "hit",
                        "crate_name": "serde",
                        "diagnostic": diagnostic,
                    })
                ),
            },
            AgentRequest::RecordActionHit {
                action: CacheDigest::blake3(b"absent"),
                restore: RestoreStats::default(),
                crate_name: Some("serde".into()),
                metadata: None,
            },
        ])
        .await;

    assert!(matches!(responses[1], AgentResponse::Error { .. }));
    assert!(observer.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_hit_carrying_an_unusable_crate_name_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    let response = agent
        .respond(AgentRequest::RecordActionHit {
            action: CacheDigest::blake3(b"action"),
            restore: RestoreStats::default(),
            crate_name: Some("serde\nrustc".into()),
            metadata: None,
        })
        .await;

    assert!(matches!(
        response,
        AgentResponse::Error { message } if message.contains("invalid compiler crate name")
    ));
}

/// A stored result whose outputs nest one directory inside another, every
/// object it names -- the action, the metadata and the compiler output it
/// names, both directory objects and both outputs -- and the files of the
/// record and of each object in that order, all last used `USE_REFRESH` times
/// three ago.
fn stored_result_used_long_ago(
    agent: &CacheAgent,
) -> (CacheDigest, Vec<CacheDigest>, Vec<PathBuf>) {
    let file = |name: &str, contents: &[u8]| {
        let digest = CacheDigest::blake3(contents);
        agent.cas.store_bytes(&digest, contents).unwrap();
        CacheFileNode {
            digest,
            executable: false,
            mode: 0o644,
            name: name.into(),
        }
    };
    let directory = |directories, files| {
        let bytes = serde_json::to_vec(&CacheDirectory {
            directories,
            files,
            symlinks: Vec::new(),
            version: 1,
        })
        .unwrap();
        let digest = CacheDigest::blake3(&bytes);
        agent.cas.store_bytes(&digest, &bytes).unwrap();
        digest
    };
    let deps = file("libdep.rlib", b"rlib");
    let nested = directory(Vec::new(), vec![deps.clone()]);
    let output = file("out.d", b"dep-info");
    let output_root = directory(
        vec![CacheDirectoryNode {
            digest: nested.clone(),
            mode: 0o755,
            name: "deps".into(),
        }],
        vec![output.clone()],
    );
    let action = CacheDigest::blake3(b"action");
    agent.cas.store_bytes(&action, b"action").unwrap();
    let stdout = CacheDigest::blake3(b"");
    let stderr = CacheDigest::blake3(b"warning: unused variable");
    agent.cas.store_bytes(&stdout, b"").unwrap();
    agent
        .cas
        .store_bytes(&stderr, b"warning: unused variable")
        .unwrap();
    let metadata_bytes = serde_json::to_vec(&crate::RustcMetadata {
        version: 1,
        kind: "rustc".into(),
        stdout: stdout.clone(),
        stderr: stderr.clone(),
    })
    .unwrap();
    let metadata = CacheDigest::blake3(&metadata_bytes);
    agent.cas.store_bytes(&metadata, &metadata_bytes).unwrap();
    agent
        .actions
        .store(&RemoteActionResult {
            action: action.clone(),
            metadata: Some(metadata.clone()),
            output_root: Some(output_root.clone()),
            version: 1,
        })
        .unwrap();
    let objects = vec![
        action.clone(),
        metadata,
        stdout,
        stderr,
        output_root,
        nested,
        output.digest,
        deps.digest,
    ];
    let paths: Vec<_> = std::iter::once(agent.actions.path_for(&action).unwrap())
        .chain(
            objects
                .iter()
                .map(|digest| agent.cas.path_for(digest).unwrap()),
        )
        .collect();
    for path in &paths {
        crate::local::tests::backdate(path, 3 * crate::USE_REFRESH);
    }
    (action, objects, paths)
}

fn last_used(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().accessed().unwrap()
}

#[tokio::test]
async fn a_hit_records_the_use_of_its_result_and_everything_it_names() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (action, _, paths) = stored_result_used_long_ago(&agent);
    let written: Vec<_> = paths
        .iter()
        .map(|path| fs::metadata(path).unwrap().modified().unwrap())
        .collect();
    let before = SystemTime::now() - Duration::from_secs(1);

    let response = agent
        .respond(AgentRequest::RecordActionHit {
            action,
            restore: RestoreStats::default(),
            crate_name: None,
            metadata: None,
        })
        .await;

    assert!(matches!(response, AgentResponse::ActionHitRecorded));
    for (path, written) in paths.iter().zip(written) {
        assert!(last_used(path) >= before, "{}", path.display());
        // A remembered blob is checked against its modification time, so a
        // recorded use must not look like a rewrite.
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), written);
    }
}

#[tokio::test]
async fn the_first_hit_on_a_result_stored_this_session_records_everything_it_names() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (action, _, paths) = stored_result_used_long_ago(&agent);
    // Published again in this session, the way a compilation or a prefetch
    // writes it: its record is new, but its objects were already stored and
    // have not been used in a long time.
    let result = agent.actions.find(&action).unwrap().unwrap();
    fs::remove_file(&paths[0]).unwrap();
    let response = agent
        .respond(AgentRequest::StoreActionResult { result })
        .await;
    assert!(matches!(response, AgentResponse::ActionStored { .. }));
    for path in &paths[1..] {
        crate::local::tests::backdate(path, 3 * crate::USE_REFRESH);
    }
    let before = SystemTime::now() - Duration::from_secs(1);

    let response = agent
        .respond(AgentRequest::RecordActionHit {
            action,
            restore: RestoreStats::default(),
            crate_name: None,
            metadata: None,
        })
        .await;

    assert!(matches!(response, AgentResponse::ActionHitRecorded));
    for path in &paths {
        assert!(last_used(path) >= before, "{}", path.display());
    }
}

#[tokio::test]
async fn looking_a_result_up_is_not_a_use() {
    // Lookups also answer publication conflict checks, verification builds
    // and speculative prefetches. Only a restored hit counts toward keeping a
    // result.
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (action, blobs, paths) = stored_result_used_long_ago(&agent);
    let unused: Vec<_> = paths.iter().map(|path| last_used(path)).collect();

    let found = agent
        .handle_requests([
            AgentRequest::FindActionResult { action },
            AgentRequest::FindBlob {
                digest: blobs[0].clone(),
            },
            AgentRequest::FindBlobs { digests: blobs },
        ])
        .await;

    assert!(matches!(
        found[0],
        AgentResponse::ActionResult { result: Some(_) }
    ));
    assert!(matches!(found[1], AgentResponse::Blob { path: Some(_) }));
    assert!(
        matches!(&found[2], AgentResponse::Blobs { paths } if paths.iter().all(Option::is_some))
    );
    // Verifying a blob reads it, and Linux's `relatime` or a small Windows
    // volume may refresh the access time on that read. APFS leaves a time
    // that is not older than the modification time alone, so there the
    // times show that nothing here wrote them.
    if cfg!(target_os = "macos") {
        for (path, unused) in paths.iter().zip(unused) {
            assert_eq!(last_used(path), unused, "{}", path.display());
        }
    }
}

#[tokio::test]
async fn publishes_a_complete_action_result() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let action = CacheDigest::blake3(b"action");
    let metadata = CacheDigest::blake3(b"metadata");
    let output_root = CacheDigest::blake3(b"directory");
    for (digest, contents) in [
        (&action, b"action".as_slice()),
        (&metadata, b"metadata".as_slice()),
        (&output_root, b"directory".as_slice()),
    ] {
        agent.cas.store_bytes(digest, contents).unwrap();
    }
    let response = agent
        .respond(AgentRequest::StoreActionResult {
            result: RemoteActionResult {
                action: action.clone(),
                metadata: Some(metadata),
                output_root: Some(output_root),
                version: 1,
            },
        })
        .await;
    assert!(matches!(response, AgentResponse::ActionStored { .. }));
    let response = agent
        .respond(AgentRequest::FindActionResult {
            action: action.clone(),
        })
        .await;
    assert!(matches!(
        response,
        AgentResponse::ActionResult {
            result: Some(result)
        } if result.action == action
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionHit {
                action: action.clone(),
                restore: RestoreStats {
                    duration_ns: 7,
                    avoided_compiler_duration_ns: 13,
                    avoided_compiler_cpu_ns: 9,
                    output_files: 4,
                    output_bytes: 18,
                    reflinked_output_files: 1,
                    reflinked_output_bytes: 7,
                    hardlinked_output_files: 1,
                    hardlinked_output_bytes: 5,
                    copied_output_files: 1,
                    copied_output_bytes: 4,
                    reused_output_files: 1,
                    reused_output_bytes: 2,
                },
                crate_name: None,
                metadata: None,
            })
            .await,
        AgentResponse::ActionHitRecorded
    ));
    assert_eq!(
        agent.stats(),
        AgentStats {
            lookups: 1,
            hits: 1,
            materialization_duration_ns: 7,
            restored_output_files: 4,
            restored_output_bytes: 18,
            reflinked_output_files: 1,
            reflinked_output_bytes: 7,
            hardlinked_output_files: 1,
            hardlinked_output_bytes: 5,
            reused_output_files: 1,
            reused_output_bytes: 2,
            copied_output_files: 1,
            copied_output_bytes: 4,
            avoided_compiler_duration_ns: 13,
            local_hits: HitSourceStats {
                hits: 1,
                avoided_compiler_duration_ns: 13,
                avoided_compiler_cpu_ns: 9,
                cpu_timed_hits: 1
            },
            ..AgentStats::default()
        }
    );
}

/// A lookup is counted with the outcome it ends in, not per read, so hits,
/// misses, and verifications always add up to the lookups. A compilation that
/// reads several results -- a second key, a flight it waited on -- still
/// counts once, and a compilation nothing was looked up for counts none.
#[tokio::test]
async fn lookups_are_counted_by_the_outcome_they_end_in() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    for action in [b"first key".as_slice(), b"second key", b"after a flight"] {
        agent
            .respond(AgentRequest::FindActionResult {
                action: CacheDigest::blake3(action),
            })
            .await;
    }
    assert_eq!(agent.stats().lookups, 0, "a read alone is not a lookup");

    for outcome in ["miss", "unconsulted", "bypass", "verification"] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordCompilerInvocation {
                    outcome: outcome.into(),
                    crate_name: None,
                    duration_ns: 1,
                    metadata: None,
                })
                .await,
            AgentResponse::CompilerInvocationRecorded
        ));
    }
    let stats = agent.stats();
    assert_eq!(stats.lookups, 2, "a miss and a verification: {stats:?}");
    assert_eq!(stats.unconsulted, 0);
}

#[tokio::test]
async fn missing_action_result_is_a_cache_miss() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let action = CacheDigest::blake3(b"missing action");
    let response = agent
        .respond(AgentRequest::FindActionResult {
            action: action.clone(),
        })
        .await;

    assert!(matches!(
        response,
        AgentResponse::ActionResult { result: None }
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionHit {
                action,
                restore: RestoreStats::default(),
                crate_name: None,
                metadata: None,
            })
            .await,
        AgentResponse::Error { .. }
    ));
    // The read alone is not the lookup, and a rejected hit is not an
    // outcome: nothing is counted until the compilation's miss is recorded.
    assert_eq!(agent.stats(), AgentStats::default());

    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionVerification {
                matched: false,
                restore: RestoreStats {
                    duration_ns: 7,
                    output_files: 2,
                    output_bytes: 11,
                    ..RestoreStats::default()
                },
                metadata: None,
            })
            .await,
        AgentResponse::ActionVerificationRecorded
    ));
    assert_eq!(agent.stats().verifications, 1);
    assert_eq!(agent.stats().divergences, 1);
    assert_eq!(agent.stats().materialization_duration_ns, 7);
    assert_eq!(agent.stats().restored_output_files, 0);
    assert_eq!(agent.stats().restored_output_bytes, 0);
}

#[tokio::test]
async fn coalesces_repeated_remote_action_lookups() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"remote action");
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let remote = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_body(serde_json::to_vec(&result).unwrap())
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    for _ in 0..2 {
        assert!(matches!(
            agent
                .respond(AgentRequest::FindActionResult {
                    action: action.clone(),
                })
                .await,
            AgentResponse::ActionResult {
                result: Some(found)
            } if found == result
        ));
    }
    remote.assert_async().await;

    agent.cas.store_bytes(&action, b"remote action").unwrap();
    // The hit that used the download is remote, and the one after it is local.
    for _ in 0..2 {
        let response = agent
            .respond(AgentRequest::RecordActionHit {
                action: action.clone(),
                restore: RestoreStats::default(),
                crate_name: None,
                metadata: None,
            })
            .await;
        assert!(
            matches!(response, AgentResponse::ActionHitRecorded),
            "{response:?}"
        );
    }
    assert_eq!(agent.stats().remote_hits.hits, 1);
    assert_eq!(agent.stats().local_hits.hits, 1);
}

#[tokio::test]
async fn begin_task_reports_how_many_predictions_were_loaded() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "b".repeat(64);

    let seed = CacheAgent::new(&cache, "test-version");
    let run = seed.begin_task(&task).await.unwrap();
    assert_eq!(seed.stats().predictions_loaded, 0);
    for name in ["first", "second"] {
        assert!(matches!(
            seed.respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: ActionPrediction {
                    invocation: CacheDigest::blake3(name.as_bytes()),
                    action: CacheDigest::blake3(name.as_bytes()),
                    adapter: "rustc".into(),
                    payload: "{}".into(),
                },
            })
            .await,
            AgentResponse::ActionPredictionRecorded
        ));
    }
    seed.commit_task(&run).await.unwrap();

    // What was loaded, not what was recorded: this is the baseline a session
    // had available to match against.
    assert_eq!(seed.stats().predictions_loaded, 0);
    let reader = CacheAgent::new(&cache, "test-version");
    reader.begin_task(&task).await.unwrap();
    assert_eq!(reader.stats().predictions_loaded, 2);
}

/// One standalone session: record a prediction of `kind` with `compiler`,
/// report another compilation of `kind` that found nothing, and commit.
async fn compiler_session(
    cache: &std::path::Path,
    task: &str,
    compiler: &str,
) -> std::collections::BTreeMap<(String, String), u64> {
    let agent = CacheAgent::new(cache, "test-version");
    // A standalone run's key is fresh, not the task identity, and it is what
    // the shim sends in its records.
    let run = agent.begin_task_on_prediction(task).await.unwrap();
    assert_ne!(run, task);
    let record = |target: &str| AgentRequest::RecordDebug {
        target: target.into(),
        message: serde_json::to_string(&crate::CompilationRecord {
            task: run.clone(),
            kind: "rustc;lib;dep-info,link;0123456789abcdef".into(),
            compiler: compiler.into(),
        })
        .unwrap(),
    };
    assert!(matches!(
        agent.respond(record(crate::COMPILATION_UNCONSULTED)).await,
        AgentResponse::DebugRecorded
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: ActionPrediction {
                    invocation: CacheDigest::blake3(compiler.as_bytes()),
                    action: CacheDigest::blake3(compiler.as_bytes()),
                    adapter: "rustc".into(),
                    payload: "{}".into(),
                },
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    assert!(matches!(
        agent.respond(record(crate::COMPILATION_RECORDED)).await,
        AgentResponse::DebugRecorded
    ));
    agent.commit_task(&run).await.unwrap();
    agent.stats().compiler_changes
}

#[tokio::test]
async fn unconsulted_compilation_loads_the_session_before_reporting_compiler_changes() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "c".repeat(64);
    compiler_session(&cache, &task, "rustc 1.99.0").await;
    let agent = CacheAgent::new(&cache, "test-version").with_task_loader(std::sync::Arc::new(
        |agent, task| Box::pin(async move { agent.begin_session_task(task).await.unwrap() }),
    ));
    let response = agent
        .respond(AgentRequest::RecordDebug {
            target: crate::COMPILATION_UNCONSULTED.into(),
            message: serde_json::to_string(&crate::CompilationRecord {
                task,
                kind: "rustc;lib;dep-info,link;0123456789abcdef".into(),
                compiler: "rustc 1.100.0".into(),
            })
            .unwrap(),
        })
        .await;
    assert!(matches!(response, AgentResponse::DebugRecorded));
    assert_eq!(
        agent.stats().compiler_changes,
        std::collections::BTreeMap::from([(("rustc 1.99.0".into(), "rustc 1.100.0".into()), 1)])
    );
}

#[tokio::test]
async fn compiler_records_from_a_standalone_run_are_kept_under_its_task() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "c".repeat(64);

    assert!(
        compiler_session(&cache, &task, "rustc 1.99.0")
            .await
            .is_empty()
    );
    assert!(crate::compiler_record_path(&cache, &task).unwrap().exists());
    assert_eq!(
        compiler_session(&cache, &task, "rustc 1.100.0").await,
        std::collections::BTreeMap::from([(("rustc 1.99.0".into(), "rustc 1.100.0".into()), 1)])
    );

    // A run this agent does not hold names no task, so it records nothing.
    let agent = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordDebug {
                target: crate::COMPILATION_UNCONSULTED.into(),
                message: serde_json::to_string(&crate::CompilationRecord {
                    task: "d".repeat(64),
                    kind: "rustc;lib;dep-info,link;0123456789abcdef".into(),
                    compiler: "rustc 1.101.0".into(),
                })
                .unwrap(),
            })
            .await,
        AgentResponse::DebugRecorded
    ));
    assert!(agent.stats().compiler_changes.is_empty());
}

#[test]
fn a_matching_prediction_activates_only_its_adapter_once() {
    let rustc_first = ActionPrediction {
        invocation: CacheDigest::blake3(b"first rustc invocation"),
        action: CacheDigest::blake3(b"first rustc action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let rustc_second = ActionPrediction {
        invocation: CacheDigest::blake3(b"second rustc invocation"),
        action: CacheDigest::blake3(b"second rustc action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let cc = ActionPrediction {
        invocation: CacheDigest::blake3(b"cc invocation"),
        action: CacheDigest::blake3(b"cc action"),
        adapter: "cc".into(),
        payload: "{}".into(),
    };
    let mut state = TaskActionState::default();
    for prediction in [&rustc_first, &rustc_second, &cc] {
        state
            .predictions
            .insert(prediction.invocation.clone(), prediction.clone());
    }

    let (prediction, prefetch) =
        activate_prediction_adapter(&mut state, &CacheDigest::blake3(b"stale invocation"));
    assert_eq!(prediction, None);
    assert_eq!(prefetch, None);
    assert!(state.prefetched_groups.is_empty());

    let (prediction, prefetch) = activate_prediction_adapter(&mut state, &rustc_first.invocation);
    assert_eq!(prediction, Some(rustc_first.clone()));
    let prefetch = prefetch.unwrap();
    assert_eq!(prefetch.len(), 2);
    assert!(
        prefetch
            .iter()
            .all(|prediction| prediction.adapter == "rustc")
    );

    let (prediction, prefetch) = activate_prediction_adapter(&mut state, &rustc_second.invocation);
    assert_eq!(prediction, Some(rustc_second));
    assert_eq!(prefetch, None, "one adapter starts only one prefetch wave");

    let (prediction, prefetch) = activate_prediction_adapter(&mut state, &cc.invocation);
    assert_eq!(prediction, Some(cc.clone()));
    assert_eq!(prefetch, Some(vec![cc]));
}

#[test]
fn a_matching_prediction_prefetches_only_its_build_settings_group() {
    let grouped = |name: &str, group: Option<&str>| ActionPrediction {
        invocation: CacheDigest::blake3(format!("{name} invocation").as_bytes()),
        action: CacheDigest::blake3(format!("{name} action").as_bytes()),
        adapter: "rustc".into(),
        payload: match group {
            Some(group) => format!(r#"{{"inputs":[],"prefetch_group":"{group}","version":5}}"#),
            None => r#"{"inputs":[],"version":4}"#.into(),
        },
    };
    let dev = grouped("dev", Some("1111111111111111"));
    let dev_other = grouped("other dev", Some("1111111111111111"));
    let release = grouped("release", Some("2222222222222222"));
    let release_other = grouped("other release", Some("2222222222222222"));
    let legacy = grouped("legacy", None);
    let mut state = TaskActionState::default();
    for prediction in [&dev, &dev_other, &release, &release_other, &legacy] {
        state
            .predictions
            .insert(prediction.invocation.clone(), prediction.clone());
    }
    let invocations = |prefetch: Option<Vec<ActionPrediction>>| {
        prefetch.map(|predictions| {
            predictions
                .into_iter()
                .map(|prediction| prediction.invocation)
                .collect::<BTreeSet<_>>()
        })
    };

    // A dev build's first hit fetches the dev group and the predictions
    // recorded before groups existed, and none of the release group.
    let (prediction, prefetch) = activate_prediction_adapter(&mut state, &dev.invocation);
    assert_eq!(prediction, Some(dev.clone()));
    assert_eq!(
        invocations(prefetch),
        Some(BTreeSet::from([
            dev.invocation.clone(),
            dev_other.invocation.clone(),
            legacy.invocation.clone(),
        ]))
    );
    let (_, prefetch) = activate_prediction_adapter(&mut state, &dev_other.invocation);
    assert_eq!(prefetch, None, "one group starts only one prefetch wave");
    let (_, prefetch) = activate_prediction_adapter(&mut state, &legacy.invocation);
    assert_eq!(prefetch, None, "the ungrouped wave already started");

    // A unit of the other profile in the same build starts its own group.
    let (_, prefetch) = activate_prediction_adapter(&mut state, &release.invocation);
    assert_eq!(
        invocations(prefetch),
        Some(BTreeSet::from([
            release.invocation.clone(),
            release_other.invocation.clone(),
        ]))
    );
}

#[test]
fn an_ungrouped_match_leaves_grouped_predictions_for_their_own_hits() {
    let legacy = ActionPrediction {
        invocation: CacheDigest::blake3(b"legacy invocation"),
        action: CacheDigest::blake3(b"legacy action"),
        adapter: "rustc".into(),
        payload: r#"{"inputs":[],"version":4}"#.into(),
    };
    let grouped = ActionPrediction {
        invocation: CacheDigest::blake3(b"grouped invocation"),
        action: CacheDigest::blake3(b"grouped action"),
        adapter: "rustc".into(),
        payload: r#"{"inputs":[],"prefetch_group":"1111111111111111","version":5}"#.into(),
    };
    let mut state = TaskActionState::default();
    for prediction in [&legacy, &grouped] {
        state
            .predictions
            .insert(prediction.invocation.clone(), prediction.clone());
    }
    let (_, prefetch) = activate_prediction_adapter(&mut state, &legacy.invocation);
    assert_eq!(prefetch, Some(vec![legacy]));
    let (_, prefetch) = activate_prediction_adapter(&mut state, &grouped.invocation);
    assert_eq!(prefetch, Some(vec![grouped]));
}

fn seeded_predictions(names: &[&str]) -> Vec<ActionPrediction> {
    names
        .iter()
        .map(|name| ActionPrediction {
            invocation: CacheDigest::blake3(name.as_bytes()),
            action: CacheDigest::blake3(name.as_bytes()),
            adapter: "rustc".into(),
            payload: "{}".into(),
        })
        .collect()
}

#[tokio::test]
async fn a_task_without_a_manifest_inherits_the_first_fallback_that_has_one() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let previous = "a".repeat(64);
    let current = "b".repeat(64);
    let unbuilt = "c".repeat(64);
    let seed = CacheAgent::new(&cache, "test-version");
    seed.persist_task_manifest(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: previous.clone(),
        predictions: seeded_predictions(&["first", "second"]),
    })
    .unwrap();

    let agent = CacheAgent::new(&cache, "test-version");
    let consulted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fallbacks = {
        let consulted = consulted.clone();
        let identities = vec![unbuilt.clone(), previous.clone()];
        move || {
            consulted.store(true, Ordering::Relaxed);
            identities.clone()
        }
    };
    agent.register_task_fallbacks(&current, fallbacks).unwrap();
    let run = agent.begin_task(&current).await.unwrap();
    assert!(consulted.load(Ordering::Relaxed));
    assert_eq!(agent.stats().predictions_loaded, 2);
    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run.clone(),
                invocation: CacheDigest::blake3(b"first"),
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(_)
        }
    ));

    // Adopted under the current identity as a whole, and the source is left
    // as it was.
    let adopted = agent.load_task_manifest(&current).unwrap().unwrap();
    assert_eq!(adopted.task, current);
    assert_eq!(adopted.predictions.len(), 2);
    assert!(agent.load_task_manifest(&unbuilt).unwrap().is_none());
    assert_eq!(
        agent.load_task_manifest(&previous).unwrap().unwrap().task,
        previous
    );

    // A command that uses only part of it commits the whole: the next
    // command under this identity, a test run after a build, starts from the
    // units the first one never compiled rather than from a partial record.
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: seeded_predictions(&["first"]).remove(0),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();
    let later = CacheAgent::new(&cache, "test-version");
    later.begin_task(&current).await.unwrap();
    assert_eq!(later.stats().predictions_loaded, 2);
}

#[tokio::test]
async fn an_unpublished_locally_inherited_fallback_is_withheld_from_its_new_identity() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let previous = "a".repeat(64);
    let current = "b".repeat(64);
    let prediction = seeded_predictions(&["locally inherited"]).remove(0);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: previous.clone(),
            predictions: vec![prediction.clone()],
        })
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let (_, fallback_selector) = CacheAgent::task_manifest_selector(&previous).unwrap();
    let fallback_missing = server
        .mock("GET", action_manifest_path(&fallback_selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let expected = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: current.clone(),
        predictions: vec![],
    })
    .unwrap();
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(expected)
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadWrite);
    let fallback = previous.clone();
    agent
        .register_task_fallbacks(&current, move || vec![fallback.clone()])
        .unwrap();

    let run = agent.begin_task_on_prediction(&current).await.unwrap();
    assert!(
        agent
            .task_actions
            .lock()
            .unwrap()
            .get(&run)
            .unwrap()
            .remote_predictions
            .as_ref()
            .is_some_and(BTreeMap::is_empty)
    );
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    missing.assert_async().await;
    fallback_missing.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn a_proven_locally_inherited_fallback_is_published_under_its_new_identity() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let previous = "a".repeat(64);
    let current = "b".repeat(64);
    let prediction = seeded_predictions(&["remotely proven fallback"]).remove(0);
    let fallback_manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: previous.clone(),
        predictions: vec![prediction.clone()],
    };
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&fallback_manifest)
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let (_, fallback_selector) = CacheAgent::task_manifest_selector(&previous).unwrap();
    let fallback_bytes = canonical_json(&fallback_manifest).unwrap();
    let fallback_etag = blake3::hash(&fallback_bytes).to_hex().to_string();
    let fallback_found = server
        .mock("GET", action_manifest_path(&fallback_selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{fallback_etag}\""))
        .with_body(fallback_bytes)
        .expect(1)
        .create_async()
        .await;
    let expected = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: current.clone(),
        predictions: vec![prediction.clone()],
    })
    .unwrap();
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(expected)
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadWrite);
    let fallback = previous.clone();
    agent
        .register_task_fallbacks(&current, move || vec![fallback.clone()])
        .unwrap();

    let run = agent.begin_task_on_prediction(&current).await.unwrap();
    let remote_predictions = agent
        .task_actions
        .lock()
        .unwrap()
        .get(&run)
        .unwrap()
        .remote_predictions
        .clone()
        .unwrap();
    assert_eq!(
        remote_predictions.get(&prediction.invocation),
        Some(&prediction)
    );
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    missing.assert_async().await;
    fallback_found.assert_async().await;
    published.assert_async().await;
}

#[test]
fn the_first_manifest_generation_is_the_task_identity_itself() {
    let task = "a".repeat(64);
    assert_eq!(generation_task_identity(&task, 1).unwrap(), task);
    let second = generation_task_identity(&task, 2).unwrap();
    assert_eq!(
        second,
        blake3::hash(
            format!(
                r#"{{"generation":2,"kind":"task_action_manifest_generation","task":"{task}"}}"#
            )
            .as_bytes()
        )
        .to_hex()
        .to_string()
    );
    assert!(is_task_identity(&second));
    assert_ne!(second, generation_task_identity(&task, 3).unwrap());
    assert_ne!(
        second,
        generation_task_identity(&"b".repeat(64), 2).unwrap()
    );
    assert!(generation_task_identity("not-an-identity", 2).is_err());
}

/// What an older client recorded for a task, served under the identity
/// that client addresses it by.
async fn serve_task_manifest(
    server: &mut mockito::ServerGuard,
    addressed: &str,
    predictions: Vec<ActionPrediction>,
) -> mockito::Mock {
    let bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: addressed.to_owned(),
        predictions,
    })
    .unwrap();
    let etag = blake3::hash(&bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(addressed).unwrap();
    server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{etag}\""))
        .with_body(bytes)
        .expect(1)
        .create_async()
        .await
}

#[tokio::test]
async fn a_rewritten_prediction_goes_to_its_generation_and_not_to_an_older_clients_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "d".repeat(64);
    let current = generation_task_identity(&task, TASK_MANIFEST_GENERATION).unwrap();
    let released = seeded_predictions(&["hit by both", "only built by the older client"]);
    let older = serve_task_manifest(&mut server, &task, released.clone()).await;
    let (_, older_selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let older_untouched = server
        .mock("PUT", action_manifest_path(&older_selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    // A hit re-records its prediction in the current payload format, which
    // the older client could not parse.
    let rewritten = ActionPrediction {
        payload: r#"{"newer":true}"#.into(),
        ..released[0].clone()
    };
    let expected = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: current.clone(),
        predictions: vec![released[1].clone(), rewritten.clone()],
    })
    .unwrap();
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(expected)
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadWrite)
        .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    {
        let runs = agent.task_actions.lock().unwrap();
        let state = runs.get(&run).unwrap();
        assert_eq!(
            state.predictions,
            released
                .iter()
                .map(|prediction| (prediction.invocation.clone(), prediction.clone()))
                .collect::<BTreeMap<_, _>>(),
            "the older client's predictions are the baseline"
        );
        assert_eq!(
            state.remote_predictions.as_ref().unwrap().len(),
            2,
            "and count as published"
        );
    }
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: rewritten,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    older.assert_async().await;
    missing.assert_async().await;
    published.assert_async().await;
    older_untouched.assert_async().await;
}

#[tokio::test]
async fn a_generations_own_prediction_wins_over_an_older_clients() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "e".repeat(64);
    let current = generation_task_identity(&task, TASK_MANIFEST_GENERATION).unwrap();
    let released = seeded_predictions(&["predicted by both", "only predicted by the older client"]);
    let newer = ActionPrediction {
        payload: r#"{"newer":true}"#.into(),
        ..released[0].clone()
    };
    let older = serve_task_manifest(&mut server, &task, released.clone()).await;
    let own = serve_task_manifest(&mut server, &current, vec![newer.clone()]).await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadOnly)
        .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();

    older.assert_async().await;
    own.assert_async().await;
    let runs = agent.task_actions.lock().unwrap();
    let state = runs.get(&run).unwrap();
    assert_eq!(
        state.predictions,
        [newer, released[1].clone()]
            .into_iter()
            .map(|prediction| (prediction.invocation.clone(), prediction))
            .collect::<BTreeMap<_, _>>()
    );
    assert_eq!(
        state.remote_manifest.as_ref().unwrap().task,
        task,
        "the remote copy is held under the task it predicts"
    );
}

#[tokio::test]
async fn strict_prefetch_inherits_a_local_fallback_when_its_provenance_lookup_fails() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let previous = "a".repeat(64);
    let current = "b".repeat(64);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: previous.clone(),
            predictions: seeded_predictions(&["local fallback"]),
        })
        .unwrap();
    let (_, current_selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let current_missing = server
        .mock("GET", action_manifest_path(&current_selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let (_, fallback_selector) = CacheAgent::task_manifest_selector(&previous).unwrap();
    let provenance_failure = server
        .mock("GET", action_manifest_path(&fallback_selector).as_str())
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadOnly);
    let fallback = previous.clone();
    agent
        .register_task_fallbacks(&current, move || vec![fallback.clone()])
        .unwrap();

    let run = agent.prefetch_task(&current).await.unwrap();

    let state = agent
        .task_actions
        .lock()
        .unwrap()
        .get(&run)
        .unwrap()
        .clone();
    assert_eq!(state.predictions.len(), 1);
    assert!(state.remote_predictions.is_none());
    current_missing.assert_async().await;
    provenance_failure.assert_async().await;
}

#[tokio::test]
async fn a_concurrent_current_identity_write_keeps_its_known_empty_provenance() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let previous = "a".repeat(64);
    let current = "b".repeat(64);
    let fallback_prediction = seeded_predictions(&["fallback candidate"]).remove(0);
    let current_prediction = seeded_predictions(&["concurrent current value"]).remove(0);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: previous.clone(),
            predictions: vec![fallback_prediction],
        })
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let (_, fallback_selector) = CacheAgent::task_manifest_selector(&previous).unwrap();
    let fallback_missing = server
        .mock("GET", action_manifest_path(&fallback_selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: current.clone(),
                predictions: vec![],
            })
            .unwrap(),
        )
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache.clone(), RemoteCacheMode::ReadWrite);
    let fallback = previous.clone();
    let concurrent_cache = cache.clone();
    let concurrent_task = current.clone();
    let concurrent_prediction = current_prediction.clone();
    agent
        .register_task_fallbacks(&current, move || {
            CacheAgent::new(&concurrent_cache, "test-version")
                .persist_task_manifest(&TaskActionManifest {
                    version: TASK_ACTION_MANIFEST_VERSION,
                    task: concurrent_task.clone(),
                    predictions: vec![concurrent_prediction.clone()],
                })
                .unwrap();
            vec![fallback.clone()]
        })
        .unwrap();

    let run = agent.begin_task_on_prediction(&current).await.unwrap();
    let state = agent
        .task_actions
        .lock()
        .unwrap()
        .get(&run)
        .unwrap()
        .clone();
    assert_eq!(state.predictions.len(), 1);
    assert!(
        state
            .remote_predictions
            .as_ref()
            .is_some_and(BTreeMap::is_empty)
    );
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: current_prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    missing.assert_async().await;
    fallback_missing.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn a_failed_begin_lookup_does_not_withhold_or_rewrite_the_local_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "c".repeat(64);
    let prediction = seeded_predictions(&["local baseline"]).remove(0);
    let seed = CacheAgent::new(&cache, "test-version");
    seed.persist_task_manifest(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction.clone()],
    })
    .unwrap();
    let manifest_path = seed.task_manifest_path(&task);
    let written = std::fs::metadata(&manifest_path).unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let failed = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    let skipped = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadWrite);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(
        agent
            .task_actions
            .lock()
            .unwrap()
            .get(&run)
            .unwrap()
            .remote_predictions
            .is_none()
    );
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    failed.assert_async().await;
    skipped.assert_async().await;
    let unchanged = std::fs::metadata(manifest_path).unwrap();
    assert_eq!(unchanged.modified().unwrap(), written.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(unchanged.ino(), written.ino(), "the manifest was replaced");
    }
}

#[tokio::test]
async fn a_missing_read_write_manifest_withholds_an_unproven_local_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "d".repeat(64);
    let prediction = seeded_predictions(&["unproven local baseline"]).remove(0);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![prediction.clone()],
        })
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: task.clone(),
                predictions: vec![],
            })
            .unwrap(),
        )
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::ReadWrite);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(
        agent
            .task_actions
            .lock()
            .unwrap()
            .get(&run)
            .unwrap()
            .remote_predictions
            .as_ref()
            .is_some_and(BTreeMap::is_empty)
    );
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    missing.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn a_write_only_hit_seeds_a_missing_remote_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "d".repeat(64);
    let prediction = seeded_predictions(&["warm local baseline"]).remove(0);
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction.clone()],
    };
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&manifest)
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(canonical_json(&manifest).unwrap())
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::WriteOnly);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    missing.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn a_write_only_hit_does_not_republish_an_existing_remote_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "e".repeat(64);
    let prediction = seeded_predictions(&["warm local baseline"]).remove(0);
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction.clone()],
    };
    let bytes = canonical_json(&manifest).unwrap();
    let etag = blake3::hash(&bytes).to_hex().to_string();
    let seed = CacheAgent::new(&cache, "test-version");
    seed.persist_task_manifest(&manifest).unwrap();
    let path = seed.task_manifest_path(&task);
    let written = std::fs::metadata(&path).unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let found = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{etag}\""))
        .with_body(bytes)
        .expect(1)
        .create_async()
        .await;
    let skipped = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::WriteOnly);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    found.assert_async().await;
    skipped.assert_async().await;
    let unchanged = std::fs::metadata(path).unwrap();
    assert_eq!(unchanged.modified().unwrap(), written.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(unchanged.ino(), written.ino(), "the manifest was replaced");
    }
}

#[tokio::test]
async fn a_write_only_hit_adds_a_fallback_missing_from_the_remote_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "f".repeat(64);
    let predictions = seeded_predictions(&["remote baseline", "local-only fallback"]);
    let local_manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: predictions.clone(),
    };
    let remote_manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![predictions[0].clone()],
    };
    let remote_bytes = canonical_json(&remote_manifest).unwrap();
    let etag = blake3::hash(&remote_bytes).to_hex().to_string();
    let quoted_etag = format!("\"{etag}\"");
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&local_manifest)
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let found = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &quoted_etag)
        .with_body(remote_bytes)
        .expect(2)
        .create_async()
        .await;
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-match", quoted_etag.as_str())
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: task.clone(),
                predictions: vec![predictions[1].clone(), predictions[0].clone()],
            })
            .unwrap(),
        )
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::WriteOnly);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: predictions[0].clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    found.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn a_write_only_hit_does_not_hide_an_older_generations_value_behind_a_stale_local_one() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "a".repeat(64);
    let current = generation_task_identity(&task, TASK_MANIFEST_GENERATION).unwrap();
    let recorded = seeded_predictions(&["recorded by an older client"]).remove(0);
    let stale = ActionPrediction {
        payload: r#"{"stale":true}"#.into(),
        ..recorded.clone()
    };
    CacheAgent::new(directory.path().join("writer"), "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![stale.clone()],
        })
        .unwrap();
    let bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![recorded.clone()],
    })
    .unwrap();
    let etag = blake3::hash(&bytes).to_hex().to_string();
    let (_, older_selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    // Read once by the writer at commit and once by the reader below.
    let older = server
        .mock("GET", action_manifest_path(&older_selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{etag}\""))
        .with_body(bytes)
        .expect(2)
        .create_async()
        .await;
    let older_untouched = server
        .mock("PUT", action_manifest_path(&older_selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let not_published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .with_status(201)
        .expect(0)
        .create_async()
        .await;
    let writer = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    )
    .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);

    let run = writer.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        writer
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: stale,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    writer.commit_task(&run).await.unwrap();
    not_published.assert_async().await;

    let reader = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    )
    .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);
    let run = reader.begin_task_on_prediction(&task).await.unwrap();
    {
        let runs = reader.task_actions.lock().unwrap();
        assert_eq!(
            runs.get(&run).unwrap().predictions,
            BTreeMap::from([(recorded.invocation.clone(), recorded)]),
            "the older client's value still reaches a current reader"
        );
    }

    older.assert_async().await;
    missing.assert_async().await;
    older_untouched.assert_async().await;
}

#[tokio::test]
async fn a_write_only_fallback_leaves_out_what_only_an_older_generation_knows() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "c".repeat(64);
    let current = generation_task_identity(&task, TASK_MANIFEST_GENERATION).unwrap();
    let predictions = seeded_predictions(&["recorded by an older client", "unknown remotely"]);
    let stale = ActionPrediction {
        payload: r#"{"stale":true}"#.into(),
        ..predictions[0].clone()
    };
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![stale.clone(), predictions[1].clone()],
        })
        .unwrap();
    let older = serve_task_manifest(&mut server, &task, vec![predictions[0].clone()]).await;
    let (_, older_selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let older_untouched = server
        .mock("PUT", action_manifest_path(&older_selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    // Only the invocation no generation knows; the stale value stays local.
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: current.clone(),
                predictions: vec![predictions[1].clone()],
            })
            .unwrap(),
        )
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::WriteOnly)
        .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: stale,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    older.assert_async().await;
    missing.assert_async().await;
    published.assert_async().await;
    older_untouched.assert_async().await;
}

#[tokio::test]
async fn a_write_only_hit_publishes_a_fallback_no_generation_knows() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "b".repeat(64);
    let current = generation_task_identity(&task, TASK_MANIFEST_GENERATION).unwrap();
    let prediction = seeded_predictions(&["warm local baseline"]).remove(0);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![prediction.clone()],
        })
        .unwrap();
    let (_, older_selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let older_missing = server
        .mock("GET", action_manifest_path(&older_selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let older_untouched = server
        .mock("PUT", action_manifest_path(&older_selector).as_str())
        .expect(0)
        .create_async()
        .await;
    let (_, selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    let published = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: current.clone(),
                predictions: vec![prediction.clone()],
            })
            .unwrap(),
        )
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(&server, cache, RemoteCacheMode::WriteOnly)
        .with_remote_manifest_generation(TASK_MANIFEST_GENERATION);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    older_missing.assert_async().await;
    missing.assert_async().await;
    published.assert_async().await;
    older_untouched.assert_async().await;
}

/// An agent whose remote is an S3 store at this mock server.
fn s3_remote_agent(
    server: &mockito::ServerGuard,
    cache_dir: PathBuf,
    mode: RemoteCacheMode,
) -> CacheAgent {
    let client = RemoteCacheClient::new_s3(crate::S3RemoteCacheConfig {
        bucket: "cache-bucket".into(),
        prefix: String::new(),
        namespace: "test".into(),
        region: "us-east-1".into(),
        endpoint: Some(server.url().parse().unwrap()),
        force_path_style: None,
        conditional_writes: crate::S3ConditionalWrites::Auto,
        compression: crate::S3Compression::None,
        compression_level: crate::DEFAULT_S3_COMPRESSION_LEVEL,
        credentials: Some(crate::S3Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        download_timeout: Duration::from_secs(1),
        retries: 0,
    })
    .unwrap();
    CacheAgent::new_remote_with_download_limit(
        &cache_dir,
        "test-version",
        AgentRemoteCache {
            client,
            mode,
            staging_dir: cache_dir.join("remote"),
        },
        DEFAULT_MAX_REMOTE_DOWNLOAD_BYTES,
    )
    .with_remote_manifest_generation(1)
}

#[tokio::test]
async fn a_store_without_conditional_writes_keeps_a_concurrent_writers_predictions() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let mut server = mockito::Server::new_async().await;
    let task = "f".repeat(64);
    let predictions = seeded_predictions(&["shared", "this build's", "another job's"]);
    CacheAgent::new(&cache, "test-version")
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            // The manifest lists the larger entry first.
            predictions: vec![predictions[1].clone(), predictions[0].clone()],
        })
        .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let path = format!(
        "/cache-bucket/test/v1/action-manifests/blake3/{}/{}",
        selector.hash, selector.size
    );
    let manifest_with = |predictions: Vec<ActionPrediction>| {
        canonical_json(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions,
        })
        .unwrap()
    };
    // What this job reads as it starts, and again before it writes.
    let first_read = server
        .mock("GET", path.as_str())
        .with_status(200)
        .with_header("etag", "\"first\"")
        .with_body(manifest_with(vec![predictions[0].clone()]))
        .expect(2)
        .create_async()
        .await;
    // Another job publishes before this one's write lands.
    let second_read = server
        .mock("GET", path.as_str())
        .with_status(200)
        .with_header("etag", "\"second\"")
        .with_body(manifest_with(vec![
            predictions[2].clone(),
            predictions[0].clone(),
        ]))
        .expect(1)
        .create_async()
        .await;
    let refused = server
        .mock("PUT", path.as_str())
        .match_header("if-match", "\"first\"")
        .with_status(501)
        .with_body("<Error><Code>NotImplemented</Code></Error>")
        .expect(1)
        .create_async()
        .await;
    let hex = |prediction: &ActionPrediction| prediction.invocation.hash.clone();
    let published = server
        .mock("PUT", path.as_str())
        .match_header("if-match", mockito::Matcher::Missing)
        .match_header("if-none-match", mockito::Matcher::Missing)
        .match_body(mockito::Matcher::AllOf(
            predictions
                .iter()
                .map(|prediction| mockito::Matcher::Regex(hex(prediction)))
                .collect(),
        ))
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = s3_remote_agent(&server, cache, RemoteCacheMode::WriteOnly);

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: predictions[0].clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    first_read.assert_async().await;
    refused.assert_async().await;
    second_read.assert_async().await;
    published.assert_async().await;
}

#[tokio::test]
async fn the_newest_manifest_in_the_store_is_the_last_resort() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let older = "5".repeat(64);
    let newer = "6".repeat(64);
    let current = "7".repeat(64);
    let huge = "9".repeat(64);
    let seed = CacheAgent::new(&cache, "test-version");
    // The newest manifest belongs to some other, enormous workspace: adopting
    // it would leave this one's recordings no room under the limit.
    let oversized: Vec<String> = (0..=MAX_TASK_ACTION_PREDICTIONS / 2)
        .map(|index| format!("huge {index}"))
        .collect();
    let oversized: Vec<&str> = oversized.iter().map(String::as_str).collect();
    for (task, names, age) in [
        (&older, vec!["old"], 120),
        (&newer, vec!["new"], 60),
        (&huge, oversized, 30),
    ] {
        seed.persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: seeded_predictions(&names),
        })
        .unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(seed.task_manifest_path(task))
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(age))
            .unwrap();
    }

    // Without registered fallbacks the store is not searched.
    let plain = CacheAgent::new(&cache, "test-version");
    plain.begin_task(&current).await.unwrap();
    assert_eq!(plain.stats().predictions_loaded, 0);

    let agent = CacheAgent::new(&cache, "test-version");
    agent
        .register_task_fallbacks(&current, || vec!["8".repeat(64)])
        .unwrap();
    let run = agent.begin_task(&current).await.unwrap();
    assert_eq!(agent.stats().predictions_loaded, 1);
    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run,
                invocation: CacheDigest::blake3(b"new"),
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(_)
        }
    ));
}

#[tokio::test]
async fn fallbacks_are_not_consulted_for_a_task_that_has_a_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "d".repeat(64);
    let agent = CacheAgent::new(&cache, "test-version");
    agent
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: seeded_predictions(&["own"]),
        })
        .unwrap();
    let consulted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fallbacks = {
        let consulted = consulted.clone();
        move || {
            consulted.store(true, Ordering::Relaxed);
            vec!["e".repeat(64)]
        }
    };
    agent.register_task_fallbacks(&task, fallbacks).unwrap();
    agent.begin_task(&task).await.unwrap();
    assert!(!consulted.load(Ordering::Relaxed));
    assert_eq!(agent.stats().predictions_loaded, 1);
}

#[tokio::test]
async fn a_fallback_manifest_is_fetched_from_the_remote_when_absent_locally() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let previous = "1".repeat(64);
    let current = "2".repeat(64);
    let remote_manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: previous.clone(),
        predictions: seeded_predictions(&["remote"]),
    };
    let remote_bytes = canonical_json(&remote_manifest).unwrap();
    let remote_etag = blake3::hash(&remote_bytes).to_hex().to_string();
    let (_, current_selector) = CacheAgent::task_manifest_selector(&current).unwrap();
    let (_, previous_selector) = CacheAgent::task_manifest_selector(&previous).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&current_selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let found = server
        .mock("GET", action_manifest_path(&previous_selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{remote_etag}\""))
        .with_body(remote_bytes)
        .expect(1)
        .create_async()
        .await;

    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let fallbacks = {
        let previous = previous.clone();
        move || vec![previous.clone()]
    };
    agent.register_task_fallbacks(&current, fallbacks).unwrap();
    let run = agent.begin_task(&current).await.unwrap();
    assert_eq!(agent.stats().predictions_loaded, 1);
    assert_eq!(
        agent
            .task_actions
            .lock()
            .unwrap()
            .get(&run)
            .unwrap()
            .remote_predictions
            .as_ref()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        remote_manifest.predictions
    );
    let adopted = agent.load_task_manifest(&current).unwrap().unwrap();
    assert_eq!(adopted.task, current);
    assert_eq!(adopted.predictions, remote_manifest.predictions);
    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run,
                invocation: CacheDigest::blake3(b"remote"),
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(_)
        }
    ));
    missing.assert_async().await;
    found.assert_async().await;
}

#[tokio::test]
async fn commit_receipt_contains_this_runs_predictions_not_its_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "9".repeat(64);
    let first = ActionPrediction {
        invocation: CacheDigest::blake3(b"first invocation"),
        action: CacheDigest::blake3(b"first action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let seed = CacheAgent::new(&cache, "test-version");
    let seed_run = seed.begin_task(&task).await.unwrap();
    assert!(matches!(
        seed.respond(AgentRequest::RecordActionPrediction {
            task: seed_run.clone(),
            prediction: first,
        })
        .await,
        AgentResponse::ActionPredictionRecorded
    ));
    seed.commit_task(&seed_run).await.unwrap();

    let second = ActionPrediction {
        invocation: CacheDigest::blake3(b"second invocation"),
        action: CacheDigest::blake3(b"second action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: second.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));

    let completed = agent.commit_task_actions(&run).await.unwrap();

    assert_eq!(completed, vec![second]);
    assert_eq!(task_manifest_actions(&cache, &task).unwrap().len(), 2);
}

#[tokio::test]
async fn an_unchanged_prediction_is_receipted_without_rewriting_the_manifest() {
    // A hit re-records its prediction byte for byte so the receipt can name
    // it. The manifest already says it, so the commit must not rewrite it.
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "8".repeat(64);
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"invocation"),
        action: CacheDigest::blake3(b"action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let seed = CacheAgent::new(&cache, "test-version");
    let seed_run = seed.begin_task(&task).await.unwrap();
    assert!(matches!(
        seed.respond(AgentRequest::RecordActionPrediction {
            task: seed_run.clone(),
            prediction: prediction.clone(),
        })
        .await,
        AgentResponse::ActionPredictionRecorded
    ));
    seed.commit_task(&seed_run).await.unwrap();
    let manifest_path = seed.task_manifest_path(&task);
    let written = std::fs::metadata(&manifest_path).unwrap();

    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: prediction.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    let completed = agent.commit_task_actions(&run).await.unwrap();

    assert_eq!(completed, vec![prediction.clone()]);
    let unchanged = std::fs::metadata(&manifest_path).unwrap();
    assert_eq!(unchanged.modified().unwrap(), written.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(unchanged.ino(), written.ino(), "the manifest was replaced");
    }

    // A prediction that moved and moved back within one run is no change.
    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    for recorded in [
        ActionPrediction {
            action: CacheDigest::blake3(b"a passing action"),
            ..prediction.clone()
        },
        prediction.clone(),
    ] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordActionPrediction {
                    task: run.clone(),
                    prediction: recorded,
                })
                .await,
            AgentResponse::ActionPredictionRecorded
        ));
    }
    assert_eq!(
        agent.commit_task_actions(&run).await.unwrap(),
        vec![prediction.clone()]
    );
    let still = std::fs::metadata(&manifest_path).unwrap();
    assert_eq!(still.modified().unwrap(), written.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(still.ino(), written.ino(), "the manifest was replaced");
    }

    // A prediction that did change still reaches the manifest.
    let changed = ActionPrediction {
        action: CacheDigest::blake3(b"another action"),
        ..prediction
    };
    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: changed.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    assert_eq!(
        agent.commit_task_actions(&run).await.unwrap(),
        vec![changed.clone()]
    );
    assert_eq!(
        task_manifest_actions(&cache, &task).unwrap(),
        vec![changed.action]
    );
}

#[tokio::test]
async fn a_local_only_hit_below_the_refresh_margin_does_not_reorder_the_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "8".repeat(64);
    let predictions = seeded_predictions(&["older hit", "newer untouched"]);
    let seed = CacheAgent::new(&cache, "test-version");
    seed.persist_task_manifest(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: predictions.clone(),
    })
    .unwrap();
    let manifest_path = seed.task_manifest_path(&task);
    let before = fs::read(&manifest_path).unwrap();
    let written = fs::metadata(&manifest_path).unwrap();

    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: predictions[0].clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    let completed = agent.commit_task_actions(&run).await.unwrap();

    assert_eq!(completed, vec![predictions[0].clone()]);
    assert_eq!(fs::read(&manifest_path).unwrap(), before);
    let unchanged = fs::metadata(&manifest_path).unwrap();
    assert_eq!(unchanged.modified().unwrap(), written.modified().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(unchanged.ino(), written.ino(), "the manifest was replaced");
    }
}

#[tokio::test]
async fn a_refused_prediction_reports_the_constraint_the_shim_should_print() {
    // The shim prints whatever this error says. "invalid action prediction"
    // on its own left an oversized payload from one crate looking identical
    // to a malformed one, in a build log with nothing else to go on.
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let task = agent.begin_task(&"c".repeat(64)).await.unwrap();
    let digest = CacheDigest::blake3(b"invocation");
    let payload = format!("\"{}\"", "p".repeat(MAX_ACTION_PREDICTION_PAYLOAD));
    let payload_len = payload.len();

    let response = agent
        .respond(AgentRequest::RecordActionPrediction {
            task,
            prediction: ActionPrediction {
                invocation: digest.clone(),
                action: digest,
                adapter: "rustc".into(),
                payload,
            },
        })
        .await;
    let AgentResponse::Error { message } = response else {
        panic!("an oversized payload must be refused, got {response:?}");
    };
    assert_eq!(
        message,
        format!(
            "invalid action prediction: payload is {payload_len} bytes, \
             over the {MAX_ACTION_PREDICTION_PAYLOAD} byte limit"
        )
    );
}

#[tokio::test]
async fn publishes_only_successfully_committed_task_action_manifests() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "a".repeat(64);
    let first_invocation = CacheDigest::blake3(b"first invocation");
    let first = ActionPrediction {
        invocation: first_invocation.clone(),
        action: CacheDigest::blake3(b"first action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };

    let agent = CacheAgent::new(&cache, "test-version");
    let first_run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: first_run.clone(),
                prediction: first.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&first_run).await.unwrap();

    let uncommitted = CacheAgent::new(&cache, "test-version");
    let uncommitted_run = uncommitted.begin_task(&task).await.unwrap();
    let second_invocation = CacheDigest::blake3(b"second invocation");
    assert!(matches!(
        uncommitted
            .respond(AgentRequest::RecordActionPrediction {
                task: uncommitted_run,
                prediction: ActionPrediction {
                    invocation: second_invocation.clone(),
                    action: CacheDigest::blake3(b"second action"),
                    adapter: "rustc".into(),
                    payload: "{}".into(),
                },
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));

    let next_session = CacheAgent::new(&cache, "test-version");
    let next_run = next_session.begin_task(&task).await.unwrap();
    assert!(matches!(
        next_session
            .respond(AgentRequest::FindActionPrediction {
                task: next_run.clone(),
                invocation: first_invocation,
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(prediction)
        } if prediction == first
    ));
    assert!(matches!(
        next_session
            .respond(AgentRequest::FindActionPrediction {
                task: next_run,
                invocation: second_invocation,
            })
            .await,
        AgentResponse::ActionPrediction { prediction: None }
    ));

    let corrupt_task = "b".repeat(64);
    fs::create_dir_all(next_session.manifest_dir.as_path()).unwrap();
    fs::write(next_session.task_manifest_path(&corrupt_task), b"not json").unwrap();
    assert!(next_session.begin_task(&corrupt_task).await.is_err());
    let corrupt_run = "c".repeat(64);
    next_session.task_actions.lock().unwrap().insert(
        corrupt_run.clone(),
        TaskActionState {
            manifest: corrupt_task.clone(),
            ..TaskActionState::default()
        },
    );
    assert!(matches!(
        next_session
            .respond(AgentRequest::RecordActionPrediction {
                task: corrupt_run.clone(),
                prediction: first,
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    assert!(next_session.commit_task(&corrupt_run).await.is_err());
    assert_eq!(
        fs::read(next_session.task_manifest_path(&corrupt_task)).unwrap(),
        b"not json"
    );
}

#[tokio::test]
async fn concurrent_task_commits_do_not_republish_stale_baselines() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "d".repeat(64);
    let first_invocation = CacheDigest::blake3(b"first invocation");
    let old = ActionPrediction {
        invocation: first_invocation.clone(),
        action: CacheDigest::blake3(b"old action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };

    let seed = CacheAgent::new(&cache, "test-version");
    let seed_run = seed.begin_task(&task).await.unwrap();
    assert!(matches!(
        seed.respond(AgentRequest::RecordActionPrediction {
            task: seed_run.clone(),
            prediction: old,
        })
        .await,
        AgentResponse::ActionPredictionRecorded
    ));
    seed.commit_task(&seed_run).await.unwrap();

    // Both agents load the old value before either publishes. The second
    // commit must merge only its new entry, not its stale baseline.
    let first = CacheAgent::new(&cache, "test-version");
    let second = CacheAgent::new(&cache, "test-version");
    let first_run = first.begin_task(&task).await.unwrap();
    let second_run = second.begin_task(&task).await.unwrap();
    let updated = ActionPrediction {
        invocation: first_invocation.clone(),
        action: CacheDigest::blake3(b"updated action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    assert!(matches!(
        first
            .respond(AgentRequest::RecordActionPrediction {
                task: first_run.clone(),
                prediction: updated.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    first.commit_task(&first_run).await.unwrap();

    let second_prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"second invocation"),
        action: CacheDigest::blake3(b"second action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    assert!(matches!(
        second
            .respond(AgentRequest::RecordActionPrediction {
                task: second_run.clone(),
                prediction: second_prediction.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    second.commit_task(&second_run).await.unwrap();

    let reader = CacheAgent::new(&cache, "test-version");
    let reader_run = reader.begin_task(&task).await.unwrap();
    assert!(matches!(
        reader
            .respond(AgentRequest::FindActionPrediction {
                task: reader_run.clone(),
                invocation: first_invocation,
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(prediction)
        } if prediction == updated
    ));
    assert!(matches!(
        reader
            .respond(AgentRequest::FindActionPrediction {
                task: reader_run,
                invocation: second_prediction.invocation.clone(),
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(prediction)
        } if prediction == second_prediction
    ));
}

#[tokio::test]
async fn round_trips_task_actions_between_fresh_local_caches() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "e".repeat(64);
    let invocation = CacheDigest::blake3(b"remote invocation");
    let action_bytes = canonical_json(&serde_json::json!({"kind":"rustc"})).unwrap();
    let stdout_bytes = b"cached stdout".to_vec();
    let stderr_bytes = b"cached stderr".to_vec();
    let artifact_bytes = b"cached artifact".to_vec();
    let stdout = CacheDigest::blake3(&stdout_bytes);
    let stderr = CacheDigest::blake3(&stderr_bytes);
    let artifact = CacheDigest::blake3(&artifact_bytes);
    let metadata_bytes = canonical_json(&RustcMetadata {
        version: 1,
        kind: "rustc".into(),
        stdout: stdout.clone(),
        stderr: stderr.clone(),
    })
    .unwrap();
    let directory_bytes = canonical_json(&serde_json::json!({
        "directories":[],
        "files":[{"digest":artifact,"executable":false,"mode":420,"name":"artifact"}],
        "symlinks":[],
        "version":1
    }))
    .unwrap();
    let action = CacheDigest::blake3(&action_bytes);
    let metadata = CacheDigest::blake3(&metadata_bytes);
    let output_root = CacheDigest::blake3(&directory_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: Some(metadata.clone()),
        output_root: Some(output_root.clone()),
        version: 1,
    };
    let prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction.clone()],
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();

    let mut mocks = Vec::new();
    for (digest, bytes) in [
        (&action, action_bytes.as_slice()),
        (&metadata, metadata_bytes.as_slice()),
        (&output_root, directory_bytes.as_slice()),
        (&stdout, stdout_bytes.as_slice()),
        (&stderr, stderr_bytes.as_slice()),
        (&artifact, artifact_bytes.as_slice()),
    ] {
        mocks.push(
            server
                .mock("PUT", blob_path(digest).as_str())
                .match_header("mbx-cache-namespace", "test")
                .match_body(bytes.to_vec())
                .with_status(200)
                .expect(1)
                .create_async()
                .await,
        );
    }
    mocks.push(
        server
            .mock("PUT", action_path(&result.action).as_str())
            .match_header("mbx-cache-namespace", "test")
            .with_status(200)
            .expect(1)
            .create_async()
            .await,
    );
    mocks.push(
        server
            .mock("PUT", action_manifest_path(&selector).as_str())
            .match_header("mbx-cache-namespace", "test")
            .match_header("if-none-match", "*")
            .match_body(manifest_bytes.clone())
            .with_status(201)
            .expect(1)
            .create_async()
            .await,
    );
    // The write-only publisher reads manifest metadata for provenance and an
    // update precondition, but never uses it to satisfy an action lookup.
    let missing_manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(2)
        .create_async()
        .await;
    mocks.push(
        server
            .mock("GET", action_path(&action).as_str())
            .with_status(200)
            .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
            .with_body(serde_json::to_vec(&result).unwrap())
            .expect(1)
            .create_async()
            .await,
    );
    for (digest, bytes) in [
        (&action, action_bytes.as_slice()),
        (&metadata, metadata_bytes.as_slice()),
        (&output_root, directory_bytes.as_slice()),
        (&stdout, stdout_bytes.as_slice()),
        (&stderr, stderr_bytes.as_slice()),
        (&artifact, artifact_bytes.as_slice()),
    ] {
        mocks.push(
            server
                .mock("GET", blob_path(digest).as_str())
                .with_status(200)
                .with_body(bytes)
                .expect(1)
                .create_async()
                .await,
        );
    }

    let writer = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    for (index, (digest, bytes)) in [
        (&action, action_bytes.as_slice()),
        (&metadata, metadata_bytes.as_slice()),
        (&output_root, directory_bytes.as_slice()),
        (&stdout, stdout_bytes.as_slice()),
        (&stderr, stderr_bytes.as_slice()),
        (&artifact, artifact_bytes.as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, bytes).unwrap();
        assert!(matches!(
            writer
                .respond(AgentRequest::StoreBlob {
                    digest: digest.clone(),
                    source,
                    link: false,
                })
                .await,
            AgentResponse::Stored { .. }
        ));
    }
    assert!(matches!(
        writer
            .respond(AgentRequest::StoreActionResult {
                result: result.clone(),
            })
            .await,
        AgentResponse::ActionStored { .. }
    ));
    let run = writer.begin_task(&task).await.unwrap();
    assert!(matches!(
        writer
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: prediction.clone(),
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    writer.commit_task(&run).await.unwrap();
    missing_manifest.assert_async().await;
    missing_manifest.remove_async().await;
    mocks.push(
        server
            .mock("GET", action_manifest_path(&selector).as_str())
            .with_status(200)
            .with_header("etag", &format!("\"{manifest_etag}\""))
            .with_body(manifest_bytes.clone())
            .expect(1)
            .create_async()
            .await,
    );

    let reader = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let run = reader.begin_task(&task).await.unwrap();
    reader.wait_for_prefetches().await;
    assert!(matches!(
        reader
            .respond(AgentRequest::FindActionPrediction {
                task: run,
                invocation,
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(found)
        } if found == prediction
    ));
    assert!(matches!(
        reader
            .respond(AgentRequest::FindActionResult {
                action: action.clone(),
            })
            .await,
        AgentResponse::ActionResult {
            result: Some(found)
        } if found == result
    ));
    for digest in [&action, &metadata, &output_root] {
        assert!(matches!(
            reader
                .respond(AgentRequest::FindBlob {
                    digest: digest.clone(),
                })
                .await,
            AgentResponse::Blob { path: Some(_) }
        ));
    }
    // The first hit on a prefetched result is a remote one; the next finds it
    // on this machine.
    for _ in 0..2 {
        assert!(matches!(
            reader
                .respond(AgentRequest::RecordActionHit {
                    action: action.clone(),
                    restore: RestoreStats::default(),
                    crate_name: None,
                    metadata: None,
                })
                .await,
            AgentResponse::ActionHitRecorded
        ));
    }
    assert_eq!(reader.stats().remote_hits.hits, 1);
    assert_eq!(reader.stats().local_hits.hits, 1);
    for mock in mocks {
        mock.assert_async().await;
    }
    let stats = reader.stats();
    assert_eq!(stats.prefetch_runs, 1);
    assert_eq!(stats.prefetched_actions, 1);
    assert!(stats.remote_manifest_lookups > 0);
    assert!(stats.remote_action_lookups > 0);
    assert!(stats.remote_blob_requests > 0);
    assert!(stats.remote_manifest_lookup_duration_ns > 0);
    assert!(stats.remote_action_lookup_duration_ns > 0);
    assert!(stats.remote_blob_transfer_duration_ns > 0);
    assert!(stats.local_cas_write_duration_ns > 0);
    assert!(stats.prefetch_duration_ns > 0);
}

#[tokio::test]
async fn keeps_newer_local_predictions_when_remote_manifest_is_stale() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "f".repeat(64);
    let invocation = CacheDigest::blake3(b"shared invocation");
    let local_prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"new local action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let remote_prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"stale remote action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let remote_manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![remote_prediction],
    };
    let remote_bytes = canonical_json(&remote_manifest).unwrap();
    let remote_etag = blake3::hash(&remote_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let remote = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{remote_etag}\""))
        .with_body(remote_bytes)
        .expect(1)
        .create_async()
        .await;

    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    agent
        .persist_task_manifest(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![local_prediction.clone()],
        })
        .unwrap();

    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run,
                invocation,
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(found)
        } if found == local_prediction
    ));
    let persisted = agent.load_task_manifest(&task).unwrap().unwrap();
    assert_eq!(persisted.predictions, vec![local_prediction]);
    remote.assert_async().await;
}

#[tokio::test]
async fn prefetch_does_not_block_task_initialization() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "9".repeat(64);
    let invocation = CacheDigest::blake3(b"prefetched invocation");
    let action_bytes = b"prefetched action";
    let action = CacheDigest::blake3(action_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![ActionPrediction {
            invocation,
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_body(manifest_bytes)
        .expect(1)
        .create_async()
        .await;
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let response_release = release.clone();
    let result_bytes = serde_json::to_vec(&result).unwrap();
    let action_result = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_chunked_body(move |writer| {
            let (released, condition) = &*response_release;
            let mut released = released.lock().unwrap();
            while !*released {
                released = condition.wait(released).unwrap();
            }
            std::io::Write::write_all(writer, &result_bytes)
        })
        .expect(1)
        .create_async()
        .await;
    let action_blob = server
        .mock("GET", blob_path(&action).as_str())
        .with_status(200)
        .with_body(action_bytes)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    let begin = tokio::time::timeout(Duration::from_secs(2), agent.begin_task(&task)).await;
    let (released, condition) = &*release;
    *released.lock().unwrap() = true;
    condition.notify_all();
    let run = begin
        .expect("task initialization waited for prefetch")
        .unwrap();
    assert_eq!(
        agent
            .task_actions
            .lock()
            .unwrap()
            .get(&run)
            .unwrap()
            .predictions
            .len(),
        1
    );
    agent.wait_for_prefetches().await;
    manifest.assert_async().await;
    action_result.assert_async().await;
    action_blob.assert_async().await;
    assert!(agent.actions.find(&action).unwrap().is_some());
}

#[tokio::test]
async fn local_predictions_start_prefetching_while_the_remote_manifest_loads() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    mock_agent_capabilities(&mut server, serde_json::json!({})).await;
    let task = "5".repeat(64);
    let action_bytes = b"locally predicted action";
    let action = CacheDigest::blake3(action_bytes);
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"local invocation"),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let manifest_value = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction],
    };
    let manifest_bytes = canonical_json(&manifest_value).unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_release = release.clone();
    let remote_manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_chunked_body(move |writer| {
            while !response_release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::io::Write::write_all(writer, &manifest_bytes)
        })
        .expect(1)
        .create_async()
        .await;
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_started = started.clone();
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let action_result = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_chunked_body(move |writer| {
            response_started.store(true, Ordering::Release);
            std::io::Write::write_all(writer, &serde_json::to_vec(&result).unwrap())
        })
        .expect(1)
        .create_async()
        .await;
    let action_blob = server
        .mock("GET", blob_path(&action).as_str())
        .with_status(200)
        .with_body(action_bytes)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    agent.persist_task_manifest(&manifest_value).unwrap();

    let begin_agent = agent.clone();
    let begin_task = tokio::spawn(async move { begin_agent.begin_task(&task).await });
    let prefetched_before_manifest = tokio::time::timeout(Duration::from_secs(2), async {
        while !started.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    release.store(true, Ordering::Release);
    prefetched_before_manifest.expect("local prefetch waited for the remote manifest");
    begin_task.await.unwrap().unwrap();
    agent.wait_for_prefetches().await;

    remote_manifest.assert_async().await;
    action_result.assert_async().await;
    action_blob.assert_async().await;
    assert!(agent.actions.find(&action).unwrap().is_some());
}

#[tokio::test]
async fn prefetches_complete_actions_in_directory_wave_blob_packs() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action_bytes = b"packed action descriptor";
    let stdout_bytes = b"packed stdout";
    let stderr_bytes = b"packed stderr";
    let artifact_bytes = b"packed artifact";
    let action = CacheDigest::blake3(action_bytes);
    let stdout = CacheDigest::blake3(stdout_bytes);
    let stderr = CacheDigest::blake3(stderr_bytes);
    let artifact = CacheDigest::blake3(artifact_bytes);
    let metadata_bytes = canonical_json(&RustcMetadata {
        version: 1,
        kind: "rustc".into(),
        stdout: stdout.clone(),
        stderr: stderr.clone(),
    })
    .unwrap();
    let metadata = CacheDigest::blake3(&metadata_bytes);
    let directory_bytes = canonical_json(&serde_json::json!({
        "directories": [],
        "files": [{
            "digest": artifact,
            "executable": false,
            "mode": 420,
            "name": "artifact",
        }],
        "symlinks": [],
        "version": 1,
    }))
    .unwrap();
    let output_root = CacheDigest::blake3(&directory_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: Some(metadata.clone()),
        output_root: Some(output_root.clone()),
        version: 1,
    };
    let action_result = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_body(serde_json::to_vec(&result).unwrap())
        .expect(1)
        .create_async()
        .await;
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let mut top = vec![
        (action.clone(), action_bytes.as_slice()),
        (metadata.clone(), metadata_bytes.as_slice()),
        (output_root.clone(), directory_bytes.as_slice()),
    ];
    top.sort_by(|left, right| left.0.cmp(&right.0));
    let first_pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": top.iter().map(|(digest, _)| digest).collect::<Vec<_>>()
        })))
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_body(blob_pack_body(&top))
        .expect(1)
        .create_async()
        .await;
    let mut leaves = vec![
        (stdout.clone(), stdout_bytes.as_slice()),
        (stderr.clone(), stderr_bytes.as_slice()),
        (artifact.clone(), artifact_bytes.as_slice()),
    ];
    leaves.sort_by(|left, right| left.0.cmp(&right.0));
    let second_pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": leaves.iter().map(|(digest, _)| digest).collect::<Vec<_>>()
        })))
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_body(blob_pack_body(&leaves))
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    agent
        .prefetch_action(action.clone(), "rustc".into())
        .await
        .unwrap();

    assert_eq!(agent.actions.find(&action).unwrap(), Some(result));
    let stats = agent.stats();
    assert_eq!(stats.prefetched_actions, 1);
    assert_eq!(stats.remote_blob_requests, 0);
    assert_eq!(stats.remote_blob_pack_requests, 2);
    assert_eq!(stats.remote_blob_pack_blobs, 6);
    action_result.assert_async().await;
    capabilities.assert_async().await;
    first_pack.assert_async().await;
    second_pack.assert_async().await;
}

#[tokio::test]
async fn foreground_blob_batches_use_blob_packs() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let mut entries = [
        (CacheDigest::blake3(b"first"), b"first".as_slice()),
        (CacheDigest::blake3(b"second"), b"second".as_slice()),
    ];
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let requested = entries
        .iter()
        .map(|(digest, _)| digest.clone())
        .collect::<Vec<_>>();
    let response_requested = vec![
        entries[0].0.clone(),
        entries[1].0.clone(),
        entries[0].0.clone(),
    ];
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": requested.clone()
        })))
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_body(blob_pack_body(&entries))
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let response = agent
        .respond(AgentRequest::FindBlobs {
            digests: response_requested,
        })
        .await;

    let AgentResponse::Blobs { paths } = response else {
        panic!("unexpected blob lookup response");
    };
    assert_eq!(paths.len(), 3);
    for (expected, path) in [entries[0].1, entries[1].1, entries[0].1]
        .into_iter()
        .zip(paths)
    {
        assert_eq!(fs::read(path.unwrap()).unwrap(), expected);
    }
    let stats = agent.stats();
    assert_eq!(stats.remote_blob_requests, 0);
    assert_eq!(stats.remote_blob_pack_requests, 1);
    assert_eq!(stats.remote_blob_pack_blobs, 2);
    capabilities.assert_async().await;
    pack.assert_async().await;
}

#[tokio::test]
async fn downloads_independent_blob_packs_concurrently() {
    let directory = tempfile::tempdir().unwrap();
    let entries = BTreeMap::from([
        (CacheDigest::blake3(b"first pack"), b"first pack".to_vec()),
        (CacheDigest::blake3(b"second pack"), b"second pack".to_vec()),
    ]);
    let (base_url, maximum_in_flight, server) =
        delayed_pack_server(entries.clone(), Duration::from_millis(50)).await;
    let agent = remote_agent_url(
        base_url,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let verified = agent
        .fetch_remote_blobs(remote, entries.keys().cloned().collect(), None)
        .await;
    server.await.unwrap();

    assert_eq!(verified.len(), entries.len());
    for (digest, bytes) in entries {
        assert_eq!(fs::read(&verified[&digest]).unwrap(), bytes);
    }
    assert!(maximum_in_flight.load(Ordering::Relaxed) > 1);
}

#[tokio::test]
async fn pack_and_individual_fetches_share_a_digest_lock() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let bytes = b"one remote transfer";
    let digest = CacheDigest::blake3(bytes);
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_started = started.clone();
    let response_release = release.clone();
    let pack_body = blob_pack_body(&[(digest.clone(), bytes.as_slice())]);
    let pack = server
        .mock("POST", "/v1/blobs:pack")
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_chunked_body(move |writer| {
            response_started.store(true, Ordering::Release);
            while !response_release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::io::Write::write_all(writer, &pack_body)
        })
        .expect(1)
        .create_async()
        .await;
    let individual = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_body(bytes)
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    let pack_agent = agent.clone();
    let pack_digest = digest.clone();
    let pack_fetch = tokio::spawn(async move {
        let remote = pack_agent.remote.as_deref().unwrap();
        pack_agent
            .fetch_remote_blobs(remote, vec![pack_digest], None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while !started.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pack request did not start");

    let foreground_agent = agent.clone();
    let foreground_digest = digest.clone();
    let foreground_fetch = tokio::spawn(async move {
        let remote = foreground_agent.remote.as_deref().unwrap();
        foreground_agent
            .fetch_remote_blob(remote, &foreground_digest)
            .await
    });
    release.store(true, Ordering::Release);

    let packed = pack_fetch.await.unwrap();
    let foreground = foreground_fetch.await.unwrap().unwrap();
    assert_eq!(fs::read(&packed[&digest]).unwrap(), bytes);
    assert_eq!(fs::read(foreground).unwrap(), bytes);
    assert_eq!(
        agent.remote_download_bytes.load(Ordering::Relaxed),
        digest.size
    );
    capabilities.assert_async().await;
    pack.assert_async().await;
    individual.assert_async().await;
}

#[tokio::test]
async fn a_smaller_server_pack_cap_does_not_block_later_candidates() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let oversized = CacheDigest {
        algorithm: "blake3".into(),
        hash: "00".repeat(32),
        size: MAX_STAGED_BLOB_PACK_BYTES,
    };
    let packed_bytes = b"fit";
    let packed = CacheDigest::blake3(packed_bytes);
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":4}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": [&packed]
        })))
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_body(blob_pack_body(&[(packed.clone(), packed_bytes.as_slice())]))
        .expect(1)
        .create_async()
        .await;
    let fallback = server
        .mock("GET", blob_path(&oversized).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let verified = agent
        .fetch_remote_blobs(remote, vec![oversized, packed.clone()], None)
        .await;

    assert_eq!(verified.len(), 1);
    assert_eq!(fs::read(&verified[&packed]).unwrap(), packed_bytes);
    capabilities.assert_async().await;
    pack.assert_async().await;
    fallback.assert_async().await;
}

#[tokio::test]
async fn preserves_successful_pack_metrics_when_a_later_chunk_falls_back() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let mut entries = [
        (CacheDigest::blake3(b"first"), b"first".as_slice()),
        (CacheDigest::blake3(b"second"), b"second".as_slice()),
    ];
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let (first_digest, first_bytes) = entries[0].clone();
    let (second_digest, second_bytes) = entries[1].clone();
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":1,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let first_pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": [&first_digest]
        })))
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_body(blob_pack_body(&[(first_digest.clone(), first_bytes)]))
        .expect(1)
        .create_async()
        .await;
    let failed_pack = server
        .mock("POST", "/v1/blobs:pack")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": [&second_digest]
        })))
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    let fallback = server
        .mock("GET", blob_path(&second_digest).as_str())
        .with_status(200)
        .with_body(second_bytes)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let verified = agent
        .fetch_remote_blobs(
            remote,
            vec![first_digest.clone(), second_digest.clone()],
            Some(&agent.prefetch_transfers),
        )
        .await;

    assert_eq!(verified.len(), 2);
    assert_eq!(fs::read(&verified[&first_digest]).unwrap(), first_bytes);
    assert_eq!(fs::read(&verified[&second_digest]).unwrap(), second_bytes);
    let stats = agent.stats();
    assert_eq!(stats.remote_blob_pack_requests, 1);
    assert_eq!(stats.remote_blob_pack_blobs, 1);
    assert_eq!(stats.remote_blob_requests, 1);
    capabilities.assert_async().await;
    first_pack.assert_async().await;
    failed_pack.assert_async().await;
    fallback.assert_async().await;
}

#[tokio::test]
async fn malformed_blob_pack_metadata_falls_back_to_individual_blobs() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let bytes = b"fallback blob";
    let digest = CacheDigest::blake3(bytes);
    server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"blob_packs":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let pack = server
        .mock("POST", "/v1/blobs:pack")
        .with_status(200)
        .with_header("content-type", crate::BLOB_PACK_MEDIA_TYPE)
        .with_header(crate::BLOB_PACK_BYTES_HEADER, "not-a-number")
        .with_body(blob_pack_body(&[(digest.clone(), bytes.as_slice())]))
        .expect(1)
        .create_async()
        .await;
    let fallback = server
        .mock("GET", blob_path(&digest).as_str())
        .with_status(200)
        .with_body(bytes)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let verified = agent
        .fetch_remote_blobs(remote, vec![digest.clone()], None)
        .await;

    assert_eq!(fs::read(&verified[&digest]).unwrap(), bytes);
    let stats = agent.stats();
    assert_eq!(stats.remote_blob_pack_requests, 0);
    assert_eq!(stats.remote_blob_pack_blobs, 0);
    assert_eq!(stats.remote_blob_requests, 1);
    pack.assert_async().await;
    fallback.assert_async().await;
}

#[tokio::test]
async fn foreground_action_lookup_does_not_wait_for_prefetch_output() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action_bytes = b"prefetched action";
    let artifact_bytes = b"prefetched artifact";
    let action = CacheDigest::blake3(action_bytes);
    let artifact = CacheDigest::blake3(artifact_bytes);
    let directory_bytes = canonical_json(&serde_json::json!({
        "directories": [],
        "files": [{
            "digest": artifact,
            "executable": false,
            "mode": 420,
            "name": "artifact",
        }],
        "symlinks": [],
        "version": 1,
    }))
    .unwrap();
    let output_root = CacheDigest::blake3(&directory_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: Some(output_root.clone()),
        version: 1,
    };
    let action_result = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_body(serde_json::to_vec(&result).unwrap())
        .expect(1)
        .create_async()
        .await;
    let action_blob = server
        .mock("GET", blob_path(&action).as_str())
        .with_status(200)
        .with_body(action_bytes)
        .expect(1)
        .create_async()
        .await;
    let output_directory = server
        .mock("GET", blob_path(&output_root).as_str())
        .with_status(200)
        .with_body(directory_bytes)
        .expect(1)
        .create_async()
        .await;
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_started = started.clone();
    let response_release = release.clone();
    let artifact_blob = server
        .mock("GET", blob_path(&artifact).as_str())
        .with_status(200)
        .with_chunked_body(move |writer| {
            response_started.store(true, Ordering::Release);
            while !response_release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::io::Write::write_all(writer, artifact_bytes)
        })
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let prefetch_agent = agent.clone();
    let prefetch_action = action.clone();
    let prefetch = tokio::spawn(async move {
        prefetch_agent
            .prefetch_action(prefetch_action, "rustc".into())
            .await
    });
    // The prefetch reaches the output blob only after three round trips
    // against the mock server, and the foreground lookup below makes three of
    // its own. Both budgets are only ever spent when something hangs, so they
    // are generous: what this test proves is that the foreground lookup does
    // not block on the held-open artifact response, not that either side is
    // fast. A tight bound instead measures the runner, and a contended
    // windows-latest agent loses that race while behaving correctly.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !started.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("prefetch did not request the output blob");

    let foreground =
        tokio::time::timeout(Duration::from_secs(30), agent.find_action_result(&action)).await;
    release.store(true, Ordering::Release);
    prefetch.await.unwrap().unwrap();
    let foreground = foreground.expect("foreground action lookup waited for output prefetch");

    assert!(matches!(
        foreground.unwrap(),
        AgentResponse::ActionResult {
            result: Some(found)
        } if found == result
    ));
    action_result.assert_async().await;
    action_blob.assert_async().await;
    output_directory.assert_async().await;
    artifact_blob.assert_async().await;
}

#[tokio::test]
async fn session_completion_cancels_outstanding_prefetches() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let task = tokio::spawn(std::future::pending::<()>());
    agent.prefetch_tasks.lock().unwrap().push(task);

    tokio::time::timeout(Duration::from_secs(1), agent.cancel_prefetches())
        .await
        .expect("prefetch cancellation blocked session completion");
    assert!(agent.prefetch_tasks.lock().unwrap().is_empty());
}

/// A blocking response is what makes this deterministic: were the store waiting
/// for its upload, it could not return while the server is still holding the
/// response open.
#[tokio::test]
async fn storing_a_blob_returns_before_its_remote_upload() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let bytes = b"deferred blob".to_vec();
    let digest = CacheDigest::blake3(&bytes);
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let response_release = release.clone();
    let upload = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .with_chunked_body(move |writer| {
            let (released, condition) = &*response_release;
            let mut released = released.lock().unwrap();
            while !*released {
                released = condition.wait(released).unwrap();
            }
            std::io::Write::write_all(writer, b"")
        })
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let source = directory.path().join("source");
    fs::write(&source, &bytes).unwrap();

    let stored = tokio::time::timeout(
        Duration::from_secs(2),
        agent.respond(AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        }),
    )
    .await
    .expect("storing a blob waited for its remote upload");
    assert!(matches!(stored, AgentResponse::Stored { .. }));
    assert!(agent.cas.find(&digest).unwrap().is_some());

    let (released, condition) = &*release;
    *released.lock().unwrap() = true;
    condition.notify_all();
    agent.wait_for_uploads().await;
    upload.assert_async().await;
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 1);
    assert_eq!(stats.background_upload_failures, 0);
    assert_eq!(stats.uploaded_bytes, digest.size);
}

#[tokio::test]
async fn an_action_result_is_published_after_the_blobs_it_references() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action_bytes = b"ordered action".to_vec();
    let action = CacheDigest::blake3(&action_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    // Recorded as each request arrives rather than as each response is written:
    // an upload finishes without reading the response body, so the body is no
    // signal for when the client moved on. Each matcher guards on its own path,
    // because mockito may consult a matcher for a request another mock answers.
    let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
    let blob_arrivals = arrivals.clone();
    let blob_route = blob_path(&action);
    let matched_blob_route = blob_route.clone();
    let blob = server
        .mock("PUT", blob_route.as_str())
        .match_request(move |request| {
            if request.path() == matched_blob_route {
                blob_arrivals.lock().unwrap().push("blob");
            }
            true
        })
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let result_arrivals = arrivals.clone();
    let action_route = action_path(&action);
    let matched_action_route = action_route.clone();
    let action_result = server
        .mock("PUT", action_route.as_str())
        .match_request(move |request| {
            if request.path() == matched_action_route {
                result_arrivals.lock().unwrap().push("action result");
            }
            true
        })
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let source = directory.path().join("source");
    fs::write(&source, &action_bytes).unwrap();

    let responses = agent
        .handle_requests([
            AgentRequest::StoreBlob {
                digest: action.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult {
                result: result.clone(),
            },
        ])
        .await;
    assert!(matches!(responses[0], AgentResponse::Stored { .. }));
    assert!(matches!(responses[1], AgentResponse::ActionStored { .. }));
    agent.wait_for_uploads().await;

    blob.assert_async().await;
    action_result.assert_async().await;
    assert_eq!(
        *arrivals.lock().unwrap(),
        vec!["blob", "action result"],
        "an action result reached the server before a blob it references"
    );
}

/// Warnings logged by any test in this binary, kept so a test can check what
/// it reported. Each test filters for its own messages.
fn captured_warnings() -> &'static std::sync::Mutex<Vec<String>> {
    struct Capture;
    static WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    impl log::Log for Capture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::Level::Warn
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                WARNINGS.lock().unwrap().push(record.args().to_string());
            }
        }
        fn flush(&self) {}
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        static CAPTURE: Capture = Capture;
        log::set_logger(&CAPTURE).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
    });
    &WARNINGS
}

/// A server that advertises an older schema for an action kind would reject
/// every result of that kind, so the session skips them and says once why.
/// Other kinds the server accepts still publish.
#[tokio::test]
async fn results_of_a_kind_whose_schema_the_server_predates_are_skipped_with_one_warning() {
    let warnings = captured_warnings();
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol": {"major": 1},
                "action_kinds": {
                    "build-script": {"action_schema": 5, "metadata_schema": 1},
                    "rustc": {"action_schema": 1, "metadata_schema": 1},
                },
            })
            .to_string(),
        )
        .create_async()
        .await;
    let descriptors = [
        br#"{"kind":"build-script","script":"first","version":6}"#.as_slice(),
        br#"{"kind":"build-script","script":"second","version":6}"#.as_slice(),
        br#"{"kind":"rustc","version":1}"#.as_slice(),
    ];
    let actions: Vec<CacheDigest> = descriptors
        .iter()
        .map(|bytes| CacheDigest::blake3(bytes))
        .collect();
    for action in &actions {
        server
            .mock("PUT", blob_path(action).as_str())
            .with_status(200)
            .create_async()
            .await;
    }
    let refused: Vec<_> = futures_util::future::join_all(actions[..2].iter().map(|action| {
        server
            .mock("PUT", action_path(action).as_str())
            .with_status(422)
            .expect(0)
            .create_async()
    }))
    .await;
    let accepted = server
        .mock("PUT", action_path(&actions[2]).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );

    let mut requests = Vec::new();
    for (index, (bytes, action)) in descriptors.iter().zip(&actions).enumerate() {
        let source = directory.path().join(format!("descriptor-{index}"));
        fs::write(&source, bytes).unwrap();
        requests.push(AgentRequest::StoreBlob {
            digest: action.clone(),
            source,
            link: false,
        });
        requests.push(AgentRequest::StoreActionResult {
            result: RemoteActionResult {
                action: action.clone(),
                metadata: None,
                output_root: None,
                version: 1,
            },
        });
    }
    agent.handle_requests(requests).await;
    agent.wait_for_uploads().await;

    for mock in refused {
        mock.assert_async().await;
    }
    accepted.assert_async().await;
    let reported: Vec<String> = warnings
        .lock()
        .unwrap()
        .iter()
        .filter(|warning| warning.contains("build-script uploads skipped"))
        .cloned()
        .collect();
    assert_eq!(reported.len(), 1, "{reported:?}");
    for expected in ["schema 6", "at most schema 5", "upgrade the cache server"] {
        assert!(reported[0].contains(expected), "{}", reported[0]);
    }
}

/// A hit-only run must not retract or needlessly republish what an earlier
/// session advertised, even if a speculative re-upload fails.
#[tokio::test]
async fn a_task_hit_does_not_republish_inherited_predictions_whose_upload_fails() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "4".repeat(64);
    let action_bytes = b"inherited action".to_vec();
    let action = CacheDigest::blake3(&action_bytes);
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"inherited invocation"),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![prediction.clone()],
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    // The prediction is already advertised remotely when this session starts.
    server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_body(manifest_bytes.clone())
        .create_async()
        .await;
    server
        .mock("GET", action_path(&action).as_str())
        .with_status(404)
        .create_async()
        .await;
    server
        .mock("PUT", blob_path(&action).as_str())
        .with_status(500)
        .create_async()
        .await;
    let manifest = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_body(manifest_bytes)
        .with_status(201)
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::ReadWrite,
    );
    let run = agent.begin_task(&task).await.unwrap();
    agent.wait_for_prefetches().await;
    let source = directory.path().join("source");
    fs::write(&source, &action_bytes).unwrap();
    agent
        .handle_requests([
            AgentRequest::StoreBlob {
                digest: action.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult {
                result: RemoteActionResult {
                    action: action.clone(),
                    metadata: None,
                    output_root: None,
                    version: 1,
                },
            },
            AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction,
            },
        ])
        .await;
    agent.commit_task(&run).await.unwrap();
    agent.wait_for_uploads().await;

    manifest.assert_async().await;
}

#[test]
fn a_failed_replacement_drops_retired_remote_history() {
    let task = "8".repeat(64);
    let prediction = |label: &[u8]| {
        let invocation = CacheDigest::blake3(label);
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let baseline: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS)
        .map(|index| prediction(&index.to_le_bytes()))
        .collect();
    let retired = baseline
        .iter()
        .min_by_key(|prediction| &prediction.invocation)
        .unwrap()
        .clone();
    let replacement = prediction(b"replacement whose upload fails");
    let mut manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task,
        predictions: baseline
            .iter()
            .filter(|prediction| **prediction != retired)
            .cloned()
            .chain(std::iter::once(replacement.clone()))
            .collect(),
    };
    let introduced = BTreeSet::from([replacement.invocation.clone()]);
    let unpublished = BTreeSet::from([replacement.action.clone()]);
    assert_eq!(
        withhold_unpublished_updates(&mut manifest, &introduced, &[], &unpublished),
        introduced
    );
    assert_eq!(manifest.predictions.len(), MAX_TASK_ACTION_PREDICTIONS - 1);
    assert!(!manifest.predictions.contains(&replacement));
    assert!(!manifest.predictions.contains(&retired));
}

#[test]
fn an_unpublished_replacement_restores_the_previous_prediction() {
    let task = "8".repeat(64);
    let invocation = CacheDigest::blake3(b"same invocation");
    let previous = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"published action"),
        adapter: "rustc".into(),
        payload: "old".into(),
    };
    let replacement = ActionPrediction {
        invocation,
        action: CacheDigest::blake3(b"unpublished action"),
        adapter: "rustc".into(),
        payload: "new".into(),
    };
    let mut manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task,
        predictions: vec![replacement.clone()],
    };

    assert_eq!(
        withhold_unpublished_updates(
            &mut manifest,
            &BTreeSet::from([previous.invocation.clone()]),
            std::slice::from_ref(&previous),
            &BTreeSet::from([replacement.action]),
        ),
        BTreeSet::from([previous.invocation.clone()])
    );
    assert_eq!(manifest.predictions, vec![previous]);
}

#[test]
fn a_restored_remote_replacement_remains_newest() {
    let task = "8".repeat(64);
    let previous = seeded_predictions(&["previous"]).remove(0);
    let replacement = ActionPrediction {
        action: CacheDigest::blake3(b"unpublished replacement"),
        payload: "replacement".into(),
        ..previous.clone()
    };
    let newer = seeded_predictions(&["newer"]).remove(0);
    let mut manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task,
        predictions: vec![replacement.clone(), newer.clone()],
    };

    let withheld = withhold_unpublished_updates(
        &mut manifest,
        &BTreeSet::from([previous.invocation.clone()]),
        std::slice::from_ref(&previous),
        &BTreeSet::from([replacement.action]),
    );

    assert_eq!(manifest.predictions, vec![newer, previous.clone()]);
    assert_eq!(withheld, BTreeSet::from([previous.invocation]));
}

#[test]
fn replacement_fallbacks_are_derived_for_every_withhold_candidate() {
    let inherited = seeded_predictions(&["inherited"]).remove(0);
    let replacement = ActionPrediction {
        action: CacheDigest::blake3(b"unpublished replacement"),
        payload: "replacement".into(),
        ..inherited.clone()
    };
    let candidates = BTreeSet::from([replacement.invocation.clone()]);
    let remote = BTreeMap::from([(inherited.invocation.clone(), inherited.clone())]);
    let restored = replaced_task_predictions(&remote, &candidates);

    assert_eq!(restored, vec![inherited]);
    assert!(replaced_task_predictions(&BTreeMap::new(), &candidates).is_empty());
}

#[test]
fn an_own_replacement_is_not_a_concurrent_prediction() {
    let invocation = CacheDigest::blake3(b"same invocation");
    let previous = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"published action"),
        adapter: "rustc".into(),
        payload: "old".into(),
    };
    let replacement = ActionPrediction {
        invocation: invocation.clone(),
        action: CacheDigest::blake3(b"unpublished action"),
        adapter: "rustc".into(),
        payload: "new".into(),
    };
    let state = TaskActionState {
        predictions: BTreeMap::from([(invocation.clone(), replacement.clone())]),
        pending_predictions: BTreeMap::from([(invocation.clone(), replacement)]),
        changed_predictions: BTreeMap::from([(invocation, Some(previous.clone()))]),
        ..TaskActionState::default()
    };

    assert!(concurrent_task_predictions(&[previous], &state).is_empty());
}

#[test]
fn a_hit_refreshes_a_concurrent_replacement_without_clobbering_it() {
    let previous = seeded_predictions(&["same invocation"]).remove(0);
    let concurrent = ActionPrediction {
        action: CacheDigest::blake3(b"newer concurrent action"),
        ..previous.clone()
    };
    let state = TaskActionState {
        predictions: BTreeMap::from([(previous.invocation.clone(), previous.clone())]),
        pending_predictions: BTreeMap::from([(previous.invocation.clone(), previous.clone())]),
        ..TaskActionState::default()
    };

    let updates = effective_task_updates(std::slice::from_ref(&concurrent), &state);

    assert_eq!(
        updates.get(&concurrent.invocation),
        Some(&concurrent),
        "the hit refreshes the commit-time value rather than its stale snapshot"
    );
}

#[test]
fn only_predictions_this_run_changed_or_failed_to_upload_are_reported_withheld() {
    let mut predictions = seeded_predictions(&["changed", "failed", "evicted"]);
    let withheld = predictions
        .iter()
        .map(|prediction| prediction.invocation.clone())
        .collect();
    let failed = BTreeSet::from([predictions[1].invocation.clone()]);
    let changed = predictions.remove(0);
    let changed = BTreeMap::from([(changed.invocation.clone(), changed)]);

    assert_eq!(newly_withheld(&withheld, &changed, &failed), 2);
}

#[test]
fn a_withheld_concurrent_replacement_restores_only_its_remote_value() {
    let previous = seeded_predictions(&["same invocation"]).remove(0);
    let concurrent = ActionPrediction {
        action: CacheDigest::blake3(b"unproven concurrent action"),
        ..previous.clone()
    };
    let mut remote_predictions = BTreeMap::from([(previous.invocation.clone(), previous.clone())]);
    let mut manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: "8".repeat(64),
        predictions: vec![concurrent.clone()],
    };
    let invocation = concurrent.invocation.clone();
    let candidates = BTreeSet::from([invocation.clone()]);
    let replaced = replaced_task_predictions(&remote_predictions, &candidates);

    withhold_unpublished_updates(
        &mut manifest,
        &candidates,
        &replaced,
        &BTreeSet::from([concurrent.action.clone()]),
    );
    assert_eq!(manifest.predictions, vec![previous]);

    remote_predictions.clear();
    let replaced = replaced_task_predictions(&remote_predictions, &candidates);
    let mut manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: "8".repeat(64),
        predictions: vec![concurrent.clone()],
    };
    withhold_unpublished_updates(
        &mut manifest,
        &BTreeSet::from([invocation]),
        &replaced,
        &BTreeSet::from([concurrent.action]),
    );
    assert!(manifest.predictions.is_empty());
}

fn predictions_by_invocation(
    predictions: impl IntoIterator<Item = ActionPrediction>,
) -> BTreeMap<CacheDigest, ActionPrediction> {
    predictions
        .into_iter()
        .map(|prediction| (prediction.invocation.clone(), prediction))
        .collect()
}

/// A prediction whose payload carries a compiler time and pads to about
/// `payload_bytes`, the way an adapter's input list does.
fn timed_prediction(label: &str, duration_ns: u64, payload_bytes: usize) -> ActionPrediction {
    let invocation = CacheDigest::blake3(label.as_bytes());
    ActionPrediction {
        action: CacheDigest::blake3(invocation.hash.as_bytes()),
        invocation,
        adapter: "rustc".into(),
        payload: format!(
            r#"{{"compiler_duration_ns":{duration_ns},"inputs":"{}"}}"#,
            "x".repeat(payload_bytes)
        ),
    }
}

#[test]
fn hit_only_commits_refresh_order_only_near_the_prediction_limit() {
    let threshold = MAX_TASK_ACTION_PREDICTIONS - TASK_ACTION_LRU_REFRESH_MARGIN;
    let small = |count: usize| {
        predictions_by_invocation(
            (0..count).map(|index| timed_prediction(&format!("small {index}"), 1, 0)),
        )
    };

    assert!(!should_refresh_task_prediction_order(
        &small(threshold - 1),
        true
    ));
    assert!(should_refresh_task_prediction_order(
        &small(threshold),
        true
    ));
    assert!(!should_refresh_task_prediction_order(
        &small(MAX_TASK_ACTION_PREDICTIONS),
        false
    ));
}

/// Far below the entry limit, a manifest of large predictions reaches the
/// byte budget first, and the next run to record anything retires entries.
/// A run that only hit must then still move its hits out of the way.
#[test]
fn hit_only_commits_refresh_order_near_the_byte_budget() {
    let large = |count: usize| {
        predictions_by_invocation(
            (0..count).map(|index| timed_prediction(&format!("large {index}"), 1, 200 * 1024)),
        )
    };
    // About 10 MiB and about 15 MiB serialized.
    assert!(!should_refresh_task_prediction_order(&large(50), true));
    assert!(should_refresh_task_prediction_order(&large(76), true));
    assert!(!should_refresh_task_prediction_order(&large(76), false));

    // Payloads under half the budget can still fill it once every quote in
    // them is escaped and each entry's digests are added.
    let escaped = predictions_by_invocation((0..1000).map(|index| {
        let mut prediction = timed_prediction(&format!("escaped {index}"), 1, 0);
        prediction.payload = format!(r#"["{}"]"#, r#"\""#.repeat(3650));
        prediction
    }));
    let payload_bytes: usize = escaped.values().map(|p| p.payload.len()).sum();
    assert!(payload_bytes < MAX_TASK_MANIFEST_BYTES / 2);
    assert!(should_refresh_task_prediction_order(&escaped, true));
}

#[test]
fn a_run_orders_its_predictions_least_valuable_first() {
    let untimed = {
        let mut prediction = timed_prediction("build script", 0, 64);
        prediction.payload = r#"{"inputs":[]}"#.into();
        prediction
    };
    let quick_and_large = timed_prediction("quick and large", 1_000_000, 16 * 1024);
    let slow_and_large = timed_prediction("slow and large", 1_000_000_000, 16 * 1024);
    let quick_and_small = timed_prediction("quick and small", 1_000_000, 64);

    // About 60, 3,000 and 60,000 nanoseconds of compiler time per byte.
    let ordered = manifest::retirement_order(vec![
        untimed.clone(),
        slow_and_large.clone(),
        quick_and_small.clone(),
        quick_and_large.clone(),
    ])
    .unwrap();

    let labels: Vec<_> = ordered
        .iter()
        .map(|prediction| {
            [
                (&untimed, "untimed"),
                (&quick_and_large, "quick and large"),
                (&slow_and_large, "slow and large"),
                (&quick_and_small, "quick and small"),
            ]
            .into_iter()
            .find(|(candidate, _)| *candidate == prediction)
            .unwrap()
            .1
        })
        .collect();
    assert_eq!(
        labels,
        [
            "quick and large",
            "quick and small",
            "slow and large",
            "untimed"
        ]
    );
}

/// One job runs several Cargo commands, and their predictions together can
/// exceed the manifest's byte budget. The later command's commit retires part
/// of the earlier command's predictions. It used to take them in invocation
/// order, an arbitrary subset that included crates whose predictions were a
/// few hundred bytes; those then compiled without a lookup in every job.
#[test]
fn an_overflowing_commit_retires_the_earlier_runs_cheapest_predictions() {
    let run = |command: &str| {
        let large = (0..40).map(|index| {
            timed_prediction(&format!("{command} large {index}"), 50_000_000, 240 * 1024)
        });
        let small = (0..12)
            .map(|index| timed_prediction(&format!("{command} small {index}"), 30_000_000, 600));
        predictions_by_invocation(large.chain(small))
    };
    let build = run("build");
    let check = run("check");
    let protected = |run: &BTreeMap<CacheDigest, ActionPrediction>| run.keys().cloned().collect();

    let manifest = update_task_predictions(Vec::new(), &build, &protected(&build)).unwrap();
    assert_eq!(manifest.len(), build.len());
    let manifest = update_task_predictions(manifest, &check, &protected(&check)).unwrap();

    let kept: BTreeSet<_> = manifest
        .iter()
        .map(|prediction| prediction.invocation.clone())
        .collect();
    assert!(check.keys().all(|invocation| kept.contains(invocation)));
    let lost: Vec<_> = build
        .values()
        .filter(|prediction| !kept.contains(&prediction.invocation))
        .collect();
    assert!(!lost.is_empty(), "the two runs must overflow the budget");
    assert!(
        lost.iter()
            .all(|prediction| prediction.payload.len() > 1024),
        "a small prediction was retired before a large one"
    );
    let serialized = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: "a".repeat(64),
        predictions: manifest,
    })
    .unwrap();
    assert!(serialized.len() <= MAX_TASK_MANIFEST_BYTES);
}

#[test]
fn a_successful_upload_proves_a_concurrent_value() {
    let published = CacheDigest::blake3(b"published here");
    let absent = CacheDigest::blake3(b"never queued here");
    let failed = CacheDigest::blake3(b"queued but failed");
    let unproven = BTreeSet::from([published.clone(), absent.clone(), failed.clone()]);
    let held = BTreeSet::from([published, failed.clone()]);

    assert_eq!(
        unpublished_task_actions(unproven, &held, BTreeSet::from([failed.clone()])),
        BTreeSet::from([absent, failed])
    );
}

#[test]
fn a_later_unrelated_commit_withholds_a_prior_local_only_prediction() {
    let local_only = seeded_predictions(&["failed first-run upload"]).remove(0);
    let published = seeded_predictions(&["remote baseline value"]).remove(0);
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: "8".repeat(64),
        predictions: vec![local_only.clone(), published.clone()],
    };
    let remote = BTreeMap::from([(published.invocation.clone(), published)]);

    assert_eq!(
        unproven_task_predictions(&manifest.predictions, &remote),
        BTreeMap::from([(local_only.invocation, local_only.action)])
    );
}

#[test]
fn a_payload_upgrade_for_a_published_action_is_not_unproven() {
    let published = seeded_predictions(&["published action"]).remove(0);
    let upgraded = ActionPrediction {
        payload: r#"{"upgraded":true}"#.into(),
        ..published.clone()
    };
    let replaced = ActionPrediction {
        action: CacheDigest::blake3(b"a different action"),
        ..published.clone()
    };
    let remote = BTreeMap::from([(published.invocation.clone(), published)]);

    assert!(unproven_task_predictions([&upgraded], &remote).is_empty());
    assert_eq!(
        unproven_task_predictions([&replaced], &remote),
        BTreeMap::from([(replaced.invocation.clone(), replaced.action.clone())])
    );
}

#[test]
fn a_write_only_publication_preserves_remote_history() {
    let task = "8".repeat(64);
    let remote = seeded_predictions(&["remote history"]).remove(0);
    let local = seeded_predictions(&["newly published here"]).remove(0);
    let merged = merge_task_manifests(
        &task,
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![remote.clone()],
        },
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![local.clone()],
        },
        &BTreeSet::from([local.invocation.clone()]),
        &BTreeSet::new(),
    )
    .unwrap();

    assert_eq!(merged.predictions, vec![remote, local]);
}

#[tokio::test]
async fn a_task_manifest_omits_predictions_that_were_not_published() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "5".repeat(64);
    let published_bytes = b"published action".to_vec();
    let withheld_bytes = b"withheld action".to_vec();
    let published = CacheDigest::blake3(&published_bytes);
    let withheld = CacheDigest::blake3(&withheld_bytes);
    let predictions: Vec<ActionPrediction> = [&published, &withheld]
        .into_iter()
        .enumerate()
        .map(|(index, action)| ActionPrediction {
            invocation: CacheDigest::blake3(format!("invocation {index}").as_bytes()),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        })
        .collect();
    server
        .mock("PUT", blob_path(&published).as_str())
        .with_status(200)
        .create_async()
        .await;
    // This blob never lands, so the action result naming it is withheld, and a
    // manifest advertising that action would send readers after nothing.
    server
        .mock("PUT", blob_path(&withheld).as_str())
        .with_status(500)
        .create_async()
        .await;
    server
        .mock("PUT", action_path(&published).as_str())
        .with_status(200)
        .create_async()
        .await;
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let expected = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![predictions[0].clone()],
    })
    .unwrap();
    let manifest = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_body(expected)
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let run = agent.begin_task(&task).await.unwrap();
    for (index, (action, bytes)) in [(&published, &published_bytes), (&withheld, &withheld_bytes)]
        .into_iter()
        .enumerate()
    {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, bytes).unwrap();
        agent
            .handle_requests([
                AgentRequest::StoreBlob {
                    digest: action.clone(),
                    source,
                    link: false,
                },
                AgentRequest::StoreActionResult {
                    result: RemoteActionResult {
                        action: action.clone(),
                        metadata: None,
                        output_root: None,
                        version: 1,
                    },
                },
                AgentRequest::RecordActionPrediction {
                    task: run.clone(),
                    prediction: predictions[index].clone(),
                },
            ])
            .await;
    }
    agent.commit_task(&run).await.unwrap();
    agent.wait_for_uploads().await;

    manifest.assert_async().await;
    // The local manifest keeps both: this checkout can still use what it built.
    let local = agent.load_task_manifest(&task).unwrap().unwrap();
    assert_eq!(local.predictions.len(), 2);
}

/// A compile that finds its key already published keeps the remote's result and
/// uploads nothing, so only the lookup says the remote holds it. A result whose
/// blobs the remote has lost is not one a reader could restore.
#[tokio::test]
async fn a_task_manifest_names_actions_the_remote_served_intact() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "5".repeat(64);
    let lost_blob = CacheDigest::blake3(b"metadata the remote lost");
    let served = RemoteActionResult {
        action: CacheDigest::blake3(b"served action"),
        metadata: None,
        output_root: None,
        version: 1,
    };
    // Restored before the commit, which takes it out of the pending results.
    let restored = RemoteActionResult {
        action: CacheDigest::blake3(b"restored action"),
        ..served.clone()
    };
    let broken = RemoteActionResult {
        action: CacheDigest::blake3(b"broken action"),
        metadata: Some(lost_blob.clone()),
        output_root: None,
        version: 1,
    };
    // Its directory was never fetched, so it may name the lost blob too.
    let unread = RemoteActionResult {
        action: CacheDigest::blake3(b"unread action"),
        output_root: Some(CacheDigest::blake3(b"directory not held here")),
        ..served.clone()
    };
    let unknown = CacheDigest::blake3(b"action the remote never had");
    for result in [&served, &restored, &broken, &unread] {
        server
            .mock("GET", action_path(&result.action).as_str())
            .with_status(200)
            .with_body(canonical_json(result).unwrap())
            .create_async()
            .await;
    }
    for path in [action_path(&unknown), blob_path(&lost_blob)] {
        server
            .mock("GET", path.as_str())
            .with_status(404)
            .create_async()
            .await;
    }
    let predictions: Vec<ActionPrediction> = [
        &served.action,
        &restored.action,
        &broken.action,
        &unread.action,
        &unknown,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, action)| ActionPrediction {
        invocation: CacheDigest::blake3(format!("invocation {index}").as_bytes()),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: "{}".into(),
    })
    .collect();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .create_async()
        .await;
    let manifest = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_body(
            canonical_json(&TaskActionManifest {
                version: TASK_ACTION_MANIFEST_VERSION,
                task: task.clone(),
                // The manifest lists the larger entry first.
                predictions: vec![predictions[1].clone(), predictions[0].clone()],
            })
            .unwrap(),
        )
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("cache"),
        RemoteCacheMode::ReadWrite,
    );

    let run = agent.begin_task(&task).await.unwrap();
    for prediction in &predictions {
        agent
            .respond(AgentRequest::FindActionResult {
                action: prediction.action.clone(),
            })
            .await;
    }
    agent
        .cas
        .store_bytes(&restored.action, b"restored action")
        .unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionHit {
                action: restored.action.clone(),
                restore: RestoreStats::default(),
                crate_name: None,
                metadata: None,
            })
            .await,
        AgentResponse::ActionHitRecorded
    ));
    assert!(
        !agent
            .pending_remote_actions
            .lock()
            .unwrap()
            .contains_key(&restored.action)
    );
    agent
        .respond(AgentRequest::FindBlobs {
            digests: vec![lost_blob],
        })
        .await;
    assert_eq!(agent.stats().remote_absent_blobs, 1);
    for prediction in &predictions {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordActionPrediction {
                    task: run.clone(),
                    prediction: prediction.clone(),
                })
                .await,
            AgentResponse::ActionPredictionRecorded
        ));
    }
    agent.commit_task(&run).await.unwrap();

    manifest.assert_async().await;
}

#[tokio::test]
async fn a_blob_that_fails_to_upload_withholds_its_action_result() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action_bytes = b"unpublishable action".to_vec();
    let action = CacheDigest::blake3(&action_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let blob = server
        .mock("PUT", blob_path(&action).as_str())
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    // A server validates an action result against the blobs it references, so
    // sending this one would be rejected anyway.
    let action_result = server
        .mock("PUT", action_path(&action).as_str())
        .with_status(200)
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let source = directory.path().join("source");
    fs::write(&source, &action_bytes).unwrap();

    agent
        .handle_requests([
            AgentRequest::StoreBlob {
                digest: action.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult { result },
        ])
        .await;
    agent.wait_for_uploads().await;

    blob.assert_async().await;
    action_result.assert_async().await;
    // The build keeps its local result: a failed upload costs hit rate, not
    // correctness.
    assert!(agent.actions.find(&action).unwrap().is_some());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert!(stats.remote_failures > 0);
}

/// A blob that failed once must not withhold everything that follows.
///
/// Compilations share blobs -- every empty stdout is the same object -- so a
/// settled failure reused for the rest of the session would let one transient
/// error suppress every action result after it.
#[tokio::test]
async fn a_blob_that_failed_is_uploaded_again_for_a_later_result() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let shared_bytes = b"shared across compilations".to_vec();
    let shared = CacheDigest::blake3(&shared_bytes);
    let second_action = CacheDigest::blake3(b"the compilation after the failure");
    let failed = server
        .mock("PUT", blob_path(&shared).as_str())
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let store_shared = |index: usize| {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, &shared_bytes).unwrap();
        AgentRequest::StoreBlob {
            digest: shared.clone(),
            source,
            link: false,
        }
    };

    // The first compilation's upload of the shared blob fails, so its result is
    // withheld.
    agent
        .handle_requests([
            store_shared(0),
            AgentRequest::StoreActionResult {
                result: RemoteActionResult {
                    action: shared.clone(),
                    metadata: None,
                    output_root: None,
                    version: 1,
                },
            },
        ])
        .await;
    agent.wait_for_uploads().await;
    failed.assert_async().await;

    // A later compilation stores the same bytes and must get its own attempt.
    let retried = server
        .mock("PUT", blob_path(&shared).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let second_blob = server
        .mock("PUT", blob_path(&second_action).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let second_result = server
        .mock("PUT", action_path(&second_action).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let source = directory.path().join("second-action");
    fs::write(&source, b"the compilation after the failure").unwrap();
    agent
        .handle_requests([
            store_shared(1),
            AgentRequest::StoreBlob {
                digest: second_action.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult {
                result: RemoteActionResult {
                    action: second_action.clone(),
                    metadata: None,
                    output_root: None,
                    version: 1,
                },
            },
        ])
        .await;
    agent.wait_for_uploads().await;

    retried.assert_async().await;
    second_blob.assert_async().await;
    second_result.assert_async().await;
}

#[tokio::test]
async fn prefetch_resolves_predicted_actions_in_one_lookup() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    mock_agent_capabilities(&mut server, serde_json::json!({ "action_batch": true })).await;
    let task = "7".repeat(64);
    let mut predictions = Vec::new();
    let mut results = Vec::new();
    let mut action_blobs = Vec::new();
    let mut skipped = Vec::new();
    for index in 0..3 {
        let action_bytes = format!("predicted action {index}").into_bytes();
        let action = CacheDigest::blake3(&action_bytes);
        predictions.push(ActionPrediction {
            invocation: CacheDigest::blake3(format!("invocation {index}").as_bytes()),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        });
        results.push(RemoteActionResult {
            action: action.clone(),
            metadata: None,
            output_root: None,
            version: 1,
        });
        action_blobs.push(
            server
                .mock("GET", blob_path(&action).as_str())
                .with_status(200)
                .with_body(action_bytes)
                .expect(1)
                .create_async()
                .await,
        );
        // One batched lookup replaces a request per predicted action.
        skipped.push(
            server
                .mock("GET", action_path(&action).as_str())
                .expect(0)
                .create_async()
                .await,
        );
    }
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: predictions.clone(),
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_body(manifest_bytes)
        .expect(1)
        .create_async()
        .await;
    let batch = server
        .mock("POST", "/v1/action-results:batch")
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_BATCH_MEDIA_TYPE)
        .with_body(serde_json::json!({ "results": results }).to_string())
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    agent.begin_task(&task).await.unwrap();
    agent.wait_for_prefetches().await;

    manifest.assert_async().await;
    batch.assert_async().await;
    for mock in action_blobs.into_iter().chain(skipped) {
        mock.assert_async().await;
    }
    for result in &results {
        assert!(agent.actions.find(&result.action).unwrap().is_some());
    }
    assert_eq!(agent.stats().remote_action_lookups, 1);
}

#[tokio::test]
async fn prefetch_skips_remote_negotiation_when_every_action_is_local() {
    let directory = tempfile::tempdir().unwrap();
    let server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"already local action");
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let action_source = directory.path().join("already-local-action");
    fs::write(&action_source, b"already local action").unwrap();
    agent.cas.store_file(&action, &action_source).unwrap();
    agent.actions.store(&result).unwrap();
    let prediction = ActionPrediction {
        invocation: CacheDigest::blake3(b"already local invocation"),
        action,
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let actions = select_prefetch_actions(std::iter::once(&prediction));

    assert!(agent.prefetch_action_batches(&actions).await.unwrap());
    assert_eq!(agent.stats().remote_action_lookups, 0);
}

#[tokio::test]
async fn deferred_prefetch_waits_for_a_matching_adapter() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "5".repeat(64);
    let rustc = ActionPrediction {
        invocation: CacheDigest::blake3(b"matching rustc invocation"),
        action: CacheDigest::blake3(b"matching rustc action"),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let cc = ActionPrediction {
        invocation: CacheDigest::blake3(b"unmatched cc invocation"),
        action: CacheDigest::blake3(b"unmatched cc action"),
        adapter: "cc".into(),
        payload: "{}".into(),
    };
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![rustc.clone(), cc],
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_body(manifest_bytes)
        .expect(1)
        .create_async()
        .await;
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"action_batch":true},
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let batch = server
        .mock("POST", "/v1/action-results:batch")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "digests": [rustc.action.clone()]
        })))
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_BATCH_MEDIA_TYPE)
        .with_body(serde_json::json!({ "results": [] }).to_string())
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    let run = agent.begin_task_on_prediction(&task).await.unwrap();
    agent.wait_for_prefetches().await;
    assert_eq!(agent.stats().prefetch_runs, 0);
    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run.clone(),
                invocation: CacheDigest::blake3(b"stale invocation"),
            })
            .await,
        AgentResponse::ActionPrediction { prediction: None }
    ));
    agent.wait_for_prefetches().await;
    assert_eq!(agent.stats().prefetch_runs, 0);

    assert!(matches!(
        agent
            .respond(AgentRequest::FindActionPrediction {
                task: run,
                invocation: rustc.invocation.clone(),
            })
            .await,
        AgentResponse::ActionPrediction {
            prediction: Some(found)
        } if found == rustc
    ));
    agent.wait_for_prefetches().await;

    manifest.assert_async().await;
    capabilities.assert_async().await;
    batch.assert_async().await;
    assert_eq!(agent.stats().prefetch_runs, 1);
    assert_eq!(agent.stats().remote_action_lookups, 1);
}

#[tokio::test]
async fn prefetch_falls_back_when_batched_lookups_are_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    // Advertised, then absent: the client must still resolve the prediction.
    mock_agent_capabilities(&mut server, serde_json::json!({ "action_batch": true })).await;
    let task = "6".repeat(64);
    let action_bytes = b"fallback action".to_vec();
    let action = CacheDigest::blake3(&action_bytes);
    let result = RemoteActionResult {
        action: action.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    let manifest_bytes = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![ActionPrediction {
            invocation: CacheDigest::blake3(b"fallback invocation"),
            action: action.clone(),
            adapter: "rustc".into(),
            payload: "{}".into(),
        }],
    })
    .unwrap();
    let manifest_etag = blake3::hash(&manifest_bytes).to_hex().to_string();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let manifest = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", &format!("\"{manifest_etag}\""))
        .with_body(manifest_bytes)
        .expect(1)
        .create_async()
        .await;
    let batch = server
        .mock("POST", "/v1/action-results:batch")
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let single = server
        .mock("GET", action_path(&action).as_str())
        .with_status(200)
        .with_header("content-type", ACTION_RESULT_MEDIA_TYPE)
        .with_body(serde_json::to_vec(&result).unwrap())
        .expect(1)
        .create_async()
        .await;
    let action_blob = server
        .mock("GET", blob_path(&action).as_str())
        .with_status(200)
        .with_body(action_bytes)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    agent.begin_task(&task).await.unwrap();
    agent.wait_for_prefetches().await;

    manifest.assert_async().await;
    batch.assert_async().await;
    single.assert_async().await;
    action_blob.assert_async().await;
    assert!(agent.actions.find(&action).unwrap().is_some());
}

async fn mock_agent_capabilities(server: &mut mockito::ServerGuard, features: serde_json::Value) {
    server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":features,
                "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
            })
            .to_string(),
        )
        .create_async()
        .await;
}

#[tokio::test]
async fn queued_blobs_are_published_in_one_pack() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    mock_agent_capabilities(
        &mut server,
        serde_json::json!({ "blob_pack_uploads": true }),
    )
    .await;
    let contents = [
        b"first output".to_vec(),
        b"second output".to_vec(),
        b"third output".to_vec(),
    ];
    let digests: Vec<CacheDigest> = contents
        .iter()
        .map(|bytes| CacheDigest::blake3(bytes))
        .collect();
    let pack = server
        .mock("POST", "/v1/blobs:pack-upload")
        .match_header(BLOB_PACK_BLOBS_HEADER, "3")
        .with_status(200)
        .with_body(serde_json::json!({"created":3,"existing":0}).to_string())
        .expect(1)
        .create_async()
        .await;
    // One request replaces three, so none of the individual endpoints are used.
    let mut singles = Vec::new();
    for digest in &digests {
        singles.push(
            server
                .mock("PUT", blob_path(digest).as_str())
                .expect(0)
                .create_async()
                .await,
        );
    }
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let mut requests = Vec::new();
    for (index, (digest, bytes)) in digests.iter().zip(&contents).enumerate() {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, bytes).unwrap();
        requests.push(AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        });
    }
    agent.handle_requests(requests).await;
    agent.wait_for_uploads().await;

    pack.assert_async().await;
    for single in singles {
        single.assert_async().await;
    }
    let stats = agent.stats();
    assert_eq!(stats.remote_blob_pack_uploads, 1);
    assert_eq!(stats.remote_blob_pack_upload_blobs, 3);
    assert_eq!(stats.background_uploads, 3);
}

#[tokio::test]
async fn a_rejected_pack_falls_back_to_individual_uploads() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    mock_agent_capabilities(
        &mut server,
        serde_json::json!({ "blob_pack_uploads": true }),
    )
    .await;
    // A pack's worth of members, not a pair: the fallback republishes the whole
    // group, and doing that one round trip at a time is worst exactly when the
    // server has just refused a request.
    let contents: Vec<Vec<u8>> = (0..8)
        .map(|index| format!("output {index}").into_bytes())
        .collect();
    let digests: Vec<CacheDigest> = contents
        .iter()
        .map(|bytes| CacheDigest::blake3(bytes))
        .collect();
    let pack = server
        .mock("POST", "/v1/blobs:pack-upload")
        .with_status(500)
        .expect(1)
        .create_async()
        .await;
    let mut singles = Vec::new();
    for digest in &digests {
        singles.push(
            server
                .mock("PUT", blob_path(digest).as_str())
                .with_status(200)
                .expect(1)
                .create_async()
                .await,
        );
    }
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let mut requests = Vec::new();
    for (index, (digest, bytes)) in digests.iter().zip(&contents).enumerate() {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, bytes).unwrap();
        requests.push(AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        });
    }
    agent.handle_requests(requests).await;
    agent.wait_for_uploads().await;

    pack.assert_async().await;
    for single in singles {
        single.assert_async().await;
    }
    // Everything still published, so nothing downstream is withheld.
    assert_eq!(agent.stats().background_uploads, digests.len() as u64);
    assert_eq!(agent.stats().remote_blob_pack_uploads, 0);
}

#[tokio::test]
async fn a_repeated_blob_is_uploaded_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let bytes = b"shared blob".to_vec();
    let digest = CacheDigest::blake3(&bytes);
    let upload = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    for index in 0..3 {
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, &bytes).unwrap();
        agent
            .respond(AgentRequest::StoreBlob {
                digest: digest.clone(),
                source,
                link: false,
            })
            .await;
    }
    agent.wait_for_uploads().await;

    upload.assert_async().await;
    assert_eq!(agent.stats().background_uploads, 1);
}

#[tokio::test]
async fn a_session_that_cannot_write_queues_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let server = mockito::Server::new_async().await;
    let agent = remote_agent(
        &server,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    assert!(agent.uploads.is_none());

    let bytes = b"local only".to_vec();
    let digest = CacheDigest::blake3(&bytes);
    let source = directory.path().join("source");
    fs::write(&source, &bytes).unwrap();
    agent
        .respond(AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        })
        .await;
    // No mock is registered, so an upload attempt would fail the request.
    tokio::time::timeout(Duration::from_secs(2), agent.wait_for_uploads())
        .await
        .expect("draining a read-only session blocked");
    assert_eq!(agent.stats().background_uploads, 0);
    assert_eq!(agent.stats().remote_failures, 0);
}

#[tokio::test]
async fn a_collected_blob_is_skipped_rather_than_retried() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let bytes = b"collected blob".to_vec();
    let digest = CacheDigest::blake3(&bytes);
    let upload = server
        .mock("PUT", blob_path(&digest).as_str())
        .with_status(200)
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("writer"),
        RemoteCacheMode::WriteOnly,
    );
    let source = directory.path().join("source");
    fs::write(&source, &bytes).unwrap();
    agent
        .respond(AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        })
        .await;
    // Stand in for a collection between the store and the upload.
    fs::remove_file(agent.cas.find(&digest).unwrap().unwrap()).unwrap();
    agent.wait_for_uploads().await;

    upload.assert_async().await;
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert_eq!(stats.background_upload_failures, 1);
}

#[tokio::test]
async fn prefetch_reserves_capacity_for_foreground_transfers() {
    let transfers = tokio::sync::Semaphore::new(MAX_REMOTE_TRANSFERS);
    let _prefetch = transfers
        .acquire_many(MAX_PREFETCH_TRANSFERS as u32)
        .await
        .unwrap();
    assert!(transfers.available_permits() > 0);
}

#[tokio::test]
async fn prefetches_output_files_concurrently() {
    let directory = tempfile::tempdir().unwrap();
    let (responses, output_root) = output_tree_responses(8);
    let (base_url, maximum_in_flight, server) =
        delayed_blob_server(responses, Duration::from_millis(50)).await;
    let agent = remote_agent_url(
        base_url,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );

    agent
        .prefetch_output_tree(agent.remote.as_deref().unwrap(), &output_root)
        .await
        .unwrap();
    server.await.unwrap();

    assert!(maximum_in_flight.load(Ordering::Relaxed) > 1);
}

#[tokio::test]
#[ignore = "local remote-cache throughput benchmark"]
async fn benchmark_prefetch_output_tree_latency() {
    let files = std::env::var("MBX_BENCH_FILES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(96);
    let latency = Duration::from_millis(
        std::env::var("MBX_BENCH_LATENCY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(100),
    );

    let directory = tempfile::tempdir().unwrap();
    let (responses, output_root) = output_tree_responses(files);
    let (base_url, maximum_in_flight, server) = delayed_blob_server(responses, latency).await;
    let agent = remote_agent_url(
        base_url,
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let started = std::time::Instant::now();
    agent
        .prefetch_output_tree(remote, &output_root)
        .await
        .unwrap();
    let elapsed = started.elapsed();

    eprintln!(
        "prefetched {files} blobs with {} ms latency in {elapsed:?}",
        latency.as_millis()
    );
    server.await.unwrap();
    eprintln!(
        "maximum concurrent requests: {}",
        maximum_in_flight.load(Ordering::Relaxed)
    );
}

#[tokio::test]
#[ignore = "local saturated task-manifest commit benchmark"]
async fn benchmark_saturated_hit_only_task_manifest_commit() {
    let iterations = std::env::var("MBX_BENCH_ITERATIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let task = "8".repeat(64);
    let payload = serde_json::json!({
        "args": [
            "rustc",
            "--crate-name",
            "representative_dependency",
            "--edition=2024",
            "--emit=dep-info,metadata,link",
            "-C",
            "debuginfo=2",
            "--cfg",
            "feature=\"default\""
        ],
        "cwd": "/workspace/project",
        "env": {
            "CARGO_PKG_NAME": "representative-dependency",
            "CARGO_PKG_VERSION": "1.2.3",
            "OPT_LEVEL": "0",
            "PROFILE": "debug",
            "TARGET": "x86_64-unknown-linux-gnu"
        }
    })
    .to_string();
    let predictions: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS)
        .map(|index| {
            let invocation = CacheDigest::blake3(format!("rustc invocation {index}").as_bytes());
            ActionPrediction {
                action: CacheDigest::blake3(format!("rustc action {index}").as_bytes()),
                invocation,
                adapter: "rustc".into(),
                payload: payload.clone(),
            }
        })
        .collect();
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: predictions.clone(),
    };
    let serialized_bytes = canonical_json(&manifest).unwrap().len();

    async fn measure(
        directory: &std::path::Path,
        task: &str,
        manifest: &TaskActionManifest,
        hit: &ActionPrediction,
        iterations: usize,
    ) -> (Duration, usize) {
        let mut samples = Vec::with_capacity(iterations);
        let mut bytes_written = 0;
        for iteration in 0..iterations {
            let cache = directory.join(format!("sample-{iteration}"));
            let agent = CacheAgent::new(&cache, "benchmark-version");
            agent.persist_task_manifest(manifest).unwrap();
            let run = agent.begin_task_on_prediction(task).await.unwrap();
            assert!(matches!(
                agent
                    .respond(AgentRequest::RecordActionPrediction {
                        task: run.clone(),
                        prediction: hit.clone(),
                    })
                    .await,
                AgentResponse::ActionPredictionRecorded
            ));
            let path = agent.task_manifest_path(task);
            let before = fs::read(&path).unwrap();
            let started = std::time::Instant::now();
            agent.commit_task(&run).await.unwrap();
            samples.push(started.elapsed());
            let after = fs::read(path).unwrap();
            if before != after {
                bytes_written += after.len();
            }
        }
        samples.sort_unstable();
        (samples[samples.len() / 2], bytes_written / iterations)
    }

    let directory = tempfile::tempdir().unwrap();
    let (refresh_median, refresh_bytes) = measure(
        &directory.path().join("refresh"),
        &task,
        &manifest,
        predictions.first().unwrap(),
        iterations,
    )
    .await;
    let (steady_median, steady_bytes) = measure(
        &directory.path().join("steady"),
        &task,
        &manifest,
        predictions.last().unwrap(),
        iterations,
    )
    .await;

    eprintln!(
        "saturated hit-only task manifest: entries={}, serialized_bytes={serialized_bytes}, iterations={iterations}",
        predictions.len()
    );
    eprintln!(
        "changed LRU order: median_commit={refresh_median:?}, manifest_bytes_written_per_commit={refresh_bytes}"
    );
    eprintln!(
        "identical LRU order: median_commit={steady_median:?}, manifest_bytes_written_per_commit={steady_bytes}"
    );
}

fn output_tree_responses(files: usize) -> (BTreeMap<String, Vec<u8>>, CacheDigest) {
    let mut entries = Vec::with_capacity(files);
    let mut responses = BTreeMap::new();
    for index in 0..files {
        let body = format!("cached artifact {index}").into_bytes();
        let digest = CacheDigest::blake3(&body);
        entries.push(serde_json::json!({
            "digest": digest,
            "executable": false,
            "mode": 420,
            "name": format!("artifact-{index}"),
        }));
        responses.insert(blob_path(&digest), body);
    }
    let directory = canonical_json(&serde_json::json!({
        "directories": [],
        "files": entries,
        "symlinks": [],
        "version": 1,
    }))
    .unwrap();
    let output_root = CacheDigest::blake3(&directory);
    responses.insert(blob_path(&output_root), directory);
    (responses, output_root)
}

fn blob_pack_body(entries: &[(CacheDigest, &[u8])]) -> Vec<u8> {
    let mut pack = crate::BLOB_PACK_MAGIC.to_vec();
    for (digest, bytes) in entries {
        pack.push(match digest.algorithm.as_str() {
            "blake3" => 1,
            "sha256" => 2,
            algorithm => panic!("unexpected test digest algorithm {algorithm}"),
        });
        pack.extend(hex::decode(&digest.hash).unwrap());
        pack.extend(digest.size.to_be_bytes());
        pack.extend_from_slice(bytes);
    }
    pack
}

async fn delayed_blob_server(
    responses: BTreeMap<String, Vec<u8>>,
    latency: Duration,
) -> (
    url::Url,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = Arc::new(responses);
    let request_count = responses.len();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let maximum_in_flight = Arc::new(AtomicUsize::new(0));
    let observed_maximum = maximum_in_flight.clone();
    let server = tokio::spawn(async move {
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.unwrap();
            let responses = responses.clone();
            let in_flight = in_flight.clone();
            let maximum_in_flight = maximum_in_flight.clone();
            requests.spawn(async move {
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0; 1024];
                    let size = socket.read(&mut chunk).await.unwrap();
                    assert!(size > 0, "client closed before sending request headers");
                    request.extend_from_slice(&chunk[..size]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap();
                let body = responses.get(path).unwrap();
                let active = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                maximum_in_flight.fetch_max(active, Ordering::Relaxed);
                tokio::time::sleep(latency).await;
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                socket.write_all(body).await.unwrap();
                in_flight.fetch_sub(1, Ordering::Relaxed);
            });
        }
        while requests.join_next().await.is_some() {}
    });
    (
        format!("http://{address}").parse().unwrap(),
        observed_maximum,
        server,
    )
}

async fn delayed_pack_server(
    entries: BTreeMap<CacheDigest, Vec<u8>>,
    latency: Duration,
) -> (
    url::Url,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let entries = Arc::new(entries);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let maximum_in_flight = Arc::new(AtomicUsize::new(0));
    let observed_maximum = maximum_in_flight.clone();
    let server = tokio::spawn(async move {
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let entries = entries.clone();
            let in_flight = in_flight.clone();
            let maximum_in_flight = maximum_in_flight.clone();
            requests.spawn(async move {
                let mut request = Vec::new();
                let (header_end, content_length) = loop {
                    let mut chunk = [0; 1024];
                    let size = socket.read(&mut chunk).await.unwrap();
                    assert!(size > 0, "client closed before sending request headers");
                    request.extend_from_slice(&chunk[..size]);
                    let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                        continue;
                    };
                    let header_end = header_end + 4;
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    break (header_end, content_length);
                };
                while request.len() < header_end + content_length {
                    let mut chunk = [0; 1024];
                    let size = socket.read(&mut chunk).await.unwrap();
                    assert!(size > 0, "client closed before sending request body");
                    request.extend_from_slice(&chunk[..size]);
                }
                let first_line = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .next()
                    .unwrap()
                    .to_owned();
                let path = first_line.split_whitespace().nth(1).unwrap();
                if path == "/v1/capabilities" {
                    let body = serde_json::json!({
                        "protocol":{"major":1},
                        "features":{"blob_packs":true},
                        "limits":{"max_batch_items":1,"max_pack_bytes":1048576}
                    })
                    .to_string();
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    return;
                }
                assert_eq!(path, "/v1/blobs:pack");
                let body: serde_json::Value =
                    serde_json::from_slice(&request[header_end..header_end + content_length])
                        .unwrap();
                let digest: CacheDigest =
                    serde_json::from_value(body["digests"][0].clone()).unwrap();
                let bytes = entries.get(&digest).unwrap();
                let body = blob_pack_body(&[(digest, bytes.as_slice())]);
                let active = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                maximum_in_flight.fetch_max(active, Ordering::Relaxed);
                tokio::time::sleep(latency).await;
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            crate::BLOB_PACK_MEDIA_TYPE,
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                socket.write_all(&body).await.unwrap();
                in_flight.fetch_sub(1, Ordering::Relaxed);
            });
        }
        while let Some(result) = requests.join_next().await {
            result.unwrap();
        }
    });
    (
        url::Url::parse(&format!("http://{address}/")).unwrap(),
        observed_maximum,
        server,
    )
}

fn remote_agent(
    server: &mockito::ServerGuard,
    cache_dir: PathBuf,
    mode: RemoteCacheMode,
) -> CacheAgent {
    remote_agent_url(server.url().parse().unwrap(), cache_dir, mode)
}

fn remote_agent_url(base_url: url::Url, cache_dir: PathBuf, mode: RemoteCacheMode) -> CacheAgent {
    remote_agent_url_with_limit(base_url, cache_dir, mode, DEFAULT_MAX_REMOTE_DOWNLOAD_BYTES)
}

fn remote_agent_url_with_limit(
    base_url: url::Url,
    cache_dir: PathBuf,
    mode: RemoteCacheMode,
    max_remote_download_bytes: u64,
) -> CacheAgent {
    let client = RemoteCacheClient::new(crate::RemoteCacheConfig {
        base_url,
        namespace: "test".into(),
        token: None,
        token_file: None,
        oidc_audience: None,
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        download_timeout: Duration::from_secs(1),
        retries: 0,
    })
    .unwrap();
    CacheAgent::new_remote_with_download_limit(
        &cache_dir,
        "test-version",
        AgentRemoteCache {
            client,
            mode,
            staging_dir: cache_dir.join("remote"),
        },
        max_remote_download_bytes,
    )
    // These tests mock one remote manifest per task, addressed as every
    // release before manifest generations addresses it. Generations have
    // their own tests.
    .with_remote_manifest_generation(1)
}

#[tokio::test]
async fn a_read_write_agent_claims_an_advertised_action_promise() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let invocation = CacheDigest::blake3(b"fleet invocation");
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"action_promises":true}
            })
            .to_string(),
        )
        .create_async()
        .await;
    let promise_path = format!(
        "/v1/action-promises/blake3/{}/{}",
        invocation.hash, invocation.size
    );
    let claim = server
        .mock("POST", promise_path.as_str())
        .with_status(200)
        .with_header("content-type", ACTION_PROMISE_MEDIA_TYPE)
        .with_body(r#"{"state":"claimed","claim":"fleet-lease"}"#)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().to_path_buf(),
        RemoteCacheMode::ReadWrite,
    );

    assert!(matches!(
        agent
            .respond(AgentRequest::JoinActionPromise {
                adapter: "rustc".into(),
                invocation,
            })
            .await,
        AgentResponse::ActionPromise {
            claim: Some(claim),
            prediction: None,
        } if claim == "fleet-lease"
    ));
    capabilities.assert_async().await;
    claim.assert_async().await;
}

#[tokio::test]
async fn a_read_only_agent_never_claims_fleet_work() {
    let directory = tempfile::tempdir().unwrap();
    let server = mockito::Server::new_async().await;
    let agent = remote_agent(
        &server,
        directory.path().to_path_buf(),
        RemoteCacheMode::ReadOnly,
    );

    assert!(matches!(
        agent
            .respond(AgentRequest::JoinActionPromise {
                adapter: "rustc".into(),
                invocation: CacheDigest::blake3(b"read-only invocation"),
            })
            .await,
        AgentResponse::ActionPromise {
            claim: None,
            prediction: None,
        }
    ));
}

#[tokio::test]
async fn completing_a_fleet_promise_waits_for_its_action_upload() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let invocation = CacheDigest::blake3(b"promised invocation");
    let action = CacheDigest::blake3(b"promised action");
    let output_root = CacheDigest::blake3(b"promised output root");
    let result = RemoteActionResult {
        version: 1,
        action: action.clone(),
        output_root: Some(output_root.clone()),
        metadata: None,
    };
    let prediction = ActionPrediction {
        invocation: invocation.clone(),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: "{}".into(),
    };
    let capabilities = server
        .mock("GET", "/v1/capabilities")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "protocol":{"major":1},
                "features":{"action_promises":true}
            })
            .to_string(),
        )
        .create_async()
        .await;
    let upload = server
        .mock("PUT", action_path(&action).as_str())
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let action_blob_upload = server
        .mock("PUT", blob_path(&action).as_str())
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let output_blob_upload = server
        .mock("PUT", blob_path(&output_root).as_str())
        .with_status(201)
        .expect(1)
        .create_async()
        .await;
    let promise_path = format!(
        "/v1/action-promises/blake3/{}/{}",
        invocation.hash, invocation.size
    );
    let complete = server
        .mock("PUT", promise_path.as_str())
        .match_body(mockito::Matcher::Json(
            serde_json::to_value(ActionPromiseCompletion {
                claim: "fleet-lease".into(),
                prediction: prediction.clone(),
            })
            .unwrap(),
        ))
        .with_status(204)
        .expect(1)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().to_path_buf(),
        RemoteCacheMode::ReadWrite,
    );

    let action_source = directory.path().join("action-source");
    let output_source = directory.path().join("output-source");
    std::fs::write(&action_source, b"promised action").unwrap();
    std::fs::write(&output_source, b"promised output root").unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::StoreBlob {
                digest: action.clone(),
                source: action_source,
                link: false,
            })
            .await,
        AgentResponse::Stored { .. }
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::StoreBlob {
                digest: output_root,
                source: output_source,
                link: false,
            })
            .await,
        AgentResponse::Stored { .. }
    ));

    assert!(matches!(
        agent
            .respond(AgentRequest::StoreActionResult { result })
            .await,
        AgentResponse::ActionStored { .. }
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::CompleteActionPromise {
                claim: "fleet-lease".into(),
                prediction,
            })
            .await,
        AgentResponse::ActionPromiseCompleted
    ));
    capabilities.assert_async().await;
    action_blob_upload.assert_async().await;
    output_blob_upload.assert_async().await;
    upload.assert_async().await;
    complete.assert_async().await;
}

fn blob_path(digest: &CacheDigest) -> String {
    format!(
        "/v1/blobs/{}/{}/{}",
        digest.algorithm, digest.hash, digest.size
    )
}

fn action_path(digest: &CacheDigest) -> String {
    format!(
        "/v1/action-results/{}/{}/{}",
        digest.algorithm, digest.hash, digest.size
    )
}

fn action_manifest_path(digest: &CacheDigest) -> String {
    format!(
        "/v1/action-manifests/{}/{}/{}",
        digest.algorithm, digest.hash, digest.size
    )
}

#[tokio::test]
async fn bounds_cumulative_remote_downloads_for_a_session() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let first = CacheDigest::blake3(b"first");
    let second = CacheDigest::blake3(b"second");
    let first_download = server
        .mock("GET", blob_path(&first).as_str())
        .with_status(200)
        .with_body("first")
        .expect(1)
        .create_async()
        .await;
    let second_download = server
        .mock("GET", blob_path(&second).as_str())
        .with_status(200)
        .with_body("second")
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent_url_with_limit(
        server.url().parse().unwrap(),
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
        first.size,
    );

    assert!(matches!(
        agent
            .respond(AgentRequest::FindBlob {
                digest: first.clone()
            })
            .await,
        AgentResponse::Blob { path: Some(_) }
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::FindBlob { digest: second })
            .await,
        AgentResponse::Error { message } if message.contains("download budget")
    ));
    assert_eq!(
        agent.remote_download_bytes.load(Ordering::Relaxed),
        first.size
    );
    first_download.assert_async().await;
    second_download.assert_async().await;
}

#[tokio::test]
async fn a_recovered_budget_refusal_is_not_blamed_for_a_later_miss() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let blob = CacheDigest::blake3(b"refused once");
    let _gone = server
        .mock("GET", blob_path(&blob).as_str())
        .with_status(404)
        .create_async()
        .await;
    let agent = remote_agent_url_with_limit(
        server.url().parse().unwrap(),
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
        100,
    );
    // An earlier lookup was refused while another download held the budget.
    agent
        .budget_refused_blobs
        .lock()
        .unwrap()
        .insert(blob.clone());

    assert!(matches!(
        agent.respond(AgentRequest::FindBlob { digest: blob }).await,
        AgentResponse::Blob { path: None }
    ));
}

#[tokio::test]
async fn prefetch_leaves_part_of_the_download_budget_for_restores() {
    let directory = tempfile::tempdir().unwrap();
    let agent = remote_agent_url_with_limit(
        "http://127.0.0.1:1".parse().unwrap(),
        directory.path().join("reader"),
        RemoteCacheMode::ReadOnly,
        100,
    );

    let prefetched = agent.reserve_remote_download(50, true).unwrap();
    let refused = agent.reserve_remote_download(1, true).unwrap_err();
    assert!(
        refused.to_string().contains("prefetch download budget"),
        "{refused}"
    );
    assert_eq!(
        agent
            .reserve_remote_download_up_to(10, true)
            .unwrap()
            .bytes(),
        0
    );
    prefetched.commit(50);

    // What prefetch left is still there for the build's own restores.
    let restore = agent.reserve_remote_download(50, false).unwrap();
    let refused = agent.reserve_remote_download(1, false).unwrap_err();
    assert!(
        refused.to_string().contains("restore download budget"),
        "{refused}"
    );
    restore.commit(50);
}

#[tokio::test]
async fn merges_overlapping_runs_into_one_task_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "d".repeat(64);
    let agent = CacheAgent::new(&cache, "test-version");
    let first_run = agent.begin_task(&task).await.unwrap();
    let second_run = agent.begin_task(&task).await.unwrap();
    assert_ne!(first_run, second_run);
    let first_invocation = CacheDigest::blake3(b"overlap one");
    let second_invocation = CacheDigest::blake3(b"overlap two");
    for (run, invocation) in [
        (&first_run, &first_invocation),
        (&second_run, &second_invocation),
    ] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordActionPrediction {
                    task: run.clone(),
                    prediction: ActionPrediction {
                        invocation: invocation.clone(),
                        action: CacheDigest::blake3(invocation.hash.as_bytes()),
                        adapter: "rustc".into(),
                        payload: "{}".into(),
                    },
                })
                .await,
            AgentResponse::ActionPredictionRecorded
        ));
    }
    agent.commit_task(&first_run).await.unwrap();
    agent.commit_task(&second_run).await.unwrap();

    let next = CacheAgent::new(cache, "test-version");
    let run = next.begin_task(&task).await.unwrap();
    for invocation in [first_invocation, second_invocation] {
        assert!(matches!(
            next.respond(AgentRequest::FindActionPrediction {
                task: run.clone(),
                invocation,
            })
            .await,
            AgentResponse::ActionPrediction {
                prediction: Some(_)
            }
        ));
    }
}

#[tokio::test]
async fn full_task_manifest_rotates_stale_predictions_for_current_and_concurrent_runs() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "6".repeat(64);
    let prediction = |label: &[u8]| {
        let invocation = CacheDigest::blake3(label);
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let baseline: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS)
        .map(|index| prediction(&index.to_le_bytes()))
        .collect();
    let retained = baseline[0].clone();
    let seed = CacheAgent::new(&cache, "test-version");
    seed.persist_task_manifest(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: baseline.clone(),
    })
    .unwrap();

    // Both runs begin from the full baseline. Re-recording a prediction makes
    // it part of the working set, while each new prediction must displace
    // untouched history instead of being refused.
    let first = CacheAgent::new(&cache, "test-version");
    let second = CacheAgent::new(&cache, "test-version");
    let first_run = first.begin_task(&task).await.unwrap();
    let second_run = second.begin_task(&task).await.unwrap();
    let first_new = prediction(b"first new invocation");
    let second_new = prediction(b"second new invocation");
    for (agent, run, predictions) in [
        (
            &first,
            &first_run,
            vec![retained.clone(), first_new.clone()],
        ),
        (&second, &second_run, vec![second_new.clone()]),
    ] {
        for prediction in predictions {
            assert!(matches!(
                agent
                    .respond(AgentRequest::RecordActionPrediction {
                        task: run.clone(),
                        prediction,
                    })
                    .await,
                AgentResponse::ActionPredictionRecorded
            ));
        }
    }
    first.commit_task(&first_run).await.unwrap();
    second.commit_task(&second_run).await.unwrap();

    let manifest = second.load_task_manifest(&task).unwrap().unwrap();
    assert_eq!(manifest.predictions.len(), MAX_TASK_ACTION_PREDICTIONS);
    for expected in [&retained, &first_new, &second_new] {
        assert!(manifest.predictions.contains(expected));
    }
    assert_eq!(
        baseline
            .iter()
            .filter(|prediction| !manifest.predictions.contains(prediction))
            .count(),
        2
    );
}

#[test]
fn a_conflict_merge_prunes_independently_rotated_full_manifests() {
    let task = "9".repeat(64);
    let prediction = |label: &[u8]| {
        let invocation = CacheDigest::blake3(label);
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let baseline: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS)
        .map(|index| prediction(&index.to_le_bytes()))
        .collect();
    let local_new = prediction(b"local replacement");
    let remote_new = prediction(b"remote replacement");
    let mut local_changed = baseline[2].clone();
    local_changed.action = CacheDigest::blake3(b"newer local action");
    let mut local_predictions: Vec<_> = baseline[1..]
        .iter()
        .cloned()
        .chain(std::iter::once(local_new.clone()))
        .collect();
    *local_predictions
        .iter_mut()
        .find(|prediction| prediction.invocation == local_changed.invocation)
        .unwrap() = local_changed.clone();
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: local_predictions,
    };
    let remote = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: baseline[..baseline.len() - 1]
            .iter()
            .cloned()
            .chain(std::iter::once(remote_new.clone()))
            .collect(),
    };
    // The current run requires `local_new`; `local_changed` was committed by a
    // concurrent local writer after this run loaded its baseline. Both must
    // outrank the stale remote value during an ETag retry.
    let required = BTreeSet::from([
        local_new.invocation.clone(),
        local_changed.invocation.clone(),
    ]);

    let merged = merge_task_manifests(&task, remote, local, &required, &BTreeSet::new()).unwrap();

    assert_eq!(merged.predictions.len(), MAX_TASK_ACTION_PREDICTIONS);
    assert!(merged.predictions.contains(&local_new));
    assert!(merged.predictions.contains(&remote_new));
    assert!(merged.predictions.contains(&local_changed));
    assert!(!merged.predictions.contains(&baseline[2]));
}

#[test]
fn a_remote_fallback_never_overwrites_a_newer_remote_prediction() {
    let task = "9".repeat(64);
    let previous = seeded_predictions(&["same invocation"]).remove(0);
    let newer = ActionPrediction {
        action: CacheDigest::blake3(b"newer remote action"),
        ..previous.clone()
    };
    let invocation = previous.invocation.clone();
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![previous],
    };
    let remote = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![newer.clone()],
    };

    let merged = merge_task_manifests(
        &task,
        remote,
        local,
        &BTreeSet::new(),
        &BTreeSet::from([invocation]),
    )
    .unwrap();

    assert_eq!(merged.predictions, vec![newer]);
}

#[test]
fn an_unchanged_hit_does_not_overwrite_a_newer_remote_prediction() {
    let task = "9".repeat(64);
    let previous = seeded_predictions(&["same invocation"]).remove(0);
    let newer = ActionPrediction {
        action: CacheDigest::blake3(b"newer remote action"),
        ..previous.clone()
    };
    let invocation = previous.invocation.clone();
    let state = TaskActionState {
        pending_predictions: BTreeMap::from([(invocation.clone(), previous.clone())]),
        ..TaskActionState::default()
    };
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![previous.clone()],
    };
    let published = BTreeMap::from([(invocation.clone(), &previous)]);
    let (required, fallbacks) = remote_publication_precedence(
        &state,
        std::slice::from_ref(&previous),
        &BTreeMap::new(),
        &BTreeSet::new(),
        &published,
        &BTreeSet::new(),
    );

    let merged = merge_task_manifests(
        &task,
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![newer.clone()],
        },
        local,
        &required,
        &fallbacks,
    )
    .unwrap();

    assert!(required.is_empty());
    assert_eq!(fallbacks, BTreeSet::from([invocation]));
    assert_eq!(merged.predictions, vec![newer]);
}

#[test]
fn an_unknown_concurrent_hit_does_not_overwrite_a_remote_prediction() {
    let task = "9".repeat(64);
    let hit = seeded_predictions(&["same invocation"]).remove(0);
    let concurrent = ActionPrediction {
        action: CacheDigest::blake3(b"concurrent local action"),
        ..hit.clone()
    };
    let remote = ActionPrediction {
        action: CacheDigest::blake3(b"current remote action"),
        ..hit.clone()
    };
    let invocation = hit.invocation.clone();
    let state = TaskActionState {
        pending_predictions: BTreeMap::from([(invocation.clone(), hit.clone())]),
        remote_predictions: None,
        ..TaskActionState::default()
    };
    let concurrent_updates = BTreeMap::from([(invocation.clone(), concurrent.clone())]);
    let published = BTreeMap::from([(invocation.clone(), &concurrent)]);
    let (required, fallbacks) = remote_publication_precedence(
        &state,
        std::slice::from_ref(&hit),
        &concurrent_updates,
        &BTreeSet::new(),
        &published,
        &BTreeSet::new(),
    );

    let merged = merge_task_manifests(
        &task,
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![remote.clone()],
        },
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![concurrent],
        },
        &required,
        &fallbacks,
    )
    .unwrap();

    assert!(required.is_empty());
    assert_eq!(fallbacks, BTreeSet::from([invocation]));
    assert_eq!(merged.predictions, vec![remote]);
}

#[test]
fn a_proven_unknown_concurrent_update_overwrites_a_remote_prediction() {
    let task = "9".repeat(64);
    let hit = seeded_predictions(&["same invocation"]).remove(0);
    let concurrent = ActionPrediction {
        action: CacheDigest::blake3(b"concurrent uploaded action"),
        ..hit.clone()
    };
    let remote = ActionPrediction {
        action: CacheDigest::blake3(b"stale remote action"),
        ..hit.clone()
    };
    let invocation = hit.invocation.clone();
    let state = TaskActionState {
        pending_predictions: BTreeMap::from([(invocation.clone(), hit.clone())]),
        remote_predictions: None,
        ..TaskActionState::default()
    };
    let concurrent_updates = BTreeMap::from([(invocation.clone(), concurrent.clone())]);
    let proven_uploads = BTreeSet::from([concurrent.action.clone()]);
    let published = BTreeMap::from([(invocation.clone(), &concurrent)]);
    let (required, fallbacks) = remote_publication_precedence(
        &state,
        std::slice::from_ref(&hit),
        &concurrent_updates,
        &proven_uploads,
        &published,
        &BTreeSet::new(),
    );

    let merged = merge_task_manifests(
        &task,
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![remote],
        },
        TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: vec![concurrent.clone()],
        },
        &required,
        &fallbacks,
    )
    .unwrap();

    assert_eq!(required, BTreeSet::from([invocation.clone()]));
    assert_eq!(fallbacks, BTreeSet::from([invocation]));
    assert_eq!(merged.predictions, vec![concurrent]);
}

#[test]
fn a_missing_remote_fallback_is_protected_during_conflict_pruning() {
    let task = "9".repeat(64);
    let labels: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS)
        .map(|index| index.to_string())
        .collect();
    let names: Vec<_> = labels.iter().map(String::as_str).collect();
    let remote_predictions = seeded_predictions(&names);
    let fallback = seeded_predictions(&["known remote fallback"]).remove(0);
    let invocation = fallback.invocation.clone();
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![fallback.clone()],
    };
    let remote = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: remote_predictions,
    };
    let state = TaskActionState {
        remote_predictions: None,
        remote_manifest: Some(remote.clone()),
        ..TaskActionState::default()
    };
    let published = BTreeMap::from([(invocation.clone(), &fallback)]);
    let (required, fallbacks) = remote_publication_precedence(
        &state,
        &[],
        &BTreeMap::new(),
        &BTreeSet::new(),
        &published,
        &BTreeSet::new(),
    );

    let merged = merge_task_manifests(&task, remote, local, &required, &fallbacks).unwrap();

    assert!(required.is_empty());
    assert_eq!(fallbacks, BTreeSet::from([invocation]));
    assert_eq!(merged.predictions.len(), MAX_TASK_ACTION_PREDICTIONS);
    assert_eq!(merged.predictions.last(), Some(&fallback));
}

#[test]
fn local_pruning_keeps_the_newest_concurrent_prediction() {
    let prediction = |index: usize| {
        let invocation = CacheDigest::blake3(&index.to_le_bytes());
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let predictions: Vec<_> = (0..MAX_TASK_ACTION_PREDICTIONS).map(prediction).collect();
    let concurrent = predictions.first().unwrap().clone();
    let concurrent_updates = BTreeMap::from([(concurrent.invocation.clone(), concurrent.clone())]);
    // Leave two existing predictions untouched and introduce one new one. The
    // update therefore needs to retire one leftover entry, but not the newest
    // prediction another process committed after this run began.
    let mut updates: BTreeMap<_, _> = predictions[1..]
        .iter()
        .take(MAX_TASK_ACTION_PREDICTIONS - 2)
        .map(|prediction| (prediction.invocation.clone(), prediction.clone()))
        .collect();
    let added = prediction(MAX_TASK_ACTION_PREDICTIONS);
    updates.insert(added.invocation.clone(), added);
    let required = required_local_predictions(&predictions, &updates, &concurrent_updates);

    let manifest = update_task_predictions(predictions, &updates, &required).unwrap();

    assert_eq!(manifest.len(), MAX_TASK_ACTION_PREDICTIONS);
    assert!(manifest.contains(&concurrent));
}

#[test]
fn task_predictions_are_pruned_to_fit_the_serialized_byte_budget() {
    let prediction = |index: usize| {
        let invocation = CacheDigest::blake3(&index.to_le_bytes());
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: format!("\"{}\"", "x".repeat(4096)),
        }
    };
    // Well under the entry limit, but about 20 MiB serialized.
    let predictions: Vec<_> = (0..5000).map(prediction).collect();
    let newest = predictions.last().unwrap().invocation.clone();
    let protected = BTreeSet::from([newest.clone()]);

    let kept = merge_task_action_predictions(predictions, Vec::new(), &protected).unwrap();

    assert!(kept.len() < 5000);
    assert_eq!(kept.last().unwrap().invocation, newest);
    let manifest = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: "a".repeat(64),
        predictions: kept,
    };
    assert!(manifest.validate());
    assert!(canonical_json(&manifest).unwrap().len() <= crate::MAX_REMOTE_JSON_BYTES as usize);
}

#[test]
fn task_predictions_protected_beyond_the_byte_budget_are_refused() {
    let predictions: Vec<_> = (0..5000usize)
        .map(|index| {
            let invocation = CacheDigest::blake3(&index.to_le_bytes());
            ActionPrediction {
                action: CacheDigest::blake3(invocation.hash.as_bytes()),
                invocation,
                adapter: "rustc".into(),
                payload: format!("\"{}\"", "x".repeat(4096)),
            }
        })
        .collect();
    let protected = predictions
        .iter()
        .map(|prediction| prediction.invocation.clone())
        .collect();

    assert!(merge_task_action_predictions(predictions, Vec::new(), &protected).is_err());
}

#[test]
fn task_prediction_merge_keeps_the_last_value_and_position_for_duplicate_updates() {
    let mut first = seeded_predictions(&["first update"]).remove(0);
    let untouched = seeded_predictions(&["untouched baseline"]).remove(0);
    let middle = seeded_predictions(&["middle update"]).remove(0);
    let mut last = first.clone();
    first.action = CacheDigest::blake3(b"first value");
    last.action = CacheDigest::blake3(b"last value");

    let merged = merge_task_action_predictions(
        vec![first.clone(), untouched.clone()],
        vec![first, middle.clone(), last.clone()],
        &BTreeSet::new(),
    )
    .unwrap();

    assert_eq!(merged, vec![untouched, middle, last]);
}

#[test]
fn remote_manifest_merge_prunes_to_the_prediction_limit() {
    let task = "7".repeat(64);
    let prediction = |index: usize| {
        let digest = CacheDigest::blake3(&index.to_le_bytes());
        ActionPrediction {
            invocation: digest.clone(),
            action: digest,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: (0..MAX_TASK_ACTION_PREDICTIONS).map(prediction).collect(),
    };
    let oldest_local = local.predictions[0].clone();
    let active_local = local.predictions.last().unwrap().clone();
    let required = BTreeSet::from([active_local.invocation.clone()]);
    let remote_only = prediction(MAX_TASK_ACTION_PREDICTIONS);
    let remote = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![remote_only.clone()],
    };

    let manifest = merge_task_manifests(&task, remote, local, &required, &BTreeSet::new()).unwrap();

    assert_eq!(manifest.predictions.len(), MAX_TASK_ACTION_PREDICTIONS);
    assert!(manifest.predictions.contains(&remote_only));
    assert!(manifest.predictions.contains(&active_local));
    assert!(!manifest.predictions.contains(&oldest_local));
    assert_eq!(manifest.predictions.last(), Some(&active_local));
}

#[test]
fn remote_manifest_merge_preserves_durable_lru_order() {
    let task = "7".repeat(64);
    let prediction = |label: &[u8]| {
        let invocation = CacheDigest::blake3(label);
        ActionPrediction {
            action: CacheDigest::blake3(invocation.hash.as_bytes()),
            invocation,
            adapter: "rustc".into(),
            payload: "{}".into(),
        }
    };
    let remote_only = prediction(b"remote only");
    let stale_overlap = prediction(b"overlap");
    let mut local_overlap = stale_overlap.clone();
    local_overlap.action = CacheDigest::blake3(b"local action");
    let local_recent = prediction(b"local recent");
    let remote = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![stale_overlap, remote_only.clone()],
    };
    let local = TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![local_overlap.clone(), local_recent.clone()],
    };

    let required = local
        .predictions
        .iter()
        .map(|prediction| prediction.invocation.clone())
        .collect();
    let manifest = merge_task_manifests(&task, remote, local, &required, &BTreeSet::new()).unwrap();

    assert_eq!(
        manifest.predictions,
        vec![remote_only, local_overlap, local_recent]
    );
}

#[test]
fn task_manifest_lock_is_shared_across_agents() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let first = CacheAgent::new(&cache, "test-version");
    let second = CacheAgent::new(&cache, "test-version");
    let task = "8".repeat(64);

    let first_lock = first.lock_task_manifest(&task).unwrap();
    let mut contender = fslock::LockFile::open(&second.task_manifest_lock_path(&task)).unwrap();
    assert!(!contender.try_lock().unwrap());
    drop(first_lock);
    assert!(contender.try_lock().unwrap());
}

#[tokio::test]
async fn memoizes_client_observed_executable_identities() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let executable = directory.path().join("rustc");
    let environment = BTreeMap::from([("RUSTUP_TOOLCHAIN".into(), Some("stable".into()))]);

    let response = agent
        .respond(AgentRequest::FindExecutableIdentity {
            executable: executable.clone(),
            environment: environment.clone(),
        })
        .await;
    assert!(matches!(
        response,
        AgentResponse::ExecutableIdentity { stdout: None }
    ));

    let response = agent
        .respond(AgentRequest::StoreExecutableIdentity {
            executable: executable.clone(),
            environment: environment.clone(),
            stdout: b"rustc identity".to_vec(),
            pins: Vec::new(),
        })
        .await;
    assert!(matches!(
        response,
        AgentResponse::ExecutableIdentity {
            stdout: Some(stdout)
        } if stdout == b"rustc identity"
    ));

    let response = agent
        .respond(AgentRequest::FindExecutableIdentity {
            executable,
            environment,
        })
        .await;
    assert!(matches!(
        response,
        AgentResponse::ExecutableIdentity {
            stdout: Some(stdout)
        } if stdout == b"rustc identity"
    ));
}

/// A linker driver's identity depends on the SDK and toolchain environment it
/// builds against, and on the working directory when its search path reaches
/// into it, so those names key an identity too. Everything else stays
/// refused: a name that does not select what the probe reports would let one
/// key stand for two answers.
#[tokio::test]
async fn identity_keys_admit_only_names_that_select_the_answer() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let executable = directory.path().join("cc");

    for name in [
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LIBRARY_PATH",
        "MBX_DRIVER_PREFIXES",
        "MBX_FUSE_LD",
        "MBX_HOST_CPU",
        "MBX_RUSTC_HOST_LINK",
        "MBX_WORKING_DIRECTORY",
        "PATH",
        "SDKROOT",
        "MACOSX_DEPLOYMENT_TARGET",
        "LIB",
        "UCRTVersion",
        "UniversalCRTSdkDir",
        "VCToolsInstallDir",
        "VCToolsVersion",
        "WindowsSdkDir",
        "WindowsSDKVersion",
    ] {
        let response = agent
            .respond(AgentRequest::StoreExecutableIdentity {
                executable: executable.clone(),
                environment: BTreeMap::from([(name.into(), Some("value".into()))]),
                stdout: b"cc identity".to_vec(),
                pins: Vec::new(),
            })
            .await;
        assert!(
            matches!(response, AgentResponse::ExecutableIdentity { .. }),
            "{name} should key an identity"
        );
    }

    let response = agent
        .respond(AgentRequest::StoreExecutableIdentity {
            executable,
            environment: BTreeMap::from([("HOME".into(), Some("/home/user".into()))]),
            stdout: b"cc identity".to_vec(),
            pins: Vec::new(),
        })
        .await;
    assert!(matches!(response, AgentResponse::Error { .. }));
}

#[tokio::test]
async fn a_pinned_executable_identity_outlives_the_session() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let executable = directory.path().join("rustc");
    std::fs::write(&executable, "compiler bytes").unwrap();
    let environment = BTreeMap::from([("RUSTUP_TOOLCHAIN".into(), Some("stable".into()))]);

    let first = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        first
            .respond(AgentRequest::StoreExecutableIdentity {
                executable: executable.clone(),
                environment: environment.clone(),
                stdout: b"rustc identity".to_vec(),
                pins: vec![PinnedFile::describe(&executable).unwrap()],
            })
            .await,
        AgentResponse::ExecutableIdentity { .. }
    ));

    // A later session finds it without probing.
    let second = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        second
            .respond(AgentRequest::FindExecutableIdentity {
                executable: executable.clone(),
                environment: environment.clone(),
            })
            .await,
        AgentResponse::ExecutableIdentity { stdout: Some(stdout) } if stdout == b"rustc identity"
    ));

    // Keyed on the environment as well as the path.
    assert!(matches!(
        second
            .respond(AgentRequest::FindExecutableIdentity {
                executable: executable.clone(),
                environment: BTreeMap::from([("RUSTUP_TOOLCHAIN".into(), Some("beta".into()))]),
            })
            .await,
        AgentResponse::ExecutableIdentity { stdout: None }
    ));

    // A rewritten executable is a different compiler until it is probed again.
    std::fs::write(&executable, "different compiler bytes").unwrap();
    let third = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        third
            .respond(AgentRequest::FindExecutableIdentity {
                executable,
                environment,
            })
            .await,
        AgentResponse::ExecutableIdentity { stdout: None }
    ));
}

/// A pin notices a replacement of the same length with its timestamp put
/// back, and a permission change, neither of which moves length or mtime.
#[test]
#[cfg(unix)]
fn a_pin_notices_what_length_and_mtime_cannot() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("rustc");
    std::fs::write(&executable, "compiler bytes").unwrap();
    let pin = PinnedFile::describe(&executable).unwrap();
    assert!(pin.holds());

    // Replaced by a file of the same length, dated as the original was.
    let modified = std::fs::metadata(&executable).unwrap().modified().unwrap();
    let replacement = directory.path().join("rustc.new");
    std::fs::write(&replacement, "compiler BYTES").unwrap();
    std::fs::rename(&replacement, &executable).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&executable)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let now = std::fs::metadata(&executable).unwrap();
    assert_eq!(now.len(), 14);
    assert_eq!(now.modified().unwrap(), modified);
    assert!(!pin.holds(), "a replaced file must not hold");

    // Made executable in place.
    let pin = PinnedFile::describe(&executable).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!pin.holds(), "a permission change must not hold");
}

#[tokio::test]
async fn an_identity_whose_pin_moved_during_the_probe_is_not_kept() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let executable = directory.path().join("rustc");
    std::fs::write(&executable, "compiler bytes").unwrap();
    // Described, then replaced before the identity reaches the agent.
    let pin = PinnedFile::describe(&executable).unwrap();
    std::fs::write(&executable, "replacement compiler bytes").unwrap();

    let first = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        first
            .respond(AgentRequest::StoreExecutableIdentity {
                executable: executable.clone(),
                environment: BTreeMap::new(),
                stdout: b"rustc identity".to_vec(),
                pins: vec![pin],
            })
            .await,
        AgentResponse::ExecutableIdentity { .. }
    ));

    let second = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        second
            .respond(AgentRequest::FindExecutableIdentity {
                executable,
                environment: BTreeMap::new(),
            })
            .await,
        AgentResponse::ExecutableIdentity { stdout: None }
    ));
}

#[tokio::test]
async fn an_unpinned_executable_identity_lasts_one_session() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let executable = directory.path().join("cc");
    std::fs::write(&executable, "driver bytes").unwrap();

    let first = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        first
            .respond(AgentRequest::StoreExecutableIdentity {
                executable: executable.clone(),
                environment: BTreeMap::new(),
                stdout: b"cc identity".to_vec(),
                pins: Vec::new(),
            })
            .await,
        AgentResponse::ExecutableIdentity { .. }
    ));

    let second = CacheAgent::new(&cache, "test-version");
    assert!(matches!(
        second
            .respond(AgentRequest::FindExecutableIdentity {
                executable,
                environment: BTreeMap::new(),
            })
            .await,
        AgentResponse::ExecutableIdentity { stdout: None }
    ));
}

#[test]
fn bounds_executable_identity_entry_count() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    for index in 0..MAX_EXECUTABLE_IDENTITIES {
        agent
            .store_executable_identity(
                directory.path().join(format!("rustc-{index}")),
                BTreeMap::new(),
                vec![b'x'],
                Vec::new(),
            )
            .unwrap();
    }

    assert!(
        agent
            .store_executable_identity(
                directory.path().join("one-too-many"),
                BTreeMap::new(),
                vec![b'x'],
                Vec::new(),
            )
            .is_err()
    );
}

#[test]
fn bounds_executable_identity_retained_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    for index in 0..MAX_EXECUTABLE_IDENTITY_BYTES / MAX_EXECUTABLE_IDENTITY_SIZE {
        agent
            .store_executable_identity(
                directory.path().join(format!("rustc-{index}")),
                BTreeMap::new(),
                vec![b'x'; MAX_EXECUTABLE_IDENTITY_SIZE],
                Vec::new(),
            )
            .unwrap();
    }

    assert!(
        agent
            .store_executable_identity(
                directory.path().join("one-byte-too-many"),
                BTreeMap::new(),
                vec![b'x'],
                Vec::new(),
            )
            .is_err()
    );
}

#[tokio::test]
async fn version_skew_is_a_handshake_miss() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "agent-version");
    let (mut client, server) = tokio::io::duplex(1024);
    let task = tokio::spawn(async move { agent.handle_connection(server).await });
    let request = AgentRequest::Hello {
        protocol: AGENT_PROTOCOL_VERSION,
        client_version: "other-version".into(),
    };
    let mut encoded = serde_json::to_vec(&request).unwrap();
    encoded.push(b'\n');
    client.write_all(&encoded).await.unwrap();
    let mut response = String::new();
    BufReader::new(&mut client)
        .read_line(&mut response)
        .await
        .unwrap();

    assert!(matches!(
        serde_json::from_str(&response).unwrap(),
        AgentResponse::Error { .. }
    ));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn reports_the_action_digests_a_task_manifest_recorded() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let task = "b".repeat(64);
    let action = CacheDigest::blake3(b"recorded action");

    let agent = CacheAgent::new(&cache, "test-version");
    let run = agent.begin_task(&task).await.unwrap();
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: ActionPrediction {
                    invocation: CacheDigest::blake3(b"an invocation"),
                    action: action.clone(),
                    adapter: "rustc".into(),
                    payload: "{}".into(),
                },
            })
            .await,
        AgentResponse::ActionPredictionRecorded
    ));
    agent.commit_task(&run).await.unwrap();

    assert_eq!(task_manifest_actions(&cache, &task).unwrap(), vec![action]);
}

#[test]
fn reports_no_actions_for_a_task_without_a_usable_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path();
    let task = "c".repeat(64);
    assert!(task_manifest_actions(cache, &task).unwrap().is_empty());

    // A manifest the current code can no longer parse is worth exactly as
    // much as a missing one, and neither is worth failing a sweep over.
    let path = task_manifest_dir(cache).join(format!("{task}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"not json").unwrap();
    assert!(task_manifest_actions(cache, &task).unwrap().is_empty());

    // A manifest naming a different task is somebody else's; claiming its
    // actions would root objects this task never used.
    fs::write(
        &path,
        serde_json::to_vec(&TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: "d".repeat(64),
            predictions: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    assert!(task_manifest_actions(cache, &task).unwrap().is_empty());

    assert!(task_manifest_actions(cache, "not-an-identity").is_err());
}

#[test]
fn recognizes_only_well_formed_task_identities() {
    assert!(is_task_identity(&"a".repeat(64)));
    assert!(is_task_identity(&"0123456789abcdef".repeat(4)));
    assert!(!is_task_identity(&"A".repeat(64)));
    assert!(!is_task_identity(&"g".repeat(64)));
    assert!(!is_task_identity(&"a".repeat(63)));
    assert!(!is_task_identity(""));
}

fn ledger_identity(path: &str, len: u64, nanos: u32) -> FileIdentity {
    // Rooted per platform so `is_absolute` holds on both, and timed in
    // multiples of 100ns so Windows file-time resolution keeps two distinct
    // nanos values distinct.
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    FileIdentity {
        path: PathBuf::from(format!("{root}{path}")),
        len,
        modified: SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, nanos * 100),
        changed: Some((1_700_000_000, nanos.into())),
        object: None,
    }
}

fn ledger_digest(len: u64) -> CacheDigest {
    CacheDigest {
        algorithm: "blake3".into(),
        hash: "b".repeat(64),
        size: len,
    }
}

#[tokio::test]
async fn file_digest_ledger_answers_only_matching_identities() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let file = ledger_identity("work/target/libserde.rlib", 7, 21);

    let response = agent
        .respond(AgentRequest::RecordFileDigests {
            scope: FileDigestScope::Content,
            entries: vec![RecordedFileDigest {
                file: file.clone(),
                digest: ledger_digest(7),
            }],
        })
        .await;
    assert!(matches!(response, AgentResponse::FileDigestsRecorded));

    // The exact identity answers; a touched or truncated file does not.
    let response = agent
        .respond(AgentRequest::FindFileDigests {
            scope: FileDigestScope::Content,
            files: vec![
                file.clone(),
                ledger_identity("work/target/libserde.rlib", 7, 22),
                ledger_identity("work/target/libserde.rlib", 8, 21),
                ledger_identity("work/target/absent.rlib", 7, 21),
            ],
        })
        .await;
    let AgentResponse::FileDigests { digests } = response else {
        panic!("expected file digests");
    };
    assert_eq!(
        digests,
        vec![Some(ledger_digest(7)), None, None, None],
        "only the recorded identity may answer"
    );
}

#[tokio::test]
async fn file_digest_ledger_rejects_replaced_file_objects() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let mut file = ledger_identity("work/target/libserde.rlib", 7, 21);
    file.object = Some(FileObjectIdentity {
        device_major: 1,
        device_minor: 2,
        mount_id: 3,
        inode: 4,
    });
    let response = agent
        .respond(AgentRequest::RecordFileDigests {
            scope: FileDigestScope::Content,
            entries: vec![RecordedFileDigest {
                file: file.clone(),
                digest: ledger_digest(7),
            }],
        })
        .await;
    assert!(matches!(response, AgentResponse::FileDigestsRecorded));

    // Same-tick replacements can keep every timestamp and the length.
    let mut replacements = Vec::new();
    for component in 0..4 {
        let mut replacement = file.clone();
        let object = replacement.object.as_mut().unwrap();
        match component {
            0 => object.inode += 1,
            1 => object.device_major += 1,
            2 => object.device_minor += 1,
            _ => object.mount_id += 1,
        }
        replacements.push(replacement);
    }
    replacements.push(file);
    let response = agent
        .respond(AgentRequest::FindFileDigests {
            scope: FileDigestScope::Content,
            files: replacements,
        })
        .await;
    let AgentResponse::FileDigests { digests } = response else {
        panic!("expected file digests");
    };
    assert_eq!(
        digests,
        vec![None, None, None, None, Some(ledger_digest(7))]
    );
}

#[tokio::test]
async fn file_digest_ledger_scopes_do_not_answer_for_each_other() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let file = ledger_identity("work/vendor/header.h", 7, 21);

    agent
        .respond(AgentRequest::RecordFileDigests {
            scope: FileDigestScope::Content,
            entries: vec![RecordedFileDigest {
                file: file.clone(),
                digest: ledger_digest(7),
            }],
        })
        .await;

    // A content digest never vouches for the cc input scan.
    let response = agent
        .respond(AgentRequest::FindFileDigests {
            scope: FileDigestScope::CcInput,
            files: vec![file.clone()],
        })
        .await;
    assert!(
        matches!(response, AgentResponse::FileDigests { digests } if digests == vec![None]),
        "scopes must not answer for each other"
    );

    let response = agent
        .respond(AgentRequest::FindFileDigests {
            scope: FileDigestScope::Content,
            files: vec![file],
        })
        .await;
    assert!(
        matches!(response, AgentResponse::FileDigests { digests } if digests == vec![Some(ledger_digest(7))])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_file_digest_misses_share_one_large_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large-input.rlib");
    let bytes = vec![b'x'; 256 * 1024];
    std::fs::write(&path, &bytes).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let metadata = std::fs::metadata(&path).unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &metadata)
        .unwrap()
        .unwrap();
    let expected = CacheDigest::blake3(&bytes);
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let barrier = Arc::new(tokio::sync::Barrier::new(65));
    let mut tasks = Vec::new();
    for _ in 0..64 {
        let agent = agent.clone();
        let identity = identity.clone();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            agent
                .resolve_file_digest(FileDigestScope::Content, identity)
                .await
        }));
    }
    barrier.wait().await;
    for task in tasks {
        assert_eq!(
            task.await.unwrap(),
            FileDigestResolution::Digest(expected.clone())
        );
    }
    assert_eq!(agent.file_digest_reads.load(Ordering::Relaxed), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn agent_does_not_answer_an_obsolete_file_identity() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.rlib");
    let replacement = directory.path().join("replacement.rlib");
    std::fs::write(&path, b"original....").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &std::fs::metadata(&path).unwrap())
        .unwrap()
        .unwrap();
    let stale = CacheDigest::blake3(b"original....");
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    agent
        .record_file_digests(
            FileDigestScope::Content,
            vec![RecordedFileDigest {
                file: identity.clone(),
                digest: stale,
            }],
        )
        .unwrap();

    std::fs::write(&replacement, b"replacement!").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&replacement, &path).unwrap();

    assert_eq!(
        agent
            .resolve_file_digest(FileDigestScope::Content, identity)
            .await,
        FileDigestResolution::Unresolved
    );
    assert_eq!(agent.file_digest_reads.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_timestamp_macro_resolutions_share_one_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timestamp-input.c");
    std::fs::write(&path, b"const char *built = __DATE__;\n").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let metadata = std::fs::metadata(&path).unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &metadata)
        .unwrap()
        .unwrap();
    let key = (FileDigestScope::CcInput, identity.clone());
    let flight = Arc::new(FileDigestFlight {
        lock: tokio::sync::Mutex::new(()),
        resolution: Mutex::new(None),
    });
    let owner = flight.lock.lock().await;
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    agent
        .file_digest_locks
        .lock()
        .unwrap()
        .insert(key, Arc::downgrade(&flight));

    let mut tasks = Vec::new();
    for _ in 0..64 {
        let agent = agent.clone();
        let identity = identity.clone();
        tasks.push(tokio::spawn(async move {
            agent
                .resolve_file_digest(FileDigestScope::CcInput, identity)
                .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&flight) != 65 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("waiters did not join the same digest flight");
    drop(owner);

    for task in tasks {
        assert_eq!(
            task.await.unwrap(),
            FileDigestResolution::EmbeddedTimestampMacro
        );
    }
    assert_eq!(agent.file_digest_reads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn abandoned_file_digest_owner_wakes_the_next_waiter() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.rlib");
    std::fs::write(&path, b"dependency bytes").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let metadata = std::fs::metadata(&path).unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &metadata)
        .unwrap()
        .unwrap();
    let key = (FileDigestScope::Content, identity.clone());
    let lock = Arc::new(FileDigestFlight {
        lock: tokio::sync::Mutex::new(()),
        resolution: Mutex::new(None),
    });

    let acquired = Arc::new(tokio::sync::Notify::new());
    let owner_lock = Arc::clone(&lock);
    let owner_acquired = Arc::clone(&acquired);
    let owner = tokio::spawn(async move {
        let _guard = owner_lock.lock.lock().await;
        owner_acquired.notify_one();
        std::future::pending::<()>().await;
    });
    acquired.notified().await;

    let agent = CacheAgent::new(directory.path().join("waiter-cache"), "test-version");
    agent
        .file_digest_locks
        .lock()
        .unwrap()
        .insert(key, Arc::downgrade(&lock));
    let waiter_agent = agent.clone();
    let waiter = tokio::spawn(async move {
        waiter_agent
            .resolve_file_digest(FileDigestScope::Content, identity)
            .await
    });
    tokio::task::yield_now().await;
    owner.abort();
    let resolution = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter stayed blocked after its owner was aborted")
        .unwrap();
    assert!(matches!(resolution, FileDigestResolution::Digest(_)));
}

#[tokio::test]
async fn file_digest_records_are_validated() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");

    let response = agent
        .respond(AgentRequest::RecordFileDigests {
            scope: FileDigestScope::Content,
            entries: vec![RecordedFileDigest {
                file: FileIdentity {
                    path: PathBuf::from("relative/libserde.rlib"),
                    ..ledger_identity("work/libserde.rlib", 7, 21)
                },
                digest: ledger_digest(7),
            }],
        })
        .await;
    assert!(matches!(response, AgentResponse::Error { .. }));

    let response = agent
        .respond(AgentRequest::RecordFileDigests {
            scope: FileDigestScope::Content,
            entries: vec![RecordedFileDigest {
                file: ledger_identity("work/libserde.rlib", 8, 21),
                digest: ledger_digest(7),
            }],
        })
        .await;
    assert!(
        matches!(response, AgentResponse::Error { .. }),
        "a length that disagrees with the digest must be refused"
    );
}

#[test]
fn file_digest_ledger_needs_saving_only_after_recording() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path(), "test-version");
    let scope = FileDigestScope::Content;
    let record = |len| RecordedFileDigest {
        file: ledger_identity("work/libdep.rlib", len, 21),
        digest: ledger_digest(len),
    };
    assert!(!agent.has_recorded_file_digests());
    assert_eq!(agent.seed_file_digests(vec![(scope, record(7))]), 1);
    agent.record_file_digests(scope, vec![]).unwrap();
    assert!(!agent.has_recorded_file_digests());

    agent
        .clone()
        .record_file_digests(scope, vec![record(8)])
        .unwrap();
    assert!(agent.has_recorded_file_digests());
    assert_eq!(agent.file_digests(), vec![(scope, record(8))]);
}

/// A seeded ledger answers like one this session filled, drops what it cannot
/// vouch for, and never overrides what this session recorded itself.
#[test]
fn seeded_file_digests_answer_lookups_and_yield_to_this_sessions_records() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let file = directory.path().join("libdep.rlib");
    std::fs::write(&file, b"rlib bytes").unwrap();
    let identity = FileIdentity::describe(&file, &std::fs::metadata(&file).unwrap()).unwrap();
    let digest = CacheDigest::blake3(b"rlib bytes");
    // A digest hashing could never produce, sized like the file so the ledger
    // accepts it: whichever entry answers is then unambiguous.
    let own = RecordedFileDigest {
        file: identity.clone(),
        digest: CacheDigest {
            algorithm: "blake3".into(),
            hash: "a".repeat(64),
            size: identity.len,
        },
    };
    let wrong_length = RecordedFileDigest {
        file: FileIdentity {
            len: identity.len + 1,
            ..identity.clone()
        },
        digest: digest.clone(),
    };
    let relative = RecordedFileDigest {
        file: FileIdentity {
            path: "relative/libdep.rlib".into(),
            ..identity.clone()
        },
        digest: digest.clone(),
    };

    // Recorded by a shim first: the seed must not replace it.
    agent
        .record_file_digests(FileDigestScope::Content, vec![own.clone()])
        .unwrap();
    let seeded = agent.seed_file_digests(vec![
        (
            FileDigestScope::Content,
            RecordedFileDigest {
                file: identity.clone(),
                digest: digest.clone(),
            },
        ),
        (
            FileDigestScope::CcInput,
            RecordedFileDigest {
                file: identity.clone(),
                digest: digest.clone(),
            },
        ),
        (FileDigestScope::Content, wrong_length),
        (FileDigestScope::Content, relative),
    ]);
    assert_eq!(seeded, 1, "only the cc entry was new and valid");
    assert!(agent.has_recorded_file_digests());

    let AgentResponse::FileDigests { digests } = agent
        .find_file_digests(FileDigestScope::Content, vec![identity.clone()])
        .unwrap()
    else {
        panic!("expected digests");
    };
    assert_eq!(digests, vec![Some(own.digest.clone())]);
    let AgentResponse::FileDigests { digests } = agent
        .find_file_digests(FileDigestScope::CcInput, vec![identity.clone()])
        .unwrap()
    else {
        panic!("expected digests");
    };
    assert_eq!(digests, vec![Some(digest.clone())]);

    let mut exported = agent.file_digests();
    exported.sort_by_key(|(scope, _)| *scope);
    assert_eq!(
        exported,
        vec![
            (FileDigestScope::Content, own),
            (
                FileDigestScope::CcInput,
                RecordedFileDigest {
                    file: identity,
                    digest
                }
            ),
        ]
    );
}

#[tokio::test]
async fn cold_cas_blob_reuses_seeded_ledger_across_sessions_and_ctime_changes() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let source = directory.path().join("artifact.bin");
    let bytes = b"cached compiled artifact bytes";
    std::fs::write(&source, bytes).unwrap();
    let digest = CacheDigest::blake3(bytes);

    let writer = CacheAgent::new(&cache, "test-version");
    let responses = writer
        .handle_requests([AgentRequest::StoreBlob {
            digest: digest.clone(),
            source,
            link: false,
        }])
        .await;
    assert!(matches!(
        responses.as_slice(),
        [AgentResponse::Stored { .. }]
    ));
    let saved_ledger = writer.file_digests();
    assert!(
        saved_ledger
            .iter()
            .any(|(scope, entry)| *scope == FileDigestScope::Content && entry.digest == digest),
        "storing a CAS blob should record its identity in the ledger"
    );

    // Simulate a hardlink/unlink cycle (which updates ctime without changing
    // mtime, size, or inode) before a new session looks up the blob.
    let cas_path = writer.cas.path_for(&digest).unwrap();
    let hardlink = directory.path().join("hardlink.bin");
    std::fs::hard_link(&cas_path, &hardlink).unwrap();
    std::fs::remove_file(&hardlink).unwrap();

    let reader = CacheAgent::new(&cache, "test-version");
    reader.seed_file_digests(saved_ledger);
    let path = reader
        .find_ledger_verified_cas_blob(&digest)
        .expect("seeded ledger should match CAS blob even after ctime changes");
    assert_eq!(path, cas_path);

    // Changing mtime invalidates the ledger shortcut so verify_cold_blob falls
    // back to full verification.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&cas_path)
        .unwrap();
    let _ = file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    if std::fs::metadata(&cas_path).unwrap().modified().unwrap()
        == std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    {
        assert!(
            reader.find_ledger_verified_cas_blob(&digest).is_none(),
            "mtime change must invalidate the CAS ledger shortcut"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_file_digest_seed_blocks_ledger_requests_until_complete() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let identity = FileIdentity::describe(&file, &file.metadata().unwrap()).unwrap();
    let digest = CacheDigest::blake3_file(&file).unwrap();
    let record = RecordedFileDigest {
        file: identity.clone(),
        digest: digest.clone(),
    };

    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let record_for_seed = record.clone();
    agent.start_file_digest_seed(move |agent| {
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
        agent.seed_file_digests(vec![(FileDigestScope::Content, record_for_seed)]);
    });
    entered_rx.recv().unwrap();

    // A non-ledger request completes immediately while seeding is blocked.
    let non_ledger = agent
        .handle_requests([AgentRequest::FindActionResult {
            action: CacheDigest::blake3(b"missing-action"),
        }])
        .await;
    assert!(matches!(
        non_ledger.as_slice(),
        [AgentResponse::ActionResult { result: None }]
    ));

    // A ledger request waits for the background seed and sees the seeded entry.
    let agent_for_lookup = agent.clone();
    let lookup = tokio::spawn(async move {
        agent_for_lookup
            .handle_requests([AgentRequest::FindFileDigests {
                scope: FileDigestScope::Content,
                files: vec![identity],
            }])
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !lookup.is_finished(),
        "ledger lookup must remain pending while the background seed is still blocked"
    );
    release_tx.send(()).unwrap();
    let responses = lookup.await.unwrap();
    assert!(matches!(
        responses.as_slice(),
        [AgentResponse::FileDigests { digests }] if digests == &[Some(digest)]
    ));
}

#[tokio::test]
async fn wrapper_timing_aggregates_without_changing_action_counters() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let mut timing = WrapperTiming::default();
    timing.phases_ns.insert("key".into(), 20);
    timing.phases_ns.insert("unattributed".into(), 5);
    for _ in 0..2 {
        let response = agent
            .respond(AgentRequest::RecordWrapperTiming {
                timing: timing.clone(),
            })
            .await;
        assert!(matches!(response, AgentResponse::WrapperTimingRecorded));
    }
    let stats = agent.stats();
    assert_eq!(stats.wrapper_phases_ns["key"], 40);
    assert_eq!(stats.wrapper_phases_ns["unattributed"], 10);
    assert_eq!(stats.lookups, 0);
    assert_eq!(stats.hits, 0);
    assert!(stats.compiler.is_empty());
    timing.spans.resize(513, WrapperSpan::default());
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordWrapperTiming { timing })
            .await,
        AgentResponse::Error { .. }
    ));
    assert_eq!(agent.stats(), stats);
}

#[tokio::test]
async fn debug_records_do_not_consume_warning_or_error_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for index in 0..MAX_DIAGNOSTICS + 1 {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordDebug {
                    target: "mbx::session".into(),
                    message: format!("routine bypass {index}"),
                })
                .await,
            AgentResponse::DebugRecorded
        ));
    }
    assert!(agent.diagnostics.lock().unwrap().is_empty());
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordWarning {
                message: "storage failure".into(),
            })
            .await,
        AgentResponse::WarningRecorded
    ));
    assert!(matches!(
        agent
            .respond(AgentRequest::RecordError {
                message: "fatal failure".into(),
            })
            .await,
        AgentResponse::ErrorRecorded
    ));
}

#[tokio::test]
async fn malformed_debug_records_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for (target, message) in [
        (String::new(), "message".into()),
        ("x".repeat(257), "message".into()),
        ("mbx\nforged".into(), "message".into()),
        ("mbx".into(), String::new()),
        ("mbx".into(), "x".repeat(MAX_DIAGNOSTIC_BYTES + 1)),
        ("mbx".into(), "line\nline".into()),
        ("mbx".into(), "nul\0byte".into()),
    ] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordDebug { target, message })
                .await,
            AgentResponse::Error { .. }
        ));
    }
}

#[tokio::test]
async fn unit_outcomes_do_not_merge_equal_crate_names() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    for (unit, outcome) in [
        ("serde:1111111111111111", "hit"),
        ("serde:2222222222222222", "miss"),
    ] {
        assert!(matches!(
            agent
                .respond(AgentRequest::RecordDebug {
                    target: "mbx::unit-outcome".into(),
                    message: serde_json::to_string(&(unit, outcome)).unwrap(),
                })
                .await,
            AgentResponse::DebugRecorded
        ));
    }
    assert_eq!(
        agent.stats().unit_outcomes["serde:1111111111111111"],
        ["hit".into()].into()
    );
    assert_eq!(
        agent.stats().unit_outcomes["serde:2222222222222222"],
        ["miss".into()].into()
    );
}

#[test]
#[ignore = "manual performance measurement; run in release mode"]
fn benchmark_manifest_merge() {
    for count in [1024_usize, 16384] {
        let task = "a".repeat(64);
        let template = TaskActionManifest {
            version: TASK_ACTION_MANIFEST_VERSION,
            task: task.clone(),
            predictions: (0..count)
                .map(|index| ActionPrediction {
                    invocation: CacheDigest::blake3(&index.to_le_bytes()),
                    action: CacheDigest::blake3(b"action"),
                    adapter: "rustc".into(),
                    payload: format!("\"{}\"", "x".repeat(4096)),
                })
                .collect(),
        };
        let mut samples = Vec::new();
        for _ in 0..9 {
            // Snapshot setup is outside the timed merge, as in the agent.
            let base = template.clone();
            let update = template.clone();
            let start = std::time::Instant::now();
            let merged =
                merge_task_manifests(&task, base, update, &BTreeSet::new(), &BTreeSet::new())
                    .unwrap();
            samples.push(start.elapsed().as_secs_f64() * 1e3);
            assert_eq!(merged, template);
            std::hint::black_box(merged);
        }
        samples.sort_by(f64::total_cmp);
        eprintln!(
            "{count} predictions, 4 KiB payload: median {:.3} ms, range {:.3}..{:.3} ms",
            samples[4], samples[0], samples[8]
        );
    }
}

#[tokio::test]
async fn a_racy_file_digest_is_returned_but_neither_recorded_nor_shared() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.rs");
    std::fs::write(&path, b"pub const VAL: &str = \"v1\";").unwrap();
    // A modification time ahead of the clock is racy however long the test
    // stalls.
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600)),
        )
        .unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &std::fs::metadata(&path).unwrap())
        .unwrap()
        .unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");

    let resolution = agent
        .resolve_file_digest(FileDigestScope::Content, identity)
        .await;

    assert!(matches!(resolution, FileDigestResolution::Digest(_)));
    assert!(agent.file_digests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn waiting_callers_read_a_racy_file_digest_independently() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("input.rs");
    std::fs::write(&path, b"pub const VAL: &str = \"v1\";").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(3600)),
        )
        .unwrap();
    let identity = FileIdentity::for_digest_cache(&path, &std::fs::metadata(&path).unwrap())
        .unwrap()
        .unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    // Keep the flight alive as a queued caller would, independently of scheduling.
    let flight = Arc::new(FileDigestFlight {
        lock: tokio::sync::Mutex::new(()),
        resolution: Mutex::new(None),
    });
    agent.file_digest_locks.lock().unwrap().insert(
        (FileDigestScope::Content, identity.clone()),
        Arc::downgrade(&flight),
    );
    let (first, second) = tokio::join!(
        agent.resolve_file_digest(FileDigestScope::Content, identity.clone()),
        agent.resolve_file_digest(FileDigestScope::Content, identity),
    );
    let expected = FileDigestResolution::Digest(CacheDigest::blake3_file(&path).unwrap());
    assert_eq!(first, expected);
    assert_eq!(second, expected);
    assert_eq!(agent.file_digest_reads.load(Ordering::Relaxed), 2);
    assert!(agent.file_digests.lock().unwrap().is_empty());
    assert!(flight.resolution.lock().unwrap().is_none());
}

/// How long draining uploads may take when the remote is down. Long enough for
/// the few connections that find the outage to time out, on a system that does
/// not refuse them at once; far short of every upload waiting its turn to fail.
const DRAIN_WITHOUT_THE_REMOTE: Duration = Duration::from_secs(20);

/// An agent whose cache server is not running.
fn refusing_remote_agent(cache_dir: PathBuf, mode: RemoteCacheMode) -> CacheAgent {
    remote_agent_url(crate::reachability::tests::refusing_url(), cache_dir, mode)
}

/// An agent whose S3 endpoint is not running.
fn refusing_s3_remote_agent(cache_dir: PathBuf, mode: RemoteCacheMode) -> CacheAgent {
    let client = RemoteCacheClient::new_s3(crate::S3RemoteCacheConfig {
        bucket: "cache-bucket".into(),
        prefix: String::new(),
        namespace: "test".into(),
        region: "us-east-1".into(),
        endpoint: Some(crate::reachability::tests::refusing_url()),
        force_path_style: None,
        conditional_writes: crate::S3ConditionalWrites::Auto,
        compression: crate::S3Compression::None,
        compression_level: crate::DEFAULT_S3_COMPRESSION_LEVEL,
        credentials: Some(crate::S3Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        download_timeout: Duration::from_secs(1),
        retries: 0,
    })
    .unwrap();
    CacheAgent::new_remote_with_download_limit(
        &cache_dir,
        "test-version",
        AgentRemoteCache {
            client,
            mode,
            staging_dir: cache_dir.join("remote"),
        },
        DEFAULT_MAX_REMOTE_DOWNLOAD_BYTES,
    )
    .with_remote_manifest_generation(1)
}

/// What a build asks of its remote: many lookups, then uploads of what it
/// compiled. Against a remote that is down, every one of them must come back
/// as a miss or an unpublished object, and only the first few may be tried.
async fn a_build_carries_on_without_an_unreachable_remote(agent: CacheAgent, directory: &Path) {
    const LOOKUPS: u64 = 40;
    for index in 0..LOOKUPS {
        let action = CacheDigest::blake3(format!("an action nobody can serve {index}").as_bytes());
        let response = agent
            .respond(AgentRequest::FindActionResult { action })
            .await;
        assert!(
            matches!(response, AgentResponse::ActionResult { result: None }),
            "an unreachable remote is a miss, not a failed build"
        );
    }
    let stats = agent.stats();
    // Each lookup here is one connection. Three are sent and fail, the third
    // showing the outage; everything after that is not sent.
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, LOOKUPS - 3);

    let bytes = b"compiled without the remote".to_vec();
    let digest = CacheDigest::blake3(&bytes);
    let source = directory.join("source");
    fs::write(&source, &bytes).unwrap();
    let result = RemoteActionResult {
        action: digest.clone(),
        metadata: None,
        output_root: None,
        version: 1,
    };
    agent
        .handle_requests([
            AgentRequest::StoreBlob {
                digest: digest.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult { result },
        ])
        .await;
    tokio::time::timeout(DRAIN_WITHOUT_THE_REMOTE, agent.wait_for_uploads())
        .await
        .expect("draining uploads waited on a remote that is down");

    // The build keeps what it compiled; only publishing was left out.
    assert!(agent.actions.find(&digest).unwrap().is_some());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert_eq!(stats.background_upload_failures, 2);
    // Neither upload was tried, so neither is a failed request.
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, LOOKUPS - 1);
}

/// The action a prefetch would restore from `descriptor` alone.
fn prefetched_action(descriptor: &CacheDigest) -> PrefetchedAction {
    PrefetchedAction {
        adapter: "rustc".into(),
        result: RemoteActionResult {
            action: descriptor.clone(),
            metadata: None,
            output_root: None,
            version: 1,
        },
    }
}

/// An outage that starts after a build resolved its predictions leaves every
/// prefetched action incomplete. The prefetch has to know which objects the
/// outage kept from it, or it reports each of those actions on top of the
/// one warning the outage already got.
#[tokio::test]
async fn a_prefetch_knows_what_an_unreachable_remote_kept_from_it() {
    let directory = tempfile::tempdir().unwrap();
    let agent = refusing_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadOnly);
    let remote = agent.remote.as_deref().unwrap();
    for index in 0..3 {
        let action =
            CacheDigest::blake3(format!("a lookup that finds the outage {index}").as_bytes());
        agent
            .respond(AgentRequest::FindActionResult { action })
            .await;
    }
    assert!(remote.is_unreachable());

    let digests: BTreeSet<_> = (0..5)
        .map(|index| CacheDigest::blake3(format!("an object nobody can serve {index}").as_bytes()))
        .collect();
    let mut lost = BTreeSet::new();
    let verified = agent
        .fetch_remote_blobs_noting_outage(
            remote,
            digests.iter().cloned().collect(),
            None,
            &mut lost,
        )
        .await;
    assert!(verified.is_empty());
    assert_eq!(lost, digests);

    let descriptor = digests.first().unwrap();
    let error = CacheAgent::validate_prefetched_action(
        &prefetched_action(descriptor),
        &verified,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap_err();
    let missing = error
        .downcast_ref::<prefetch::PrefetchObjectMissing>()
        .expect("an incomplete action names the object it lacks");
    assert_eq!(&missing.digest, descriptor);
    assert!(lost.contains(&missing.digest));
}

/// An outage can be found by the downloads of a prefetch rather than by a
/// lookup. Those print nothing for what the outage cost them, so each has to
/// be counted: the ones that were sent as failures, the rest as skipped.
#[tokio::test]
async fn an_outage_found_by_a_prefetch_is_counted() {
    let directory = tempfile::tempdir().unwrap();
    let agent = refusing_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadOnly);
    let remote = agent.remote.as_deref().unwrap();

    let digests: Vec<_> = (0..8)
        .map(|index| CacheDigest::blake3(format!("an object nobody can serve {index}").as_bytes()))
        .collect();
    let mut lost = BTreeSet::new();
    let verified = agent
        .fetch_remote_blobs_noting_outage(remote, digests, None, &mut lost)
        .await;
    assert!(verified.is_empty());
    assert!(remote.is_unreachable());

    let stats = agent.stats();
    assert!(
        stats.remote_failures >= 1,
        "the download that showed the outage was sent, and failed"
    );
    assert_eq!(
        stats.remote_failures + stats.remote_skipped,
        lost.len() as u64,
        "every download the outage silenced is counted once"
    );
}

/// Look up `count` actions nobody can serve, one connection each.
async fn look_up_unserved_actions(agent: &CacheAgent, count: u64) {
    for index in 0..count {
        let action = CacheDigest::blake3(format!("an action nobody can serve {index}").as_bytes());
        let response = agent
            .respond(AgentRequest::FindActionResult { action })
            .await;
        assert!(matches!(
            response,
            AgentResponse::ActionResult { result: None }
        ));
    }
}

/// Store three blobs at once, which queues them for one pack, and wait for
/// the queue to drain.
async fn store_three_blobs(agent: &CacheAgent, directory: &Path) {
    let mut requests = Vec::new();
    for index in 0..3 {
        let bytes = format!("compiled without the remote {index}").into_bytes();
        let source = directory.join(format!("source-{index}"));
        fs::write(&source, &bytes).unwrap();
        requests.push(AgentRequest::StoreBlob {
            digest: CacheDigest::blake3(&bytes),
            source,
            link: false,
        });
    }
    agent.handle_requests(requests).await;
    tokio::time::timeout(DRAIN_WITHOUT_THE_REMOTE, agent.wait_for_uploads())
        .await
        .expect("draining uploads waited on a remote that is down");
}

/// Several queued blobs go out as one request. When that request is the one
/// that shows the outage, it was sent and failed, and its members are then
/// not sent on their own. Counting only the members would report an outage
/// that no request found.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_pack_upload_that_finds_the_outage_is_a_failure() {
    let directory = tempfile::tempdir().unwrap();
    let (url, server) = crate::reachability::tests::answering_once(
        serde_json::json!({
            "protocol":{"major":1},
            "features":{"blob_pack_uploads":true},
            "limits":{"max_batch_items":100,"max_pack_bytes":1048576}
        })
        .to_string(),
    );
    let agent = remote_agent_url(
        url,
        directory.path().join("cache"),
        RemoteCacheMode::ReadWrite,
    );
    let remote = agent.remote.as_deref().unwrap();
    // The server says that it takes packs, and that is the last it says.
    assert!(remote.blob_pack_upload_limits().await.unwrap().is_some());
    server.await.unwrap();
    look_up_unserved_actions(&agent, 2).await;
    assert_eq!(agent.stats().remote_failures, 2);
    assert!(!remote.is_unreachable());

    store_three_blobs(&agent, directory.path()).await;

    assert!(remote.is_unreachable());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    // Each blob is not published once, however it came to be left out.
    assert_eq!(stats.background_upload_failures, 3);
    // Two lookups and the pack were sent; the three blobs were not.
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, 3);
}

/// Before packing, the queue asks what the server accepts. That request can
/// be the one that shows the outage too, and nothing else would count it.
#[tokio::test]
async fn asking_what_the_server_accepts_can_find_the_outage() {
    let directory = tempfile::tempdir().unwrap();
    let agent = refusing_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadWrite);
    let remote = agent.remote.as_deref().unwrap();
    look_up_unserved_actions(&agent, 2).await;
    assert_eq!(agent.stats().remote_failures, 2);
    assert!(!remote.is_unreachable());

    store_three_blobs(&agent, directory.path()).await;

    assert!(remote.is_unreachable());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert_eq!(stats.background_upload_failures, 3);
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, 3);
}

/// One queued blob is sent on its own, and before it is, the queue asks what
/// the server accepts so as to know whether to compress it. When that request
/// is the one that shows the outage it was sent and failed, and the blob it
/// was for is then not sent.
#[tokio::test]
async fn asking_before_one_upload_can_find_the_outage() {
    let directory = tempfile::tempdir().unwrap();
    let agent = refusing_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadWrite);
    let remote = agent.remote.as_deref().unwrap();
    look_up_unserved_actions(&agent, 2).await;
    assert_eq!(agent.stats().remote_failures, 2);
    assert!(!remote.is_unreachable());

    let bytes = b"compiled without the remote";
    let source = directory.path().join("source");
    fs::write(&source, bytes).unwrap();
    agent
        .handle_requests(vec![AgentRequest::StoreBlob {
            digest: CacheDigest::blake3(bytes),
            source,
            link: false,
        }])
        .await;
    tokio::time::timeout(DRAIN_WITHOUT_THE_REMOTE, agent.wait_for_uploads())
        .await
        .expect("draining uploads waited on a remote that is down");

    assert!(remote.is_unreachable());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert_eq!(stats.background_upload_failures, 1);
    // Two lookups and the question were sent; the blob was not.
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, 1);
}

/// An action result whose descriptor declares a schema is preceded by asking
/// whether the server accepts that schema. That request can be the one that
/// shows the outage as well, with the result then not sent.
#[tokio::test]
async fn asking_before_an_action_upload_can_find_the_outage() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let descriptor = br#"{"kind":"rustc","version":1}"#;
    let action = CacheDigest::blake3(descriptor);
    // The descriptor is already in the store, so that no blob upload goes
    // ahead of the result and asks first.
    let source = directory.path().join("descriptor");
    fs::write(&source, descriptor).unwrap();
    CacheAgent::new(cache.clone(), "test-version")
        .handle_requests(vec![AgentRequest::StoreBlob {
            digest: action.clone(),
            source,
            link: false,
        }])
        .await;

    let agent = refusing_remote_agent(cache, RemoteCacheMode::ReadWrite);
    let remote = agent.remote.as_deref().unwrap();
    look_up_unserved_actions(&agent, 2).await;
    assert_eq!(agent.stats().remote_failures, 2);
    assert!(!remote.is_unreachable());

    agent
        .handle_requests(vec![AgentRequest::StoreActionResult {
            result: RemoteActionResult {
                action,
                metadata: None,
                output_root: None,
                version: 1,
            },
        }])
        .await;
    tokio::time::timeout(DRAIN_WITHOUT_THE_REMOTE, agent.wait_for_uploads())
        .await
        .expect("draining uploads waited on a remote that is down");

    assert!(remote.is_unreachable());
    let stats = agent.stats();
    assert_eq!(stats.background_uploads, 0);
    assert_eq!(stats.background_upload_failures, 1);
    // Two lookups and the question were sent; the result was not.
    assert_eq!(stats.remote_failures, 3);
    assert_eq!(stats.remote_skipped, 1);
}

/// An object a reachable remote refuses to serve was neither lost to an outage
/// nor expired, so the action that needs it is still reported.
#[tokio::test]
async fn a_prefetch_still_reports_an_object_the_remote_refused() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let _anything = server
        .mock("GET", mockito::Matcher::Any)
        .with_status(400)
        .create_async()
        .await;
    let agent = remote_agent_url(
        server.url().parse().unwrap(),
        directory.path().join("cache"),
        RemoteCacheMode::ReadOnly,
    );
    let remote = agent.remote.as_deref().unwrap();

    let digest = CacheDigest::blake3(b"an object the remote will not serve");
    let mut lost = BTreeSet::new();
    let verified = agent
        .fetch_remote_blobs_noting_outage(remote, vec![digest.clone()], None, &mut lost)
        .await;
    assert!(verified.is_empty());
    assert!(lost.is_empty());
    assert!(!remote.is_unreachable());

    let error = CacheAgent::validate_prefetched_action(
        &prefetched_action(&digest),
        &verified,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap_err();
    let missing = error
        .downcast_ref::<prefetch::PrefetchObjectMissing>()
        .unwrap();
    assert!(!lost.contains(&missing.digest));
}

#[tokio::test]
async fn a_build_carries_on_without_an_unreachable_cache_server() {
    let directory = tempfile::tempdir().unwrap();
    let agent = refusing_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadWrite);
    a_build_carries_on_without_an_unreachable_remote(agent, directory.path()).await;
}

#[tokio::test]
async fn a_build_carries_on_without_an_unreachable_s3_endpoint() {
    let directory = tempfile::tempdir().unwrap();
    let agent =
        refusing_s3_remote_agent(directory.path().join("cache"), RemoteCacheMode::ReadWrite);
    a_build_carries_on_without_an_unreachable_remote(agent, directory.path()).await;
}

#[test]
fn a_prefetch_that_finishes_after_a_hit_does_not_make_the_next_one_remote() {
    let action = CacheDigest::blake3(b"action");

    let uses = super::stats::FirstUses::default();
    assert!(uses.hit(&action, true));
    uses.published(&action);
    assert!(!uses.hit(&action, false));

    let uses = super::stats::FirstUses::default();
    uses.produced(&action);
    uses.published(&action);
    assert!(!uses.hit(&action, false));
}

#[tokio::test]
async fn a_hit_waits_for_the_publication_of_its_result_to_be_marked() {
    let directory = tempfile::tempdir().unwrap();
    let agent = CacheAgent::new(directory.path().join("cache"), "test-version");
    let action = CacheDigest::blake3(b"action");
    agent.cas.store_bytes(&action, b"action").unwrap();

    let publication = agent.publication_lock(&action);
    let guard = publication.lock().await;
    agent
        .actions
        .store(&RemoteActionResult {
            action: action.clone(),
            metadata: None,
            output_root: None,
            version: 1,
        })
        .unwrap();
    let mut hit = std::pin::pin!(agent.respond(AgentRequest::RecordActionHit {
        action: action.clone(),
        restore: RestoreStats::default(),
        crate_name: None,
        metadata: None,
    }));
    assert!(futures_util::poll!(hit.as_mut()).is_pending());
    agent.first_uses.published(&action);
    drop(guard);

    assert!(matches!(hit.await, AgentResponse::ActionHitRecorded));
    assert_eq!(agent.stats().remote_hits.hits, 1);
}

/// A store short of its reserve refuses each object with the recognisable
/// message and warns once, naming the store and what is free; objects it can
/// still share are stored.
#[tokio::test]
async fn a_store_short_of_its_reserve_refuses_objects_and_warns_once() {
    let directory = tempfile::tempdir().unwrap();
    let cache = directory.path().join("cache");
    let agent = CacheAgent::new(cache.clone(), "test-version").with_space_reserve(
        crate::SpaceReserve::new(2 * 1024 * 1024 * 1024, |_| Some(512 * 1024 * 1024)),
    );
    for index in 0..3 {
        let bytes = format!("object {index}");
        let source = directory.path().join(format!("source-{index}"));
        fs::write(&source, &bytes).unwrap();
        let digest = CacheDigest::blake3(bytes.as_bytes());
        let response = agent
            .respond(AgentRequest::StoreBlob {
                digest: digest.clone(),
                source,
                link: false,
            })
            .await;
        match response {
            AgentResponse::Error { message } => {
                assert_eq!(message, crate::STORE_SPACE_REFUSED_MESSAGE);
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(agent.cas.find(&digest).unwrap().is_none());
    }
    assert_eq!(agent.stats().stores, 0);
    let diagnostics = agent.diagnostics.lock().unwrap().clone();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let (level, message) = diagnostics.into_iter().next().unwrap();
    assert_eq!(level, DiagnosticLevel::Warning);
    assert!(message.contains("0.5 GiB free"), "{message}");
    assert!(message.contains(&cache.display().to_string()), "{message}");
    assert!(message.contains("2.0 GiB reserve"), "{message}");
    assert!(message.contains("gc.store_reserve_size"), "{message}");
}

#[tokio::test]
async fn a_result_naming_an_expired_blob_is_counted_and_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"action with an expired output");
    let expired = CacheDigest::blake3(b"expired metadata");
    let stale = RemoteActionResult {
        action: action.clone(),
        metadata: Some(expired.clone()),
        output_root: None,
        version: 1,
    };
    let object = |kind: &str, digest: &CacheDigest| {
        format!(
            "/cache-bucket/test/v1/{kind}/{}/{}/{}",
            digest.algorithm, digest.hash, digest.size
        )
    };
    server
        .mock("GET", object("action-results", &action).as_str())
        .with_status(200)
        .with_header("etag", "\"stale\"")
        .with_body(serde_json::to_vec(&stale).unwrap())
        .create_async()
        .await;
    server
        .mock("GET", object("blobs", &expired).as_str())
        .with_status(404)
        .create_async()
        .await;
    server
        .mock("PUT", mockito::Matcher::Regex("/blobs/".into()))
        .with_status(200)
        .create_async()
        .await;
    let overwrite = server
        .mock("PUT", object("action-results", &action).as_str())
        .match_header("if-match", "\"stale\"")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = s3_remote_agent(
        &server,
        directory.path().join("cache"),
        RemoteCacheMode::ReadWrite,
    );

    agent
        .respond(AgentRequest::FindActionResult {
            action: action.clone(),
        })
        .await;
    let response = agent
        .respond(AgentRequest::FindBlobs {
            digests: vec![expired],
        })
        .await;
    assert!(
        matches!(&response, AgentResponse::Blobs { paths } if paths == &[None]),
        "{response:?}"
    );
    assert_eq!(agent.stats().remote_absent_blobs, 1);

    let mut rebuilt = stale;
    let descriptor = directory.path().join("descriptor");
    let metadata = directory.path().join("metadata");
    fs::write(&descriptor, b"action with an expired output").unwrap();
    fs::write(&metadata, b"rebuilt metadata").unwrap();
    rebuilt.metadata = Some(CacheDigest::blake3(b"rebuilt metadata"));
    for (digest, source) in [
        (action, descriptor),
        (rebuilt.metadata.clone().unwrap(), metadata),
    ] {
        agent
            .respond(AgentRequest::StoreBlob {
                digest,
                source,
                link: false,
            })
            .await;
    }
    let response = agent
        .respond(AgentRequest::StoreActionResult { result: rebuilt })
        .await;
    assert!(
        matches!(response, AgentResponse::ActionStored { .. }),
        "{response:?}"
    );
    agent.wait_for_uploads().await;

    overwrite.assert_async().await;
}

#[tokio::test]
async fn an_expired_blob_is_accounted_for_and_its_local_record_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let action = CacheDigest::blake3(b"action recorded here earlier");
    let expired = CacheDigest::blake3(b"metadata since evicted");
    let object = |kind: &str, digest: &CacheDigest| {
        format!(
            "/cache-bucket/test/v1/{kind}/{}/{}/{}",
            digest.algorithm, digest.hash, digest.size
        )
    };
    server
        .mock("GET", object("blobs", &expired).as_str())
        .with_status(404)
        .create_async()
        .await;
    server
        .mock("PUT", mockito::Matcher::Regex("/blobs/".into()))
        .with_status(200)
        .create_async()
        .await;
    server
        .mock("GET", object("action-results", &action).as_str())
        .with_status(200)
        .with_header("etag", "\"stale\"")
        .with_body(
            serde_json::to_vec(&RemoteActionResult {
                action: action.clone(),
                metadata: Some(expired.clone()),
                output_root: None,
                version: 1,
            })
            .unwrap(),
        )
        .create_async()
        .await;
    let overwrite = server
        .mock("PUT", object("action-results", &action).as_str())
        .match_header("if-match", "\"stale\"")
        .with_status(200)
        .expect(1)
        .create_async()
        .await;
    let agent = s3_remote_agent(
        &server,
        directory.path().join("cache"),
        RemoteCacheMode::ReadWrite,
    );
    // A local record whose metadata the local store no longer holds.
    agent
        .cas
        .store_bytes(&action, b"action recorded here earlier")
        .unwrap();
    let evicted = agent
        .cas
        .store_bytes(&expired, b"metadata since evicted")
        .unwrap();
    agent
        .actions
        .store(&RemoteActionResult {
            action: action.clone(),
            metadata: Some(expired.clone()),
            output_root: None,
            version: 1,
        })
        .unwrap();
    fs::remove_file(evicted).unwrap();

    let mut lost = BTreeSet::new();
    agent
        .fetch_remote_blobs_noting_outage(
            agent.remote.as_ref().unwrap(),
            vec![expired.clone()],
            None,
            &mut lost,
        )
        .await;
    assert!(lost.contains(&expired), "prefetch must not report it again");

    let metadata = directory.path().join("metadata");
    fs::write(&metadata, b"rebuilt metadata").unwrap();
    let rebuilt = RemoteActionResult {
        action,
        metadata: Some(CacheDigest::blake3(b"rebuilt metadata")),
        output_root: None,
        version: 1,
    };
    agent
        .respond(AgentRequest::StoreBlob {
            digest: rebuilt.metadata.clone().unwrap(),
            source: metadata,
            link: false,
        })
        .await;
    let response = agent
        .respond(AgentRequest::StoreActionResult { result: rebuilt })
        .await;
    assert!(
        matches!(response, AgentResponse::ActionStored { .. }),
        "{response:?}"
    );
    agent.wait_for_uploads().await;

    overwrite.assert_async().await;
}

/// Publish one build of `task` whose manifest another build writes while it
/// runs, after a lookup at its start found none. `theirs` is what that other
/// build published, and the returned mock is this build's write over it.
async fn publish_after_another_build(
    theirs: impl FnOnce(&ActionPrediction) -> ActionPrediction,
    writes: usize,
) {
    let directory = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new_async().await;
    let task = "6".repeat(64);
    let bytes = b"the compiled crate".to_vec();
    let action = CacheDigest::blake3(&bytes);
    let ours = ActionPrediction {
        invocation: CacheDigest::blake3(b"the crate"),
        action: action.clone(),
        adapter: "rustc".into(),
        payload: r#"{"compiler_duration_ns":20,"inputs":["main.rs"]}"#.into(),
    };
    for path in [blob_path(&action), action_path(&action)] {
        server
            .mock("PUT", path.as_str())
            .with_status(200)
            .create_async()
            .await;
    }
    let published = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![theirs(&ours)],
    })
    .unwrap();
    // What readers get: this build's prediction, over whatever was there.
    let expected = canonical_json(&TaskActionManifest {
        version: TASK_ACTION_MANIFEST_VERSION,
        task: task.clone(),
        predictions: vec![ours.clone()],
    })
    .unwrap();
    let (_, selector) = CacheAgent::task_manifest_selector(&task).unwrap();
    let missing = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let found = server
        .mock("GET", action_manifest_path(&selector).as_str())
        .with_status(200)
        .with_header("etag", "\"theirs\"")
        .with_body(published)
        .expect(1)
        .create_async()
        .await;
    let written = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-match", "\"theirs\"")
        .match_body(expected)
        .with_status(201)
        .expect(writes)
        .create_async()
        .await;
    let refused = server
        .mock("PUT", action_manifest_path(&selector).as_str())
        .match_header("if-none-match", "*")
        .with_status(412)
        .expect(0)
        .create_async()
        .await;
    let agent = remote_agent(
        &server,
        directory.path().join("cache"),
        RemoteCacheMode::ReadWrite,
    );
    let run = agent.begin_task(&task).await.unwrap();
    let source = directory.path().join("source");
    fs::write(&source, &bytes).unwrap();
    agent
        .handle_requests([
            AgentRequest::StoreBlob {
                digest: action.clone(),
                source,
                link: false,
            },
            AgentRequest::StoreActionResult {
                result: RemoteActionResult {
                    action,
                    metadata: None,
                    output_root: None,
                    version: 1,
                },
            },
            AgentRequest::RecordActionPrediction {
                task: run.clone(),
                prediction: ours,
            },
        ])
        .await;
    agent.commit_task(&run).await.unwrap();
    agent.wait_for_uploads().await;

    missing.assert_async().await;
    found.assert_async().await;
    written.assert_async().await;
    refused.assert_async().await;
}

#[tokio::test]
async fn a_build_with_nothing_to_add_leaves_another_builds_manifest_alone() {
    publish_after_another_build(
        |ours| ActionPrediction {
            payload: r#"{"compiler_duration_ns":10,"inputs":["main.rs"]}"#.into(),
            ..ours.clone()
        },
        0,
    )
    .await;
}

#[tokio::test]
async fn a_build_with_something_to_add_writes_over_the_newest_manifest() {
    publish_after_another_build(
        |ours| ActionPrediction {
            action: CacheDigest::blake3(b"another source"),
            ..ours.clone()
        },
        1,
    )
    .await;
}
