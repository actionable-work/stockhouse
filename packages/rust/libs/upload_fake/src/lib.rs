//! Loopback-only fixture for the public Stockhouse upload and lease protocols.

mod complete;
mod decode;
mod staging;
mod v3;

use crate::http::{Body, Reply, bad, empty, json_reply, respond};
use bytes::Bytes;
use hyper::{
    Request,
    body::Incoming,
    header::{AUTHORIZATION, CONTENT_LENGTH},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use state::Tenant;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};
use stockhouse_upload_fake_core::{http, legacy, state};
use tokio::{net::TcpListener, sync::oneshot};

struct Service {
    tenants: [Arc<Tenant>; 2],
    tokens: [PathBuf; 2],
    started: Instant,
}

impl Service {
    fn open(root: &Path, tokens: [PathBuf; 2]) -> io::Result<Self> {
        fs::create_dir_all(root.join("chunks"))?;
        Ok(Self {
            tenants: [
                Arc::new(Tenant::open(root, 1)?),
                Arc::new(Tenant::open(root, 2)?),
            ],
            tokens,
            started: Instant::now(),
        })
    }

    fn authorized(&self, index: usize, request: &Request<Incoming>) -> bool {
        let Ok(token) = fs::read_to_string(&self.tokens[index]) else {
            return false;
        };
        let token = token.trim();
        !token.is_empty()
            && request.headers().get(AUTHORIZATION).is_some_and(|header| {
                header.as_bytes().strip_prefix(b"Bearer ") == Some(token.as_bytes())
            })
    }

    async fn request(&self, request: Request<Incoming>, written: v3::Written) -> Reply {
        let Some((index, route)) = tenant_route(request.uri().path()) else {
            return empty(404);
        };
        let verb = request.method().as_str();
        let tenant = &self.tenants[index];
        if verb == "GET" && route == "nix-cache-info" {
            return Ok(respond(
                200,
                "text/plain",
                Bytes::from_static(b"StoreDir: /nix/store\n"),
            ));
        }
        if route.is_empty() || route.ends_with(".narinfo") {
            return empty(404);
        }
        if let Some(reply) = self.before_body(tenant, index, &request, verb, route) {
            return reply;
        }
        if verb == "GET" && route == "protocol" {
            tenant.log("requests.log", format_args!("GET protocol - 200"));
            let v2 = self.tenants[0].control("v2-only");
            if !v2 && tenant.control("zstd") {
                return json_reply(200, json!({"versions":[1,2,3],"v3_encodings":["zstd"]}));
            }
            return json_reply(
                200,
                json!({"versions": if v2 { vec![1, 2] } else { vec![1, 2, 3] }}),
            );
        }
        let (parts, incoming) = request.into_parts();
        let verb = parts.method.as_str();
        let (_, route) = tenant_route(parts.uri.path()).expect("already routed");
        let len = parts
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse().ok());
        let body = Body::new(incoming, len);
        if route.starts_with("v3/") && verb == "POST" {
            v3::handle(tenant.clone(), route, body, &written).await
        } else {
            legacy::handle(tenant, verb, route, body, self.started).await
        }
    }

    fn before_body(
        &self,
        tenant: &Tenant,
        index: usize,
        request: &Request<Incoming>,
        verb: &str,
        route: &str,
    ) -> Option<Reply> {
        let control = &self.tenants[0];
        let new = route.starts_with("v3/");
        let withdraw =
            control.control("v1-only") && (route == "protocol" || route.starts_with("v2/") || new);
        let status = if !self.authorized(index, request) {
            401
        } else if tenant.control("down") {
            503
        } else if withdraw || (new && control.control("v2-only")) {
            404
        } else if new && control.control("refuse-v3") {
            403
        } else if proxy_capped(control, request) {
            413
        } else {
            return None;
        };
        tenant.log("requests.log", format_args!("{verb} {route} - {status}"));
        Some(match status {
            503 => bad(503, "unavailable"),
            413 => Ok(respond(
                413,
                "text/plain",
                Bytes::from_static(b"proxy body limit"),
            )),
            _ => empty(status),
        })
    }
}

