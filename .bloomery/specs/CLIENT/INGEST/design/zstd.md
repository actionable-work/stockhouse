# Client policy for [v3 encoding](../../PROTO/design/zstd.md)

Add optional integer zstd_level to the server backend TOML alongside
protocol. Omission selects 3. Zero disables encoding. Levels 1 through
19 select that encoder effort. Older strict config readers require
omitting this key. No automatic idle detection. Sample NAR ratios of
2.3–3.1× at 3 and 3.8–5.8× at 19 motivate an explicit high setting for
idle backfill. Independent frames lose cross-entry redundancy. Measure
CPU seconds, wall time, peak memory and wire bytes on representative
mixed data before tuning. Higher effort can slow foreground uploads.

Keep [the existing transfer pipeline](ingest.md). After presence filtering
encode only missing chunks and recipe pieces. Encode each complete small
NAR only after local verification. Work synchronously inside each transfer
slot, one single-threaded encoder at a time. Try once into scratch capped
at D−1, skipping D=1. On no fit or encoder failure retain raw. Replace
the owned bytes only on success, retaining original identity and D.
Reuse selected bytes only on retries already allowed by the base rules.
In particular, never resend an uncertain small batch in the group
(INGEST-SMALL-004). Finalize lengths
before streaming the header and slices. No second dump or full-body copy.

Admit entries by raw sizes including worst-case header growth before
compression. Reserve 1 MiB candidate space inside the existing 18 MiB
chunk transfer or 32 MiB small batch payload ceiling when enabled.
Swap buffers and release the old allocation before the next candidate.
Count capacities including retained slack and preserve dump backpressure.
Keep chunk windows within 16 MiB and existing count caps. Budget codec
workspace separately at most 32 MiB per active slot with input size
pledged and window capped at 1 MiB. Use a bounded context or a proven
upper bound before allocation, falling back to raw if unavailable.
Reuse the aligned allocation across entries and windows in the slot,
reinitializing the context for each independent frame. Release it on slot exit. At N = max_inflight_nars, payload plus codec
is at most 64N MiB (256 MiB at four), excluding existing non-payload
overhead. No compression task queue or extra transfer slots.

Count fully streamed v3 payloads including retries, excluding framing and
control requests. Count raw entries only as fallbacks when enabled. Append
the totals to the single INFO summary on each pass with uploads attempted.

## Planned tests

Each number denotes CLIENT-INGEST-ZSTD-NNN.

| IDs | Test and assertion |
| --- | --- |
| 001–004 | uploader_config omission, 0, 1, 3, 19, −1, 20 and string. Assert exact variants and encoder level via spy. Require smaller output at CHUNK_MAX for every level 1–19 |
| 005–006 | upload fake clock and two endpoints across expiry, downgrade, invalidation, withdrawal and group retry. Exercise protocol compatibility table with recorded request bytes |
| 007–008 | upload_v3 encoder spy on present, missing, repeated and recipe chunks plus valid and locally corrupt small NARs |
| 009–011 | mixed compressible, one-byte, equal and expanding inputs, injected codec failure and lost replies. Compare retained slices and invocation counts |
| 012–016 | concurrent full windows and batches at levels 3 and 19. Verify arena reuse. Track peak capacities, worker count, codec allocation refusal, slow reader backpressure and unchanged dump count. Assert streamed slices and BatchFull at worst-case header and raw capacity boundaries |
| 017–018 | Compare totals with captured payloads including a retry, raw fallback and disabled compression. Assert the complete pass summary |
