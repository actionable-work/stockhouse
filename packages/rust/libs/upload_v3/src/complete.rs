use crate::{
    rejected,
    request::{Payload, PostStop, Route, post, wait},
    retry, transient,
};
use std::time::Duration;
use stockhouse_chunk::ChunkId;
use stockhouse_ingest::RetryKind;
use stockhouse_upload::RequestFailure;
use stockhouse_upload_v2::{GroupCtx, SendPath, TransferResult};
use stockhouse_wire::UploadRefusal;
use stockhouse_wire_v2::NarReply;
use stockhouse_wire_v3::{CompleteReply, CompleteRequest, parse_complete_reply};

const REBUILD_BYTES_PER_SEC: u64 = 16 * 1024 * 1024;

pub(crate) enum Result {
    Outcome(TransferResult),
    Missing(Vec<ChunkId>),
}

impl From<TransferResult> for Result {
    fn from(outcome: TransferResult) -> Self {
        Self::Outcome(outcome)
    }
}

pub(crate) fn send(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    request: &CompleteRequest,
    deadline: &mut Option<Duration>,
) -> Result {
    let json = request.render();
    let base_timeout = ctx.endpoint().timeout();
    let deadline = *deadline.get_or_insert_with(|| {
        let seconds = base_timeout
            .as_secs()
            .saturating_add(path.info.nar_size.div_ceil(REBUILD_BYTES_PER_SEC));
        ctx.monotonic_now() + Duration::from_secs(seconds.min(3600))
    });
    let mut poll = false;
    let mut failures = 0;
    loop {
        if poll && ctx.monotonic_now() >= deadline {
            return uncertain(path, "verification still running");
        }
        let route = Route::Complete(path.entry.id, poll.then_some(deadline));
        let attempt = match post(
            ctx,
            std::iter::once(path),
            route,
            Payload::Json(&json),
            parse_complete_reply,
        ) {
            Ok(attempt) => attempt,
            Err(PostStop::CallStopped) => return TransferResult::Stopped.into(),
            Err(PostStop::Deadline) => return uncertain(path, "verification still running"),
        };
        let (why, delay) = match attempt.result {
            Ok(CompleteReply::State(state)) => {
                return TransferResult::Reply(NarReply::State(state)).into();
            }
            Ok(CompleteReply::Refused(code)) => return refusal(path, code).into(),
            Ok(CompleteReply::MissingChunks(ids)) => return Result::Missing(ids),
            Ok(CompleteReply::NotSupported) => {
                return route.refused(ctx, attempt.status, path).into();
            }
            Ok(CompleteReply::Unauthorized) => return transient(path, "unauthorized").into(),
            Ok(CompleteReply::Verifying { retry_after }) => {
                poll = true;
                failures = 0;
                let delay =
                    Duration::from_secs(u64::from(retry_after.map_or(5, |n| n.clamp(1, 30))));
                wait_until(ctx, deadline, delay);
                continue;
            }
            Ok(CompleteReply::Busy { retry_after }) => ("server busy", retry_after),
            Ok(CompleteReply::Unavailable { retry_after }) => ("server unavailable", retry_after),
            Err(RequestFailure::Transport) => ("request failed", None),
            Err(error) => return uncertain(path, error),
        };
        ctx.observe(path, route.label(), attempt.status, delay);
        if failures == 2 {
            return uncertain(path, why);
        }
        let mut delay = wait(ctx, failures, delay);
        if poll {
            delay = delay.min(deadline.saturating_sub(ctx.monotonic_now()));
        }
        ctx.warn_retry(path, failures + 1, delay);
        ctx.sleep(delay);
        failures += 1;
    }
}

fn wait_until(ctx: &GroupCtx<'_>, deadline: Duration, delay: Duration) {
    let remaining = deadline.saturating_sub(ctx.monotonic_now());
    ctx.sleep(delay.min(remaining));
}

fn uncertain(path: SendPath<'_>, why: impl std::fmt::Display) -> Result {
    retry(
        path,
        RetryKind::Uncertain,
        format_args!("POST v3 complete: {why}"),
    )
    .into()
}

pub(crate) fn refusal(path: SendPath<'_>, code: UploadRefusal) -> TransferResult {
    match code {
        UploadRefusal::UnknownUpload => TransferResult::Reply(NarReply::Refused(code)),
        UploadRefusal::QuotaExceeded => retry(path, RetryKind::QuotaExceeded, code.code()),
        _ => rejected(path, code.code()),
    }
}
