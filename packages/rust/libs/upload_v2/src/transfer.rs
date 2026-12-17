use crate::dispatch::ServerBackend;
use crate::group::{Group, Stage, Work};
use reqwest::{Method, header::CONTENT_TYPE};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex, mpsc};
use stockhouse_credentials::Secret;
use stockhouse_ingest::{Observation, Queue, RetryKind, UploadEntry, UploadOutcome, UploadReport};
use stockhouse_proto::{ServedIntegrity, StorePath, UploadId};
use stockhouse_upload::{
    ClosureEntry, Dump, DumpFailure, RequestFailure, ServerEndpoint, classified_stream, nar_timeout,
};
use stockhouse_wire::UploadRefusal;
use stockhouse_wire_v2::{MAX_NAR_REPLY, NarReply, UploadState, nar_path, parse_nar_reply};

#[derive(Default)]
struct Stop {
    withdrawn: Option<u16>,
    v3_refused: bool,
    narrowed: bool,
    credential_error: Option<String>,
}

#[derive(Default)]
pub(crate) struct CallAuth {
    zstd_level: u8,
    pub(crate) report: Mutex<UploadReport>,
    pub(crate) paths: Mutex<std::collections::HashMap<StorePath, Observation>>,
    start: std::time::Duration,
    stop: Mutex<Stop>,
    invalidations: Mutex<Vec<(Secret, bool)>>,
}

impl CallAuth {
    pub(crate) fn new(start: std::time::Duration, zstd_level: u8) -> Self {
        Self {
            start,
            zstd_level,
            ..Self::default()
        }
    }

    pub(crate) fn observe(
        &self,
        path: &StorePath,
        route: &'static str,
        status: Option<u16>,
        retry_floor: std::time::Duration,
    ) {
        self.paths.lock().expect("observations").insert(
            path.clone(),
            Observation {
                route,
                status,
                retry_floor,
                nar_bytes: None,
            },
        );
    }

    pub(crate) fn stopped(&self) -> bool {
        let stop = self.stop.lock().expect("stop lock");
        stop.withdrawn.is_some() || stop.credential_error.is_some()
    }

    pub(crate) fn withdrawn(&self) -> Option<u16> {
        self.stop.lock().expect("stop lock").withdrawn
    }

    pub(crate) fn withdraw(&self) {
        self.stop
            .lock()
            .expect("stop lock")
            .withdrawn
            .get_or_insert(2);
    }

    pub(crate) fn credential_error(&self) -> Option<String> {
        self.stop
            .lock()
            .expect("stop lock")
            .credential_error
            .clone()
    }

    pub(crate) fn stop_credential(&self, error: String) {
        self.stop
            .lock()
            .expect("stop lock")
            .credential_error
            .get_or_insert(error);
    }

    pub(crate) fn next_group(&self) {
        self.paths.lock().expect("observations").clear();
        let mut stop = self.stop.lock().expect("stop lock");
        stop.credential_error = None;
        stop.narrowed = false;
    }

    pub(crate) fn read(&self, endpoint: &ServerEndpoint) -> Option<Secret> {
        if self.stopped() {
            return None;
        }
        match endpoint.credential() {
            Ok(secret) => Some(secret),
            Err(error) => {
                self.stop_credential(format!("credential unavailable: {error}"));
                None
            }
        }
    }

    pub(crate) fn invalidate(&self, endpoint: &ServerEndpoint, sent: &Secret) -> bool {
        let mut cache = self.invalidations.lock().expect("invalidation lock");
        if let Some((_, result)) = cache
            .iter()
            .find(|(previous, _)| previous.expose() == sent.expose())
        {
            return *result;
        }
        let result = endpoint.invalidate(sent);
        cache.push((Secret::new(sent.expose().to_vec()), result));
        result
    }
}

/// One path scheduled for transfer, with the closure facts and durable mark.
#[derive(Clone, Copy)]
pub struct SendPath<'a> {
    pub entry: UploadEntry,
    pub info: &'a ClosureEntry,
}

/// Executes the transfer phase while the group owns reconciliation and publish.
pub trait Transfer: Send + Sync {
    /// Return one result per path in the supplied order.
    fn run(&self, ctx: &GroupCtx<'_>, paths: &[SendPath<'_>]) -> Vec<TransferResult>;
}

pub enum TransferResult {
    Reply(NarReply),
    Ended(UploadOutcome),
    Stopped,
}

/// Resources and shared call state for a transfer round.
pub struct GroupCtx<'a> {
    backend: &'a ServerBackend,
    auth: &'a CallAuth,
}

