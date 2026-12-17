# Optional zstd in protocol v3

This extension supersedes the compression row in [the base design](proto.md)
only for negotiated transfers. The existing V3 and SMALL renderers and
closed parsers remain the raw profile. See [client policy](../../INGEST/design/zstd.md).

## Selection and compatibility

Example 200 body for authenticated GET protocol

```json
{"versions":[1,2,3],"v3_encodings":["zstd"]}
```

Run the existing capped version classifier first (NEGOTIATE-002 still
ignores extra keys for version selection). Read the capability separately
from that same successful document only for selected version 3. Both
auto and pinned v3 require the offer. Raw is implicit and always accepted.
Only an array entirely of strings containing exact lowercase "zstd"
enables the extension. Ignore unknown strings and repeated tokens.
A missing, empty or ill-typed list grants nothing. Invalid versions,
failed probes and 404 retain existing behavior. No additional probe.

| Client in auto mode | v1 only | v2 highest | v3 without offer | v3 offering zstd |
| --- | --- | --- | --- | --- |
| Through v2 | v1 | v2 | v2 | v2 |
| Base v3 | v1 | v2 | raw | raw |
| Extended v3 | v1 | v2 | raw | raw or mixed per entry |

Assumes lower versions offered. Existing forced-version errors stand.
Scope the capability to the endpoint's current one-hour selection.
Snapshot it with the version for a group including retries. Forget it
on invalidation or downgrade for subsequent work. Roll out readers on
both routes everywhere behind an endpoint before advertising. Withdraw
the offer first and drain cached selections plus outstanding groups
before removing readers. A stale offer gives no new retry or downgrade
on 400. Existing presence and status recovery cover uncertain writes.

## Entry layout

POST v3/chunks and v3/nars retain their media types and version.
No HTTP Content-Encoding. Each example shows the complete JSON header
with placeholder identities and illustrative byte counts.

```json
{"version":3,"chunks":[{"id":"<A>","size":4096,"enc":"zstd","len":912},{"id":"<B>","size":84}]}
{"version":3,"nars":[{"id":"<U>","nar_size":1024,"enc":"zstd","len":300}]}
```

Each entry declares decoded bytes D in size or nar_size. Omit both
optional keys for raw (wire length W = D). Otherwise append the enc
flag then len, the positive integer byte length W of one independent
standard zstd frame, including frame overhead, W < D. No dictionaries,
skippable frames, concatenation or padding. Use a window at most 1 MiB.
No level on the wire. Payload slices follow in header order. The first
example sends 912 bytes then 84. Content-Length = 4 + H + ΣW where
the big-endian u32 H counts actual UTF-8 header bytes.

Keep base validation order, duplicate identity rules, entry counts
(1024/256), H caps (128/64 KiB) and D range 1..1048576 for both.
Unknown or duplicate keys and wrong JSON types are Malformed. At field
validation reject missing partners, unknown enc or invalid integer range
as InvalidField { index, field } naming the missing or offending key.
Use checked sums. Require both actual framing and 4 + H + ΣD within
32 MiB. LengthMismatch covers overflow, budget excess or disagreement
with Content-Length. A declared wire body above cap gets 413 before
reading. Other header errors get 400 before any storage. Base transport
truncation and overrun rules stand.

## Receiver

Read exactly W through a limited reader. Before allocating decoder
history enforce the window cap. Reject a supplied frame content size
different from D. Never allocate based on frame claims. Stream into a
bounded tentative sink with at most D output bytes, including across
blocks. At capacity require frame completion without further output.
Reject short output, excess output, decoder errors and leftover input.
Discard failed tentative data and drain only the remainder of this W
before processing the next entry. A short HTTP read still fails transport.

Verify ChunkId on decoded chunk or recipe piece bytes. For a small NAR
check D against the upload declaration before decoding and verify the
decoded NAR against that declaration including NarHash and NarSize.
Keep base authorization, possession, durability and reply ordering.
For an otherwise eligible entry map invalid frame or decoded integrity
failure to hash_mismatch (chunk) or verification_failed (NAR). No
possession or verified state follows failure. Presence, recipe references,
completion, publish and lease messages are unchanged. After verification
a server may keep decoded bytes, retain the frame or recompress locally.
Storage representation is outside the protocol.

## Planned tests

Each number denotes CLIENT-PROTO-ZSTD-NNN. Trace each separately.

| IDs | Test and assertion |
| --- | --- |
| 001 | upload_fake accepts raw and compressed entries together on both advertised routes |
| 002–003 | wire_v2 probe vectors for both modes, extra tokens, wrong case, mixed types, absent key, invalid versions and 404 |
| 004–006 | wire_v3 golden headers and exact binary offsets on both routes, mixed and all raw, including base parser interoperability |
| 007–009 | wire_v3 negative vectors for each key, limit ±1, count and aggregate decoded overflow despite tiny wire length, fake HTTP 400/413 with empty state |
| 010–013 | upload_fake bounded reader with oversized window, forged or absent content size, D±1, corrupt, dictionary, concatenated, skippable and trailing bytes. Instrument maximum output and next slice offset |
| 014–015 | upload_fake wrong digest, recipe reconstruction, declaration mismatch and raw/compressed equivalence across levels |
| 016–017 | upload_fake bad middle frame between two good entries on each route, exact ordered errors and durable state via presence/status |
