//! A bounded body pump that permits an early HTTP response while uploading.

use reqwest::header::{CONTENT_LENGTH, RETRY_AFTER};
use std::io::{self, Read};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use tokio::{runtime::Runtime, sync::mpsc};

pub const STREAM_BLOCK: usize = 8 * 1024;

pub struct Reply {
    pub status: u16,
    pub retry_after: Option<String>,
    /// Absent when the reply body could not be read.
    pub body: Option<Vec<u8>>,
}

type Block = io::Result<Vec<u8>>;

/// Awaits the HTTP response independently of the producer. After the response
/// headers or a transport failure, closes the body channel, reads the bounded
/// reply, runs the reader's cleanup callback, and joins the producer. The flag means HTTP pulled the
/// entire declared body from the channel.
pub fn exchange(
    request: reqwest::RequestBuilder,
    reader: impl Read + Send + 'static,
    length: u64,
    limit: usize,
    skip_body: impl FnOnce(u16) -> bool,
    finish_reading: impl FnOnce(),
) -> (Option<Reply>, bool) {
    static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();
    let Some(runtime) = RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
    else {
        finish_reading();
        return (None, false);
    };
    runtime.block_on(async {
        let (send, receive) = mpsc::channel(1);
        let delivery = Arc::new(Mutex::new(Delivery {
            receive: Some(receive),
            remaining: length,
            reply_pending: false,
            waker: None,
        }));
        let producer = tokio::task::spawn_blocking(move || pump(reader, send, length));
        let response = request
            .header(CONTENT_LENGTH, length)
            .body(reqwest::Body::wrap_stream(body_stream(delivery.clone())))
            .send()
            .await;
        let sent = delivery.lock().expect("upload body lock").suspend();
        let reply = match response {
            Ok(response) => Some(collect_reply(response, limit, skip_body).await),
            Err(_) => None,
        };
        complete_reply(&delivery);
        finish_reading();
        let _ = producer.await;
        (reply, sent)
    })
}

struct Delivery {
    receive: Option<mpsc::Receiver<Block>>,
    remaining: u64,
    reply_pending: bool,
    waker: Option<Waker>,
}

impl Delivery {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Block>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let Some(receive) = &mut self.receive else {
            if self.reply_pending {
                self.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            return Poll::Ready(None);
        };
        let next = receive.poll_recv(cx);
        match &next {
            Poll::Pending => self.waker = Some(cx.waker().clone()),
            Poll::Ready(Some(Ok(bytes))) => self.remaining -= bytes.len() as u64,
            Poll::Ready(_) => {}
        }
        next
    }

    fn suspend(&mut self) -> bool {
        // Stop the producer, but keep the HTTP stream pending until we finish
        // reading the reply. A short outgoing body can close the connection.
        self.reply_pending = true;
        self.receive.take();
        self.remaining == 0
    }
}

fn complete_reply(delivery: &Mutex<Delivery>) {
    let waker = {
        let mut delivery = delivery.lock().expect("upload body lock");
        delivery.reply_pending = false;
        delivery.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn body_stream(delivery: Arc<Mutex<Delivery>>) -> impl futures_util::Stream<Item = Block> {
    futures_util::stream::poll_fn(move |cx| delivery.lock().expect("upload body lock").poll(cx))
}

fn pump(mut reader: impl Read, send: mpsc::Sender<Block>, mut remaining: u64) {
    while remaining != 0 && !send.is_closed() {
        let count = remaining.min(STREAM_BLOCK as u64) as usize;
        let mut bytes = vec![0; count];
        if let Err(error) = reader.read_exact(&mut bytes) {
            let _ = send.blocking_send(Err(error));
            return;
        }
        if send.blocking_send(Ok(bytes)).is_err() {
            return;
        }
        remaining -= count as u64;
    }
}

async fn collect_reply(
    mut response: reqwest::Response,
    limit: usize,
    skip_body: impl FnOnce(u16) -> bool,
) -> Reply {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = if skip_body(status) {
        Some(Vec::new())
    } else {
        read_reply(&mut response, limit).await
    };
    Reply {
        status,
        retry_after,
        body,
    }
}

async fn read_reply(response: &mut reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while body.len() <= limit {
        let Some(chunk) = response.chunk().await.ok()? else {
            break;
        };
        let count = chunk.len().min(limit + 1 - body.len());
        body.extend_from_slice(&chunk[..count]);
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Wake;

    #[derive(Default)]
    struct Signal(AtomicBool);

    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[cfg_attr(any(), bloomery("CLIENT-INGEST-V3-014"))]
    #[test]
    fn empty_early_reply_wakes_a_body_already_waiting_for_the_producer() {
        let (_sender, receiver) = mpsc::channel(1);
        let mut delivery = Delivery {
            receive: Some(receiver),
            remaining: 1,
            reply_pending: false,
            waker: None,
        };
        let signal = Arc::new(Signal::default());
        let waker = Waker::from(signal.clone());
        let mut context = Context::from_waker(&waker);
        assert!(delivery.poll(&mut context).is_pending());
        assert!(!delivery.suspend());
        let delivery = Mutex::new(delivery);
        complete_reply(&delivery);
        assert!(signal.0.load(Ordering::Acquire));
        assert!(matches!(
            delivery.lock().unwrap().poll(&mut context),
            Poll::Ready(None)
        ));
    }
}