impl GroupCtx<'_> {
    pub fn zstd_level(&self) -> u8 {
        self.auth.zstd_level
    }

    pub fn record_frame(&self, raw: usize, wire: usize, raw_entries: usize) {
        let mut report = self.auth.report.lock().expect("report");
        report.raw_bytes += raw as u64;
        report.wire_bytes += wire as u64;
        if self.zstd_level() != 0 {
            report.raw_fallbacks += raw_entries as u64;
        }
    }

    pub fn endpoint(&self) -> &ServerEndpoint {
        self.backend.v1.endpoint()
    }

    pub fn nix(&self) -> &std::path::Path {
        self.backend.v1.nix()
    }

    pub fn queue(&self) -> &Queue {
        self.backend.v1.queue()
    }

    pub fn max_inflight(&self) -> usize {
        self.backend.max_inflight
    }

    pub fn monotonic_now(&self) -> std::time::Duration {
        self.backend.elapsed()
    }

    pub fn backoff_max(&self) -> u64 {
        self.backend.backoff_max
    }

    pub fn effective_inflight(&self) -> usize {
        self.backend.effective_inflight()
    }

    pub fn rate_limited(&self) {
        let mut until = self.backend.cooldown.lock().expect("cooldown");
        *until = self
            .monotonic_now()
            .saturating_add(std::time::Duration::from_secs(60));
    }

    pub fn observe(
        &self,
        path: SendPath<'_>,
        route: &'static str,
        status: Option<u16>,
        hint: Option<u32>,
    ) {
        let floor = hint.map_or(std::time::Duration::ZERO, |seconds| {
            self.monotonic_now()
                .saturating_sub(self.auth.start)
                .saturating_add(std::time::Duration::from_secs(
                    u64::from(seconds).min(self.backoff_max()),
                ))
        });
        self.auth.observe(&path.info.path, route, status, floor);
    }

    pub fn warn_retry(&self, path: SendPath<'_>, attempt: usize, wait: std::time::Duration) {
        let key = &path.info.path;
        let info = self.auth.paths.lock().expect("observations")[key];
        let status = info
            .status
            .map_or_else(|| "transport".into(), |n| n.to_string());
        let warning = format!(
            "stockhouse-uploader: WARN hash={} route={} status={status} attempt={attempt} retry_secs={}",
            key.hash(),
            info.route,
            wait.as_secs()
        );
        if let Some(log) = self.backend.retry_log {
            log(&warning);
        } else {
            self.auth
                .report
                .lock()
                .expect("report")
                .warnings
                .push(warning);
        }
    }

    pub fn sleep(&self, duration: std::time::Duration) {
        (self.backend.sleep)(duration);
    }

    pub fn stopped(&self) -> bool {
        self.auth.stopped()
    }

    pub fn credential(&self) -> Option<Secret> {
        self.auth.read(self.endpoint())
    }

    pub fn invalidate(&self, sent: &Secret) -> bool {
        self.auth.invalidate(self.endpoint(), sent)
    }

    pub fn stop_credential(&self, error: stockhouse_upload::InvalidCredential) {
        self.auth
            .stop_credential(format!("credential unavailable: {error}"));
    }

    pub fn v3_refused(&self) -> bool {
        self.auth.stop.lock().expect("stop lock").v3_refused
    }

    pub fn narrow_chunked(&self) {
        self.auth.stop.lock().expect("stop lock").narrowed = true;
    }

    pub fn chunked_narrowed(&self) -> bool {
        self.auth.stop.lock().expect("stop lock").narrowed
    }

    pub fn refuse_v3(&self, route: &str, status: u16) {
        use stockhouse_wire_v2::ProtocolMode;
        let mut stop = self.auth.stop.lock().expect("stop lock");
        if stop.v3_refused {
            return;
        }
        stop.v3_refused = true;
        if self.backend.mode == ProtocolMode::Auto {
            eprintln!(
                "stockhouse uploader: POST {route} returned HTTP {status}, using protocol v2"
            );
            self.backend.negotiator.downgrade_v3();
        } else {
            stop.withdrawn = Some(3);
        }
    }

    pub fn run_v2(&self, paths: &[SendPath<'_>]) -> Vec<TransferResult> {
        V2Transfer.run(self, paths)
    }

    pub fn send_recipe_fallback(&self, path: SendPath<'_>) -> TransferResult {
        send(self.backend, self.auth, path.entry.id, path.info, true)
    }
}

pub(crate) struct V2Transfer;

impl Transfer for V2Transfer {
    fn run(&self, ctx: &GroupCtx<'_>, paths: &[SendPath<'_>]) -> Vec<TransferResult> {
        let jobs = paths.iter().map(|path| (path.entry.id, path.info));
        let mut results: std::collections::HashMap<_, _> =
            parallel(ctx.max_inflight(), jobs, ctx.auth, |(id, info)| {
                send(ctx.backend, ctx.auth, id, info, false)
            })
            .into_iter()
            .collect();
        paths
            .iter()
            .map(|path| {
                results
                    .remove(&path.info.path)
                    .unwrap_or(TransferResult::Stopped)
            })
            .collect()
    }
}

