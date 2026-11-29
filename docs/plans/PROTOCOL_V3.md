# Plan: upload and lease protocol v3 (client)

Implementation plan for the dedicated implementer of protocol v3:
content-addressed, resumable chunk transfer and batched small NARs. The
normative behavior is in the specs; this plan orders the work and maps
tests to requirement IDs. Do not change behavior here: if implementation
forces a spec change, update the requirement and design first and get an
independent review (AGENTS.md).

- [`CLIENT/PROTO` design](../../.bloomery/specs/CLIENT/PROTO/design/proto.md):
  "Chunk profile `stockhouse-cdc-v1`", "NAR recipes", "Upload and lease
  protocol v3" (including its server rules); `requirements/CHUNK.toml`
  (001–007), `RECIPE.toml` (001–007), `V3.toml` (001–018), `SMALL.toml`
  (001–004), `SERVER.toml` (001–021), and the amended `NEGOTIATE.toml`
  006–007.
- [`CLIENT/INGEST` design](../../.bloomery/specs/CLIENT/INGEST/design/ingest.md):
  "Server backend, protocol v3", "Lease renewal, protocol v2" (v3
  paragraph), configuration; `requirements/V3.toml` (001–015),
  `CHUNK.toml` (001–020), `SMALL.toml` (001–005), and the amended
  `CONFIG.toml` 007.
- [`CLIENT/INTEGRATION` design](../../.bloomery/specs/CLIENT/INTEGRATION/design/integration.md):
  module option, "Protocol v3 stories"; the amended `MODULE.toml` 027 and
  `VM.toml` 036–040.
- Server counterpart: [`docs/PROTOCOL_V3_SERVER.md`](../PROTOCOL_V3_SERVER.md).

Suggested commit subject: `feat: add chunked upload protocol v3`. Write a
bounded root `PLAN.md` from this file before starting, and remove it at
cleanup. Get an independent review of the design commit before
implementing.

## Outcomes, in order

