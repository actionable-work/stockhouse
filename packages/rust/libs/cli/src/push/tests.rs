use super::*;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const A: &str = "/nix/store/00000000000000000000000000000000-a";
const B: &str = "/nix/store/11111111111111111111111111111111-b";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "push-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join(&A[1..])).unwrap();
        fs::write(root.join(&B[1..]), b"output").unwrap();
        Queue::create(&root.join("queue"), 1).unwrap();
        Self(root)
    }

    fn send(&self, entries: &str) -> Result<()> {
        enqueue(
            &self.0.join("queue"),
            &self.0,
            &paths(&[], entries.as_bytes())?,
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-001"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-007"))]
#[test]
fn arguments_then_stdin_require_acknowledgement() {
    let f = Fixture::new();
    let socket = f.0.join("sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        stream.read_to_string(&mut request).unwrap();
        assert_eq!(request, format!("{A}\n{B}\n"));
        stream.write_all(b"ok\n").unwrap();
        drop(stream);
        let (mut lost, _) = listener.accept().unwrap();
        io::copy(&mut lost, &mut io::sink()).unwrap();
    });
    let batch = paths(&[A.to_owned()], B.as_bytes()).unwrap();
    submit(&socket, &batch).unwrap();
    let missing = submit(&socket, &batch).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::Other);
    assert_eq!(missing.to_string(), "missing queue acknowledgement");
    peer.join().unwrap();
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-002"))]
#[test]
fn reject_invalid_missing_and_symlink_before_any_placement() {
    let f = Fixture::new();
    assert_eq!(f.send("/tmp/result"), Err(INVALID));
    assert_eq!(paths(&[format!("{A}\n{B}")], io::empty()), Err(INVALID));
    let b = f.0.join(&B[1..]);
    fs::remove_file(&b).unwrap();
    assert_eq!(f.send(B), Err("missing or inaccessible store path"));
    symlink(f.0.join(&A[1..]), b).unwrap();
    assert_eq!(f.send(&format!("{A}\n{B}")), Err(INVALID));
    assert_eq!(
        Queue::open(&f.0.join("queue"))
            .unwrap()
            .pending_count()
            .unwrap(),
        0
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-003"))]
#[test]
fn enforce_batch_and_line_limits() {
    assert_eq!(paths(&[], io::empty()), Err(SIZE));
    assert_eq!(paths(&[], &[b'x'; WIDTH + 1][..]), Err(SIZE));
    let full = format!("{A}\n").repeat(LIMIT);
    assert_eq!(paths(&[], full.as_bytes()).unwrap().len(), LIMIT);
    assert_eq!(paths(&[A.into()], full.as_bytes()), Err(SIZE));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-004"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-005"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-006"))]
#[test]
fn reuse_ledger_pending_failed_and_overflow_rules() {
    let f = Fixture::new();
    let q = f.0.join("queue");
    f.send(A).unwrap();
    let name = format!("{}.json", &A[11..43]);
    let pending = q.join("pending").join(&name);
    let initial = fs::read(&pending).unwrap();
    f.send(A).unwrap();
    assert_eq!(fs::read(&pending).unwrap(), initial);
    assert_eq!(f.send(B), Err("queue full or blocked, retry later"));
    assert_eq!(fs::read(q.join("overflow")).unwrap(), b"o");
    let failed = q.join("failed").join(&name);
    fs::rename(&pending, &failed).unwrap();
    assert_eq!(f.send(A), Err("path already failed"));
    assert_eq!(fs::read(&failed).unwrap(), initial);
    let record = format!(
        "{{\"version\":1,\"id\":\"x\",\"store_path\":\"{A}\",\"uploaded_at\":{}}}",
        crate::commands::now()
    );
    fs::write(q.join("done").join(&name), record).unwrap();
    fs::remove_file(failed).unwrap();
    f.send(A).unwrap();
    assert!(!pending.exists());
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-PUSH-007"))]
#[test]
fn unusable_queue_is_an_error() {
    let f = Fixture::new();
    fs::remove_file(f.0.join("queue/FORMAT")).unwrap();
    assert_eq!(f.send(A), Err(UNAVAILABLE));
    assert_eq!(
        submit(&f.0.join("absent"), &[]).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let mut err = Vec::new();
    assert_eq!(run(&["bad".into()], false, &mut err), EXIT_FAILURE);
    assert!(String::from_utf8(err).unwrap().contains(INVALID));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-029"))]
#[test]
fn a_path_left_for_later_is_not_reported_as_queued() {
    let hash = &A[11..43];
    let expired =
        format!("{{\"version\":1,\"id\":\"x\",\"store_path\":\"{A}\",\"uploaded_at\":0}}");
    let cases: [&[(&str, &str, &str)]; 3] = [
        &[("done", ".again", "")],
        &[("done", ".json", &expired)],
        &[("done", ".again", ""), ("failed", ".json", "garbage")],
    ];
    let results = cases.map(|files| {
        let f = Fixture::new();
        // Half of the queue, here its one slot, is taken.
        f.send(B).unwrap();
        for (dir, extension, text) in files {
            let file = format!("queue/{dir}/{hash}{extension}");
            fs::write(f.0.join(file), text).unwrap();
        }
        let result = f.send(A);
        assert!(!f.0.join("queue/overflow").exists());
        assert!(!f.0.join(format!("queue/pending/{hash}.json")).exists());
        result
    });
    assert_eq!(results, [Err("queue full, try again later"); 3]);
}