fn retry(path: &StorePath, kind: RetryKind, why: &str) -> TransferResult {
    TransferResult::Ended(UploadOutcome::Retry(
        kind,
        format!("{path}: PUT v2 nar: {why}"),
    ))
}

fn dump_failure(path: &StorePath, failure: DumpFailure) -> TransferResult {
    match failure {
        DumpFailure::Mismatch => TransferResult::Ended(UploadOutcome::Rejected(format!(
            "{path}: local NAR does not match its NarHash"
        ))),
        DumpFailure::Failed => retry(path, RetryKind::Transient, "NAR dump failed"),
    }
}

fn transport_failure(path: &StorePath, fully_sent: bool, error: RequestFailure) -> TransferResult {
    let kind = if fully_sent {
        RetryKind::Uncertain
    } else {
        RetryKind::Transient
    };
    retry(path, kind, &error.to_string())
}

fn send_once(
    backend: &ServerBackend,
    auth: &CallAuth,
    id: UploadId,
    info: &ClosureEntry,
    secret: &Secret,
    recipe_fallback: bool,
) -> TransferResult {
    let endpoint = backend.v1.endpoint();
    let timeout = nar_timeout(endpoint.timeout(), info.nar_size);
    let request = match endpoint.streaming_request(Method::PUT, &nar_path(&id), secret, timeout) {
        Ok(request) => request,
        Err(error) => {
            auth.stop_credential(format!("credential unavailable: {error}"));
            return TransferResult::Stopped;
        }
    };
    let expected = ServedIntegrity {
        size: info.nar_size,
        hash: info.nar_hash,
    };
    let (dump, reader) =
        match Dump::start(backend.v1.nix(), &info.path, expected, endpoint.timeout()) {
            Ok(dump) => dump,
            Err(error) => return dump_failure(&info.path, error),
        };
    if auth.stopped() {
        dump.reap();
        return TransferResult::Stopped;
    }
    let request = request.header(CONTENT_TYPE, "application/x-nix-nar");
    let mut failure = None;
    let (status, reply, sent) = classified_stream(
        request,
        reader,
        info.nar_size,
        MAX_NAR_REPLY,
        |_| false,
        || {
            failure = dump.failure();
            dump.reap();
        },
        parse_nar_reply,
    );
    auth.observe(&info.path, "PUT v2 nar", status, std::time::Duration::ZERO);
    if let Ok(NarReply::NotSupported) = reply {
        auth.withdraw();
    }
    if recipe_fallback && status == Some(413) {
        return if matches!(reply, Ok(NarReply::Refused(UploadRefusal::TooLarge))) {
            TransferResult::Reply(NarReply::Refused(UploadRefusal::TooLarge))
        } else {
            TransferResult::Ended(UploadOutcome::Rejected(format!(
                "{}: NAR exceeds the server's proxy body limit",
                info.path
            )))
        };
    }
    if let Some(error) = failure {
        return dump_failure(&info.path, error);
    }
    match reply {
        Ok(reply) => TransferResult::Reply(reply),
        Err(error) => transport_failure(&info.path, sent, error),
    }
}

fn send(
    backend: &ServerBackend,
    auth: &CallAuth,
    id: UploadId,
    info: &ClosureEntry,
    recipe_fallback: bool,
) -> TransferResult {
    let endpoint = backend.v1.endpoint();
    let Some(secret) = auth.read(endpoint) else {
        return TransferResult::Stopped;
    };
    let result = send_once(backend, auth, id, info, &secret, recipe_fallback);
    if !matches!(result, TransferResult::Reply(NarReply::Unauthorized)) {
        return result;
    }
    if !auth.stopped() && auth.invalidate(endpoint, &secret) {
        if let Some(fresh) = auth.read(endpoint) {
            return send_once(backend, auth, id, info, &fresh, recipe_fallback);
        }
        return TransferResult::Stopped;
    }
    result
}

