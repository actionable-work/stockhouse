use crate::transient;
use reqwest::{Method, header::CONTENT_TYPE};
use std::sync::Arc;
use std::time::Duration;
use stockhouse_credentials::Secret;
use stockhouse_proto::UploadId;
use stockhouse_upload::{RequestFailure, classified_exchange, classified_stream, nar_timeout};
use stockhouse_upload_v2::{GroupCtx, SendPath, TransferResult};
use stockhouse_wire::ReplyError;
use stockhouse_wire_v3::{
    FramedHeader, MAX_CHUNK_REPLY, MAX_COMPLETE_REPLY, MAX_SMALL_REPLY, QUERY_CAP,
    chunks_missing_path, chunks_path, complete_path, nars_path,
};

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Presence,
    Chunks,
    Complete(UploadId, Option<Duration>),
    Nars,
}

impl Route {
    fn path(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Presence => chunks_missing_path().into(),
            Self::Chunks => chunks_path().into(),
            Self::Complete(id, _) => complete_path(&id).into(),
            Self::Nars => nars_path().into(),
        }
    }

    fn cap(self) -> usize {
        match self {
            Self::Presence => QUERY_CAP,
            Self::Chunks => MAX_CHUNK_REPLY,
            Self::Complete(..) => MAX_COMPLETE_REPLY,
            Self::Nars => MAX_SMALL_REPLY,
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Presence | Self::Complete(..) => "application/json",
            Self::Chunks => "application/x-stockhouse-chunks",
            Self::Nars => "application/x-stockhouse-nars",
        }
    }

    fn status_only(self, status: u16) -> bool {
        status == 403 || (status == 404 && !matches!(self, Self::Complete(..)))
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Presence => "POST v3 chunks/missing",
            Self::Chunks => "POST v3 chunks",
            Self::Complete(..) => "POST v3 complete",
            Self::Nars => "POST v3 nars",
        }
    }

    pub(crate) fn refused(
        self,
        ctx: &GroupCtx<'_>,
        status: Option<u16>,
        path: SendPath<'_>,
    ) -> TransferResult {
        ctx.refuse_v3(
            &self.path(),
            status.expect("NotSupported comes from a status"),
        );
        transient(path, "protocol v3 not available")
    }
}

pub(crate) enum Payload<'a> {
    Json(&'a [u8]),
    Frame(&'a FramedHeader, &'a [Arc<Vec<u8>>]),
}

impl Payload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Json(bytes) => bytes.len(),
            Self::Frame(header, _) => header.content_length,
        }
    }
}

pub(crate) struct Attempt<T> {
    pub(crate) status: Option<u16>,
    pub(crate) result: Result<T, RequestFailure>,
    pub(crate) sent: bool,
}

pub(crate) enum PostStop {
    CallStopped,
    Deadline,
}

pub(crate) fn post<'a, T>(
    ctx: &GroupCtx<'_>,
    paths: impl Iterator<Item = SendPath<'a>> + Clone,
    route: Route,
    payload: Payload<'_>,
    classify: impl Fn(u16, Option<&str>, &[u8]) -> Result<T, ReplyError>,
) -> Result<Attempt<T>, PostStop> {
    let mut secret = ctx.credential().ok_or(PostStop::CallStopped)?;
    let mut already_refreshed = false;
    loop {
        let reply = send(ctx, route, &payload, &secret, &classify)?;
        if reply.sent
            && let Payload::Frame(header, _) = &payload
        {
            ctx.record_frame(header.raw_bytes, header.wire_bytes, header.raw_entries);
        }
        if reply.status == Some(429) {
            ctx.rate_limited();
        }
        for path in paths.clone() {
            ctx.observe(path, route.label(), reply.status, None);
        }
        if reply.status != Some(401) || already_refreshed || !ctx.invalidate(&secret) {
            return Ok(reply);
        }
        for path in paths.clone() {
            ctx.warn_retry(path, 1, Duration::ZERO);
        }
        already_refreshed = true;
        secret = ctx.credential().ok_or(PostStop::CallStopped)?;
    }
}

fn send<T>(
    ctx: &GroupCtx<'_>,
    route: Route,
    payload: &Payload<'_>,
    secret: &Secret,
    classify: impl FnOnce(u16, Option<&str>, &[u8]) -> Result<T, ReplyError>,
) -> Result<Attempt<T>, PostStop> {
    let endpoint = ctx.endpoint();
    let invalid = |error| {
        ctx.stop_credential(error);
        PostStop::CallStopped
    };
    let timeout = request_timeout(ctx, route, payload.len())?;
    let skip_body = |status| route.status_only(status);
    let (status, result, sent) = match payload {
        Payload::Json(bytes) => {
            let request = endpoint
                .request(Method::POST, &route.path(), secret, timeout)
                .map_err(invalid)?
                .header(CONTENT_TYPE, route.content_type())
                .body(bytes.to_vec());
            check_running(ctx)?;
            let (status, result) = classified_exchange(request, route.cap(), skip_body, classify);
            (status, result, false)
        }
        Payload::Frame(header, payloads) => {
            let reader = FramedHeader::clone(header).reader(payloads.to_vec());
            let request = endpoint
                .streaming_request(Method::POST, &route.path(), secret, timeout)
                .map_err(invalid)?
                .header(CONTENT_TYPE, route.content_type());
            check_running(ctx)?;
            classified_stream(
                request,
                reader,
                header.content_length as u64,
                route.cap(),
                skip_body,
                || {},
                classify,
            )
        }
    };
    Ok(Attempt {
        status,
        result,
        sent,
    })
}

fn check_running(ctx: &GroupCtx<'_>) -> Result<(), PostStop> {
    if ctx.stopped() {
        Err(PostStop::CallStopped)
    } else {
        Ok(())
    }
}

fn request_timeout(ctx: &GroupCtx<'_>, route: Route, bytes: usize) -> Result<Duration, PostStop> {
    let base = ctx.endpoint().timeout();
    match route {
        Route::Complete(_, Some(deadline)) => {
            let remaining = deadline.saturating_sub(ctx.monotonic_now());
            if remaining.is_zero() {
                Err(PostStop::Deadline)
            } else {
                Ok(base.min(remaining))
            }
        }
        Route::Complete(_, None) => Ok(base),
        _ => Ok(nar_timeout(base, bytes as u64)),
    }
}

pub(crate) fn wait(ctx: &GroupCtx<'_>, attempt: usize, retry_after: Option<u32>) -> Duration {
    Duration::from_secs(retry_after.map_or(2 << attempt, |n| u64::from(n).min(ctx.backoff_max())))
}
