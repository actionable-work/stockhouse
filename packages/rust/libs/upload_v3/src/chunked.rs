use crate::{PayloadObserver, complete, mark_sent, rejected, transient, window::Window};
use std::io::Read;
use stockhouse_chunk::{Chunk, Chunker, NarEvent, NarParser, RecipeBuilder, RecipeError};
use stockhouse_proto::ServedIntegrity;
use stockhouse_upload::{CHUNK, Dump, DumpFailure};
use stockhouse_upload_v2::{GroupCtx, SendPath, TransferResult};
use stockhouse_wire_v3::CompleteRequest;

enum PassError {
    Outcome(TransferResult),
    Oversized,
}

impl From<TransferResult> for PassError {
    fn from(result: TransferResult) -> Self {
        Self::Outcome(result)
    }
}

impl From<RecipeError> for PassError {
    fn from(error: RecipeError) -> Self {
        assert_eq!(
            error,
            RecipeError::TooLarge,
            "valid NAR creates valid segments"
        );
        Self::Oversized
    }
}

pub(crate) fn run(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    observe: Option<PayloadObserver>,
) -> TransferResult {
    let mut deadline = None;
    for round in 0..2 {
        let (request, window) = match pass(ctx, path, observe.clone()) {
            Ok(pass) => pass,
            Err(PassError::Outcome(outcome)) => return outcome,
            Err(PassError::Oversized) => return ctx.send_recipe_fallback(path),
        };
        if let Err(outcome) = mark_sent(ctx, path) {
            return outcome;
        }
        match complete::send(ctx, path, &request, &mut deadline) {
            complete::Result::Outcome(outcome) => return outcome,
            complete::Result::Missing(ids) if ids.iter().any(|id| !window.knows(id)) => {
                return transient(path, "protocol violation");
            }
            complete::Result::Missing(_) if round == 1 => {
                return transient(path, "chunks missing after upload");
            }
            complete::Result::Missing(_) => {}
        }
    }
    unreachable!("at most two passes")
}

fn pass(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    observe: Option<PayloadObserver>,
) -> Result<(CompleteRequest, Window), PassError> {
    let expected = ServedIntegrity {
        size: path.info.nar_size,
        hash: path.info.nar_hash,
    };
    let (dump, mut reader) = Dump::start(
        ctx.nix(),
        &path.info.path,
        expected,
        ctx.endpoint().timeout(),
    )
    .map_err(|error| dump_failure(path, error))?;
    let result = parse(ctx, path, &mut reader, &dump, observe);
    drop(reader);
    dump.reap();
    result
}

fn dump_failure(path: SendPath<'_>, error: DumpFailure) -> TransferResult {
    match error {
        DumpFailure::Mismatch => rejected(path, "local NAR does not match its NarHash"),
        DumpFailure::Failed => transient(path, "NAR dump failed"),
    }
}

fn parse(
    ctx: &GroupCtx<'_>,
    path: SendPath<'_>,
    reader: &mut impl Read,
    dump: &Dump,
    observe: Option<PayloadObserver>,
) -> Result<(CompleteRequest, Window), PassError> {
    let mut parser = NarParser::new();
    let mut recipe = Pass::new(ctx, path, observe);
    let mut block = vec![0; CHUNK];
    let mut invalid = false;
    loop {
        if ctx.stopped() {
            return Err(TransferResult::Stopped.into());
        }
        let count = reader
            .read(&mut block)
            .map_err(|_| dump_failure(path, dump.failure().unwrap_or(DumpFailure::Failed)))?;
        if count == 0 {
            break;
        }
        if invalid {
            continue;
        }
        match parser.feed(&block[..count]) {
            Ok(events) => {
                for event in events {
                    recipe.event(event, &block)?;
                }
            }
            Err(_) => {
                // Stop building the recipe. The dump still has to exit and
                // verify before an invalid archive is a permanent failure.
                invalid = true;
            }
        }
    }
    if invalid || parser.finish().is_err() {
        return Err(rejected(path, "local NAR is not a valid NAR").into());
    }
    recipe.finish()
}

struct Pass<'a> {
    ctx: &'a GroupCtx<'a>,
    path: SendPath<'a>,
    chunker: Chunker,
    builder: RecipeBuilder,
    pieces: Vec<stockhouse_chunk::ChunkId>,
    window: Window,
}

impl<'a> Pass<'a> {
    fn new(ctx: &'a GroupCtx<'a>, path: SendPath<'a>, observe: Option<PayloadObserver>) -> Self {
        Self {
            ctx,
            path,
            chunker: Chunker::new(),
            builder: RecipeBuilder::new(),
            pieces: Vec::new(),
            window: Window::new(observe),
        }
    }

    fn event(&mut self, event: NarEvent, block: &[u8]) -> Result<(), PassError> {
        let ctx = self.ctx;
        let path = self.path;
        let window = &mut self.window;
        let pieces = &mut self.pieces;
        let mut emit = |piece: Chunk| {
            pieces.push(piece.id);
            window.add(ctx, path, piece).map_err(PassError::from)
        };
        let chunks = match event {
            NarEvent::Framing(range) => return self.builder.push_framing(&block[range], emit),
            NarEvent::Contents(range) => {
                self.builder.end_framing(&mut emit)?;
                self.chunker.feed(&block[range]).collect::<Vec<_>>()
            }
            NarEvent::FileEnd => self.chunker.finish().collect(),
        };
        for chunk in chunks {
            let (id, len) = (chunk.id, chunk.bytes.len());
            window.add(ctx, path, chunk)?;
            self.builder.push_chunk(id, len, |piece: Chunk| {
                pieces.push(piece.id);
                window.add(ctx, path, piece).map_err(PassError::from)
            })?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(CompleteRequest, Window), PassError> {
        let size = self.builder.finish(|piece: Chunk| {
            self.pieces.push(piece.id);
            self.window
                .add(self.ctx, self.path, piece)
                .map_err(PassError::from)
        })?;
        self.window.flush(self.ctx, self.path)?;
        let request = CompleteRequest::new(size, self.pieces).expect("bounded recipe pieces");
        Ok((request, self.window))
    }
}