| # | Outcome | Crates and files |
| --- | --- | --- |
| O0 | Seam, no behavior change: put the v2 group engine's transfer phase behind a `Transfer` trait in `stockhouse-upload-v2` (input: the round's paths to send in upload order with their declarations and `UploadState`; output: one `TransferResult` per path, the same enum the phase tables use), so a v3 transfer can replace it; the v2 `PUT v2/nar` worker becomes the default implementation and stays callable by path for the recipe fallback. Existing tests keep their IDs | `libs/upload_v2/src/{phases.rs,transfer.rs,lib.rs}` |
| O1 | Chunk profile and recipes: `ChunkId` (`of`, `parse`, `Display`), profile constants, `Chunker` (streaming, over `fastcdc::v2020` with the profile arguments), `NarParser` (streaming, events for framing and file contents), `NarRecipe::{from_nar, parse, rebuild, pieces}` | new crate `stockhouse-chunk` (`packages/rust/libs/chunk`): `src/{lib.rs,id.rs,profile.rs,nar.rs,recipe.rs}`; workspace deps `blake3 =1.8.7` (`std` only) and `fastcdc =5.0.0`, both `default-features = false`; dev-dep `md-5` (exact pin) for the reference gear table |
| O2 | Negotiation: `WIRE_VERSIONS = [1, 2, 3]`, `ProtocolMode::V3`, the new `select_version` table, `VersionError::NotOffered` for v3 | `libs/wire_v2/src/version.rs` |
| O3 | v3 codecs: paths; `ChunkQuery`; framed bodies (`FramedHeader`, `content_length`); `ChunkBody` with `ChunkPushError`; `CompleteRequest`; `SmallBatch` with `SmallPushError`; `parse_presence_reply`, `parse_chunk_reply`, `parse_complete_reply`, `parse_small_reply` (request level through the v2 classifier); `NotSupported` on 404 | new crate `stockhouse-wire-v3` (`packages/rust/libs/wire_v3`): `src/{lib.rs,paths.rs,query.rs,frame.rs,chunks.rs,complete.rs,small.rs,reply.rs}` over `stockhouse-wire-v2`, `stockhouse-wire`, `stockhouse-proto`, `stockhouse-chunk` |
| O4 | Configuration: `protocol = "v3"` for the backend and the lease client | `libs/uploader_config`, `libs/lease/src/config.rs` |
| O5 | v3 transfer: `ChunkedTransfer` (dump, parser, verifier, chunker, 16 MiB windows, presence and upload, `staging_full` narrowing, resume-by-query resends, recipe pieces in the last window, `mark_nar_sent`, completion with `Verifying` repeats and one `MissingChunks` re-pass, recipe fallback to the v2 worker), `SmallBatchTransfer` (in-memory verified dumps, marks, one request, per-entry mapping), the dispatcher that splits a round by `nar_size` within `max_inflight_nars` slots, and `ServerBackend` for v3 (v1 / v2 / v3 routing by the negotiated version) | new crate `stockhouse-upload-v3` (`packages/rust/libs/upload_v3`): `src/{lib.rs,dispatch.rs,split.rs,chunked.rs,window.rs,complete.rs,small.rs}`, depending on `stockhouse-upload-v2`, `stockhouse-upload`, `stockhouse-ingest`, `stockhouse-wire-v3`, `stockhouse-chunk` |
| O6 | Lease client: version 3 uses the v2 lease batch; `v3` mode probe rule | `libs/lease/src/{lib.rs,batch.rs}` |
| O7 | CLI: build `stockhouse_upload_v3::ServerBackend`; no new command or flag | `libs/cli/src/commands.rs`, `libs/cli/Cargo.toml` |
| O8 | Module: `uploader.protocol` accepts `"v3"`; `tests/module-upload-protocol.test.nix` | `nix/module.nix`, `tests/module-upload-protocol.test.nix` |
| O9a | Rust upload fake: port `tests/lib/upload_server.py` (v1, v2 and every control file, unchanged meaning) into the test-only library `stockhouse-upload-fake` and add v3 with the server rules and two tenants; thin binary `stockhouse-upload-fake` (Cargo package `stockhouse-upload-fake-bin`) for the VM node (the library exposes `pub fn main(Vec<String>) -> ExitCode`); the library is also the in-process fake of the `upload_v3` component tests and hosts the `CLIENT-PROTO-SERVER-*` conformance tests. Remove the Python fake once every VM story passes on the binary | new `packages/rust/libs/upload_fake` (`publish = false`, a dev-dependency of other crates), new `packages/rust/bins/stockhouse-upload-fake` (`Cargo.toml` and `src/main.rs` only), `tests/lib/vm.nix`, delete `tests/lib/upload_server.py` |
| O9b | VM stories (below) | `tests/lib/vm.nix`, new `tests/vm-upload-v3{,-recovery}.test.nix`, `tests/flake.nix` |
| O10 | Docs and generated files: `AGENTS.md` layout rows (`chunk`, `wire_v3`, `upload_v3`, `upload_fake`, the fake binary; the `tests/` row no longer names `upload_server.py`), the slice record in `docs/`, `bloomery sync`, code-health rewrite | `AGENTS.md`, `docs/`, `Cargo.lock`, `bloomery.lock`, `.bloomery/code-health-summary.json` |

## Crates and budgets

| Crate | Expected SLOC | Note |
| --- | --- | --- |
| `stockhouse-chunk` (new) | about 700 | pure; profile, ids, NAR parser, recipes |
| `stockhouse-wire-v3` (new) | about 900 | pure; reuses v2 request-level classification and `parse_retry_after` |
| `stockhouse-upload-v3` (new) | about 1 300 | split `chunked.rs` further if the crate nears 1 450 |
| `stockhouse-upload-v2` | +about 60 | the `Transfer` seam only |
| `stockhouse-upload-fake` (new, test-only) | about 1 400 | split v1/v2 and v3 into two crates if it nears 1 450 (for example `upload_fake` and `upload_fake_v3`) |
| `stockhouse-wire-v2`, `uploader-config`, `lease` | small | version and setting |

