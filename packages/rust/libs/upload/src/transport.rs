use crate::ServerEndpoint;
use reqwest::blocking::RequestBuilder;
use reqwest::header::RETRY_AFTER;
use std::{fmt, io::Read};
use stockhouse_wire::ReplyError;
use stockhouse_wire_v2::{
    BatchKind, BatchReply, EntryKey, MAX_BATCH_REPLY, MAX_PROBE_REPLY, ProbeReply,
    parse_batch_reply, parse_probe_offer,
};

/// A v2 HTTP exchange that did not produce a classified reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestFailure {
    Transport,
    Reply(ReplyError),
}

impl fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport => f.write_str("request failed"),
            Self::Reply(error) => error.fmt(f),
        }
    }
}

impl ServerEndpoint {
    /// Sends an authenticated version probe.
    pub(crate) fn probe_reply(
        &self,
        request: RequestBuilder,
    ) -> Result<(ProbeReply, bool), RequestFailure> {
        read_v2(request, MAX_PROBE_REPLY, true, parse_probe_offer)
    }

    /// Sends a v2 batch request and checks all replies against the sent entry keys.
    pub fn batch_reply(
        &self,
        request: RequestBuilder,
        kind: BatchKind,
        keys: &[EntryKey],
    ) -> Result<BatchReply, RequestFailure> {
        read_v2(request, MAX_BATCH_REPLY, true, |status, retry, body| {
            parse_batch_reply(kind, keys, status, retry, body)
        })
    }
}

fn read_v2<T>(
    request: RequestBuilder,
    limit: usize,
    ignore_404_body: bool,
    classify: impl FnOnce(u16, Option<&str>, &[u8]) -> Result<T, ReplyError>,
) -> Result<T, RequestFailure> {
    classified_exchange(
        request,
        limit,
        |status| status == 404 && ignore_404_body,
        classify,
    )
    .1
}

/// Sends one request and passes a capped body to a wire classifier. The
/// classifier sees one byte past the cap to recognize oversized replies.
/// On a 404, an unreadable body cannot establish an unknown upload.
pub fn classified_exchange<T>(
    request: RequestBuilder,
    limit: usize,
    status_only: impl FnOnce(u16) -> bool,
    classify: impl FnOnce(u16, Option<&str>, &[u8]) -> Result<T, ReplyError>,
) -> (Option<u16>, Result<T, RequestFailure>) {
    let Ok(response) = request.send() else {
        return (None, Err(RequestFailure::Transport));
    };
    let status = response.status().as_u16();
    let retry_after = response.headers().get(RETRY_AFTER).cloned();
    let retry_after = retry_after.as_ref().and_then(|value| value.to_str().ok());
    let mut body = Vec::new();
    if !matches!(status, 401 | 429 | 503)
        && !status_only(status)
        && response
            .take(limit as u64 + 1)
            .read_to_end(&mut body)
            .is_err()
    {
        if status != 404 {
            return (Some(status), Err(RequestFailure::Transport));
        }
        body.clear();
    }
    (
        Some(status),
        classify(status, retry_after, &body).map_err(RequestFailure::Reply),
    )
}

/// Classifies a streaming exchange while retaining an early response status.
pub fn classified_stream<T>(
    request: reqwest::RequestBuilder,
    reader: impl Read + Send + 'static,
    length: u64,
    limit: usize,
    status_only: impl FnOnce(u16) -> bool,
    finish_reading: impl FnOnce(),
    classify: impl FnOnce(u16, Option<&str>, &[u8]) -> Result<T, ReplyError>,
) -> (Option<u16>, Result<T, RequestFailure>, bool) {
    let (reply, sent) = stockhouse_upload_stream::exchange(
        request,
        reader,
        length,
        limit,
        |status| matches!(status, 401 | 429 | 503) || status_only(status),
        finish_reading,
    );
    let Some(reply) = reply else {
        return (None, Err(RequestFailure::Transport), sent);
    };
    let status = Some(reply.status);
    if (200..300).contains(&reply.status) && !sent {
        return (status, Err(RequestFailure::Transport), false);
    }
    let body = match &reply.body {
        Some(bytes) => bytes.as_slice(),
        None if reply.status == 404 => &[],
        None => return (status, Err(RequestFailure::Transport), sent),
    };
    (
        status,
        classify(reply.status, reply.retry_after.as_deref(), body).map_err(RequestFailure::Reply),
        sent,
    )
}