impl Group<'_> {
    pub(crate) fn transfer(&mut self) {
        let paths = self.paths(Work::Transfer);
        let jobs: Vec<_> = paths
            .iter()
            .map(|path| SendPath {
                entry: self.entry(path),
                info: &self.facts[path],
            })
            .collect();
        let ctx = GroupCtx {
            backend: self.backend,
            auth: self.auth,
        };
        for path in &paths {
            self.auth
                .observe(path, "local-nar", None, std::time::Duration::ZERO);
        }
        let results = self.transfer_engine.run(&ctx, &jobs);
        assert_eq!(paths.len(), results.len());
        for (path, result) in paths.into_iter().zip(results) {
            match result {
                TransferResult::Reply(reply) => self.transfer_reply(&path, reply),
                TransferResult::Ended(outcome) => self.set(&path, Stage::Ended(outcome)),
                TransferResult::Stopped => {}
            }
        }
        self.complete_confirmed();
    }

    fn transfer_reply(&mut self, path: &StorePath, reply: NarReply) {
        let stage = match reply {
            NarReply::State(UploadState::Verified) => Stage::Work(Work::Ready),
            NarReply::State(UploadState::Present | UploadState::Published) => Stage::Confirmed,
            NarReply::State(UploadState::Open) => unreachable!("NAR may not return open"),
            NarReply::NotSupported => return,
            NarReply::Refused(UploadRefusal::UnknownUpload) => {
                if !self.stopped() {
                    self.unknown_nar(path);
                }
                return;
            }
            NarReply::Refused(code) => return self.refuse(path, "PUT v2 nar", &code),
            NarReply::Unauthorized => Stage::Ended(UploadOutcome::Retry(
                RetryKind::Transient,
                "unauthorized".into(),
            )),
            NarReply::Busy { .. } | NarReply::Unavailable { .. } => {
                let why = if matches!(reply, NarReply::Busy { .. }) {
                    "busy"
                } else {
                    "unavailable"
                };
                Stage::Ended(UploadOutcome::Retry(
                    RetryKind::Transient,
                    format!("{path}: PUT v2 nar: {why}"),
                ))
            }
        };
        self.set(path, stage);
    }
}

fn parallel<'a>(
    limit: usize,
    mut jobs: impl ExactSizeIterator<Item = (UploadId, &'a ClosureEntry)>,
    auth: &CallAuth,
    transfer: impl Fn((UploadId, &'a ClosureEntry)) -> TransferResult + Sync,
) -> Vec<(StorePath, TransferResult)> {
    let workers = limit.min(jobs.len());
    std::thread::scope(|scope| {
        let (work, inbox) = mpsc::sync_channel(workers);
        let inbox = Arc::new(Mutex::new(inbox));
        let (outbox, results) = mpsc::channel();
        for _ in 0..workers {
            let (inbox, outbox, transfer) = (inbox.clone(), outbox.clone(), &transfer);
            scope.spawn(move || {
                loop {
                    let job: Result<(_, &ClosureEntry), _> =
                        inbox.lock().expect("dispatch lock").recv();
                    let Ok(job) = job else { break };
                    let path = job.1.path.clone();
                    let result = catch_unwind(AssertUnwindSafe(|| transfer(job)));
                    if outbox.send((path, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(outbox);
        let mut count = 0;
        for job in jobs.by_ref().take(workers) {
            work.send(job).expect("workers take initial transfers");
            count += 1;
        }
        let mut outcomes = Vec::new();
        while count > 0 {
            let (path, result) = results
                .recv()
                .expect("workers return a result for each transfer");
            match result {
                Ok(result) => outcomes.push((path, result)),
                Err(panic) => {
                    drop(work);
                    resume_unwind(panic);
                }
            }
            count -= 1;
            if !auth.stopped()
                && let Some(job) = jobs.next()
            {
                work.send(job).expect("workers take further transfers");
                count += 1;
            }
        }
        drop(work);
        outcomes
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockhouse_proto::{Sha256, nix32};

    #[cfg_attr(any(), bloomery("CLIENT-INGEST-BATCH-012"))]
    #[test]
    fn dispatches_in_the_given_upload_order_even_when_completion_varies() {
        let entries: Vec<_> = (0..5).map(fixture).collect();
        let order: Vec<_> = entries.iter().map(|entry| entry.path.clone()).collect();
        let mut dispatched = Vec::new();
        let jobs = entries
            .iter()
            .map(|entry| (UploadId::generate(), entry))
            .inspect(|(_, entry)| dispatched.push(entry.path.clone()));
        let results = parallel(3, jobs, &CallAuth::default(), |(_, entry)| {
            if entry.path.name().ends_with('0') {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            TransferResult::Reply(NarReply::State(UploadState::Verified))
        });
        assert_eq!(dispatched, order);
        assert_eq!(results.len(), order.len());
    }

    #[test]
    fn a_panicking_worker_unwinds_without_stranding_the_scheduler() {
        let entry = fixture(0);
        let jobs = [(UploadId::generate(), &entry)];
        let result = catch_unwind(|| {
            parallel(1, jobs.into_iter(), &CallAuth::default(), |_| {
                panic!("test panic")
            });
        });
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"test panic")
        );
    }

    fn fixture(i: u8) -> ClosureEntry {
        let hash = nix32::encode(&Sha256::digest(&[i]).bytes()[..20]);
        ClosureEntry {
            path: StorePath::parse(&format!("/nix/store/{hash}-entry-{i}")).unwrap(),
            nar_hash: Sha256::digest(&[]),
            nar_size: 1,
            references: Vec::new(),
            deriver: None,
            ca: None,
        }
    }
}