Dependency order (`A → B`: A depends on B; no cycles): `chunk → proto`;
`wire-v3 → wire-v2, wire, proto, chunk`; `uploader-config → wire-v2`;
`upload-v3 → upload-v2, upload, ingest, wire-v3, chunk`; `lease → upload,
wire-v2`; `upload-fake → wire-v3, wire-v2, wire, chunk, proto` (never on
the client engines, so the fake models the spec, not the client); `cli →`
all product crates. Nothing depends on `upload-v3` except `cli`, and only
tests and the fake binary depend on `upload-fake`.

New external crates (`blake3`, `fastcdc`, test-only `md-5`) are public,
pinned exactly with `default-features = false`; record them in the slice
record. The profile is fixed by the spec, not by the crate: CHUNK-007's
independent reference keeps a future `fastcdc` upgrade from changing
boundaries unnoticed.

## Interfaces

- `stockhouse_chunk`: `ChunkId::{of(&[u8]), parse(&str), as_bytes}`,
  `Display`; `CHUNK_MIN`, `CHUNK_AVG`, `CHUNK_MAX`, `MASK_S`, `MASK_L`,
  `CHUNK_CONTEXT`; `Chunker::new()` with `feed(&[u8]) -> impl Iterator<Item =
  Chunk>` and `finish()`, restartable per file; `NarParser::new()` with
  `feed(&[u8]) -> Result<Vec<NarEvent>, NarError>` (`Framing(range)`,
  `Contents(range)`, `FileEnd`) and `finish()`; `RecipeBuilder` (streaming,
  `push_framing`, `push_chunk`, `finish -> Result<NarRecipe, RecipeError>`);
  `NarRecipe::{parse, bytes, len, segments, pieces() -> Vec<(ChunkId,
  Range<usize>)>, rebuild(lookup)}`; `MAX_RECIPE_SIZE`, `RECIPE_PIECE`.
- `stockhouse_wire_v3`: `chunks_missing_path()`, `chunks_path()`,
  `complete_path(id)`, `nars_path()`; `ChunkQuery::{new, push, render,
  parse}`; `ChunkBody::{new, push, header, content_length, parse_header}`;
  `CompleteRequest::{new(recipe_size, pieces), render, parse}`;
  `SmallBatch::{new, push, header, content_length, parse_header}`;
  `parse_presence_reply`, `parse_chunk_reply`, `parse_complete_reply`,
  `parse_small_reply` (all `(request, status, retry_after, body)`), with
  `CompleteReply::{State, Verifying { retry_after }, MissingChunks,
  Refused, NotSupported, Unauthorized, Busy, Unavailable}`.
- `stockhouse_upload_v2::Transfer` (O0):
  `fn run(&self, ctx: &GroupCtx, paths: &[SendPath]) -> Vec<TransferResult>`.
- The framed request body is a `Read` that yields the 4-byte length, the
  header and then each payload from the caller's buffers, so the HTTP
  client sends an exact `Content-Length` without copying the window.

## Tests per requirement

Rust tests trace IDs with `#[cfg_attr(any(), bloomery("<ID>"))]` and assert
exact variants. The in-process v3 fake is the
`stockhouse-upload-fake` library (used in-process), shares the HTTP stub of
`stockhouse-test-support`, models per-tenant possession (two tenant bases),
staging retention as a controllable clock, chunk hashing, recipe rebuild
with NarHash checks and every reply of the tables, and records requests,
body sizes and peak concurrency.

