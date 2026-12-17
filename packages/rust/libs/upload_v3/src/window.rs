use crate::{
    PayloadObserver,
    request::{Payload, Route, post, wait},
    transient,
};
use std::collections::HashSet;
use std::sync::Arc;
use stockhouse_chunk::{CHUNK_MAX, Chunk, ChunkId};
use stockhouse_upload::{CHUNK, RequestFailure, STREAM_BLOCK};
use stockhouse_upload_v2::{GroupCtx, SendPath, TransferResult};
use stockhouse_wire_v3::{
    BatchRefusalCode, BatchReply, ChunkBody, ChunkQuery, ChunkResult, MAX_CHUNK_HEADER,
    MAX_CHUNK_REPLY, MAX_QUERY_ENTRIES, MAX_UPLOAD_ENTRIES, QUERY_CAP, parse_chunk_reply,
    parse_presence_reply,
};

// Keep the dump's two read-ahead blocks and parser block live. Chunking
// can allocate a completed chunk before shortening its lookahead, alongside
// one partial recipe piece. During framing the recipe scratch can hold
// nearly two pieces, while there is no active file chunk.
//
// A flush also holds request and reply buffers. Rendered bodies grow by
// doubling and are copied into the request, so each counts three times its
// length; a capped reply buffer can double past its cap. The query, reply
// and frame identity lists and sets are counted generously: a reply list of
// up to MAX_QUERY_ENTRIES identities, and eight lists or hash sets of
// 1024 entries at 64 bytes each (a set's buckets take about 66).
const SCRATCH: usize = 3 * CHUNK_MAX + 3 * CHUNK + 3 * STREAM_BLOCK + 64 + REQUESTS;
const QUERY_JSON: usize = MAX_UPLOAD_ENTRIES * (ChunkId::TEXT_LEN + 3) + 64;
const ID_SETS: usize = 64 * MAX_QUERY_ENTRIES + 8 * 64 * MAX_UPLOAD_ENTRIES;
const PRESENCE: usize = 3 * QUERY_JSON + 2 * QUERY_CAP + ID_SETS;
const UPLOAD: usize = 3 * MAX_CHUNK_HEADER + 2 * MAX_CHUNK_REPLY + ID_SETS;
const REQUESTS: usize = if PRESENCE > UPLOAD { PRESENCE } else { UPLOAD };
const MAX_PAYLOAD: usize = 18 * 1024 * 1024;
const WINDOW_BYTES: usize = MAX_PAYLOAD - SCRATCH;

struct Item {
    id: ChunkId,
    size: usize,
    bytes: Arc<Vec<u8>>,
}

#[derive(Default)]
pub(crate) struct Window {
    arena: crate::encode::Arena,
    items: Vec<Item>,
    bytes: usize,
    seen: HashSet<ChunkId>,
    observe: Option<PayloadObserver>,
}

impl Window {
    pub(crate) fn new(observe: Option<PayloadObserver>) -> Self {
        Self {
            observe,
            ..Self::default()
        }
    }

    /// A second dump must query presence again, but can reuse the slot's storage.
    pub(crate) fn restart(mut self) -> Self {
        debug_assert!(self.items.is_empty());
        self.seen.clear();
        self
    }

    pub(crate) fn add(
        &mut self,
        ctx: &GroupCtx<'_>,
        path: SendPath<'_>,
        chunk: Chunk,
    ) -> Result<(), TransferResult> {
        debug_assert_eq!(
            chunk.bytes.capacity(),
            chunk.bytes.len(),
            "window accounting counts heap capacity"
        );
        if !self.seen.insert(chunk.id) {
            return Ok(());
        }
        let reserve = crate::encode::reserve(ctx.zstd_level());
        if self.bytes + chunk.bytes.capacity() + reserve > WINDOW_BYTES
            || self.items.len() == MAX_UPLOAD_ENTRIES
        {
            self.flush(ctx, path)?;
        }
        self.bytes += chunk.bytes.capacity();
        if let Some(observe) = &self.observe {
            (observe.payload)(self.bytes + SCRATCH + reserve);
        }
        self.items.push(Item {
            id: chunk.id,
            size: chunk.bytes.len(),
            bytes: Arc::new(chunk.bytes),
        });
        Ok(())
    }

    pub(crate) fn knows(&self, id: &ChunkId) -> bool {
        self.seen.contains(id)
    }

