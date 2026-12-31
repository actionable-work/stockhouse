use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use stockhouse_auth::Clock;
use stockhouse_chunk::{ChunkId, MAX_RECIPE_SIZE, NarRecipe};
use stockhouse_credentials::StaticCredential;
use stockhouse_ingest::{RetryKind, UploadOutcome, Uploader};
use stockhouse_proto::{StorePath, UploadId};
use stockhouse_test_support::{
    Action, FakeServer, Request, Store, TOKEN, entry_file, job, server, temp_dir, wait_gone,
};
use stockhouse_upload::{ServerEndpoint, ServerUploader};
use stockhouse_upload_v3::ServerBackend;
use stockhouse_wire_v2::{DeclareBatch, IdBatch, ProtocolMode};
use stockhouse_wire_v3::{ChunkBody, ChunkQuery, CompleteRequest, SmallBatch};

const MIB: usize = 1024 * 1024;

fn field(nar: &mut Vec<u8>, bytes: &[u8]) {
    nar.extend((bytes.len() as u64).to_le_bytes());
    nar.extend(bytes);
    nar.resize(nar.len().next_multiple_of(8), 0);
}

fn words(nar: &mut Vec<u8>, tokens: &[&[u8]]) {
    for bytes in tokens {
        field(nar, bytes);
    }
}

fn regular(nar: &mut Vec<u8>, bytes: &[u8]) {
    words(nar, &[b"(", b"type", b"regular", b"contents", bytes, b")"]);
}

fn archive(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    field(&mut nar, b"nix-archive-1");
    regular(&mut nar, contents);
    nar
}

fn generated(size: usize, seed: u8) -> Vec<u8> {
    let mut data = vec![0; size];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut data);
    data
}

fn path(store: &mut Store, label: &str, size: usize) -> StorePath {
    store.add_bytes(label, &[], archive(&generated(size, label.as_bytes()[0])))
}

#[derive(Default)]
struct Tick(AtomicU64);