| IDs | Test file | What it asserts |
| --- | --- | --- |
| PROTO-CHUNK-001 | `chunk/tests/nar_chunks.rs` | a NAR with empty, 1-byte, 64 KiB, 2 MiB files and symlinks: chunks start at every file's first byte, no empty-file chunk, chunk bytes never include framing (compare with the parsed contents ranges) |
| PROTO-CHUNK-002 | `chunk/tests/profile.rs` | sizes 1, 65 536 and 65 537 are one chunk; 65 538 can cut only at 65 537 (65 536 zeros then `eb 59 00` gives 65 537 and 2; no single byte cuts at 65 536); 1 048 577 and 2 097 153 zeros give `CHUNK_MAX` chunks and a 1-byte tail; all lengths in 1..=1 MiB over random inputs; only the last chunk below `CHUNK_MIN`; constants equal the spec |
| PROTO-CHUNK-003 | `chunk/tests/profile.rs` | the reference gear table from `md-5` equals the one in use; `GEAR[0]`, `GEAR[255]` values |
| PROTO-CHUNK-004–005 | `chunk/tests/id.rs` | `derive_key` with the context; the BLAKE3 official `derive_key` vector as a sanity check of the call; render lowercase; `Invalid` for uppercase, 63/65 chars, non-hex |
| PROTO-CHUNK-006 | `chunk/tests/vectors.rs` | every published vector, regenerating `X` from the BLAKE3 XOF |
| PROTO-CHUNK-007 | `chunk/tests/reference.rs` | a test-local implementation of the cut pseudocode (no `fastcdc`) against the chunker on seeded random inputs up to 8 MiB, zeros, `0xff` runs and odd lengths |
| PROTO-RECIPE-001–002, 007 | `chunk/tests/recipe.rs` | canonical recipes for the three vectors (byte-exact constants for the small two; segment list, plain BLAKE3 and pieces for the large one, built in memory); rebuild equals the NAR for random trees |
| PROTO-RECIPE-003 | `chunk/tests/recipe.rs` | each error in rule order with its offset |
| PROTO-RECIPE-004 | `chunk/tests/recipe.rs` | a synthetic NAR stream whose framing passes 256 MiB stops with `TooLarge` and does not read the remainder (counting reader, generated lazily) |
| PROTO-RECIPE-005 | `chunk/tests/nar.rs` | wrong magic, bad padding, unknown node type, unsorted or duplicate entry names, early end, trailing bytes |
| PROTO-RECIPE-006 | `chunk/tests/recipe.rs` | piece counts and last-piece sizes at 1 MiB − 1, 1 MiB, 1 MiB + 1, 256 MiB; pieces are emitted as each completes (the builder never holds more than one partial piece) |
| PROTO-NEGOTIATE-006–007 (amended) | `wire_v2/tests/version.rs` | the new mode × offered table including `v3`; `WIRE_VERSIONS == [1, 2, 3]` |
| PROTO-V3-001–003 | `wire_v3/tests/paths.rs` | the four paths; `"version":3` in every v3 body and v2 bodies unchanged; 403 and 404 with non-JSON and JSON bodies are `NotSupported` on every v3 route, completion `unknown_upload` is a refusal |
| PROTO-V3-004 | `wire_v3/tests/replies.rs` | request-level table on the three batch routes with `Retry-After` cases |
| PROTO-V3-005–007 | `wire_v3/tests/query.rs` | builder, round-trip at 4096, error order; reply subset rules (foreign, repeated, reordered, extra key, 512 KiB + 1) |
| PROTO-V3-008–011 | `wire_v3/tests/chunks.rs` | framing bytes and `Content-Length`; `Duplicate`, `InvalidSize` (0, 1 MiB + 1), `BatchFull` at 1024 entries or 32 MiB; reject a raw header above 128 KiB; header parse errors in order with `LengthMismatch`; reply results, mismatches and the 256 KiB cap |
| PROTO-V3-012, 014–015 | `wire_v3/tests/complete.rs` | request bytes and piece-count rule at 14 bytes, 1 MiB boundaries and 256 MiB, 32 KiB cap; missing-list rules; `verifying` rejected outside completion replies |
| PROTO-V3-013, 016–018 | `wire_v3/tests/complete.rs` | one test per reply group: 200/202 states with `Retry-After`; each refusal body; 401/429/503 with non-JSON bodies; unexpected statuses and bodies, 512 KiB + 1, oversized 403/404 as `NotSupported` |
| PROTO-SERVER-001–021 | `upload_fake/tests/conformance.rs` | one test per ID against the fake with two tenants: tenant 2 sees tenant 1's chunks as missing and its completion gets `missing_chunks`; presence uses only the tenant index (a counter on the shared index stays zero) and leaves retention times unchanged; for a chunk tenant 1 holds and a new one, tenant 2's `stored` reply for the same id is byte-identical with and without tenant 1's holdings, the tenant-scoped copy and possession record exist before the reply, the staging charge is equal and dedup runs only afterwards; a foreign chunk with a wrong `len` gives the same 422 body as a never-seen one; a request failing several checks gets the first, including step 0 (caps, state, limiter) before piece possession before geometry; bad piece geometry; size sum refused with a content-read counter at zero; grammar and hash failures; forced eviction and retention expiry injected between the possession check and the outcome, between steps 1 and 2 and between 2 and 5, never removes a pinned chunk, and a chunk deleted from storage after admission gives `missing_chunks` or 503, never `verification_failed`; limiter 429 before step 1, charges of `recipe_size` and `nar_size`, repeats never limited; LRU eviction before `staging_full`; capacity 503 identical for held and new bytes; 413 for a declared and for an undeclared (chunked-coding) oversized body; longer and shorter framed bodies; 24-hour retention on a fake clock; the allowance floor with one maximum NAR; completion repeats while verifying and after `verified`; `verified` survives a fake restart after the reply; tenant 1 rate-limited while tenant 2 is served; a path only tenant 1 holds is `open`, not `present`, for tenant 2 on declare, completion and small batches |
| PROTO-SMALL-001–004 | `wire_v3/tests/small.rs` | builder limits (256, 1 MiB + 1, 32 MiB), header bytes, parse order, per-entry results with `open` unexpected |
| INGEST-CONFIG-007 (amended) | `uploader_config/tests/config.rs`, `lease/tests/lease_config.rs` | `v3` accepted; `v4` is `Parse` |
| INGEST-V3-001–003, 011 | `upload_v3/tests/negotiate.rs` | `auto` against `[1,2,3]`; `v3` against `[1,2]`; `v2` against `[1,2,3]` sends no `v3/` request; `auto` against `[1,2]` |
| INGEST-V3-004 | `upload_v3/tests/group.rs` | control requests are the v2 routes with v2 bodies; reconcile, declare and publish behave as the v2 tests expect (reuse two v2 scenarios) |
| INGEST-V3-005 | `upload_v3/tests/negotiate.rs` | `v3` mode: a `v3/chunks` 404 mid-group: running transfers finish, nothing new starts, later jobs `protocol v3 not available`, next call probes |
| INGEST-V3-012 | `upload_v3/tests/negotiate.rs` | `auto` mode: a 403 on `v3/chunks` logs a warning (captured), the refused path is transient, the group's other paths go through `v2/nar`, a later call within the hour sends no probe and no `v3/` request, a call after the hour probes again |
| INGEST-V3-006–007 | `upload_v3/tests/split.rs` | dispatch order and batching at the 1 MiB threshold (1 MiB small, 1 MiB + 1 chunked), `BatchFull` at 256 and 32 MiB; peak concurrency equals `max_inflight_nars` with small batches counted as one slot |
| INGEST-V3-008, 014 | `upload_v3/tests/fallback.rs` | a synthetic dump whose recipe passes 256 MiB: dump killed and reaped, no completion, one `PUT v2/nar`; that transfer answered 413 with a text body is `Rejected("<path>: NAR exceeds the server's proxy body limit")`, and with the protocol's `too_large` JSON keeps the v2 rejection |
| INGEST-V3-009, 013 | `lease/tests/lease.rs` | version 3 renews with one `v2/leases`; `v3` against `[1,2]` exits 75 with no renewal |
| INGEST-V3-015 | `upload_v3/tests/memory.rs` | the fake records body sizes and the transfer reports its buffered bytes through a test hook: at most 32 MiB per small batch and 16 MiB + 2 MiB per chunked transfer, including a 3-piece recipe |
| INGEST-V3-010 | `upload_v3/tests/bounds.rs` | a hostile fake (always `missing`, `MissingChunks`, `staging_full`, `Verifying` until the deadline, `unknown_upload` once) stays within the per-path counts |
| INGEST-CHUNK-001 | `upload_v3/tests/chunked.rs` | windows close at 16 MiB or 1024 identities (fake records entry counts and body sizes); the dump is not read during a flush (pipe-backed fake dump) |
| INGEST-CHUNK-002–003 | `upload_v3/tests/chunked.rs` | query then upload exactly the missing set; no upload when none missing; identities confirmed earlier in the pass not queried again; a chunk the client uploaded and the fake later forgot, or that only tenant 2 holds, is uploaded again |
| INGEST-CHUNK-004 | `upload_v3/tests/chunked.rs` | corrupted dump (hash and size) and a non-NAR dump: `Rejected` with the exact messages, no completion |
| INGEST-CHUNK-005–006 | `upload_v3/tests/complete.rs` | recipe pieces in the final window's query; the fake checks the queue file's `nar_sent` when the completion starts |
| INGEST-CHUNK-007–009, 015–018, 020 | `upload_v3/tests/complete.rs` | one test per completion group: success states; `Verifying` repeats with recorded waits (`Retry-After` 1, absent → 5, 31 → 30) until `request_timeout_secs + ceil(nar_size / 16 MiB)` capped at 3600 on a fake clock, then uncertain; `MissingChunks` with a foreign name is a protocol violation, with valid names one re-pass, a second one transient; refusals rejected; quota; `unknown_upload` rework; three outages or an invalid completion reply end uncertain |
| INGEST-CHUNK-010, 019 | `upload_v3/tests/staging.rs` | `hash_mismatch` result; `staging_full` narrows to one chunked transfer (fake records concurrent chunked transfers), retries at most twice, then `staging full` |
| INGEST-CHUNK-011 | `upload_v3/tests/resume.rs` | the fake drops a chunk upload after storing half its chunks: the client queries again and uploads only the rest; presence 503 resends identically; three failures end transient |
| INGEST-CHUNK-012 | `upload_v3/tests/resume.rs` | a job stopped mid-transfer, then a fresh backend: `v2/status` first, then only the missing chunks; queue directory contents byte-identical in format to v2 |
| INGEST-CHUNK-013–014 | `upload_v3/tests/chunked.rs` | `BadRequest`, `TooLarge` and `ReplyError` on both chunk routes end the path transient, never rejected; per-request timeouts recorded by the stub |
| INGEST-SMALL-001–005 | `upload_v3/tests/small.rs` | mismatching and failing dumps left out, no request when empty; marks durable before the body; per-entry mapping; lost reply before and after the body; next job's `v2/status`; `BadRequest` and `TooLarge` transient for every entry |
| INTEGRATION-MODULE-027 (amended) | `tests/module-upload-protocol.test.nix` | `"v3"` written to both files; `"v4"` refused |
| INTEGRATION-VM-036–038 | `tests/vm-upload-v3.test.nix` | request log and body sizes with `body-cap`; the rebuilt variant's uploaded chunk bytes; `v2-only` fallback |
| INTEGRATION-VM-039–040 | `tests/vm-upload-v3-recovery.test.nix` | `drop-chunks-after-8` and a restart mid-transfer, with per-chunk receive counts; `verifying-once` |