    pub(crate) fn flush(
        &mut self,
        ctx: &GroupCtx<'_>,
        path: SendPath<'_>,
    ) -> Result<(), TransferResult> {
        let mut items = std::mem::take(&mut self.items);
        self.bytes = 0;
        for attempt in 0..3 {
            if items.is_empty() {
                return Ok(());
            }
            let missing = presence(ctx, path, &items)?;
            items.retain(|item| missing.contains(&item.id));
            if items.is_empty() {
                return Ok(());
            }
            if attempt == 0 && ctx.zstd_level() != 0 {
                for item in &mut items {
                    let bytes = Arc::get_mut(&mut item.bytes).expect("before first send");
                    *bytes = self.arena.select(
                        std::mem::take(bytes),
                        ctx.zstd_level(),
                        self.observe.as_ref(),
                    );
                }
            }
            let retry = upload(ctx, path, &mut items)?;
            let Some((why, delay)) = retry else {
                return Ok(());
            };
            if attempt == 2 {
                return Err(transient(path, why));
            }
            let wait = wait(ctx, attempt, delay);
            ctx.warn_retry(path, attempt + 1, wait);
            ctx.sleep(wait);
        }
        unreachable!("bounded upload loop returns on its final attempt")
    }
}

fn presence(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    items: &[Item],
) -> Result<HashSet<ChunkId>, TransferResult> {
    let route = Route::Presence;
    let mut query = ChunkQuery::new();
    for item in items {
        query.push(item.id).expect("distinct bounded window");
    }
    let json = query.render().expect("nonempty window");
    for attempt in 0..3 {
        let reply = post(
            ctx,
            std::iter::once(path),
            route,
            Payload::Json(&json),
            |s, r, b| parse_presence_reply(&query, s, r, b),
        )
        .map_err(|_| TransferResult::Stopped)?;
        let why = match reply.result {
            Ok(BatchReply::Results(ids)) => return Ok(ids.into_iter().collect()),
            other => batch_error(ctx, path, route, reply.status, other)?,
        };
        if attempt == 2 {
            return Err(transient(path, why.0));
        }
        let wait = wait(ctx, attempt, why.1);
        ctx.warn_retry(path, attempt + 1, wait);
        ctx.sleep(wait);
    }
    unreachable!("bounded query loop returns on its final attempt")
}

type Delay = (&'static str, Option<u32>);

fn upload(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    items: &mut Vec<Item>,
) -> Result<Option<Delay>, TransferResult> {
    let route = Route::Chunks;
    let mut body = ChunkBody::new();
    for item in &*items {
        body.push_wire(item.id, item.size, item.bytes.len())
            .expect("bounded window");
    }
    let header = body.header().expect("nonempty window");
    let payloads: Vec<_> = items.iter().map(|item| item.bytes.clone()).collect();
    let reply = post(
        ctx,
        std::iter::once(path),
        route,
        Payload::Frame(&header, &payloads),
        |s, r, b| parse_chunk_reply(&body, s, r, b),
    )
    .map_err(|_| TransferResult::Stopped)?;
    match reply.result {
        Ok(BatchReply::Results(results)) => store_results(ctx, path, items, results),
        other => batch_error(ctx, path, route, reply.status, other).map(Some),
    }
}

fn store_results(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    items: &mut Vec<Item>,
    results: Vec<ChunkResult>,
) -> Result<Option<Delay>, TransferResult> {
    let full = results.contains(&ChunkResult::StagingFull);
    if full {
        ctx.narrow_chunked();
    }
    if results.contains(&ChunkResult::HashMismatch) {
        return Err(transient(path, "protocol violation"));
    }
    let mut results = results.into_iter();
    items.retain(|_| matches!(results.next(), Some(ChunkResult::StagingFull)));
    Ok(full.then_some(("staging full", None)))
}

fn batch_error<T>(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    route: Route,
    status: Option<u16>,
    result: Result<BatchReply<T>, RequestFailure>,
) -> Result<Delay, TransferResult> {
    match result {
        Ok(BatchReply::NotSupported) => Err(route.refused(ctx, status, path)),
        Ok(BatchReply::Unauthorized) => Err(transient(path, "unauthorized")),
        Ok(BatchReply::Busy { retry_after }) => {
            ctx.observe(path, route.label(), status, retry_after);
            Ok(("server busy", retry_after))
        }
        Ok(BatchReply::Unavailable { retry_after }) => {
            ctx.observe(path, route.label(), status, retry_after);
            Ok(("server unavailable", retry_after))
        }
        Err(RequestFailure::Transport) => Ok(("request failed", None)),
        Ok(BatchReply::Refused(code)) => Err(transient(
            path,
            format_args!("{}: {}", route.label(), BatchRefusalCode(code)),
        )),
        Err(error) => Err(transient(path, format_args!("{}: {error}", route.label()))),
        Ok(BatchReply::Results(_)) => unreachable!("handled results"),
    }
}
