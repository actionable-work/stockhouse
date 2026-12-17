# Stockhouse protocol v3 client

The uploader prefers v3 in `auto` when the private tier offers it. It sends
large NARs as content-defined chunks and small NARs in bounded batches. Large
uploads resume by querying tenant-scoped possession. Upload identities and
`nar_sent` still reconcile through the existing queue. Declaration, status,
publish and lease renewal use the v2 routes and codecs under v3.

An unavailable v3 route downgrades `auto` to v2 for the remainder of the
current probe window. Explicit `v3` stops the call and probes again on the
next call. Recipes that exceed 256 MiB use the v2 whole-NAR transfer. The
streaming HTTP transport preserves early refusals and stops the body producer
before its transfer slot is reused.

The reviewed design reserves staging capacity for the largest admitted NAR
plus the full recipe limit. Verification polls use monotonic deadlines with
at least one second between polls. The chunked payload budget includes dump
reads, chunk ownership and recipe assembly. The pinned chunk dependencies are
`fastcdc` 5.0.0 and `blake3` 1.8.7, with `md-5` 0.11.0 for the independent
gear-table test.

The Rust loopback fixture replaces the Python upload server in every upload
and lease VM story. Its conformance tests exercise separate tenant
possession, ordered completion checks, staging, rebuild limits and durable
results. Production interoperability remains the responsibility of the
[server counterpart](PROTOCOL_V3_SERVER.md).

## Implementation review fixes

A further review before merge led to these changes:

- A `Verifying` completion reply resets the outage count, so only three
  consecutive `Busy`, `Unavailable` or transport failures end a path as
  uncertain (`CLIENT-INGEST-CHUNK-018`). The message names the last cause.
- Recipe pieces and the chunker lookahead grow by doubling capped at
  1 MiB, so no buffer copies quadratically or holds more than its limit.
  The chunked window reserves room for request and reply buffers and
  identity sets, which leaves a window of about 12.8 MiB within the 18 MiB
  slot (`CLIENT-INGEST-V3-015`).
- Reply arrays are bounded while they are parsed, so a padded reply cannot
  allocate past the protocol's entry counts.
- An allocator comparison found that mimalloc raised peak RSS 2.2 to 2.9
  times with no speedup, so the client keeps the system allocator.

## Validation

- `nix develop . --command bloomery check` passed all 219 checks in run
  `r3d106b-18ec95edba53573d-0`, including traceability and code health.
- `nix flake check` passed on `x86_64-linux`, including all 13 VM stories
  using the pinned nixpkgs default Nix client and daemon. The proxy limit
  and upload server were loopback fixtures.
- Independent design and implementation rereviews found no remaining
  actionable issues after the fixes above.

## Operational diagnostics

The uploader reports failed jobs by store hash, route, status or failure
class, attempt and retry delay. A permanent rejection has ERROR severity.
INFO totals count logical root NAR bytes per pass, including content already
held by the server. Unknown sizes are counted separately.

On v3 transfer 429 responses the uploader halves new transfer concurrency
for 60 seconds, with a minimum of one slot. Running transfers continue.
Busy and unavailable delays honor Retry-After up to backoff_max_secs.
Small batches retain their status reconciliation on the next due pass.