fn tenant_route(path: &str) -> Option<(usize, &str)> {
    path.strip_prefix("/t/1/")
        .map(|route| (0, route))
        .or_else(|| path.strip_prefix("/t/2/").map(|route| (1, route)))
}

fn proxy_capped(tenant: &Tenant, request: &Request<Incoming>) -> bool {
    let length = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    length
        .zip(tenant.number("body-cap"))
        .is_some_and(|(n, cap)| n > cap)
}

async fn serve(listener: TcpListener, service: Arc<Service>) {
    while let Ok((stream, _)) = listener.accept().await {
        let service = service.clone();
        tokio::spawn(async move {
            let written = v3::Written::default();
            let handler = service_fn(|request| service.request(request, written.clone()));
            let _ = http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), handler)
                .await;
            let stored = std::mem::take(&mut *written.lock().expect("written chunks"));
            while !stored.is_empty() && service.tenants[0].control("hold-compaction") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            for (tenant, id) in stored {
                staging::compact(&service.tenants[usize::from(tenant - 1)], id);
            }
        });
    }
}

/// Synchronous component-test handle with a private loopback listener.
pub struct FakeServer {
    address: std::net::SocketAddr,
    service: Arc<Service>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl FakeServer {
    pub fn start(root: &Path, tokens: [PathBuf; 2]) -> io::Result<Self> {
        let service = Arc::new(Service::open(root, tokens)?);
        let (ready, receive) = std::sync::mpsc::sync_channel(0);
        let (stop, stopped) = oneshot::channel();
        let worker = launch("127.0.0.1:0", service.clone(), ready, stopped);
        let address = receive.recv().map_err(io::Error::other)??;
        Ok(Self {
            address,
            service,
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    pub fn base(&self, tenant: u8) -> String {
        format!("http://{}/t/{tenant}/", self.address)
    }

    pub fn content_reads(&self, tenant: u8) -> usize {
        self.tenant(tenant).counters.reads.load(Ordering::Relaxed)
    }

    pub fn rebuild_charge(&self, tenant: u8) -> u64 {
        self.tenant(tenant).data().charged
    }

    pub fn staging_allowance(&self, tenant: u8) -> u64 {
        let tenant = self.tenant(tenant);
        tenant.staging_limit(&tenant.data())
    }

    pub fn peak_transfers(&self, tenant: u8) -> usize {
        self.tenant(tenant).counters.peak.load(Ordering::Relaxed)
    }

    fn tenant(&self, tenant: u8) -> &Tenant {
        &self.service.tenants[usize::from(tenant - 1)]
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn launch(
    bind: &'static str,
    service: Arc<Service>,
    ready: std::sync::mpsc::SyncSender<io::Result<std::net::SocketAddr>>,
    stop: oneshot::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        runtime().expect("fake runtime").block_on(async move {
            let listener = match TcpListener::bind(bind).await {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            if ready.send(listener.local_addr()).is_ok() {
                tokio::select! {
                    () = serve(listener, service) => {}
                    _ = stop => {}
                }
            }
        })
    })
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
}

/// Entry point for the VM fixture binary.
pub fn main(args: Vec<String>) -> ExitCode {
    let [_, token] = args.as_slice() else {
        return ExitCode::FAILURE;
    };
    let root = Path::new("/var/lib/stockhouse-fake");
    let tokens = [PathBuf::from(token), root.join("tenant-2-token")];
    let result = runtime().and_then(|runtime| {
        runtime.block_on(async {
            let service = Arc::new(Service::open(root, tokens)?);
            let listener = TcpListener::bind("127.0.0.1:8486").await?;
            serve(listener, service).await;
            Ok(())
        })
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("stockhouse upload fixture: {error}");
            ExitCode::FAILURE
        }
    }
}
