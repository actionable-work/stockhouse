use std::path::PathBuf;
use std::process::{Command, Stdio};
use stockhouse_proto::{StorePath, UploadId};

const STDERR_LIMIT: usize = 512;

/// One upload attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadJob {
    /// The stable upload identity (an idempotency key for a server).
    pub id: UploadId,
    /// The path to upload.
    pub store_path: StorePath,
    /// Attempts already consumed.
    pub attempts: u32,
}

/// Why a retry is needed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryKind {
    /// A transient failure.
    Transient,
    /// The outcome is unknown (for example a lost reply).
    Uncertain,
    /// The tenant quota is exhausted.
    QuotaExceeded,
}

/// The result of one upload attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UploadOutcome {
    /// Uploaded.
    Uploaded,
    /// Retry later.
    Retry(RetryKind, String),
    /// Not possible yet; retry later without consuming an attempt.
    Deferred(String),
    /// Permanently refused.
    Rejected(String),
}

/// Safe facts kept separate from arbitrary backend diagnostics.
#[derive(Default, Clone, Copy)]
pub struct Observation {
    pub route: &'static str,
    pub status: Option<u16>,
    /// Earliest retry relative to batch start.
    pub retry_floor: std::time::Duration,
    pub nar_bytes: Option<u64>,
}

#[derive(Default)]
pub struct UploadReport {
    /// Decoded v3 payload bytes fully streamed, including retries.
    pub raw_bytes: u64,
    /// Corresponding transmitted payload bytes, excluding framing.
    pub wire_bytes: u64,
    /// Entries sent raw despite enabled compression.
    pub raw_fallbacks: u64,
    pub jobs: std::collections::HashMap<StorePath, Observation>,
    pub warnings: Vec<String>,
    /// Monotonic time spent in the batch, including request-level waits.
    pub elapsed: std::time::Duration,
}

/// An upload backend.
pub trait Uploader {
    /// Attempts one upload.
    fn upload(&self, job: &UploadJob) -> UploadOutcome;

    /// Supply structured diagnostics when supported by the backend.
    fn upload_observed(
        &self,
        jobs: &[UploadJob],
        _report: &mut UploadReport,
    ) -> Vec<UploadOutcome> {
        self.upload_batch(jobs)
    }

    /// Attempts each job, returning one outcome per input in the same order.
    fn upload_batch(&self, jobs: &[UploadJob]) -> Vec<UploadOutcome> {
        jobs.iter().map(|job| self.upload(job)).collect()
    }
}

/// The default backend: nothing is uploaded until a backend is configured.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeferredUploader;

impl Uploader for DeferredUploader {
    fn upload(&self, _job: &UploadJob) -> UploadOutcome {
        UploadOutcome::Deferred(
            "no upload backend configured (set backend = \"server\")".to_owned(),
        )
    }
}

/// A local development backend: `nix copy --to file://…`.
#[derive(Clone, Debug)]
pub struct NixCopyUploader {
    nix: PathBuf,
    destination: String,
}

impl NixCopyUploader {
    /// Uses `nix` to copy into an absolute `file://` destination.
    pub fn new(nix: PathBuf, destination: String) -> Self {
        Self { nix, destination }
    }
}

impl Uploader for NixCopyUploader {
    fn upload(&self, job: &UploadJob) -> UploadOutcome {
        let output = Command::new(&self.nix)
            .args([
                "--extra-experimental-features",
                "nix-command",
                "copy",
                "--to",
            ])
            .arg(&self.destination)
            .arg(job.store_path.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(out) if out.status.success() => UploadOutcome::Uploaded,
            Ok(out) => UploadOutcome::Retry(RetryKind::Transient, bounded(&out.stderr)),
            Err(error) => UploadOutcome::Retry(
                RetryKind::Transient,
                bounded(format!("cannot start nix: {error}").as_bytes()),
            ),
        }
    }
}

fn bounded(bytes: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(&bytes[..bytes.len().min(STDERR_LIMIT)]).into_owned();
    while text.len() > STDERR_LIMIT {
        text.pop();
    }
    text
}

/// `min(base * 2^(attempts-1), max)` for `attempts >= 1`.
pub fn backoff(attempts: u32, base: u64, max: u64) -> u64 {
    let exponent = attempts.saturating_sub(1).min(63);
    base.checked_mul(1u64 << exponent)
        .map_or(max, |delay| delay.min(max))
}