impl Clock for Tick {
    fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Time {
    clock: Arc<Tick>,
    delays: Arc<Mutex<Vec<u64>>>,
}

impl Time {
    fn engine(
        &self,
        store: &Store,
        base: &str,
        mode: ProtocolMode,
        slots: usize,
        timeout: u64,
    ) -> ServerBackend {
        let endpoint = ServerEndpoint::new(
            base,
            Arc::new(StaticCredential::new(TOKEN.as_bytes())),
            timeout,
        )
        .unwrap();
        let clock = self.clock.clone();
        let delays = self.delays.clone();
        ServerBackend::new(
            ServerUploader::new(endpoint, store.nix.clone(), 2048, store.queue()),
            mode,
            slots,
        )
        .with_time(
            self.clock.clone(),
            Arc::new(move |wait| {
                delays.lock().unwrap().push(wait.as_secs());
                clock.0.fetch_add(wait.as_secs(), Ordering::SeqCst);
            }),
        )
    }
}

fn reply(status: u16, body: Value) -> Action {
    Action::Reply(status, body.to_string())
}

fn echo(ids: impl IntoIterator<Item = String>, state: &str) -> Action {
    reply(
        200,
        json!({"results":ids.into_iter().map(|id| json!({"id":id,"state":state})).collect::<Vec<_>>()}),
    )
}

fn small_ids(req: &Request) -> Vec<UploadId> {
    let body = req.body.as_deref().unwrap();
    let len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
    SmallBatch::parse_header(&body[4..4 + len], Some(body.len()))
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect()
}

fn chunk_ids(req: &Request) -> Vec<ChunkId> {
    let body = req.body.as_deref().unwrap();
    let len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
    ChunkBody::parse_header(&body[4..4 + len], Some(body.len()))
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect()
}

fn stub(hook: impl Fn(&Request) -> Option<Action> + Send + Sync + 'static) -> FakeServer {
    let staged = Mutex::new(HashSet::<ChunkId>::new());
    FakeServer::start(move |request| {
        if let Some(action) = hook(request) {
            return Some(action);
        }
        let bytes = request.body.as_deref()?;
        Some(match request.rel() {
            "protocol" => reply(200, json!({"versions":[1,2,3]})),
            "v2/declare" => echo(
                DeclareBatch::parse(bytes)
                    .unwrap()
                    .entries()
                    .iter()
                    .map(|row| row.id.to_string()),
                "open",
            ),
            "v2/status" | "v2/publish" => {
                let state = if request.rel().ends_with("status") {
                    "open"
                } else {
                    "published"
                };
                echo(
                    IdBatch::parse(bytes)
                        .unwrap()
                        .entries()
                        .iter()
                        .map(ToString::to_string),
                    state,
                )
            }
            "v3/nars" => echo(
                small_ids(request).iter().map(ToString::to_string),
                "verified",
            ),
            "v3/chunks/missing" => {
                let query = ChunkQuery::parse(bytes).unwrap();
                let staged = staged.lock().unwrap();
                reply(
                    200,
                    json!({"missing":query.entries().iter().filter(|id| !staged.contains(*id)).map(ToString::to_string).collect::<Vec<_>>()}),
                )
            }
            "v3/chunks" => {
                let ids = chunk_ids(request);
                staged.lock().unwrap().extend(ids.iter().copied());
                echo(ids.iter().map(ToString::to_string), "stored")
            }
            route if route.starts_with("v3/complete/") => {
                CompleteRequest::parse(bytes).unwrap();
                server::state("verified")
            }
            route if route.starts_with("v2/nar/") => server::state("verified"),
            route => panic!("unexpected route {route}"),
        })
    })
}

fn count(server: &FakeServer, prefix: &str) -> usize {
    server
        .requests()
        .iter()
        .filter(|r| r.rel().starts_with(prefix))
        .count()
}

fn retry(path: &StorePath, kind: RetryKind, why: &str) -> UploadOutcome {
    UploadOutcome::Retry(kind, format!("{path}: {why}"))
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-001"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-002"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-003"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-004"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-011"))]
#[test]
fn version_modes_use_the_correct_transfer_and_v2_controls() {
    for (mode, offers, transport) in [
        (ProtocolMode::Auto, "[1,2,3]", "v3/nars"),
        (ProtocolMode::V3, "[1,2]", ""),
        (ProtocolMode::V2, "[1,2,3]", "v2/nar/"),
        (ProtocolMode::Auto, "[1,2]", "v2/nar/"),
    ] {
        let mut store = Store::new();
        let path = path(&mut store, "choice", 3);
        let server = stub(move |r| {
            (r.body.is_some() && r.rel() == "protocol")
                .then(|| Action::Reply(200, format!(r#"{{"versions":{offers}}}"#)))
        });
        let backend = Time::default().engine(&store, &server.base(), mode, 1, 10);
        let queue = store.queue();
        let job = job(&queue, &path);
        if transport.is_empty() {
            assert_eq!(
                backend.upload(&job),
                UploadOutcome::Retry(
                    RetryKind::Transient,
                    "server does not offer protocol v3".into()
                )
            );
            assert_eq!(server.lines(), ["GET protocol"]);
            continue;
        }
        if mode == ProtocolMode::Auto && offers == "[1,2,3]" {
            let entry = queue.upload_state(&path).unwrap();
            queue.mark_nar_sent(&path, entry).unwrap();
        }
        assert_eq!(backend.upload(&job), UploadOutcome::Uploaded);
        assert_eq!(count(&server, transport), 1);
        assert_eq!(count(&server, "v3/"), usize::from(transport == "v3/nars"));
        assert_eq!(count(&server, "v2/publish"), 1);
        assert_eq!(
            count(&server, "v2/status"),
            usize::from(transport == "v3/nars")
        );
        for request in server
            .requests()
            .iter()
            .filter(|r| matches!(r.rel(), "v2/status" | "v2/declare" | "v2/publish"))
        {
            assert_eq!(
                serde_json::from_slice::<Value>(request.body.as_ref().unwrap()).unwrap()["version"],
                2
            );
        }
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-005"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-012"))]
#[test]
fn v3_route_withdrawal_stops_or_downgrades_until_the_original_expiry() {
    for mode in [ProtocolMode::Auto, ProtocolMode::V3] {
        let mut store = Store::new();
        let first = path(&mut store, "aa", 2 * MIB);
        let later = path(&mut store, "bb", 2 * MIB);
        let future = path(&mut store, "cc", 2 * MIB);
        let expiry = path(&mut store, "dd", 2 * MIB);
        let refused = Arc::new(AtomicUsize::new(0));
        let once = refused.clone();
        let server = stub(move |r| {
            (r.body.is_some() && r.rel() == "v3/chunks" && once.fetch_add(1, Ordering::SeqCst) == 0)
                .then(|| {
                    Action::Reply(
                        if mode == ProtocolMode::Auto { 403 } else { 404 },
                        "route refused".into(),
                    )
                })
        });
        let time = Time::default();
        let backend = time.engine(&store, &server.base(), mode, 1, 10);
        let queue = store.queue();
        let roots = [&first, &later].map(|path| job(&queue, path));
        let results = backend.upload_batch(&roots);
        let expected = retry(&first, RetryKind::Transient, "protocol v3 not available");
        if mode == ProtocolMode::V3 {
            assert!(
                results.contains(&expected)
                    || results.contains(&retry(
                        &later,
                        RetryKind::Transient,
                        "protocol v3 not available"
                    ))
            );
            assert!(results.iter().all(|outcome| matches!(outcome, UploadOutcome::Retry(RetryKind::Transient, text) if text.ends_with("protocol v3 not available"))));
            assert_eq!(count(&server, "v2/nar/"), 0);
            assert_eq!(count(&server, "v2/publish"), 0);
            assert_eq!(
                backend.upload(&job(&queue, &future)),
                UploadOutcome::Uploaded
            );
            assert_eq!(count(&server, "protocol"), 2);
        } else {
            assert_eq!(
                results
                    .iter()
                    .filter(|o| **o == UploadOutcome::Uploaded)
                    .count(),
                1
            );
            assert_eq!(count(&server, "v2/nar/"), 1);
            let v3 = count(&server, "v3/");
            time.clock.0.store(3599, Ordering::SeqCst);
            assert_eq!(
                backend.upload(&job(&queue, &future)),
                UploadOutcome::Uploaded
            );
            assert_eq!(count(&server, "protocol"), 1);
            assert_eq!(count(&server, "v3/"), v3);
            time.clock.0.store(3600, Ordering::SeqCst);
            assert_eq!(
                backend.upload(&job(&queue, &expiry)),
                UploadOutcome::Uploaded
            );
            assert_eq!(count(&server, "protocol"), 2);
            assert!(count(&server, "v3/") > v3);
        }
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-001"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-002"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-005"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-006"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-015"))]
#[test]
fn window_payloads_and_pieces_are_bounded_and_marked_before_completion() {
    let mut store = Store::new();
    let mut nar = Vec::new();
    words(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    for i in 0..1100u32 {
        words(
            &mut nar,
            &[
                b"entry",
                b"(",
                b"name",
                format!("a{i:04}").as_bytes(),
                b"node",
            ],
        );
        regular(
            &mut nar,
            &generated(1024, (i % 219) as u8)
                .into_iter()
                .chain(i.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        field(&mut nar, b")");
    }
    let contents = generated(17 * MIB, 42);
    for name in [b"b0", b"b1"] {
        words(&mut nar, &[b"entry", b"(", b"name", name, b"node"]);
        regular(&mut nar, &contents);
        field(&mut nar, b")");
    }
    words(
        &mut nar,
        &[
            b"entry", b"(", b"name", b"z", b"node", b"(", b"type", b"symlink", b"target",
        ],
    );
    field(&mut nar, &vec![b'x'; 2 * MIB + 123]);
    words(&mut nar, &[b")", b")", b")"]);
    let expected = NarRecipe::from_nar(nar.as_slice()).unwrap();
    let path = store.add_bytes("window", &[], nar);
    let queue = store.queue();
    let file = entry_file(&queue, &path);
    let server = stub(move |r| {
        if r.body.is_some() && r.rel().starts_with("v3/complete/") {
            let mark: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(mark["nar_sent"], true);
        }
        None
    });
    let peak = Arc::new(AtomicUsize::new(0));
    let observed = peak.clone();
    let backend = Time::default()
        .engine(&store, &server.base(), ProtocolMode::V3, 1, 30)
        .with_payload_observer(Arc::new(move |bytes| {
            observed.fetch_max(bytes, Ordering::SeqCst);
        }));
    assert_eq!(backend.upload(&job(&queue, &path)), UploadOutcome::Uploaded);
    let requests = server.requests();
    let mut seen = HashSet::new();
    let mut previous_query = None;
    let mut sizes = Vec::new();
    for request in &requests {
        match request.rel() {
            "v3/chunks/missing" => {
                let query = ChunkQuery::parse(request.body.as_ref().unwrap()).unwrap();
                assert!(query.entries().len() <= 1024);
                for id in query.entries() {
                    assert!(seen.insert(*id), "queried an identity twice in one pass");
                }
                previous_query = Some(query);
            }
            "v3/chunks" => {
                let body = request.body.as_ref().unwrap();
                assert_eq!(
                    request
                        .header("Content-Length")
                        .unwrap()
                        .parse::<usize>()
                        .unwrap(),
                    body.len()
                );
                let header = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
                sizes.push(body.len() - 4 - header);
                assert_eq!(chunk_ids(request), previous_query.take().unwrap().entries());
            }
            route if route.starts_with("v3/complete/") => {
                let complete = CompleteRequest::parse(request.body.as_ref().unwrap()).unwrap();
                assert_eq!(complete.recipe_size(), expected.len());
                assert_eq!(
                    complete.pieces(),
                    expected.pieces().map(|(id, _)| id).collect::<Vec<_>>()
                );
                assert!(complete.pieces().len() >= 3);
                assert!(complete.pieces().iter().all(|id| seen.contains(id)));
            }
            _ => {}
        }
    }
    assert!(sizes.len() >= 3);
    assert!(sizes.iter().all(|n| *n <= 16 * MIB));
    assert!(sizes.iter().any(|n| *n > 11 * MIB));
    assert!((17 * MIB..=18 * MIB).contains(&peak.load(Ordering::SeqCst)));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-003"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-011"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-012"))]
#[test]
fn dropped_chunk_body_and_a_fresh_backend_resume_by_possession() {
    let root = temp_dir();
    let tokens = [root.join("one"), root.join("two")];
    fs::write(&tokens[0], TOKEN).unwrap();
    fs::write(&tokens[1], "synthetic-other-token").unwrap();
    let fake = stockhouse_upload_fake::FakeServer::start(&root, tokens).unwrap();
    let mut store = Store::new();
    let path = path(&mut store, "resume", 5 * MIB);
    let queue = store.queue();
    let job = job(&queue, &path);
    let time = Time::default();
    let target = fake.base(1);
    fs::write(root.join("control/drop-chunks-after-3"), "").unwrap();
    fs::write(root.join("control/hold-dropped-chunks"), "").unwrap();
    let backend = time.engine(&store, &target, ProtocolMode::V3, 1, 1);
    let control = root.clone();
    let stopper = std::thread::spawn(move || {
        for _ in 0..200 {
            if fs::read_to_string(control.join("requests.log"))
                .unwrap_or_default()
                .contains("dropping")
            {
                fs::write(control.join("control/rate-limit"), "").unwrap();
                fs::remove_file(control.join("control/hold-dropped-chunks")).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("first body did not reach its drop point");
    });
    let outcome = backend.upload(&job);
    stopper.join().unwrap();
    assert_eq!(outcome, retry(&path, RetryKind::Transient, "server busy"));
    let prefix = fs::read_to_string(root.join("chunks.log")).unwrap();
    let ids: Vec<_> = prefix
        .lines()
        .map(|row| row.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    let entry = fs::read(entry_file(&queue, &path)).unwrap();
    let data: Value = serde_json::from_slice(&entry).unwrap();
    assert_eq!(data["nar_sent"], true);
    assert_eq!(data["version"], 1);
    fs::remove_file(root.join("control/rate-limit")).unwrap();
    fs::write(
        root.join("control")
            .join(format!("forget-chunk-{}", ids[0])),
        "",
    )
    .unwrap();
    let before = fs::read_to_string(root.join("requests.log"))
        .unwrap()
        .lines()
        .count();
    let backend = time.engine(&store, &target, ProtocolMode::V3, 1, 5);
    assert_eq!(backend.upload(&job), UploadOutcome::Uploaded);
    let log = fs::read_to_string(root.join("requests.log")).unwrap();
    let relevant: Vec<_> = log
        .lines()
        .skip(before)
        .filter(|row| row.starts_with("POST"))
        .collect();
    assert!(relevant[0].starts_with("POST v2/status "));
    let sent = fs::read_to_string(root.join("chunks.log")).unwrap();
    assert_eq!(sent.matches(ids[0]).count(), 2);
    assert_eq!(sent.matches(ids[1]).count(), 1);
    assert_eq!(sent.matches(ids[2]).count(), 1);
    drop(fake);
    fs::remove_dir_all(root).unwrap();
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-009"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-012"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-016"))]
#[test]
fn chunks_forgotten_before_completion_are_sent_again() {
    // How often the server forgets a stored piece, and the jobs that takes.
    // One job sends twice; a third send waits for the next job.
    for (forgotten, jobs) in [(1, 1), (2, 2), (4, 3)] {
        let root = temp_dir();
        let tokens = [root.join("one"), root.join("two")];
        fs::write(&tokens[0], TOKEN).unwrap();
        fs::write(&tokens[1], "synthetic-other-token").unwrap();
        let fake = stockhouse_upload_fake::FakeServer::start(&root, tokens).unwrap();
        let mut store = Store::new();
        let path = path(&mut store, "forgotten", 2 * MIB);
        let queue = store.queue();
        let job = job(&queue, &path);
        let control = root.join("control/forget-at-complete");
        fs::write(&control, forgotten.to_string()).unwrap();
        let backend = Time::default().engine(&store, &fake.base(1), ProtocolMode::V3, 1, 10);
        for _ in 1..jobs {
            assert_eq!(
                backend.upload(&job),
                retry(&path, RetryKind::Transient, "chunks missing after upload")
            );
        }
        assert_eq!(backend.upload(&job), UploadOutcome::Uploaded);
        assert_eq!(fs::read_to_string(&control).unwrap(), "0");
        let sent = fs::read_to_string(root.join("chunks.log")).unwrap();
        let mut counts = HashMap::<&str, usize>::new();
        for row in sent.lines() {
            *counts
                .entry(row.split_whitespace().nth(1).unwrap())
                .or_default() += 1;
        }
        // Only the forgotten piece is sent more than once.
        let mut counts: Vec<_> = counts.into_values().collect();
        counts.sort_unstable();
        let resent = counts.pop().unwrap();
        assert_eq!(resent, 1 + forgotten);
        assert!(counts.iter().all(|&count| count == 1), "{counts:?}");
        drop(fake);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-004"))]
#[test]
fn local_hash_and_grammar_failures_never_complete() {
    let mut store = Store::new();
    let hash = path(&mut store, "bad-hash", 2 * MIB);
    let invalid = store.add_sized("bad-nar", &[], 2 * MIB);
    let mut bytes = store.nar(&hash).to_vec();
    bytes[MIB] ^= 1;
    fs::write(store.dir.join("nar").join(hash.hash().as_str()), bytes).unwrap();
    let server = stub(|_| None);
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    let queue = store.queue();
    for (path, message) in [
        (&hash, "local NAR does not match its NarHash"),
        (&invalid, "local NAR is not a valid NAR"),
    ] {
        assert_eq!(
            backend.upload(&job(&queue, path)),
            UploadOutcome::Rejected(format!("{path}: {message}"))
        );
    }
    store.set("dump.code", "2");
    assert_eq!(
        backend.upload(&job(&queue, &invalid)),
        retry(&invalid, RetryKind::Transient, "NAR dump failed"),
    );
    assert_eq!(count(&server, "v3/complete/"), 0);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-007"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-008"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-018"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-020"))]
#[test]
fn completions_obey_deadlines_and_preserve_uncertainty() {
    for scenario in [
        "verified",
        "present",
        "published",
        "verifying",
        "unavailable",
        "invalid",
    ] {
        let mut store = Store::new();
        let path = path(&mut store, "complete", 2 * MIB);
        let server = stub(move |r| {
            (r.body.is_some() && r.rel().starts_with("v3/complete/")).then(|| match scenario {
                "verifying" => reply(202, json!({"state":"verifying"})),
                "unavailable" => Action::Reply(503, String::new()),
                "invalid" => Action::Reply(200, "malformed reply".into()),
                state => server::state(state),
            })
        });
        let time = Time::default();
        let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
        let queue = store.queue();
        let outcome = backend.upload(&job(&queue, &path));
        let delays = time.delays.lock().unwrap();
        match scenario {
            "verifying" => {
                assert_eq!(
                    outcome,
                    retry(
                        &path,
                        RetryKind::Uncertain,
                        "POST v3 complete: verification still running"
                    )
                );
                assert_eq!(*delays, [5, 5, 1]);
                assert_eq!(count(&server, "v3/complete/"), 3);
            }
            "unavailable" => {
                assert_eq!(
                    outcome,
                    retry(
                        &path,
                        RetryKind::Uncertain,
                        "POST v3 complete: server unavailable"
                    )
                );
                assert_eq!(*delays, [2, 4]);
                assert_eq!(count(&server, "v3/complete/"), 3);
            }
            "invalid" => {
                assert_eq!(
                    outcome,
                    retry(
                        &path,
                        RetryKind::Uncertain,
                        "POST v3 complete: unexpected reply (status 200)"
                    )
                );
                assert!(delays.is_empty());
            }
            _ => {
                assert_eq!(outcome, UploadOutcome::Uploaded);
                assert_eq!(
                    count(&server, "v2/publish"),
                    usize::from(scenario == "verified")
                );
            }
        }
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-009"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-015"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-016"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-017"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-010"))]
#[test]
fn completion_rework_and_missing_passes_are_bounded() {
    for scenario in [
        "missing",
        "foreign",
        "verification_failed",
        "conflict",
        "too_large",
        "bad_request",
        "quota_exceeded",
        "unknown_upload",
    ] {
        let mut store = Store::new();
        let path = path(&mut store, "bounded", 2 * MIB);
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let server = stub(move |r| {
            if !r.rel().starts_with("v3/complete/") {
                return None;
            }
            let body = r.body.as_deref()?;
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            Some(match scenario {
                "missing" | "foreign" => {
                    let req = CompleteRequest::parse(body).unwrap();
                    let id = if scenario == "missing" {
                        req.pieces()[0]
                    } else {
                        ChunkId::of(b"foreign")
                    };
                    reply(
                        422,
                        json!({"error":"missing_chunks","missing":[id.to_string()]}),
                    )
                }
                "unknown_upload" if attempt == 0 => server::error(404, scenario),
                "unknown_upload" => server::state("verified"),
                "conflict" => server::error(409, scenario),
                "too_large" => server::error(413, scenario),
                "quota_exceeded" => server::error(507, scenario),
                _ => server::error(400, scenario),
            })
        });
        let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
        let q = store.queue();
        let expected = match scenario {
            "missing" => retry(&path, RetryKind::Transient, "chunks missing after upload"),
            "foreign" => retry(&path, RetryKind::Transient, "protocol violation"),
            "unknown_upload" => UploadOutcome::Uploaded,
            "quota_exceeded" => retry(&path, RetryKind::QuotaExceeded, scenario),
            _ => UploadOutcome::Rejected(format!("{path}: {scenario}")),
        };
        assert_eq!(backend.upload(&job(&q, &path)), expected);
        let twice = matches!(scenario, "missing" | "unknown_upload");
        assert_eq!(attempts.load(Ordering::SeqCst), 1 + usize::from(twice));
        assert_eq!(
            count(&server, "v2/declare"),
            1 + usize::from(scenario == "unknown_upload")
        );
        assert_eq!(
            store
                .args()
                .iter()
                .filter(|s| s.contains("dump-path"))
                .count(),
            1 + usize::from(twice)
        );
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-010"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-019"))]
#[test]
fn chunk_entry_failures_stop_or_retry_twice() {
    for code in ["hash_mismatch", "staging_full"] {
        let mut store = Store::new();
        let path = path(&mut store, "staging", 2 * MIB);
        let server = stub(move |r| {
            (r.body.is_some() && r.rel() == "v3/chunks").then(|| {
            reply(200, json!({"results":chunk_ids(r).iter().map(|id| json!({"id":id.to_string(),"error":code})).collect::<Vec<_>>()}))
        })
        });
        let time = Time::default();
        let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
        let outcome = backend.upload(&job(&store.queue(), &path));
        let full = code == "staging_full";
        assert_eq!(
            outcome,
            retry(
                &path,
                RetryKind::Transient,
                if full {
                    "staging full"
                } else {
                    "protocol violation"
                }
            )
        );
        assert_eq!(
            count(&server, "v3/chunks/missing"),
            if full { 3 } else { 1 }
        );
        assert_eq!(
            *time.delays.lock().unwrap(),
            if full { vec![2, 4] } else { vec![] }
        );
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-013"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-014"))]
#[test]
fn bad_chunk_replies_are_transient_and_timeouts_scale_for_bodies() {
    for route in ["v3/chunks/missing", "v3/chunks"] {
        for (status, code) in [(400, "bad_request"), (413, "too_large"), (200, "invalid")] {
            let mut store = Store::new();
            let path = path(&mut store, "bad-reply", 2 * MIB);
            let server = stub(move |r| {
                (r.body.is_some() && r.rel() == route).then(|| server::error(status, code))
            });
            let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 1);
            let mut report = stockhouse_ingest::UploadReport::default();
            let outcome = backend
                .upload_observed(&[job(&store.queue(), &path)], &mut report)
                .remove(0);
            let label = route
                .replace('/', " ")
                .replacen("chunks missing", "chunks/missing", 1);
            assert_eq!(report.jobs[&path].status, Some(status));
            assert_eq!(report.jobs[&path].route, format!("POST {label}"));
            let reason = if status == 200 {
                "unexpected reply (status 200)"
            } else {
                code
            };
            assert_eq!(
                outcome,
                retry(
                    &path,
                    RetryKind::Transient,
                    &format!("POST {label}: {reason}")
                )
            );
        }
    }
    let mut store = Store::new();
    let path = path(&mut store, "slow-query", 2 * MIB);
    let server = stub(|r| {
        (r.body.is_some() && r.rel() == "v3/chunks/missing")
            .then(|| Action::Sleep(Duration::from_millis(1200), 200, r#"{"missing":[]}"#.into()))
    });
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 1);
    assert_eq!(
        backend.upload(&job(&store.queue(), &path)),
        UploadOutcome::Uploaded
    );
    assert_eq!(count(&server, "v3/chunks/missing"), 1);
    assert_eq!(count(&server, "v3/chunks"), 1);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-006"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-007"))]
#[test]
fn split_uses_nar_sizes_and_one_slot_per_batch() {
    let mut store = Store::new();
    let small_nar = archive(&generated(MIB - 112, 1));
    assert_eq!(small_nar.len(), MIB);
    let small = store.add_bytes("threshold", &[], small_nar);
    let large1 = path(&mut store, "alpha", MIB);
    let large2 = path(&mut store, "beta", MIB);
    let queue = store.queue();
    let roots = [&small, &large1, &large2].map(|p| job(&queue, p));
    let peak = Arc::new(AtomicUsize::new(0));
    let active = AtomicUsize::new(0);
    let observed = peak.clone();
    let stub = stub(move |r| {
        if r.body.is_some() && matches!(r.rel(), "v3/chunks" | "v3/nars") {
            let simultaneous = active.fetch_add(1, Ordering::SeqCst) + 1;
            observed.fetch_max(simultaneous, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            active.fetch_sub(1, Ordering::SeqCst);
        }
        None
    });
    let backend = Time::default().engine(&store, &stub.base(), ProtocolMode::V3, 2, 5);
    assert_eq!(
        backend.upload_batch(&roots),
        vec![UploadOutcome::Uploaded; 3]
    );
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(count(&stub, "v3/nars"), 1);
    assert_eq!(count(&stub, "v3/complete/"), 2);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-001"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-002"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-003"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-005"))]
#[test]
fn small_uploads_leave_failed_dumps_out_and_map_per_entry_outcomes() {
    let mut store = Store::new();
    let good = path(&mut store, "good", 3);
    let bad = path(&mut store, "bad", 3);
    let refused = path(&mut store, "refused", 3);
    fs::write(
        store.dir.join("nar").join(bad.hash().as_str()),
        "wrong hash",
    )
    .unwrap();
    let q = store.queue();
    let marks = [entry_file(&q, &good), entry_file(&q, &refused)];
    let table = Mutex::new(HashMap::new());
    let stub = stub(move |r| {
        let body = r.body.as_deref()?;
        if r.rel() == "v2/declare" {
            let mut paths = table.lock().unwrap();
            for row in DeclareBatch::parse(body).unwrap().entries() {
                paths.insert(row.id, row.declaration.store_path().name().to_owned());
            }
        }
        if r.rel() != "v3/nars" {
            return None;
        }
        for mark in &marks {
            let value: Value = serde_json::from_slice(&fs::read(mark).unwrap()).unwrap();
            assert_eq!(value["nar_sent"], true);
        }
        let ids = small_ids(r);
        let table = table.lock().unwrap();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|id| table[id] != "bad"));
        Some(reply(
            200,
            json!({"results":ids.into_iter().map(|id| {
            if table[&id] == "refused" { json!({"id":id.to_string(),"error":"verification_failed"}) }
            else { json!({"id":id.to_string(),"state":"verified"}) }
        }).collect::<Vec<_>>()}),
        ))
    });
    let backend = Time::default().engine(&store, &stub.base(), ProtocolMode::V3, 1, 10);
    let jobs = [&good, &bad, &refused].map(|p| job(&q, p));
    assert_eq!(
        backend.upload_batch(&jobs),
        [
            UploadOutcome::Uploaded,
            UploadOutcome::Rejected(format!("{bad}: local NAR does not match its NarHash")),
            UploadOutcome::Rejected(format!("{refused}: verification_failed")),
        ]
    );
    for (status, code) in [(400, "bad_request"), (413, "too_large")] {
        let mut store = Store::new();
        let path = path(&mut store, "small-refusal", 1);
        let server = crate::stub(move |r| {
            (r.body.is_some() && r.rel() == "v3/nars").then(|| server::error(status, code))
        });
        let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
        assert_eq!(
            backend.upload(&job(&store.queue(), &path)),
            retry(
                &path,
                RetryKind::Transient,
                &format!("POST v3 nars: {code}")
            )
        );
        assert_eq!(count(&server, "v3/nars"), 1);
    }
    let mut store = Store::new();
    let path = path(&mut store, "dump-fails", 1);
    store.set("dump.code", "2");
    let server = crate::stub(|_| None);
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    assert_eq!(
        backend.upload(&job(&store.queue(), &path)),
        retry(&path, RetryKind::Transient, "NAR dump failed")
    );
    assert_eq!(count(&server, "v3/nars"), 0);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-004"))]
#[test]
fn a_lost_small_batch_reply_is_reconciled_without_a_group_resend() {
    let mut store = Store::new();
    let path = path(&mut store, "lost-reply", 1);
    let seen = AtomicUsize::new(0);
    let server = stub(move |r| {
        (r.body.is_some() && r.rel() == "v3/nars" && seen.fetch_add(1, Ordering::SeqCst) == 0)
            .then_some(Action::Close)
    });
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    let queue = store.queue();
    let job = job(&queue, &path);
    assert_eq!(
        backend.upload(&job),
        retry(&path, RetryKind::Uncertain, "POST v3 nars: request failed")
    );
    assert_eq!(count(&server, "v3/nars"), 1);
    let before = server.requests().len();
    assert_eq!(backend.upload(&job), UploadOutcome::Uploaded);
    assert_eq!(server.requests()[before].rel(), "v2/status");
    assert_eq!(count(&server, "v3/nars"), 2);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-008"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-014"))]
#[test]
fn oversized_recipe_reaps_the_dump_and_uses_the_v2_fallback() {
    for proxy in [false, true] {
        let mut store = Store::new();
        let path = path(&mut store, "oversized", 1);
        let mut prefix = Vec::new();
        words(
            &mut prefix,
            &[b"nix-archive-1", b"(", b"type", b"symlink", b"target"],
        );
        let size = (MAX_RECIPE_SIZE * 2) as u64;
        prefix.extend(size.to_le_bytes());
        fs::write(store.dir.join("prefix"), &prefix).unwrap();
        let closure = store
            .dir
            .join("closure")
            .join(format!("{}.json", path.hash()));
        let mut facts: Value = serde_json::from_slice(&fs::read(&closure).unwrap()).unwrap();
        facts[path.as_str()]["narSize"] = json!(size);
        fs::write(closure, facts.to_string()).unwrap();
        let mut script = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&store.nix)
            .unwrap();
        writeln!(script, "#!/bin/sh\nif [ \"$3\" = path-info ]; then exec cat '{}/closure/{}.json'; fi\necho $$ >> '{}/pids'\nif [ \"$(wc -l < '{}/pids')\" -eq 2 ]; then sleep 2 & exec sleep 30; fi\nexec cat '{}/prefix' /dev/zero",
            store.dir.display(), path.hash(), store.dir.display(), store.dir.display(), store.dir.display()).unwrap();
        drop(script);
        let pid_file = store.dir.join("pids");
        let observed_pids = pid_file.clone();
        let server = stub(move |r| {
            if r.body.is_none() && r.rel().starts_with("v2/nar/") {
                for _ in 0..200 {
                    if fs::read_to_string(&observed_pids).unwrap().lines().count() >= 2 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(
                    fs::read_to_string(&observed_pids).unwrap().lines().count(),
                    2
                );
                return Some(if proxy {
                    Action::EarlyReply(413, "body limit".into())
                } else {
                    Action::EarlyReply(413, r#"{"error":"too_large"}"#.into())
                });
            }
            if r.body.is_some() && r.rel() == "v3/chunks/missing" {
                return Some(reply(200, json!({"missing":[]})));
            }
            None
        });
        let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 5);
        let message = if proxy {
            "NAR exceeds the server's proxy body limit"
        } else {
            "PUT v2 nar: too_large"
        };
        assert_eq!(
            backend.upload(&job(&store.queue(), &path)),
            UploadOutcome::Rejected(format!("{path}: {message}"))
        );
        assert_eq!(count(&server, "v2/nar/"), 1);
        assert_eq!(count(&server, "v3/complete/"), 0);
        let pids = fs::read_to_string(pid_file).unwrap();
        assert_eq!(pids.lines().count(), 2);
        for (index, pid) in pids.lines().enumerate() {
            let file = store.dir.join(format!("dump-{index}.pid"));
            fs::write(&file, pid).unwrap();
            wait_gone(&file);
        }
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-008"))]
#[test]
fn zero_retry_after_makes_positive_progress_and_overlong_waits_end_at_deadline() {
    for (header, delays) in [(0, vec![1, 1, 1]), (60, vec![3])] {
        let mut store = Store::new();
        let path = path(&mut store, "poll-retries", 2 * MIB);
        let server = stub(move |r| {
            (r.body.is_some() && r.rel().starts_with("v3/complete/"))
                .then(|| Action::ReplyAfter(202, r#"{"state":"verifying"}"#.into(), header))
        });
        let time = Time::default();
        let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 2);
        assert_eq!(
            backend.upload(&job(&store.queue(), &path)),
            retry(
                &path,
                RetryKind::Uncertain,
                "POST v3 complete: verification still running"
            )
        );
        assert_eq!(*time.delays.lock().unwrap(), delays);
        assert_eq!(count(&server, "v3/complete/"), delays.len());
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-018"))]
#[test]
fn only_consecutive_completion_outages_end_uncertain() {
    let mut store = Store::new();
    let path = path(&mut store, "interleaved-outages", 2 * MIB);
    let calls = AtomicUsize::new(0);
    let server = stub(move |r| {
        (r.body.is_some() && r.rel().starts_with("v3/complete/")).then(|| {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 | 2 | 4 => Action::Reply(503, String::new()),
                1 | 3 => Action::ReplyAfter(202, r#"{"state":"verifying"}"#.into(), 1),
                _ => server::state("verified"),
            }
        })
    });
    let time = Time::default();
    let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    assert_eq!(
        backend.upload(&job(&store.queue(), &path)),
        UploadOutcome::Uploaded
    );
    assert_eq!(*time.delays.lock().unwrap(), [2, 1, 2, 1, 2]);
    assert_eq!(count(&server, "v3/complete/"), 6);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-018"))]
#[test]
fn consecutive_outages_while_verifying_end_uncertain() {
    let mut store = Store::new();
    let path = path(&mut store, "polling-outages", 2 * MIB);
    let calls = AtomicUsize::new(0);
    let server = stub(move |r| {
        (r.body.is_some() && r.rel().starts_with("v3/complete/")).then(|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Action::ReplyAfter(202, r#"{"state":"verifying"}"#.into(), 1)
            } else {
                Action::Reply(503, String::new())
            }
        })
    });
    let time = Time::default();
    let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    assert_eq!(
        backend.upload(&job(&store.queue(), &path)),
        retry(
            &path,
            RetryKind::Uncertain,
            "POST v3 complete: server unavailable"
        )
    );
    assert_eq!(*time.delays.lock().unwrap(), [1, 2, 4]);
    assert_eq!(count(&server, "v3/complete/"), 4);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-005"))]
#[test]
fn explicit_withdrawal_preserves_an_inflight_completion_refusal() {
    let mut store = Store::new();
    let quota = path(&mut store, "quota-worker", 2 * MIB);
    let withdrawn = path(&mut store, "withdrawn-worker", 2 * MIB);
    let quota_path = quota.clone();
    let quota_id = Mutex::new(None);
    let entered = std::sync::atomic::AtomicBool::new(false);
    let server = stub(move |r| {
        let bytes = r.body.as_ref()?;
        if r.rel() == "v2/declare" {
            let batch = DeclareBatch::parse(bytes).unwrap();
            *quota_id.lock().unwrap() = batch
                .entries()
                .iter()
                .find(|row| row.declaration.store_path() == &quota_path)
                .map(|row| row.id);
        }
        if let Some(id) = r.rel().strip_prefix("v3/complete/") {
            if UploadId::parse(id).ok() == *quota_id.lock().unwrap() {
                entered.store(true, Ordering::SeqCst);
                return Some(Action::Sleep(
                    Duration::from_millis(250),
                    507,
                    r#"{"error":"quota_exceeded"}"#.into(),
                ));
            }
            for _ in 0..100 {
                if entered.load(Ordering::SeqCst) {
                    return Some(Action::Reply(404, "withdrawn".into()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("the peer completion did not start");
        }
        None
    });
    let q = store.queue();
    let jobs = [&quota, &withdrawn].map(|p| job(&q, p));
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 2, 5);
    assert_eq!(
        backend.upload_batch(&jobs),
        [
            retry(&quota, RetryKind::QuotaExceeded, "quota_exceeded"),
            retry(
                &withdrawn,
                RetryKind::Transient,
                "protocol v3 not available"
            ),
        ]
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-004"))]
#[test]
fn losing_the_connection_before_the_small_batch_body_is_sent_is_transient() {
    let mut store = Store::new();
    let paths = (b'a'..=b'l')
        .map(|name| {
            path(
                &mut store,
                &format!("{}-small-early", char::from(name)),
                MIB - 112,
            )
        })
        .collect::<Vec<_>>();
    let server = stub(|r| (r.rel() == "v3/nars" && r.body.is_none()).then(|| Action::Close));
    let q = store.queue();
    let jobs = paths.iter().map(|p| job(&q, p)).collect::<Vec<_>>();
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 5);
    let expected = paths
        .iter()
        .map(|p| retry(p, RetryKind::Transient, "POST v3 nars: request failed"))
        .collect::<Vec<_>>();
    assert_eq!(backend.upload_batch(&jobs), expected);
    assert_eq!(count(&server, "v3/nars"), 1);
    for path in paths {
        let data: Value =
            serde_json::from_slice(&fs::read(entry_file(&q, &path)).unwrap()).unwrap();
        assert_eq!(data["nar_sent"], true);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-019"))]
#[test]
fn staging_full_narrows_subsequent_chunked_transfers() {
    let mut store = Store::new();
    let paths = (b'a'..=b'e')
        .map(|seed| path(&mut store, &format!("{}-narrow", char::from(seed)), 2 * MIB))
        .collect::<Vec<_>>();
    let active = Mutex::new(HashSet::new());
    let limited = Mutex::new(None::<ChunkId>);
    let narrowed = std::sync::atomic::AtomicBool::new(false);
    let overlap = Arc::new(AtomicUsize::new(0));
    let observed = overlap.clone();
    let server = stub(move |request| {
        let bytes = request.body.as_ref()?;
        match request.rel() {
            "v3/chunks/missing" => {
                let query = ChunkQuery::parse(bytes).unwrap();
                let id = *query.entries().last().unwrap();
                let mut active = active.lock().unwrap();
                if active.contains(&id) && *limited.lock().unwrap() == Some(id) {
                    narrowed.store(true, Ordering::SeqCst);
                } else if narrowed.load(Ordering::SeqCst) && !active.is_empty() {
                    observed.fetch_add(1, Ordering::SeqCst);
                }
                active.insert(id);
            }
            "v3/chunks" => {
                let ids = chunk_ids(request);
                let should_limit = {
                    let mut limited = limited.lock().unwrap();
                    if limited.is_none() {
                        *limited = ids.last().copied();
                        true
                    } else {
                        false
                    }
                };
                if should_limit {
                    for _ in 0..200 {
                        if active.lock().unwrap().len() == 2 {
                            return Some(reply(
                                200,
                                json!({"results":ids.iter().map(|id| json!({
                                "id":id.to_string(), "error":"staging_full"
                            })).collect::<Vec<_>>()}),
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    panic!("two workers should have started");
                }
            }
            route if route.starts_with("v3/complete/") => {
                let complete = CompleteRequest::parse(bytes).unwrap();
                let id = complete.pieces()[0];
                let first = *limited.lock().unwrap() == Some(id);
                if !first && !narrowed.load(Ordering::SeqCst) {
                    for _ in 0..200 {
                        if narrowed.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                if !first && active.lock().unwrap().len() > 1 {
                    // Keep the peer live while the first worker ends and a
                    // worker with an unrestricted scheduler would start.
                    std::thread::sleep(Duration::from_millis(150));
                }
                assert!(active.lock().unwrap().remove(&id));
            }
            _ => {}
        }
        None
    });
    let time = Time::default();
    let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 2, 10);
    let q = store.queue();
    let jobs = paths.iter().map(|path| job(&q, path)).collect::<Vec<_>>();
    assert_eq!(
        backend.upload_batch(&jobs),
        vec![UploadOutcome::Uploaded; paths.len()]
    );
    assert_eq!(*time.delays.lock().unwrap(), [2]);
    assert_eq!(overlap.load(Ordering::SeqCst), 0);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-CHUNK-008"))]
#[test]
fn authentication_resend_cannot_start_past_the_poll_deadline() {
    use stockhouse_credentials::{CredentialError, CredentialSource, Secret};
    struct Expiring(Arc<Tick>);
    impl CredentialSource for Expiring {
        fn credential(&self) -> Result<Secret, CredentialError> {
            Ok(Secret::new(TOKEN.as_bytes().to_vec()))
        }

        fn invalidate(&self, _: &Secret) -> bool {
            self.0.0.fetch_add(10, Ordering::SeqCst);
            true
        }
    }

    let mut store = Store::new();
    let path = path(&mut store, "auth-deadline", 2 * MIB);
    let calls = AtomicUsize::new(0);
    let server = stub(move |request| {
        (request.body.is_some() && request.rel().starts_with("v3/complete/")).then(|| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Action::ReplyAfter(202, r#"{"state":"verifying"}"#.into(), 1)
            } else {
                Action::Reply(401, String::new())
            }
        })
    });
    let clock = Arc::new(Tick::default());
    let elapsed = clock.clone();
    let source = Arc::new(Expiring(clock.clone()));
    let endpoint = ServerEndpoint::new(&server.base(), source, 2).unwrap();
    let backend = ServerBackend::new(
        ServerUploader::new(endpoint, store.nix.clone(), 64, store.queue()),
        ProtocolMode::V3,
        1,
    )
    .with_time(
        clock,
        Arc::new(move |wait| {
            elapsed.0.fetch_add(wait.as_secs(), Ordering::SeqCst);
        }),
    );
    assert_eq!(
        backend.upload(&job(&store.queue(), &path)),
        retry(
            &path,
            RetryKind::Uncertain,
            "POST v3 complete: verification still running"
        )
    );
    assert_eq!(count(&server, "v3/complete/"), 2);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-SMALL-004"))]
#[test]
fn incomplete_body_cannot_be_confirmed_by_an_early_success() {
    let mut store = Store::new();
    let paths = (b'a'..=b'l')
        .map(|seed| {
            path(
                &mut store,
                &format!("{}-small-unconfirmed", char::from(seed)),
                MIB - 112,
            )
        })
        .collect::<Vec<_>>();
    let ids = Mutex::new(Vec::new());
    let server = stub(
        move |request| match (request.rel(), request.body.as_deref()) {
            ("v2/declare", Some(body)) => {
                let declared = DeclareBatch::parse(body).unwrap();
                *ids.lock().unwrap() = declared
                    .entries()
                    .iter()
                    .map(|row| row.id.to_string())
                    .collect();
                None
            }
            ("v3/nars", None) => {
                let Action::Reply(status, body) = echo(ids.lock().unwrap().clone(), "verified")
                else {
                    unreachable!()
                };
                Some(Action::EarlyReply(status, body))
            }
            _ => None,
        },
    );
    let q = store.queue();
    let jobs = paths.iter().map(|path| job(&q, path)).collect::<Vec<_>>();
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::V3, 1, 5);
    let expected = paths
        .iter()
        .map(|path| retry(path, RetryKind::Transient, "POST v3 nars: request failed"))
        .collect::<Vec<_>>();
    assert_eq!(backend.upload_batch(&jobs), expected);
    assert_eq!(count(&server, "v2/publish"), 0);
}

fn pass(backend: &ServerBackend, store: &Store) -> String {
    use stockhouse_ingest::{NoScanner, Worker, WorkerLimits};
    let limits = WorkerLimits {
        batch_size: 8,
        max_attempts: 3,
        backoff_base_secs: 2,
        backoff_max_secs: 90,
        rescan_interval_secs: 1000,
    };
    let mut log = Vec::new();
    Worker::new(store.queue(), backend, &NoScanner, limits)
        .pass(100, &mut log)
        .unwrap();
    String::from_utf8(log).unwrap()
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-011"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-012"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-015"))]
#[test]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-018"))]
fn retry_warnings_and_success_volume_survive_recovery() {
    let mut store = Store::new();
    let root = path(&mut store, "recover", MIB);
    job(&store.queue(), &root);
    let seen = AtomicUsize::new(0);
    let server = stub(move |r| {
        if r.body.is_some() && r.rel().starts_with("v3/complete/") {
            return match seen.fetch_add(1, Ordering::SeqCst) {
                0 => Some(Action::ReplyAfter(429, TOKEN.into(), 74)),
                1 => Some(Action::ReplyAfter(503, TOKEN.into(), 120)),
                _ => None,
            };
        }
        None
    });
    let time = Time::default();
    let backend = time
        .engine(&store, &server.base(), ProtocolMode::V3, 4, 10)
        .with_backoff_max(90);
    let log = pass(&backend, &store);
    assert_eq!(*time.delays.lock().unwrap(), [74, 90]);
    let hash = root.hash();
    let size = archive(&vec![0; MIB]).len();
    let raw: usize = server
        .requests()
        .iter()
        .filter(|r| r.rel() == "v3/chunks")
        .map(|r| {
            let b = r.body.as_ref().unwrap();
            b.len() - 4 - header(b).len()
        })
        .sum();
    assert!(raw > 0);
    assert_eq!(
        log,
        format!(
            "stockhouse-uploader: WARN hash={hash} route=POST v3 complete status=429 attempt=1 retry_secs=74\nstockhouse-uploader: WARN hash={hash} route=POST v3 complete status=503 attempt=2 retry_secs=90\nstockhouse-uploader: INFO uploaded=1 nar_bytes={size} unknown_sizes=0 raw_bytes={raw} wire_bytes={raw} raw_fallbacks=0\n"
        )
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-013"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-014"))]
#[test]
fn small_batch_hints_survive_the_pass_and_throttle_new_dispatch() {
    for (status, hint, expected, slots) in [(429, 120, 90, 2), (503, 65, 65, 4)] {
        let mut store = Store::new();
        let root = path(&mut store, "small", 1);
        let queue = store.queue();
        job(&queue, &root);
        let server = stub(move |r| {
            (r.body.is_some() && r.rel() == "v3/nars")
                .then(|| Action::ReplyAfter(status, TOKEN.into(), hint))
        });
        let time = Time::default();
        let backend = time
            .engine(&store, &server.base(), ProtocolMode::V3, 4, 10)
            .with_backoff_max(90);
        let log = pass(&backend, &store);
        let record = stockhouse_ingest::Record::from_json(
            &fs::read(
                queue
                    .root()
                    .join("pending")
                    .join(format!("{}.json", root.hash())),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record.next_attempt_at, 100 + expected);
        let why = if status == 429 { "busy" } else { "unavailable" };
        assert_eq!(
            record.last_error,
            Some(format!("{root}: POST v3 nars: {why}"))
        );
        assert_eq!(
            log,
            format!(
                "stockhouse-uploader: WARN hash={} route=POST v3 nars status={status} class=uncertain attempt=1 retry_secs={expected}\nstockhouse-uploader: INFO uploaded=0 nar_bytes=0 unknown_sizes=0 raw_bytes=120 wire_bytes=120 raw_fallbacks=0\n",
                root.hash()
            )
        );
        assert_eq!(count(&server, "v3/nars"), 1);
        assert!(time.delays.lock().unwrap().is_empty());
        time.clock.0.store(59, Ordering::SeqCst);
        assert_eq!(backend.effective_inflight(), slots);
        time.clock.0.store(60, Ordering::SeqCst);
        assert_eq!(backend.effective_inflight(), 4);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-009"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-013"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-014"))]
#[test]
fn throttled_small_batch_does_not_delay_a_sibling_chunk_retry() {
    let mut store = Store::new();
    let small = path(&mut store, "limited", 4);
    let large = path(&mut store, "truncated", MIB);
    let queue = store.queue();
    for root in [&small, &large] {
        job(&queue, root);
    }
    let server = stub(|r| match (r.rel(), r.body.as_ref()) {
        ("v3/nars", Some(_)) => Some(Action::ReplyAfter(429, TOKEN.into(), 74)),
        ("v3/chunks", Some(_)) => Some(server::error(400, "bad_request")),
        _ => None,
    });
    let time = Time::default();
    let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 2, 10);
    let log = pass(&backend, &store);
    assert_eq!(log.lines().count(), 3);
    assert!(log.contains(&format!(
        "WARN hash={} route=POST v3 chunks status=400 class=transient attempt=1 retry_secs=2",
        large.hash()
    )));
    assert!(log.contains(&format!(
        "WARN hash={} route=POST v3 nars status=429 class=uncertain attempt=1 retry_secs=74",
        small.hash()
    )));
    assert_eq!(backend.effective_inflight(), 1);
    assert!(time.delays.lock().unwrap().is_empty());
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-012"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-RETRY-013"))]
#[test]
fn final_hint_starts_when_the_last_query_fails() {
    let mut store = Store::new();
    let root = path(&mut store, "last", MIB);
    let queue = store.queue();
    job(&queue, &root);
    let server = stub(|r| {
        (r.rel() == "v3/chunks/missing" && r.body.is_some())
            .then(|| Action::ReplyAfter(429, TOKEN.into(), 45))
    });
    let time = Time::default();
    let backend = time.engine(&store, &server.base(), ProtocolMode::V3, 1, 10);
    let log = pass(&backend, &store);
    assert_eq!(*time.delays.lock().unwrap(), [45, 45]);
    assert_eq!(log.lines().count(), 4);
    assert!(log.ends_with("status=429 class=transient attempt=1 retry_secs=45\nstockhouse-uploader: INFO uploaded=0 nar_bytes=0 unknown_sizes=0 raw_bytes=0 wire_bytes=0 raw_fallbacks=0\n"));
    let file = queue
        .root()
        .join("pending")
        .join(format!("{}.json", root.hash()));
    let record = stockhouse_ingest::Record::from_json(&fs::read(file).unwrap()).unwrap();
    assert_eq!(record.next_attempt_at, 235);
    assert_eq!(backend.effective_inflight(), 1);
}

fn offered() -> Action {
    reply(200, json!({"versions":[1,2,3],"v3_encodings":["zstd"]}))
}

fn header(bytes: &[u8]) -> &[u8] {
    let h = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    &bytes[4..4 + h]
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-002"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-006"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-008"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-015"))]
#[test]
fn negotiated_small_only_after_verification() {
    for (mode, offer, level) in [
        (ProtocolMode::V3, false, 19),
        (ProtocolMode::Auto, true, 0),
        (ProtocolMode::Auto, true, 3),
        (ProtocolMode::V3, true, 19),
    ] {
        let mut store = Store::new();
        let nar = archive(&[0; 4096]);
        let valid = store.add_bytes("valid", &[], nar.clone());
        let bad = path(&mut store, "bad", 300);
        fs::write(store.dir.join("nar").join(bad.hash().as_str()), "wrong").unwrap();
        let server = stub(move |r| {
            let body = r.body.as_deref()?;
            match r.rel() {
                "protocol" if offer => Some(offered()),
                "v3/nars" => {
                    let rows =
                        SmallBatch::parse_with_encoding(header(body), Some(body.len()), offer)
                            .unwrap();
                    assert_eq!(rows.len(), 1);
                    Some(echo([rows[0].id.to_string()], "verified"))
                }
                _ => None,
            }
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let backend = Time::default()
            .engine(&store, &server.base(), mode, 1, 10)
            .with_zstd_level(level)
            .with_observers(
                Arc::new(|n| assert!(n <= 32 * MIB)),
                Arc::new(move |effort, n| {
                    assert_eq!((effort, n), (level, 4208));
                    observed.fetch_add(1, Ordering::SeqCst);
                }),
            );
        let jobs = [&valid, &bad].map(|p| job(&store.queue(), p));
        let mut report = stockhouse_ingest::UploadReport::default();
        assert_eq!(
            backend.upload_observed(&jobs, &mut report),
            [
                UploadOutcome::Uploaded,
                UploadOutcome::Rejected(format!("{bad}: local NAR does not match its NarHash"))
            ]
        );
        let enabled = offer && level > 0;
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(enabled));
        assert_eq!(count(&server, "protocol"), 1);
        let requests = server.requests();
        let body = requests
            .iter()
            .find(|r| r.rel() == "v3/nars")
            .unwrap()
            .body
            .as_deref()
            .unwrap();
        let payload = &body[4 + header(body).len()..];
        assert_eq!(report.raw_bytes, nar.len() as u64);
        assert_eq!(report.wire_bytes, payload.len() as u64);
        assert_eq!(report.raw_fallbacks, 0);
        if enabled {
            assert!(payload.len() < nar.len());
        } else {
            assert_eq!(payload, nar);
            SmallBatch::parse_header(header(body), Some(body.len())).unwrap();
        }
        assert_eq!(
            fs::read_to_string(store.dir.join("args"))
                .unwrap()
                .lines()
                .filter(|l| l.contains("dump-path"))
                .count(),
            2
        );
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-007"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-011"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-013"))]
#[test]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-017"))]
fn missing_distinct_chunks_and_recipe_reuse_frames() {
    let mut store = Store::new();
    let path = store.add_bytes("repeat", &[], archive(&vec![0; 3 * MIB + 100]));
    let attempts = AtomicUsize::new(0);
    let server = stub(move |r| {
        let body = r.body.as_deref()?;
        match r.rel() {
            "protocol" => Some(offered()),
            "v3/chunks/missing" => {
                let query = ChunkQuery::parse(body).unwrap();
                let entries = query.entries();
                // Only the two retained missing entries are queried again.
                let missing = if attempts.load(Ordering::SeqCst) == 0 {
                    assert_eq!(entries.len(), 3);
                    [entries[0], entries[2]]
                } else {
                    assert_eq!(entries.len(), 2);
                    [entries[0], entries[1]]
                };
                Some(reply(
                    200,
                    json!({"missing":missing.map(|id|id.to_string())}),
                ))
            }
            "v3/chunks" => {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Some(Action::Close);
                }
                let rows =
                    ChunkBody::parse_with_encoding(header(body), Some(body.len()), true).unwrap();
                assert_eq!(rows.len(), 2);
                assert!(rows.iter().all(|r| r.wire_size < r.size));
                Some(echo(rows.iter().map(|r| r.id.to_string()), "stored"))
            }
            _ => None,
        }
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let backend = Time::default()
        .engine(&store, &server.base(), ProtocolMode::Auto, 1, 10)
        .with_observers(
            Arc::new(|n| assert!(n <= 18 * MIB)),
            Arc::new(move |level, _| {
                assert_eq!(level, 3);
                observed.fetch_add(1, Ordering::SeqCst);
            }),
        );
    let mut report = stockhouse_ingest::UploadReport::default();
    assert_eq!(
        backend.upload_observed(&[job(&store.queue(), &path)], &mut report),
        [UploadOutcome::Uploaded]
    );
    let requests = server.requests();
    let bodies = requests
        .iter()
        .filter(|r| r.rel() == "v3/chunks")
        .map(|r| r.body.as_ref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    let body = bodies[0];
    let rows = ChunkBody::parse_with_encoding(header(body), Some(body.len()), true).unwrap();
    assert_eq!(
        report.raw_bytes,
        2 * rows.iter().map(|r| r.size as u64).sum::<u64>()
    );
    assert_eq!(
        report.wire_bytes,
        2 * (body.len() - 4 - header(body).len()) as u64
    );
    assert_eq!(report.raw_fallbacks, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(count(&server, "protocol"), 1);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-012"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-013"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-014"))]
#[test]
fn negotiated_slots_publish_through_verifying_fake() {
    let root = temp_dir();
    let tokens = [root.join("one"), root.join("two")];
    fs::write(&tokens[0], TOKEN).unwrap();
    fs::write(&tokens[1], "synthetic-other-token").unwrap();
    let fake = stockhouse_upload_fake::FakeServer::start(&root, tokens).unwrap();
    fs::write(root.join("control/zstd"), "").unwrap();
    // Match both transfer slots so the fake clock cannot exhaust retries
    // while a sibling rebuild is still running on real time.
    fs::write(root.join("control/rebuild-concurrent"), "2").unwrap();
    for level in [3, 19] {
        let mut store = Store::new();
        let paths = [MIB - 112, 2 * MIB, 3 * MIB]
            .map(|n| store.add_bytes(&format!("level-{level}-{n}"), &[], archive(&vec![level; n])));
        let jobs = paths.each_ref().map(|p| job(&store.queue(), p));
        let peak = Arc::new(AtomicUsize::new(0));
        let seen = peak.clone();
        let active = AtomicUsize::new(0);
        let backend = Time::default()
            .engine(&store, &fake.base(1), ProtocolMode::Auto, 2, 20)
            .with_zstd_level(level)
            .with_observers(
                Arc::new(|bytes| assert!(bytes <= 18 * MIB)),
                Arc::new(move |effort, n| {
                    assert_eq!(level, effort);
                    assert!(n <= MIB);
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    seen.fetch_max(current, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(15));
                    active.fetch_sub(1, Ordering::SeqCst);
                }),
            );
        assert_eq!(
            backend.upload_batch(&jobs),
            vec![UploadOutcome::Uploaded; 3]
        );
        assert!((1..=2).contains(&peak.load(Ordering::SeqCst)));
    }
    let log = fs::read_to_string(root.join("requests.log")).unwrap();
    for route in ["v3/nars", "v3/chunks"] {
        let prefix = format!("POST {route} - 200 bytes=");
        let sizes = log
            .lines()
            .filter_map(|l| l.strip_prefix(&prefix))
            .map(|s| {
                s.split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(!sizes.is_empty());
        assert!(sizes.iter().all(|&n| n < 4096), "{sizes:?}");
    }
    drop(fake);
    fs::remove_dir_all(root).unwrap();
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-017"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-ZSTD-018"))]
#[test]
fn raw_fallback_is_visible_in_pass_summary() {
    let mut store = Store::new();
    let root = store.add_bytes("tiny", &[], vec![1, 2]);
    job(&store.queue(), &root);
    let server = stub(|r| (r.rel() == "protocol" && r.body.is_some()).then(offered));
    let backend = Time::default().engine(&store, &server.base(), ProtocolMode::Auto, 1, 10);
    assert_eq!(
        pass(&backend, &store),
        "stockhouse-uploader: INFO uploaded=1 nar_bytes=2 unknown_sizes=0 raw_bytes=2 wire_bytes=2 raw_fallbacks=1\n"
    );
}