## Fake server (`stockhouse-upload-fake`)

The owner chose Rust for the fake so that Bloomery covers it; only the
NixOS test scripts stay Python. Port first, then extend:

- Port `tests/lib/upload_server.py` behavior for v1 and v2 exactly: routes,
  strict parsing, state file, every control file (`v1-only`, `quota`,
  `quota-bytes`, `down`, `drop-publish`, `busy-once`, `forget-<id>`,
  `stall-<hash>`, `present-<hash>`, `reject-<hash>`, the lease controls and
  the rest), and the log line formats the VM stories read. The existing
  v1 and v2 VM stories must pass unchanged on the binary before the Python
  file is removed.
- Two tenant bases, `/t/1/` and `/t/2/`, each with its own uploads, held
  paths and chunk possession.
- `GET protocol`: `[1,2,3]`; `[1,2]` with `v2-only` (404 for `v3/`);
  `v1-only` as before; `refuse-v3` answers 403 to every `v3/` route while
  the probe still offers 3.
- Chunk store `chunks/<id>` (content, shared, deduplicated asynchronously
  after the reply as rule 3 requires) and `possess/<tenant>/<id>` (size,
  time of the last `stored`, pin count), written before the reply; presence
  answers from `possess/` only; `forget-chunk-<id>` drops possession.
