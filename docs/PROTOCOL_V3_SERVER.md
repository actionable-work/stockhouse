# Follow-up: server side of upload and lease protocol v3

The client specifies protocol v3 in
[`CLIENT/PROTO` design, "Upload and lease protocol v3"](../.bloomery/specs/CLIENT/PROTO/design/proto.md#upload-and-lease-protocol-v3),
with the public chunk profile
["Chunk profile `stockhouse-cdc-v1`"](../.bloomery/specs/CLIENT/PROTO/design/proto.md#chunk-profile-stockhouse-cdc-v1)
and ["NAR recipes"](../.bloomery/specs/CLIENT/PROTO/design/proto.md#nar-recipes)
(requirements `CLIENT-PROTO-CHUNK-*`, `CLIENT-PROTO-RECIPE-*`,
`CLIENT-PROTO-V3-*`, `CLIENT-PROTO-SMALL-*`, `CLIENT-PROTO-SERVER-*`, and
the amended `CLIENT-PROTO-NEGOTIATE-006`–`007`). This note lists what a
server must implement to interoperate. It is written from this
repository's specs only, names no server, host or deployment, and imports
no server's types; the server reconciles its own types with these codecs
as its own follow-up. Everything in [the v2 note](PROTOCOL_V2_SERVER.md)
still applies.

## What to implement

| Item | Server behavior the client relies on |
| --- | --- |
| Probe | `GET protocol` answers 200 `{"versions":[1,2,3]}`. A server that withdraws v3 answers `[1,2]` and 404 to `v3/` routes. A 403 or 404 on a `v3/` route while the probe offers 3 makes an `auto` client use v2 for the rest of its one-hour selection window |
| v2 routes | `v2/declare`, `v2/publish`, `v2/status`, `v2/leases` and `v2/nar/<id>` unchanged, with `"version":2` bodies, also for v3 clients. A v3 client sends a v2 NAR only for a path whose recipe exceeds 256 MiB |
| Chunk profile | Chunk identities are BLAKE3 `derive_key` under the context `hw-content-blake3-v1 chunk` over the chunk bytes, as 64 lowercase hex. Clients cut regular-file contents with `stockhouse-cdc-v1` (FastCDC 2020, 64 KiB / 256 KiB / 1 MiB, level 1, seed 0); the server never relies on that, it only benefits from matching boundaries |
| `v3/chunks/missing` | 1–4096 distinct ids, 512 KiB. 200 `{"missing":[…]}`: the request's ids the tenant does not possess, in request order. Strictly read-only |
| `v3/chunks` | Framed body (`u32` big-endian header length, JSON header of `{id,size}` entries, payloads back to back): 1–1024 entries, sizes 1 byte to 1 MiB, 128 KiB header, 32 MiB body, `Content-Length` exact. 200 with per-entry `stored`, `hash_mismatch` or `staging_full`. Make each chunk durable as soon as it verifies. Completed chunks may remain after a disconnect or a streamed body overrun |
| `v3/complete/<id>` | JSON naming the recipe's pieces (all 1 MiB but the last, at most 256, `recipe_size` ≤ 256 MiB, body ≤ 32 KiB). Apply step 0 and the five checks of conformance item 5 in order. Replies: 200 `verified`/`present`/`published`; 202 `verifying` (optional `Retry-After`) when not done within 30 seconds; 422 `missing_chunks` with 1–4096 ids; 400 `bad_request` or `verification_failed` (permanent); 404 `unknown_upload`; 409; 413; 507; 401; 429; 503. Idempotent: never two rebuilds of one upload at once; `verified` durable before the reply |
| `v3/nars` | Framed body of 1–256 whole NARs, each at most 1 MiB and equal to its declared `nar_size`, 64 KiB header, 32 MiB body. Each NAR verified and answered on its own as a v2 NAR transfer would be. All `verified` results durable before the 200 |
| States | Unchanged. An upload being rebuilt reports `open` to `v2/status` and `v2/declare`; `verifying` appears only in completion replies |
| Statuses | v2 request-level table for the three batch routes; 404 with any body other than completion's `unknown_upload` means the route is gone. Clients treat a request-level 400 or 413 on chunk and small-batch routes as transient |

## Conformance items (normative)

Each item is a server rule from the protocol design. The client's fake
server implements them and its conformance tests trace the listed IDs; a
server can trace the same items in its own tests.

| # | Rule | Client IDs |
| --- | --- | --- |
| 1 | **Possession only from the tenant's own bytes.** A tenant possesses a chunk only when the server holds bytes that tenant sent (chunk upload, recipe piece, or inside a NAR it sent by any version) and still retains them for it (staged and not yet forgotten, pinned by a running completion, or referenced by an upload or path held for it). Chunks held in the content of the tenant's own verified uploads count as possessed, and a server may answer from that content after staging has forgotten them. Nothing else counts. A server may, but need not, index the chunks of whole NARs sent by v2 or small batches; clients do not assume it | `CLIENT-PROTO-SERVER-001` |
| 2 | **No presence oracle.** Presence reflects only the tenant's possession, looked up in a tenant-scoped index (never a global index filtered afterwards); anything else is missing even when stored. Read-only: never stores or makes the server keep a chunk longer | `CLIENT-PROTO-SERVER-002` |
| 3 | **Tenant-scoped `stored`.** Every `stored` makes durable, before the reply, a tenant-scoped copy of the bytes the tenant sent (or a write of equal size and cost) with its possession record. Whether another tenant holds the bytes changes nothing before the reply: not the write, not staging accounting, not a 503 decision. Cross-tenant dedup and compaction only afterwards, asynchronously | `CLIENT-PROTO-SERVER-003` |
| 4 | **No claim by hash.** Completion reads chunks only through the tenant's possession index | `CLIENT-PROTO-SERVER-004` |
| 5 | **Completion order.** (0) request caps and body parse; upload state (`unknown_upload`; current state for `verified`/`present`/`published`; `verifying` for a repeat of a running rebuild, never limited, charged or restarted); rebuild limiter (429). (1) pieces possessed (else `missing_chunks`), then piece geometry (all 1 MiB but the last; last `recipe_size − (n−1)·1 MiB`; concatenation `recipe_size`) and recipe grammar (else `bad_request`); (2) possession of every named chunk, whatever its `len` (else `missing_chunks`); (3) each segment `len` equals the possessed chunk's size (else `bad_request`); (4) Σ`len` equals the declared `nar_size`, from the parsed recipe before reading any content (else `verification_failed`); (5) rebuild, NAR grammar, SHA-256 and size (else `verification_failed`). Steps 1–4 use only the tenant-scoped index. A chunk held only by another tenant, with a right or wrong `len`, gets the same 422 as a never-seen chunk. `verified` is durable before the reply. Rebuild timing is not part of any reply's contract | `CLIENT-PROTO-SERVER-005`–`008`, `018`, `019` |
| 6 | **Never trust client chunking.** Hash every chunk on receipt; report `verified` only after the rebuilt NAR parses and matches. Accept any recipe that passes item 5; re-chunk freely | `CLIENT-PROTO-SERVER-009` |
| 7 | **Pinning.** Take pins atomically with the possession checks of steps 1 and 2 (or before them); from then until the outcome is durable or the rebuild is abandoned, every chunk and piece referenced stays possessed, across `verifying`, eviction and forgetting. A chunk lost after admission is `missing_chunks` or 503, never `verification_failed` | `CLIENT-PROTO-SERVER-010` |
| 8 | **Bounded rebuilds.** Admit through a per-tenant limiter before step 1: at least one concurrent rebuild, and a rebuild byte budget per time window of at least the largest admitted `nar_size` plus 256 MiB. Charge `recipe_size`, plus `nar_size` when step 5 is reached. Over either limit, 429 with `Retry-After`, nothing started | `CLIENT-PROTO-SERVER-011` |
| 9 | **Staging.** A per-tenant allowance, in bytes the tenant sent, of at least the largest admitted `nar_size` plus 256 MiB, for staged chunks no verified upload references. Before refusing, evict the tenant's least recently stored staged chunks that no running completion pins; `staging_full` only when the entry still cannot fit. How long to keep a staged chunk is the server's decision: after `stored`, keep it long enough for the transfer it belongs to (recommended: at least 12 hours), but forgetting it at any earlier time is allowed, except while a running completion pins it. A forgotten chunk is simply missing again: a presence query lists it, a completion answers `missing_chunks`, and the client sends it again. A client must never rely on a retention time. A server-wide capacity shortage is 503 for every entry alike, never `staging_full`. Staging and verified bytes are not charged to quota | `CLIENT-PROTO-SERVER-012`, `013`, `016`, `017` |
| 10 | **Request limits.** JSON and header byte caps apply before parsing. A declared `Content-Length` over 32 MiB is 413 before reading; a body without `Content-Length` is read with a hard 32 MiB cap (413 beyond it); framing checked against the body actually received (longer: 400; shorter: broken connection, completed chunks kept). Rate limits and overload per tenant, 429 or 503 | `CLIENT-PROTO-SERVER-014`, `015`, `020` |
| 11 | **v2 equivalence.** v3-completed uploads are the same uploads as for v1 and v2, published with `v2/publish` and queried with `v2/status` | (v2 note) |
| 12 | **Path-level presence is tenant-scoped.** v2 defines `present` as the path held "from any upload". A server offering v3 narrows it on every route a v3 client uses (`v2/declare`, `v2/status`, `v2/publish`, completion, small batches): `present` only for paths held for the tenant or already served publicly to it | `CLIENT-PROTO-SERVER-021` |

## Known limitations

- **Multi-machine staging contention.** A server that keeps chunks for the
  transfer they belong to lets a tenant with one chunked transfer in flight
  across all its clients make progress (item 9).
  Several machines of one tenant transferring at once can evict each
  other's staged chunks and repeat passes. v3 has no fairness mechanism;
  each client narrows only its own concurrency after `staging_full`.
- **Unpublished verified bytes are uncapped.** Inherited from v2, which
  forbids a retained-byte cap that could block dependencies; they are
  bounded only by the 24-hour verified retention.

## Known gap: large NARs on the v2 fallback

A path whose recipe exceeds 256 MiB (roughly a million files) falls back
to a v2 NAR transfer of the whole NAR in one body. Behind a proxy that caps
request bodies that cannot succeed when the NAR is larger than the cap; the
client then gets the proxy's own 413 and rejects the path with
`NAR exceeds the server's proxy body limit` (`CLIENT-INGEST-V3-014`).
A later protocol revision could send oversized recipes in parts.

## Cost model the design assumes

- Presence queries are reads. Chunk uploads are content writes (create-only
  objects or equivalent) plus a tenant-scoped possession write, not
  authority commits.
- One durable write per completion (the `verified` record, as for a v2
  NAR) and one per small NAR batch however many entries it verifies.
  Declare, publish and leases keep v2's one commit per request.
- Checks 1–4 of item 5 use only the possession index and the recipe;
  rebuilding reads every chunk of the NAR once. A server may verify
  incrementally in recipe order but must not report `verified` before the
  full check.
- A typical client request pattern for a closure of `N` paths of which `M`
  are new: `ceil(N/1000)` declares, about `M_small / 256` small batches,
  for each large new path one presence query and one chunk upload per 16 MiB
  window plus one completion, and `ceil(M/1000)` publishes. A rebuilt large
  path whose content mostly exists costs about one presence query, one
  small chunk upload and one completion.
- Bodies stay at or under 32 MiB, under a 100 MB proxy cap with room to
  spare, and no reply waits on work proportional to NAR size, so a proxy's
  origin timeout (about 100 seconds) is never reached. 1024 entries per
  chunk upload keep a request's hashing and tenant-scoped writes well under
  30 seconds.
- Clients wait for `verifying` up to about 16 MiB/s of rebuild rate (capped
  at one hour), then stop safely and resume in a later job.

## Client qualification

The client is qualified against `stockhouse-upload-fake`, a test-only Rust
crate (with a thin binary for the VM stories) that implements these rules
from the specs, including two tenants. It claims nothing about any real
server. End-to-end v3 evidence against a real server is deferred to that
server's own drill.

## Optional zstd extension

Implement [CLIENT-PROTO-ZSTD-001 through 017](../.bloomery/specs/CLIENT/PROTO/design/zstd.md)
on both framed routes before adding `"v3_encodings":["zstd"]` to the
probe document. Raw entries remain valid. Compressed entries append
`"enc":"zstd"` and a positive integer `len` smaller than the decoded size.
Count the header and payloads against 32 MiB for both representations.
Validate a single dictionary-free frame with a window at most 1 MiB.
Check identities on decoded bytes. Refuse bad entries with
`hash_mismatch` or `verification_failed` and resume at the next wire
boundary. Withdraw the offer and drain cached selections and outstanding
groups before removing support. Reconcile the public vectors against
the server implementation before rollout.
