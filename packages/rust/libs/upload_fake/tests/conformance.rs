use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Cursor, Read, Write},
    net::{Shutdown, TcpStream},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use stockhouse_chunk::{ChunkId, MAX_RECIPE_SIZE, NarRecipe};
use stockhouse_proto::{Sha256, UploadId};
use stockhouse_test_support::{store_path, temp_dir};
use stockhouse_upload_fake::FakeServer;
use stockhouse_wire::UploadDeclaration;
use stockhouse_wire_v2::{DeclareBatch, IdBatch};
use stockhouse_wire_v3::{ChunkBody, ChunkQuery, CompleteRequest, MAX_V3_BODY, SmallBatch};

struct Fixture {
    server: Option<FakeServer>,
    root: PathBuf,
    client: Client,
    tokens: [PathBuf; 2],
}

impl Fixture {
    fn new() -> Self {
        let root = temp_dir();
        let tokens = [root.join("token-1"), root.join("token-2")];
        for (i, path) in tokens.iter().enumerate() {
            fs::write(path, format!("synthetic-tenant-{}", i + 1)).unwrap();
        }
        let client = Client::builder()
            .no_proxy()
            .tls_certs_only(std::iter::empty::<reqwest::Certificate>())
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let mut test = Self {
            server: None,
            root,
            client,
            tokens,
        };
        test.restart();
        test
    }

    fn server(&self) -> &FakeServer {
        self.server.as_ref().unwrap()
    }

    fn restart(&mut self) {
        drop(self.server.take());
        self.server = Some(FakeServer::start(&self.root, self.tokens.clone()).unwrap());
    }

    fn post(&self, tenant: u8, route: &str) -> RequestBuilder {
        self.client
            .post(format!("{}{route}", self.server().base(tenant)))
            .bearer_auth(format!("synthetic-tenant-{tenant}"))
    }

    fn call(&self, tenant: u8, route: &str, bytes: Vec<u8>, code: u16) -> Value {
        let response = self.post(tenant, route).body(bytes).send().unwrap();
        json_status(response, code)
    }

    fn control(&self, tenant: u8, name: &str, value: &str) {
        let root = if tenant == 1 {
            self.root.clone()
        } else {
            self.root.join("tenant-2")
        };
        fs::write(root.join("control").join(name), value).unwrap();
    }

    fn clear(&self, name: &str) {
        fs::remove_file(self.root.join("control").join(name)).unwrap();
    }

    fn declare(&self, tenant: u8, id: UploadId, path: &str, hash: Sha256, size: u64) -> Value {
        let decl =
            UploadDeclaration::new(store_path(path), hash, size, vec![], None, None).unwrap();
        let mut batch = DeclareBatch::new();
        batch.push(id, decl).unwrap();
        self.call(tenant, "v2/declare", batch.render().unwrap(), 200)["results"][0].clone()
    }

    fn ids(&self, tenant: u8, route: &str, id: UploadId) -> Value {
        self.call(tenant, route, IdBatch::new(vec![id]).unwrap().render(), 200)["results"][0]
            .clone()
    }

    fn put(&self, tenant: u8, payloads: &[&[u8]]) -> Value {
        self.call(tenant, "v3/chunks", framed(payloads), 200)
    }

    fn missing(&self, tenant: u8, ids: &[ChunkId]) -> Value {
        let mut q = ChunkQuery::new();
        for &id in ids {
            q.push(id).unwrap();
        }
        self.call(tenant, "v3/chunks/missing", q.render().unwrap(), 200)["missing"].clone()
    }

    fn complete(&self, tenant: u8, id: UploadId, request: &CompleteRequest, status: u16) -> Value {
        self.call(
            tenant,
            &format!("v3/complete/{id}"),
            request.render(),
            status,
        )
    }

    fn stage(&self, tenant: u8, recipe: &[u8]) -> CompleteRequest {
        let stored = self.put(tenant, &[recipe]);
        assert_eq!(stored["results"][0]["state"], "stored");
        completion(recipe)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.server.take());
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn json_status(response: Response, code: u16) -> Value {
    let actual = response.status().as_u16();
    let text = response.text().unwrap();
    assert_eq!(actual, code, "{text}");
    if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap()
    }
}

fn framed(payloads: &[&[u8]]) -> Vec<u8> {
    let mut body = ChunkBody::new();
    for bytes in payloads {
        body.push(ChunkId::of(bytes), bytes.len()).unwrap();
    }
    let payloads = payloads
        .iter()
        .map(|bytes| Arc::new(bytes.to_vec()))
        .collect();
    let mut reader = body.header().unwrap().reader(payloads);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    bytes
}

