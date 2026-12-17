//! Resumable chunked and batched small NAR transfers over the v2 control plane.

mod chunked;
mod complete;
mod dispatch;
mod encode;
mod request;
mod small;
mod window;

use std::sync::Arc;
use stockhouse_ingest::{RetryKind, UploadJob, UploadOutcome, Uploader};
use stockhouse_upload::ServerUploader;
use stockhouse_upload_v2::{SendPath, TransferResult};
use stockhouse_wire_v2::ProtocolMode;

#[derive(Clone)]
struct PayloadObserver {
    payload: Arc<dyn Fn(usize) + Send + Sync>,
    encoding: Arc<dyn Fn(u8, usize) + Send + Sync>,
}

pub struct ServerBackend(stockhouse_upload_v2::ServerBackend);

impl ServerBackend {
    pub fn new(v1: ServerUploader, protocol: ProtocolMode, max_inflight: usize) -> Self {
        Self(
            stockhouse_upload_v2::ServerBackend::new(v1, protocol, max_inflight)
                .with_v3(dispatch::Dispatcher::default()),
        )
    }

    /// Set effort for negotiated v3 frames. Zero disables compression.
    pub fn with_zstd_level(self, level: u8) -> Self {
        Self(self.0.with_zstd_level(level))
    }

    /// Stream request warnings before waiting on the server.
    pub fn with_retry_log(self, log: fn(&str)) -> Self {
        Self(self.0.with_retry_log(log))
    }

    pub fn with_backoff_max(self, seconds: u64) -> Self {
        Self(self.0.with_backoff_max(seconds))
    }

    pub fn effective_inflight(&self) -> usize {
        self.0.effective_inflight()
    }

    /// Reports a conservative bound on live payloads in a transfer slot.
    #[doc(hidden)]
    pub fn with_payload_observer(self, observe: Arc<dyn Fn(usize) + Send + Sync>) -> Self {
        self.with_observers(observe, Arc::new(|_, _| {}))
    }

    #[doc(hidden)]
    pub fn with_observers(
        self,
        payload: Arc<dyn Fn(usize) + Send + Sync>,
        encoding: Arc<dyn Fn(u8, usize) + Send + Sync>,
    ) -> Self {
        Self(self.0.with_v3(dispatch::Dispatcher {
            observe: Some(PayloadObserver { payload, encoding }),
        }))
    }

    #[doc(hidden)]
    pub fn with_time(
        self,
        clock: std::sync::Arc<dyn stockhouse_auth::Clock>,
        sleep: std::sync::Arc<dyn Fn(std::time::Duration) + Send + Sync>,
    ) -> Self {
        Self(self.0.with_time(clock, sleep))
    }
}

impl Uploader for ServerBackend {
    fn upload(&self, job: &UploadJob) -> UploadOutcome {
        self.0.upload(job)
    }

    fn upload_observed(
        &self,
        jobs: &[UploadJob],
        report: &mut stockhouse_ingest::UploadReport,
    ) -> Vec<UploadOutcome> {
        self.0.upload_observed(jobs, report)
    }

    fn upload_batch(&self, jobs: &[UploadJob]) -> Vec<UploadOutcome> {
        self.0.upload_batch(jobs)
    }
}

fn retry(path: SendPath<'_>, kind: RetryKind, why: impl std::fmt::Display) -> TransferResult {
    TransferResult::Ended(UploadOutcome::Retry(
        kind,
        format!("{}: {why}", path.info.path),
    ))
}

fn transient(path: SendPath<'_>, why: impl std::fmt::Display) -> TransferResult {
    retry(path, RetryKind::Transient, why)
}

fn rejected(path: SendPath<'_>, why: &str) -> TransferResult {
    TransferResult::Ended(UploadOutcome::Rejected(format!(
        "{}: {why}",
        path.info.path
    )))
}

fn mark_sent(
    ctx: &stockhouse_upload_v2::GroupCtx<'_>,
    path: SendPath<'_>,
) -> Result<(), TransferResult> {
    if !path.entry.nar_sent {
        ctx.queue()
            .mark_nar_sent(&path.info.path, path.entry)
            .map_err(|error| transient(path, error))?;
    }
    Ok(())
}
