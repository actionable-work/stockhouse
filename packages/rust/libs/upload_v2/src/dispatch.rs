use crate::group::{Closure, Group, GroupJobs};
use crate::known::Known;
use crate::outcome::{failure, waiting};
use crate::transfer::{CallAuth, Transfer, V2Transfer};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use stockhouse_auth::{Clock, SystemClock};
use stockhouse_ingest::{RetryKind, UploadJob, UploadOutcome, UploadReport, Uploader};
use stockhouse_proto::StorePath;
use stockhouse_upload::{Negotiator, ServerUploader, parse_closure, query, upload_order};
use stockhouse_wire_v2::ProtocolMode;

/// Chooses one upload protocol for each worker batch.
pub struct ServerBackend {
    pub(crate) v1: ServerUploader,
    pub(crate) negotiator: Negotiator,
    pub(crate) mode: ProtocolMode,
    zstd_level: u8,
    v3: Option<Box<dyn Transfer>>,
    pub(crate) retry_log: Option<fn(&str)>,
    pub(crate) cooldown: std::sync::Mutex<Duration>,
    pub(crate) backoff_max: u64,
    pub(crate) max_inflight: usize,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) started: Instant,
    pub(crate) injected_time: bool,
    pub(crate) sleep: Arc<dyn Fn(Duration) + Send + Sync>,
}

impl ServerBackend {
    pub fn new(v1: ServerUploader, protocol: ProtocolMode, max_inflight: usize) -> Self {
        Self {
            v1,
            negotiator: Negotiator::for_v2(protocol),
            mode: protocol,
            zstd_level: 3,
            v3: None,
            retry_log: None,
            cooldown: Default::default(),
            backoff_max: 3600,
            max_inflight: max_inflight.clamp(1, 16),
            clock: Arc::new(SystemClock),
            started: Instant::now(),
            injected_time: false,
            sleep: Arc::new(std::thread::sleep),
        }
    }

    /// Emit retry notices before sleeping instead of collecting them in the report.
    pub fn with_retry_log(mut self, log: fn(&str)) -> Self {
        self.retry_log = Some(log);
        self
    }

    pub fn with_backoff_max(mut self, seconds: u64) -> Self {
        self.backoff_max = seconds;
        self
    }

    pub fn elapsed(&self) -> Duration {
        if self.injected_time {
            Duration::from_secs(self.clock.now())
        } else {
            self.started.elapsed()
        }
    }

    pub fn effective_inflight(&self) -> usize {
        if self.elapsed() < *self.cooldown.lock().expect("cooldown") {
            (self.max_inflight / 2).max(1)
        } else {
            self.max_inflight
        }
    }

    pub fn with_zstd_level(mut self, level: u8) -> Self {
        self.zstd_level = level;
        self
    }

    /// Provides a transfer engine for protocol v3 selections.
    pub fn with_v3(mut self, engine: impl Transfer + 'static) -> Self {
        self.negotiator = Negotiator::new(self.mode);
        self.v3 = Some(Box::new(engine));
        self
    }

    /// Injects time and the resend wait for component tests.
    #[doc(hidden)]
    pub fn with_time(
        mut self,
        clock: Arc<dyn Clock>,
        sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    ) -> Self {
        self.clock = clock;
        self.injected_time = true;
        self.sleep = sleep;
        self
    }
}

impl Uploader for ServerBackend {
    fn upload(&self, job: &UploadJob) -> UploadOutcome {
        self.upload_batch(std::slice::from_ref(job)).remove(0)
    }

    fn upload_batch(&self, jobs: &[UploadJob]) -> Vec<UploadOutcome> {
        self.upload_observed(jobs, &mut UploadReport::default())
    }