fn nar(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    for token in [
        b"nix-archive-1".as_slice(),
        b"(",
        b"type",
        b"regular",
        b"contents",
        contents,
        b")",
    ] {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

fn completion(piece: &[u8]) -> CompleteRequest {
    CompleteRequest::new(piece.len(), vec![ChunkId::of(piece)]).unwrap()
}

fn chunk_recipe(id: ChunkId, len: u32) -> Vec<u8> {
    let mut recipe = b"SHRECIP1C".to_vec();
    recipe.extend(len.to_be_bytes());
    recipe.extend(id.as_bytes());
    recipe
}

fn ready(test: &Fixture, tenant: u8, id: UploadId) -> (CompleteRequest, ChunkId, u64) {
    let content = b"abc";
    let nar = nar(content);
    let size = nar.len() as u64;
    let recipe = NarRecipe::from_nar(nar.as_slice()).unwrap();
    assert_eq!(
        test.declare(tenant, id, "ready", Sha256::digest(&nar), size)["state"],
        "open"
    );
    test.put(tenant, &[content, recipe.bytes()]);
    (completion(recipe.bytes()), ChunkId::of(content), size)
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-001"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-002"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-004"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-006"))]
#[test]
fn tenant_lookup_ignores_foreign_storage_and_size() {
    let test = Fixture::new();
    let content = b"held elsewhere";
    let id = ChunkId::of(content);
    let upload = UploadId::generate();
    assert_eq!(
        test.declare(2, upload, "foreign", Sha256::digest(b"unused"), 1)["state"],
        "open"
    );
    let req = test.stage(2, &chunk_recipe(id, 1));
    let unknown = test.complete(2, upload, &req, 422);
    assert_eq!(
        unknown,
        json!({"error":"missing_chunks","missing":[id.to_string()]})
    );
    test.control(1, "clock", "100");
    test.put(1, &[content]);
    let record = test.root.join("possess/1").join(id.to_string());
    let before = fs::read(&record).unwrap();
    test.control(1, "clock", "110");
    assert_eq!(test.missing(1, &[id]), json!([]));
    assert_eq!(fs::read(record).unwrap(), before);
    assert_eq!(test.missing(2, &[id]), json!([id.to_string()]));
    assert!(!test.root.join("possess/2").join(id.to_string()).exists());
    assert_eq!(test.complete(2, upload, &req, 422), unknown);
    assert_eq!(test.server().content_reads(2), 0);
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-003"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-012"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-013"))]
#[test]
fn stores_are_scoped_charged_and_evict_in_lru_order() {
    let test = Fixture::new();
    let ids = [ChunkId::of(b"aa"), ChunkId::of(b"bb"), ChunkId::of(b"cc")];
    test.control(1, "hold-compaction", "");
    let first = test.put(2, &[b"aa"]);
    test.put(1, &[b"aa"]);
    assert_eq!(test.put(2, &[b"aa"]), first);
    let scoped = |tenant: u8| {
        test.root
            .join(format!("tenant-chunks/{tenant}"))
            .join(ids[0].to_string())
    };
    let inode = |tenant| fs::metadata(scoped(tenant)).unwrap().ino();
    assert_ne!(inode(1), inode(2));
    test.clear("hold-compaction");
    for _ in 0..100 {
        if inode(1) == inode(2) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(inode(1), inode(2));
    assert_eq!(test.put(2, &[b"aa"]), first);
    for _ in 0..100 {
        if inode(1) == inode(2) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(inode(1), inode(2));
    test.control(2, "clock", "100");
    test.control(2, "staging-bytes", "4");
    let second = test.put(2, &[b"aa", b"bb"]);
    for (id, bytes) in ids.into_iter().zip([b"aa", b"bb"]).take(2) {
        assert_eq!(
            fs::read(test.root.join("tenant-chunks/2").join(id.to_string())).unwrap(),
            bytes
        );
        let meta: Value = serde_json::from_slice(
            &fs::read(test.root.join("possess/2").join(id.to_string())).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["size"], 2);
    }
    assert!(
        second["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["state"] == "stored")
    );
    assert_eq!(test.missing(2, &ids[..2]), json!([]));
    assert_eq!(test.put(2, &[b"cc"])["results"][0]["state"], "stored");
    assert_eq!(test.missing(2, &ids), json!([ids[0].to_string()]));
    assert_eq!(
        test.put(2, &[b"too large for staging"])["results"][0]["error"],
        "staging_full"
    );
    test.control(1, "capacity-full", "");
    for (tenant, payload) in [(1, b"aa".as_slice()), (2, b"aa"), (2, b"new")] {
        assert_eq!(
            test.call(tenant, "v3/chunks", framed(&[payload]), 503),
            json!({"error":"unavailable"})
        );
    }
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-005"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-007"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-008"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-009"))]
#[test]
fn completion_checks_admission_geometry_and_nar_in_order() {
    let test = Fixture::new();
    let upload = UploadId::generate();
    let route = format!("v3/complete/{upload}");
    test.control(1, "rebuild-limit", "");
    assert_eq!(
        test.call(1, &route, b"malformed".to_vec(), 400),
        json!({"error":"bad_request"})
    );
    let absent = CompleteRequest::new(14, vec![ChunkId::of(b"absent")]).unwrap();
    assert_eq!(
        test.complete(1, upload, &absent, 404),
        json!({"error":"unknown_upload"})
    );
    test.declare(1, upload, "invalid", Sha256::digest(b"unused"), 2);
    assert_eq!(test.complete(1, upload, &absent, 429), Value::Null);
    test.clear("rebuild-limit");
    assert_eq!(
        test.complete(1, upload, &absent, 422)["error"],
        "missing_chunks"
    );
    let chunk = ChunkId::of(b"x");
    let req = test.stage(1, &chunk_recipe(chunk, 2));
    let geometry = CompleteRequest::new(14, req.pieces().to_vec()).unwrap();
    assert_eq!(
        test.complete(1, upload, &geometry, 400)["error"],
        "bad_request"
    );
    let grammar = test.stage(1, b"bad recipe text");
    assert_eq!(
        test.complete(1, upload, &grammar, 400)["error"],
        "bad_request"
    );
    assert_eq!(
        test.complete(1, upload, &req, 422)["error"],
        "missing_chunks"
    );
    test.put(1, &[b"x"]);
    assert_eq!(test.complete(1, upload, &req, 400)["error"], "bad_request");
    let req = test.stage(1, &chunk_recipe(chunk, 1));
    assert_eq!(
        test.complete(1, upload, &req, 400)["error"],
        "verification_failed"
    );
    assert_eq!(test.server().content_reads(1), 0);
    let chunk = ChunkId::of(b"xy");
    test.put(1, &[b"xy"]);
    let req = test.stage(1, &chunk_recipe(chunk, 2));
    assert_eq!(
        test.complete(1, upload, &req, 400)["error"],
        "verification_failed"
    );
    assert_eq!(test.server().content_reads(1), 1);
    let wrong_hash = UploadId::generate();
    let actual = nar(b"x");
    test.declare(
        1,
        wrong_hash,
        "wrong-hash",
        Sha256::digest(b"wrong"),
        actual.len() as u64,
    );
    let recipe = NarRecipe::from_nar(actual.as_slice()).unwrap();
    let req = test.stage(1, recipe.bytes());
    assert_eq!(
        test.complete(1, wrong_hash, &req, 400)["error"],
        "verification_failed"
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-016"))]
#[test]
fn forgotten_chunks_are_missing_until_sent_again() {
    let test = Fixture::new();
    let id = UploadId::generate();
    let content = b"abc";
    let archive = nar(content);
    let recipe = NarRecipe::from_nar(archive.as_slice()).unwrap();
    let (req, chunk, _) = ready(&test, 1, id);
    let piece = req.pieces()[0];
    let forgotten = |held: ChunkId| json!({"error":"missing_chunks","missing":[held.to_string()]});

    for (held, bytes) in [
        (chunk, content.as_slice()),
        (piece, recipe.bytes()),
        (chunk, content.as_slice()),
    ] {
        test.control(1, &format!("forget-chunk-{held}"), "");
        assert_eq!(test.missing(1, &[chunk, piece]), json!([held.to_string()]));
        assert_eq!(test.complete(1, id, &req, 422), forgotten(held));
        assert_eq!(test.put(1, &[bytes])["results"][0]["state"], "stored");
        assert_eq!(test.missing(1, &[chunk, piece]), json!([]));
    }
    assert_eq!(test.complete(1, id, &req, 200)["state"], "verified");

    // Verified content answers for chunks staging has forgotten.
    for held in [chunk, piece] {
        test.control(1, &format!("forget-chunk-{held}"), "");
    }
    assert_eq!(test.missing(1, &[chunk, piece]), json!([]));
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-010"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-011"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-018"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-019"))]
#[test]
fn pins_admission_and_durable_verification_survive_repeats() {
    let mut test = Fixture::new();
    let id = UploadId::generate();
    test.control(1, "clock", "1000");
    let (req, chunk, size) = ready(&test, 1, id);
    let second = UploadId::generate();
    test.declare(1, second, "second", Sha256::digest(b"anything"), size);
    test.control(1, "hold-rebuild", "");
    test.control(1, "verifying-once", "");
    let initial = test
        .post(1, &format!("v3/complete/{id}"))
        .body(req.render())
        .send()
        .unwrap();
    assert_eq!(initial.headers()["Retry-After"], "1");
    assert_eq!(json_status(initial, 202), json!({"state":"verifying"}));
    let charge = test.server().rebuild_charge(1);
    assert_eq!(charge, size + req.recipe_size() as u64);
    assert_eq!(test.ids(1, "v2/status", id)["state"], "open");
    let unauthorized = test
        .post(1, &format!("v3/complete/{second}"))
        .body(req.render())
        .send()
        .unwrap();
    assert_eq!(unauthorized.headers()["Retry-After"], "1");
    assert_eq!(unauthorized.status(), 429);
    assert_eq!(test.complete(1, id, &req, 202)["state"], "verifying");
    assert_eq!(test.server().rebuild_charge(1), charge);
    test.control(1, "rate-limit", "");
    assert_eq!(test.complete(1, id, &req, 202)["state"], "verifying");
    assert_eq!(
        test.call(1, &format!("v3/complete/{id}"), b"malformed".to_vec(), 400)["error"],
        "bad_request"
    );
    assert_eq!(test.server().rebuild_charge(1), charge);
    test.clear("rate-limit");
    test.control(1, "evict-before-rebuild", "");
    for held in [chunk, req.pieces()[0]] {
        test.control(1, &format!("forget-chunk-{held}"), "");
    }
    assert_eq!(test.missing(1, &[chunk, req.pieces()[0]]), json!([]));
    test.clear("hold-rebuild");
    await_verified(&test, id, &req);
    assert_eq!(test.server().content_reads(1), 1);
    test.restart();
    assert_eq!(test.ids(1, "v2/status", id)["state"], "verified");
    assert_eq!(test.complete(1, id, &req, 200)["state"], "verified");
    assert_eq!(test.server().content_reads(1), 0);
    assert_eq!(test.ids(1, "v2/publish", id)["state"], "published");
    assert_eq!(test.complete(1, id, &req, 200)["state"], "published");
}

fn await_verified(test: &Fixture, id: UploadId, req: &CompleteRequest) {
    for _ in 0..100 {
        let response = test
            .post(1, &format!("v3/complete/{id}"))
            .body(req.render())
            .send()
            .unwrap();
        if response.status() == 200 {
            assert_eq!(json_status(response, 200), json!({"state":"verified"}));
            return;
        }
        assert_eq!(response.status(), 202);
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("admitted rebuild did not verify");
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-010"))]
#[test]
fn a_lost_pinned_chunk_is_unavailable() {
    let test = Fixture::new();
    let id = UploadId::generate();
    let (req, chunk, _) = ready(&test, 1, id);
    fs::remove_file(test.root.join("tenant-chunks/1").join(chunk.to_string())).unwrap();
    assert_eq!(
        test.complete(1, id, &req, 503),
        json!({"error":"unavailable"})
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-014"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-015"))]
#[test]
fn framed_caps_and_dropped_prefix_are_enforced() {
    let test = Fixture::new();
    let mut stream = raw(&test, MAX_V3_BODY + 1);
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 413"), "{reply}");
    let framed = framed(&[b"aa", b"bb"]);
    let mut stream = raw(&test, framed.len());
    stream.write_all(&framed[..framed.len() - 1]).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert!(reply.is_empty(), "{reply:?}");
    let ids = [ChunkId::of(b"aa"), ChunkId::of(b"bb")];
    assert_eq!(test.missing(1, &ids), json!([ids[1].to_string()]));
    for (limit, expected) in [(framed.len() + 1, 400), (MAX_V3_BODY + 1, 413)] {
        let extra = std::io::repeat(0).take((limit - framed.len()) as u64);
        let response = test
            .post(1, "v3/chunks")
            .body(Body::new(Cursor::new(framed.clone()).chain(extra)))
            .send()
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(test.missing(1, &ids), json!([]));
}

fn raw(test: &Fixture, size: usize) -> TcpStream {
    let base = test.server().base(1);
    let address = base
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap();
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream, "POST /t/1/v3/chunks HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer synthetic-tenant-1\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n").unwrap();
    stream
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-019"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-020"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-021"))]
#[test]
fn per_tenant_limits_and_path_presence_remain_isolated() {
    let mut test = Fixture::new();
    let id = UploadId::generate();
    let (req, _, size) = ready(&test, 1, id);
    assert_eq!(test.complete(1, id, &req, 200)["state"], "verified");
    assert_eq!(test.ids(1, "v2/publish", id)["state"], "published");
    let second = UploadId::generate();
    let nar = nar(b"abc");
    assert_eq!(
        test.declare(2, second, "ready", Sha256::digest(&nar), size)["state"],
        "open"
    );
    assert_eq!(
        test.complete(2, second, &req, 422)["error"],
        "missing_chunks"
    );
    let mut batch = SmallBatch::new();
    batch.push(second, nar.len()).unwrap();
    let mut reader = batch.header().unwrap().reader(vec![Arc::new(nar)]);
    let mut body = Vec::new();
    reader.read_to_end(&mut body).unwrap();
    assert_eq!(
        test.call(2, "v3/nars", body, 200)["results"][0]["state"],
        "verified"
    );
    test.restart();
    assert_eq!(test.ids(2, "v2/status", second)["state"], "verified");
    test.control(1, "rate-limit", "");
    let query = format!(
        r#"{{"version":3,"chunks":["{}"]}}"#,
        ChunkId::of(b"unknown")
    );
    let response = test
        .post(1, "v3/chunks/missing")
        .body(query.clone())
        .send()
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["Retry-After"], "1");
    assert_eq!(
        test.post(2, "v3/chunks/missing")
            .body(query)
            .send()
            .unwrap()
            .status(),
        200
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-017"))]
#[test]
fn staging_retains_an_admitted_nar_and_the_full_recipe_allowance() {
    use stockhouse_chunk::RECIPE_PIECE;

    let test = Fixture::new();
    let id = UploadId::generate();
    test.declare(
        1,
        id,
        "staging-floor",
        Sha256::digest(b"unused"),
        RECIPE_PIECE as u64,
    );
    assert_eq!(
        test.server().staging_allowance(1),
        (RECIPE_PIECE + MAX_RECIPE_SIZE) as u64
    );
    let piece_count = MAX_RECIPE_SIZE / RECIPE_PIECE;
    let mut ids = Vec::new();
    for group in (0..=piece_count).collect::<Vec<_>>().chunks(16) {
        let pieces: Vec<_> = group
            .iter()
            .map(|&index| {
                let mut piece = vec![0; RECIPE_PIECE];
                piece[..8].copy_from_slice(&index.to_be_bytes());
                ids.push(ChunkId::of(&piece));
                piece
            })
            .collect();
        let payloads = pieces.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let response = test.put(1, &payloads);
        assert!(
            response["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["state"] == "stored")
        );
    }
    assert_eq!(test.missing(1, &ids), json!([]));
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-SERVER-018"))]
#[test]
fn asynchronous_verification_failure_is_returned_without_a_second_rebuild() {
    let test = Fixture::new();
    let id = UploadId::generate();
    let archive = nar(b"abc");
    test.declare(
        1,
        id,
        "async-invalid",
        Sha256::digest(b"wrong"),
        archive.len() as u64,
    );
    let recipe = NarRecipe::from_nar(archive.as_slice()).unwrap();
    test.put(1, &[b"abc"]);
    let req = test.stage(1, recipe.bytes());
    test.control(1, "verifying-once", "");
    assert_eq!(test.complete(1, id, &req, 202)["state"], "verifying");
    let route = format!("v3/complete/{id}");
    let mut failed = false;
    for _ in 0..200 {
        let result = test.post(1, &route).body(req.render()).send().unwrap();
        if result.status() == 400 {
            assert_eq!(
                json_status(result, 400),
                json!({"error":"verification_failed"})
            );
            failed = true;
            break;
        }
        assert_eq!(result.status(), 202);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(failed);
    assert_eq!(
        test.complete(1, id, &req, 400)["error"],
        "verification_failed"
    );
    assert_eq!(test.ids(1, "v2/status", id)["error"], "verification_failed");
    assert_eq!(test.server().content_reads(1), 1);
}

fn compressed(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0; bytes.len() - 1];
    // SAFETY: live, separate slices with their actual capacities.
    let len = unsafe {
        zstd_sys::ZSTD_compress(
            out.as_mut_ptr().cast(),
            out.len(),
            bytes.as_ptr().cast(),
            bytes.len(),
            3,
        )
    };
    assert!(len < bytes.len());
    out.truncate(len);
    out
}

fn mixed(header: stockhouse_wire_v3::FramedHeader, wire: Vec<Vec<u8>>) -> Vec<u8> {
    let mut body = vec![];
    header
        .reader(wire.into_iter().map(Arc::new).collect())
        .read_to_end(&mut body)
        .unwrap();
    body
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-001"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-014"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-015"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-016"))]
#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-017"))]
#[test]
fn both_routes_isolate_failed_entries() {
    let f = Fixture::new();
    let mut chunks = ChunkBody::new();
    let mut small = SmallBatch::new();
    let mut cw = vec![];
    let mut sw = vec![];
    let mut ids = vec![];
    let mut uploads = vec![];
    for i in 0..5u8 {
        let data = vec![i; 4096];
        let archive = nar(&data);
        let id = ChunkId::of(&data);
        let upload = UploadId::generate();
        ids.push(id);
        uploads.push(upload);
        let hash = if i == 3 {
            Sha256::digest(b"wrong")
        } else {
            Sha256::digest(&archive)
        };
        let size = archive.len() as u64 + u64::from(i == 4);
        f.declare(1, upload, &format!("mixed-{i}"), hash, size);
        let (chunk, nar) = match i {
            0 => (data.clone(), archive.clone()),
            1 => (vec![0; 14], vec![0; 14]),
            3 | 4 => (compressed(&[42; 4096]), compressed(&archive)),
            _ => (compressed(&data), compressed(&archive)),
        };
        chunks.push_wire(id, data.len(), chunk.len()).unwrap();
        small.push_wire(upload, archive.len(), nar.len()).unwrap();
        cw.push(chunk);
        sw.push(nar);
    }
    let body = mixed(chunks.header().unwrap(), cw);
    f.call(1, "v3/chunks", body.clone(), 400);
    assert_eq!(f.missing(1, &ids).as_array().unwrap().len(), 5);
    f.control(1, "zstd", "");
    let c = f.call(1, "v3/chunks", body, 200);
    let n = f.call(1, "v3/nars", mixed(small.header().unwrap(), sw), 200);
    for i in 0..5 {
        let status = f.ids(1, "v2/status", uploads[i]);
        assert_eq!(c["results"][i]["id"], ids[i].to_string());
        assert_eq!(n["results"][i]["id"], uploads[i].to_string());
        if i == 0 || i == 2 {
            assert_eq!(c["results"][i]["state"], "stored");
            assert_eq!(n["results"][i]["state"], "verified");
            assert_eq!(status["state"], "verified");
        } else {
            assert_eq!(c["results"][i]["error"], "hash_mismatch");
            assert_eq!(n["results"][i]["error"], "verification_failed");
            assert_eq!(status["error"], "verification_failed");
        }
    }
    assert_eq!(
        f.missing(1, &ids),
        json!([ids[1].to_string(), ids[3].to_string(), ids[4].to_string()])
    );
}

#[cfg_attr(any(), bloomery("CLIENT-PROTO-ZSTD-009"))]
#[test]
fn decoded_budget_rejects_the_whole_request_before_storage() {
    let f = Fixture::new();
    f.control(1, "zstd", "");
    let ids = (0..33).map(|i| ChunkId::of(&[i])).collect::<Vec<_>>();
    let mut rows = vec![json!({"id":ids[0].to_string(),"size":1})];
    rows.extend(
        ids[1..]
            .iter()
            .map(|id| json!({"id":id.to_string(),"size":1048576,"enc":"zstd","len":1})),
    );
    let header = json!({"version":3,"chunks":rows}).to_string();
    let mut body = (header.len() as u32).to_be_bytes().to_vec();
    body.extend(header.as_bytes());
    body.extend([0; 33]);
    f.call(1, "v3/chunks", body, 400);
    assert_eq!(f.missing(1, &ids).as_array().unwrap().len(), 33);
    let mut stream = raw(&f, MAX_V3_BODY + 1);
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 413"));
}
