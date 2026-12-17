use crate::{
    PayloadObserver,
    complete::refusal,
    mark_sent, rejected,
    request::{Payload, Route, post},
    retry, transient,
};
use std::{io::Read, sync::Arc};
use stockhouse_ingest::RetryKind;
use stockhouse_proto::ServedIntegrity;
use stockhouse_upload::{Dump, DumpFailure};
use stockhouse_upload_v2::{GroupCtx, SendPath, TransferResult};
use stockhouse_wire_v2::{NarReply, UploadResult};
use stockhouse_wire_v3::{BatchRefusalCode, BatchReply, SmallBatch, parse_small_reply};

const ROUTE: Route = Route::Nars;

pub(crate) fn run(
    ctx: &GroupCtx<'_>,
    paths: &[SendPath<'_>],
    indices: Vec<usize>,
    observe: Option<&PayloadObserver>,
) -> Vec<(usize, TransferResult)> {
    let mut arena = crate::encode::Arena::default();
    let mut batch = SmallBatch::new();
    let mut sent = Vec::new();
    let mut buffers = Vec::new();
    let mut results = Vec::new();
    let mut buffered = 0;
    for index in indices {
        let path = paths[index];
        match verified(ctx, path).and_then(|bytes| mark_sent(ctx, path).map(|()| bytes)) {
            Ok(bytes) => {
                let size = bytes.len();
                if let Some(observe) = observe {
                    (observe.payload)(
                        buffered + bytes.capacity() + crate::encode::reserve(ctx.zstd_level()),
                    );
                }
                let bytes = arena.select(bytes, ctx.zstd_level(), observe);
                batch
                    .push_wire(path.entry.id, size, bytes.len())
                    .expect("split into a valid batch");
                sent.push(index);
                buffered += bytes.capacity();
                buffers.push(Arc::new(bytes));
            }
            Err(outcome) => results.push((index, outcome)),
        }
    }
    if !sent.is_empty() {
        results.extend(send(ctx, paths, sent, batch, buffers));
    }
    results
}

fn verified(ctx: &GroupCtx<'_>, path: SendPath<'_>) -> Result<Vec<u8>, TransferResult> {
    if ctx.stopped() {
        return Err(TransferResult::Stopped);
    }
    let info = path.info;
    let expected = ServedIntegrity {
        size: info.nar_size,
        hash: info.nar_hash,
    };
    let failed = || transient(path, "NAR dump failed");
    let (dump, mut reader) = Dump::start(ctx.nix(), &info.path, expected, ctx.endpoint().timeout())
        .map_err(|_| failed())?;
    let mut buf = vec![0; info.nar_size as usize];
    let read = reader
        .read_exact(&mut buf)
        .and_then(|()| reader.read(&mut [0]));

    let failure = dump.failure();
    dump.reap();
    match (read, failure) {
        (Ok(0), None) => Ok(buf),
        (_, Some(DumpFailure::Mismatch)) => {
            Err(rejected(path, "local NAR does not match its NarHash"))
        }
        _ => Err(failed()),
    }
}

fn send(
    ctx: &GroupCtx<'_>,
    paths: &[SendPath<'_>],
    indices: Vec<usize>,
    batch: SmallBatch,
    buffers: Vec<Arc<Vec<u8>>>,
) -> Vec<(usize, TransferResult)> {
    let header = batch.header().expect("nonempty small batch");
    let attempt = post(
        ctx,
        indices.iter().map(|&i| paths[i]),
        ROUTE,
        Payload::Frame(&header, &buffers),
        |s, r, b| parse_small_reply(&batch, s, r, b),
    );
    let Ok(attempt) = attempt else {
        return indices
            .into_iter()
            .map(|index| (index, TransferResult::Stopped))
            .collect();
    };
    if let Ok(BatchReply::Results(entries)) = attempt.result {
        return indices
            .into_iter()
            .zip(entries)
            .map(|(index, entry)| {
                let outcome = match entry {
                    UploadResult::State(state) => TransferResult::Reply(NarReply::State(state)),
                    UploadResult::Refused(code) => refusal(paths[index], code),
                };
                (index, outcome)
            })
            .collect();
    }
    indices
        .into_iter()
        .map(|index| {
            let path = paths[index];
            let outcome = match &attempt.result {
                Ok(BatchReply::NotSupported) => ROUTE.refused(ctx, attempt.status, path),
                Ok(BatchReply::Unauthorized) => transient(path, "unauthorized"),
                Ok(BatchReply::Refused(code)) => transient(
                    path,
                    format_args!("{}: {}", ROUTE.label(), BatchRefusalCode(*code)),
                ),
                Ok(BatchReply::Busy { retry_after }) => {
                    ctx.observe(path, ROUTE.label(), attempt.status, *retry_after);
                    interrupted(path, attempt.sent, "busy")
                }
                Ok(BatchReply::Unavailable { retry_after }) => {
                    ctx.observe(path, ROUTE.label(), attempt.status, *retry_after);
                    interrupted(path, attempt.sent, "unavailable")
                }
                Err(error) => interrupted(path, attempt.sent, error),
                Ok(BatchReply::Results(_)) => unreachable!("handled results"),
            };
            (index, outcome)
        })
        .collect()
}

fn interrupted(path: SendPath<'_>, sent: bool, why: impl std::fmt::Display) -> TransferResult {
    let kind = if sent {
        RetryKind::Uncertain
    } else {
        RetryKind::Transient
    };
    retry(path, kind, format_args!("{}: {why}", ROUTE.label()))
}
