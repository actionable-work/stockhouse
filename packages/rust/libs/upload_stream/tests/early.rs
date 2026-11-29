use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use stockhouse_upload_stream::exchange;

struct Reader(Arc<AtomicBool>);

impl Read for Reader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        dst.fill(0);
        Ok(dst.len())
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-014"))]
#[test]
fn early_reply_retains_its_body_and_joins_the_upload_on_an_open_connection() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let (closed, wait_for_client) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut tcp, _) = server.accept().unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            tcp.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        assert!(String::from_utf8_lossy(&headers).contains("content-length: 16777216"));
        let json = br#"{"error":"too_large"}"#;
        let head = format!(
            "HTTP/1.1 413 Too Large\r\nContent-Length: {}\r\n\r\n",
            json.len()
        );
        tcp.write_all(head.as_bytes()).unwrap();
        tcp.write_all(&json[..8]).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        tcp.write_all(&json[8..]).unwrap();
        wait_for_client
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only(std::iter::empty::<reqwest::Certificate>())
        .build()
        .unwrap();
    let dropped = Arc::new(AtomicBool::new(false));
    let request = client
        .put(format!("http://{address}/nar"))
        .timeout(Duration::from_secs(5));
    let (reply, sent) = exchange(
        request,
        Reader(dropped.clone()),
        16 * 1024 * 1024,
        64,
        |_| false,
        || {},
    );
    let reply = reply.unwrap();
    assert_eq!(reply.status, 413);
    assert_eq!(
        reply.body.as_deref(),
        Some(br#"{"error":"too_large"}"#.as_slice())
    );
    assert!(!sent);
    assert!(dropped.load(Ordering::Acquire));
    closed.send(()).unwrap();
    peer.join().unwrap();
}