- `v3/chunks`: 413 before reading for a declared length over 32 MiB and at
  32 MiB for an undeclared body, a tenant-scoped copy per `stored`,
  strict header, framing against the received body, hash each payload,
  staging accounting in bytes sent with LRU eviction of unpinned entries
  (`staging-bytes` sets the allowance), `capacity-full` answers 503,
  `drop-chunks-after-<n>`.
- `v3/complete/<id>`: step 0 (caps, upload state, limiter with the byte
  budget), then the five steps in order using only `possess/` until step
  5, pins taken with the possession checks, eviction and expiry hooks the
  tests can fire between steps, NAR grammar, SHA-256 and size checks,
  `verifying-once`, `rebuild-limit` (429 with `Retry-After: 1`).
- `v3/nars`: per-entry verification against the declarations.
- `body-cap`: answer 413 with a text body when `Content-Length` exceeds it,
  before reading the body, as a capping proxy does.
- Counters for tests: content reads, body bytes read, per-chunk receipts,
  peak concurrent transfers; logs as the VM stories need (`requests.log`
  with body sizes, `chunks.log` per chunk entry with tenant, id and result).
- The binary takes the token file as its only argument, like the Python
  fake, so `tests/lib/vm.nix` changes only the executable.

## VM changes

- `tests/lib/vm.nix`: `fakeProtocol` accepts `"v2"` (creates `v2-only`) and
  `"v3"` (the default); existing v2 stories pass `"v2"`, so their request
  expectations are unchanged.
- The large test path is built in the VM from a fixed seed (for example
  150 MiB of BLAKE3 XOF output split into a few files) so it is
  deterministic and needs no download; its variant changes one small file.
- New stories use the pinned nixpkgs default Nix package per VM-010 and are registered in `tests/flake.nix`. Each
  traces at most five IDs.
- The node runs `stockhouse-upload-fake` from the flake's packages instead
  of `python3 tests/lib/upload_server.py`.

## Validation

- `nix fmt`; `git add -A` before any nix command.
- `nix develop . --command bloomery sync` after adding each new crate.
- `nix develop . --command bloomery check` passes with every new ID traced;
  commit the rewritten `.bloomery/code-health-summary.json`. Every crate
  scores at least 80 and regresses by at most 2.
- `nix flake check` passes, including the module checks and the thirteen
  VM stories on the pinned nixpkgs default Nix package.
- Independent implementation review, then the slice record in `docs/` with
  Bloomery run IDs, the non-claims (fake servers only, no real server or
  proxy evidence) and follow-ups.