    fn upload_observed(&self, jobs: &[UploadJob], report: &mut UploadReport) -> Vec<UploadOutcome> {
        let start = self.elapsed();
        if jobs.is_empty() {
            return Vec::new();
        }
        match self
            .negotiator
            .selection(self.v1.endpoint(), self.clock.now())
        {
            Ok((1, _)) => self.v1.upload_observed(jobs, report),
            Ok((2, _)) => self.grouped(jobs, &V2Transfer, report, start, 0),
            Ok((3, zstd)) => self.grouped(
                jobs,
                self.v3.as_deref().expect("v3 has its transfer engine"),
                report,
                start,
                if zstd { self.zstd_level } else { 0 },
            ),
            Ok(_) => unreachable!("the negotiator only selects implemented versions"),
            Err(error) => {
                use stockhouse_upload::NegotiationFailure;
                let status = match error {
                    NegotiationFailure::Busy(_) => Some(429),
                    NegotiationFailure::Unavailable(_) => Some(503),
                    NegotiationFailure::Request(stockhouse_upload::RequestFailure::Reply(
                        stockhouse_wire::ReplyError::Unexpected { status },
                    )) => Some(status),
                    NegotiationFailure::Unauthorized => Some(401),
                    _ => None,
                };
                for job in jobs {
                    report.jobs.insert(
                        job.store_path.clone(),
                        stockhouse_ingest::Observation {
                            route: "GET protocol",
                            status,
                            ..Default::default()
                        },
                    );
                }
                let outcome = if error.is_credential_error() {
                    UploadOutcome::Deferred(error.to_string())
                } else {
                    UploadOutcome::Retry(RetryKind::Transient, error.to_string())
                };
                vec![outcome; jobs.len()]
            }
        }
    }
}

impl ServerBackend {
    fn closure(&self, root: &StorePath) -> Result<Closure, UploadOutcome> {
        if !self.v1.queue().store_path_exists(root) {
            return Err(UploadOutcome::Rejected("not in the local store".into()));
        }
        let bytes = query(self.v1.nix(), root, self.v1.endpoint().timeout()).map_err(failure)?;
        let closure = parse_closure(&bytes).map_err(failure)?;
        if closure.len() > self.v1.max_closure_paths() {
            return Err(UploadOutcome::Rejected("closure too large".into()));
        }
        upload_order(&closure, root).map_err(failure)?;
        Ok(closure)
    }

    fn grouped(
        &self,
        jobs: &[UploadJob],
        engine: &dyn Transfer,
        report: &mut UploadReport,
        start: Duration,
        level: u8,
    ) -> Vec<UploadOutcome> {
        let auth = CallAuth::new(start, level);
        let mut known = Known::default();
        let mut outcomes = vec![None; jobs.len()];
        let mut plan = GroupJobs::default();
        for (index, job) in jobs.iter().enumerate() {
            let root = &job.store_path;
            let closure = match self.closure(root) {
                Ok(closure) => closure,
                Err(error) => {
                    outcomes[index] = Some(error);
                    continue;
                }
            };
            if !plan.fits(&closure, self.v1.max_closure_paths()) {
                self.run_group(
                    std::mem::take(&mut plan),
                    &auth,
                    &mut known,
                    &mut outcomes,
                    engine,
                );
                if auth.withdrawn().is_some() {
                    break;
                }
                auth.next_group();
            }
            plan.add(index, root, closure);
        }
        if !plan.is_empty() && auth.withdrawn().is_none() {
            self.run_group(plan, &auth, &mut known, &mut outcomes, engine);
        }
        if auth.withdrawn().is_some() {
            self.negotiator.forget();
        }
        let version = auth.withdrawn().unwrap_or(2);
        *report = auth.report.into_inner().expect("report");
        report.elapsed = self.elapsed().saturating_sub(start);
        self.finish(jobs, outcomes, version)
    }

    fn run_group(
        &self,
        plan: GroupJobs,
        auth: &CallAuth,
        known: &mut Known,
        outcomes: &mut [Option<UploadOutcome>],
        engine: &dyn Transfer,
    ) {
        let GroupJobs { facts, jobs } = plan;
        match Group::new(self, auth, known, facts) {
            Ok(mut group) => {
                group.transfer_engine = engine;
                group.run();
                for job in jobs {
                    let outcome = group.outcome(&job);
                    group.observe_job(&job, &outcome);
                    outcomes[job.index] = Some(outcome);
                }
            }
            Err(error) => {
                for job in jobs {
                    outcomes[job.index] = Some(error.clone());
                }
            }
        }
    }

    fn finish(
        &self,
        jobs: &[UploadJob],
        outcomes: Vec<Option<UploadOutcome>>,
        withdrawn_version: u16,
    ) -> Vec<UploadOutcome> {
        jobs.iter()
            .zip(outcomes)
            .map(|(job, outcome)| match outcome {
                Some(UploadOutcome::Uploaded) if !self.v1.queue().is_uploaded(&job.store_path) => {
                    waiting(&job.store_path)
                }
                Some(outcome) => outcome,
                None => crate::outcome::withdrawn(&job.store_path, withdrawn_version),
            })
            .collect()
    }
}
