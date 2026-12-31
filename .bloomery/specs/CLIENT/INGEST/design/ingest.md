# Ingestion design

Build success never implies upload success. The post-build hook only
records intent durably and returns; a separate long-running uploader does the
work. The queue is a directory, so the hook (run by the Nix daemon as root)
and the uploader (a service user) share it without sockets, locks or a
running peer.

## Queue layout

```text
<queue>/               owned by the uploader user, never by root
  FORMAT               "stockhouse-queue-v1\n"
  LIMITS               "max_pending=<n>\n", written by the uploader
  pending/<hash>.json  one record per store path awaiting upload
  failed/<hash>.json   records that exhausted retries, were rejected or corrupt
  done/<hash>.json     upload ledger: identity and time of each completed upload
  done/<hash>.again    an expired record: the path was uploaded once
  UPLOADED_TTL         "uploaded_ttl_secs=<n>\n", written by the uploader
  uploads/<hash>.json  server backend: wire state of a closure path in progress
  tmp/                 staging for atomic writes
  overflow             one byte per path dropped while full (≤ 1 MiB)
  overflow.rescan      the overflow marker a running rescan has taken over
```

`<hash>` is the 32-character store path hash, so a store path has at most one
pending record. A record is JSON:

```json
{"version":1,"id":"<UploadId>","store_path":"/nix/store/…","enqueued_at":0,
 "attempts":0,"next_attempt_at":0,"last_error":null}
```

Times are Unix seconds. `failed/` records add `"reason"`. Done records hold
`version`, `id`, `store_path` and `uploaded_at`. A record whose `version` is
not 1 is treated as corrupt.

`Queue::create(dir, max_pending)` (uploader side) makes the layout, writes
`FORMAT` if absent and rewrites `LIMITS`, so the hook and the uploader always
share one capacity. `Queue::open` (both sides) requires `FORMAT` to equal the
current value (`QueueError::UnsupportedFormat` otherwise, and
`QueueError::NotInitialized` when `FORMAT` or `LIMITS` is missing or
`LIMITS` does not parse). `LIMITS` is replaced atomically (staged, `fsync`ed,
renamed), so a producer never sees a torn file. A rollback to an older client keeps the same format;
a future format change must ship its reader before its writer.

`uploads/` is an additive part of format v1: `Queue::create` makes it when
absent, `Queue::open` does not require it, and the hook, older clients and
the other backends never read it. Record, done and `FORMAT` contents are
unchanged, so a rollback to the groundwork client ignores the directory.

Every record write stages a file in `tmp/`, `fsync`s it, moves it into place
and `fsync`s the directory. A new pending record is placed with a hard link,
which fails if the name exists, so concurrent hooks enqueueing the same path
create exactly one record and the first identity wins. Staging names are
`<pid>-<n>.tmp`; a name already taken (left by a crashed process whose pid
was reused) is skipped for the next `n`, and a staging write that fails
removes its own file. Leftover staging files are never read.

## Enqueue

`Queue::enqueue(path, now)` returns:

1. `AlreadyUploaded` if `done/<hash>.json` still counts (below);
2. `AlreadyQueued(id)` if `pending/<hash>.json` exists, keeping its identity;
3. `AlreadyFailed(id)` if `failed/<hash>.json` exists, keeping it visible
   for an operator rather than retrying it with a new identity (except a
   failed ask that is old enough, below);
4. `Overflow` if `pending/` already holds `max_pending` records; a producer
   appends one byte to `overflow` unless it has reached 1 MiB;
5. otherwise `Queued(id)` with a new `UploadId`, `attempts = 0` and
   `next_attempt_at = now`.

If `pending/<hash>.json` exists but cannot be read (QUEUE-015, QUEUE-016), the name stays taken
until the uploader quarantines the record. The enqueue then returns
`Overflow` and, when the producer records overflow (the hook does; rescan
keeps its own markers), appends to `overflow`, so a later rescan enqueues the
path. A rescan does not queue a path with `done/<hash>.again`: that one waits
for its next build or push.

The pending count is read once per producer batch (one hook invocation), so
the bound is `max_pending` plus the paths of producers racing at once.
Overflow records only a count: the rescan finds dropped paths from the store.

### Asking again

The server may remove a path, so a done record counts only while it is younger
than the path's lifetime: `uploaded_ttl_secs` (default 86400) and a share of up
to a quarter of it on top, taken from the path's hash, so that paths uploaded
together are not all asked about in the same minute. A record
later than the current time, one that does not parse and one with another
version do not count. The uploader stores the lifetime in `UPLOADED_TTL`, which
the hook and push read.

Enqueueing such a path forgets the record, then places a pending record. A
server that still has the path says so and no content is sent. Forgetting
renames `done/<hash>.json` to `done/<hash>.again`, which stays: a path with it
was uploaded once and is only ever asked about again. A crash between the two
steps leaves the marker, and the next build asks. Every completion replaces the
done record atomically.

An ask can fail: retries run out in a long outage, or the server rejects it.
The record moves to `failed/` with the time of failure in `next_attempt_at`.
For a path with the marker it counts for one such lifetime from then, and until then
it is reported as failed. After that, or when that time is later than now or
the record does not parse, the next enqueue removes it and places a pending
record. A path never uploaded stays failed.

Asking again is never allowed to crowd out new paths. It happens only while
`pending/` holds fewer than half of `max_pending` records, rounded up;
otherwise the result is `AskLater`, the records stay and a later build asks.
`stockhouse push` reports it as a full queue and exits nonzero; the hook says
nothing. No overflow marker is written, since a rescan does not queue these
paths. Paths with the marker are uploaded
after all other due records. Rescans never ask again, so a lifetime passing does not queue the whole store. Uploads treat
an expired dependency of a closure as not uploaded and declare it.

## Upload identities

The server backend uploads every path of a closure, not only the queued
root, and each path needs an identity that is stable across retries and
restarts, because the server treats it as an idempotency key. The queue keeps
that wire state per store path, so overlapping closures share it:

```json
{"version":1,"id":"<UploadId>","store_path":"/nix/store/…","nar_sent":false}
```

- `Queue::upload_state(path)` reads the path's current pending record for
  both roots and dependencies. A valid pending record's `id` is
  authoritative. If the `uploads/` entry is absent or has a different
  identity, write a durable entry with the record's identity and
  `nar_sent = false`. If the identities match, keep the existing mark.
  Without a valid pending record, keep a valid existing entry or stage and
  hard-link a fresh identity with `nar_sent = false`, then read back the
  winner.
- An entry that does not parse, has another version or names another store
  path is moved, bytes unchanged, to `failed/<hash>.upload.corrupt` (counted
  in `status.failed`, like quarantined records) and replaced as above. The server sees a new identity, which costs at most a
  redundant upload.
- `Queue::mark_nar_sent(path, state)` rewrites the entry with
  `nar_sent = true` (staged, `fsync`ed, renamed) and returns only after the
  write is durable. The backend calls it before the first NAR byte is sent.
- `Queue::clear_nar_sent(path, state)` rewrites it with `nar_sent = false`.
- `Queue::renew_identity(path)` replaces an identity after a declaration
  answers `unknown_upload`. It generates a fresh `UploadId`. When the path
  has a valid `pending/<hash>.json` record, rewrite that record first with
  only its `id` changed, even when the path is being uploaded as a
  dependency. Then write the `uploads/` entry with the new identity and
  `nar_sent = false`. Both replacements are staged, synced and renamed
  durably before returning. After a crash between writes, the next
  `upload_state` lookup repairs the entry from the record for either role.
  Before applying a job outcome the worker rereads the pending record and
  uses its current identity for pending, failed and done records.
- `Queue::complete_path(path, id, now)` records a dependency as uploaded: it
  writes `done/<hash>.json` with that identity, then removes the
  `uploads/` entry. A crash between the two leaves an entry that the next
  pass removes.
- `Queue::is_uploaded(path)` is the public form of the ledger check, and
  `Queue::forget_lost(path)` removes a path's `done/<hash>.json` and
  `done/<hash>.again`, so that a rescan can queue it again (used when
  the server reports a ledgered path missing).

Each pass's reconcile step also removes an `uploads/<hash>.json` whose
`done/<hash>.json` exists, or whose store path no longer exists on disk
(`lstat` reports `ENOENT`), so the directory holds only paths still in
progress.

## Post-build hook

Nix runs the hook with `OUT_PATHS` (space-separated store paths) after each
build. Nix stops its build loop if the hook exits nonzero, and the hook blocks
that loop while it runs. `stockhouse post-build-hook --queue <dir>`:

1. `lstat`s the queue directory and requires a real directory (not a
   symbolic link) whose `st_uid` and `st_gid` are both non-zero. When running
   as root it then drops to exactly that `st_uid`/`st_gid` (no name lookup) with
   `setgroups([])`, `setgid`, `setuid`, while still single-threaded, before
   any other filesystem operation. A queue owner who plants symbolic links can
   then reach only what that owner could reach anyway. If any of the three
   calls fails, the hook writes one stderr line, touches nothing and exits 0;
   it never continues as root.
2. Opens the queue without creating it. If it is missing, uninitialized,
   unsupported or unwritable, the hook writes one stderr line and does
   nothing more.
3. Enqueues up to 1024 paths per invocation, counting `pending/` once, and
   records the rest as overflow. Entries that are not valid store paths are
   skipped with a stderr line. The first queue I/O error (an unwritable
   queue shows up here) is logged once and stops the loop without creating
   anything; the periodic rescan recovers the remaining paths.
4. Never contacts the uploader, the network or a server, and never waits for
   an upload.
5. Exits 0 in every case. The CLI catches panics (`catch_unwind`; release
   builds keep `panic = "unwind"`), and the module's hook script also ends in
   `|| true`. The VM suite exercises the hook with the default Nix package
   from the flake's pinned nixpkgs.

## Uploader

`Uploader::upload(&UploadJob { id, store_path, attempts }) -> UploadOutcome`.

When applying an outcome, first check the current ledger. A later group
may have already completed the job's path as a dependency. If so, keep the
done record and remove the pending record. Otherwise apply the following
effects to the current record:

| Outcome | Effect on the record |
| --- | --- |
| `Uploaded` | write `done/<hash>.json` with the current pending `id`, then remove the pending record |
| `Retry(Transient \| Uncertain, msg)` | `attempts += 1`; `next_attempt_at = now + min(base·2^(attempts−1), max)`; `last_error = msg` |
| `Retry(QuotaExceeded, msg)` | as above but `next_attempt_at = now + max` |
| `Deferred(msg)` | `attempts` unchanged; `next_attempt_at = now + max` |
| `Rejected(msg)` | move the record to `failed/` |

When a `Retry` brings `attempts` to `max_attempts` the record moves to
`failed/`. An identity survives retries, uncertain replies, quota
exhaustion and restarts. It changes when a declaration reports that the
server forgot it, as described under Upload identities. There is no jitter, because each client retries its own queue serially.

Each pass:

1. Reconciles `pending/` with the ledger. A pending record whose `done/`
   record exists (a crash between the two writes) is removed, not
   re-uploaded. Stale `uploads/` entries are removed (see Upload
   identities). A pending record that does not parse or has another version
   moves, bytes unchanged, to `failed/<hash>.corrupt` (reason `corrupt`). Its
   identity is unreadable, so a later enqueue of that path starts afresh.
2. Rescans if needed (below).
3. Hands at most `batch_size` due records (`next_attempt_at <= now`), in
   `(next_attempt_at, id)` order with paths asked again last, to `Uploader::upload_batch` as one slice of
   jobs, and applies the returned outcomes (one per job, in job order) to the
   records in that order.

`Uploader::upload_batch(&[UploadJob]) -> Vec<UploadOutcome>` has a default
implementation that calls `upload` for each job in order and returns all
outcomes to the worker when the call ends. The `deferred` and `nix-copy`
backends and the server backend's protocol v1 path use this implementation.
The server backend's protocol v2 path uploads the jobs' closures together
(see Protocol v2 groups). The queue format stays at version 1.

The uploader process then sleeps for `poll_interval_secs` and repeats. A
failing backend only delays records; it never touches the build.

### Backends

- `deferred` (default): every job is
  `Deferred("no upload backend configured (set backend = \"server\")")`.
  Records stay pending and visible until a backend is configured. Once `pending/` is full, new builds only add to the overflow count.
  Overflow rescans are skipped while there is no free capacity.
- `nix-copy`: a local development and test backend. It runs
  `<nix> --extra-experimental-features nix-command copy --to <destination> <store path>`
  where `destination` must be an absolute `file://` URL. Exit status 0 is
  `Uploaded`; anything else is `Retry(Transient)` with at most 512 bytes of
  stderr. It passes no credential and contacts no server.
- `server`: authenticated upload to the private tier with protocol v1, v2
  or v3 (below), selected by the `protocol` setting. It lives in the `stockhouse-upload` crate behind the same
  `Uploader` trait.

## Server backend

`ServerUploader` implements `Uploader` for protocol v1 (see
[the protocol design](../../PROTO/design/proto.md#upload-and-lease-protocol-v1)).
It is built from the validated `ServerEndpoint`, the `nix` executable, the
opened `Queue` (for upload identities and the ledger) and a
`CredentialSource`. It never touches the build: like every backend it runs
only inside the uploader process, and its worst outcome delays a record. The
server backend lives in `stockhouse-upload`, and the lease client lives in
`stockhouse-lease`. They share the upload crate's server endpoint.

### Endpoint and credential

`ServerEndpoint::new(base_url, credential, request_timeout_secs)` checks the
base URL `B`, in order: it parses as an absolute URL
(`EndpointError::InvalidUrl`); its scheme is `https`, or `http` with a
loopback IP literal host (`127.0.0.0/8` or `[::1]`; names such as
`localhost` are not trusted) (`EndpointError::Cleartext` for any other
`http`; `InvalidUrl` for any other scheme); it has no user information,
query or fragment and its path ends in `/` (`InvalidUrl`).

The credential is configured with the shared serde `CredentialSpec` of
`stockhouse-credentials` (`{ file = … }`, `{ systemd = … }` or
`{ server = "<auth configuration file>" }`) and always built with
`stockhouse_auth::source`. When the spec is `server`, the CLI also compares
the private tier URL of that sign-in configuration (the tier its tokens are
for) with `B`; if they differ, the endpoint is refused with
`EndpointError::AudienceMismatch`, so a token is never sent to a tier it was
not issued for. A source that cannot be built, configured or matched at
startup is a configuration error (CLI exit 2). The server must grant the
signed-in credential the scopes `cache:read cache:write`; the client
requests both.

Every request URL is `B` joined with a protocol path rendered by
`stockhouse-wire`, so the bearer credential is only ever sent to `B`'s
origin, under `B`. Redirects are never followed: a 3xx reply is an
unexpected status. The HTTP client is `reqwest`'s blocking client, used only
outside any async runtime, with `connect_timeout = request_timeout_secs`,
`tcp_keepalive = 60 s`, no environment proxy (`no_proxy()`, so
`HTTPS_PROXY` and the like can never receive the bearer), no client-wide
timeout, and, for `http` loopback, no TLS roots, as in the proxy. Each
request has its own total timeout: `request_timeout_secs` for declare,
status and lease requests, and `request_timeout_secs + ceil(nar_size / 256
KiB)` seconds for a NAR upload (a floor of 256 KiB/s). Reply bodies are read
up to the protocol's cap.

The credential comes only from that `CredentialSource`. It is read once per
job, again after a successful `invalidate`, and again immediately before
each NAR upload (an access token lives about ten minutes, and one NAR upload
is bounded by its lifetime on the server). It is sent as
`Authorization: Bearer <credential>`. Neither the credential nor any
response body is ever included in a message, record or log line; messages
name the store path, the request (`POST declare`, `PUT nar` or `GET status`)
and the status or protocol code, for example
`<path>: PUT nar: unexpected reply (status 302)`. A credential that is not a
valid `Authorization` header value is `Deferred("credential unavailable: …")`
and is never sent as an empty bearer.

- Any credential error (`NotConfigured`, `SignedOut`, `RefreshUnavailable`,
  `RefreshRejected`, a store, key or configuration error, a missing or
  unsafe file, `Unsupported`), at any read, makes the job
  `Deferred("credential unavailable: <error>")`, where `<error>` is the
  error's display text, for example
  `credential unavailable: server credential: not signed in` for a signed-out
  machine; that text becomes the record's `last_error`. No request is sent
  after the failed read, no attempt is consumed, and upload entries keep
  their `nar_sent` state for the next job.
- A 401 reply makes the backend call `CredentialSource::invalidate(&sent)`.
  By default the signed-in credential declines a forced refresh within 60 s
  (`INVALIDATE_GUARD_SECS`) of obtaining its token, so a 401 in that window
  normally yields `Retry(Transient)` without a retry. The [test bypass](../../CREDS/design/oauth.md#test-only-invalidation-bypass) changes only the two age checks.
  Only when it returns `true` does it read the credential again and send the
  same request once more (a NAR upload is dumped again). When it returns
  `false`, or the retry is also answered 401, the job is
  `Retry(Transient, "unauthorized")`. A persistent 401 therefore consumes
  attempts; that is recorded as a follow-up.

### Closure

For a job `{ id, store_path: R, attempts }`:

1. If `lstat(R)` reports `ENOENT`, the job is `Rejected("not in the local
   store")` and nothing is contacted.
2. The closure comes from
   `<nix> --extra-experimental-features nix-command path-info --json --recursive <R>`,
   stdout only, capped at 64 MiB (`ClosureError::TooLarge`). A command that
   fails to start or exits nonzero, or produces no output for
   `request_timeout_secs` (polled, like the NAR dump), is
   `ClosureError::Command`; a command still running is killed and reaped.
3. `parse_closure` accepts the shapes the scanner accepts: an object keyed by
   full store path (Nix 2.31 and 2.34 with plain `--json`) or
   `{"info": {<basename>: …}, "version": 2, …}`. For each entry it reads
   `narHash` (SRI `sha256-<base64>` or `sha256:<nix32|hex>`), `narSize`
   (greater than zero), `references` (full paths or basenames), `deriver`
   (full path, basename or `null`/absent) and `ca` (string, or `null`/absent).
   Other fields are ignored. Any other shape or value, an entry whose
   reference is not itself an entry, or a closure without `R` is
   `ClosureError::Format`.
4. A closure of more than `max_closure_paths` entries is
   `Rejected("closure too large")`.

`ClosureError::{Command, Format, TooLarge}` are `Retry(Transient)` with a
message of at most 512 bytes; they describe the local daemon or Nix, not the
path.

The upload order is a topological order of the reference graph with
references before referrers, ties broken by store path bytewise, and
self-references ignored. A cycle (impossible in a valid store) is
`ClosureError::Format`.

### Per-path upload

The job keeps an explicit worklist, initially the closure in upload order;
there is no recursion. A dependency (any path other than `R`) whose ledger
entry exists is skipped without a request: that is path-level
deduplication. `R` itself is never skipped, because the worker only hands
out records that are not in the ledger. For each other path `P` the backend
gets `Queue::upload_state(P)` and runs the steps below. The job
stops at the first path whose result is not "complete" and returns that
result. When the worklist is empty it returns `Uploaded`, and the worker
writes the record's own ledger entry as before. Completing a dependency
calls `Queue::complete_path`. Completing `R` removes its `uploads/` entry
before returning `Uploaded`.

Each path has a budget of 8 declare, NAR and status requests per job; the
single retry after a successful `invalidate` is part of the same request, so
at most 16 HTTP requests are sent for one path. A path that exhausts its
budget is `Retry(Transient, "upload step budget exhausted")`. The once-only
transitions below already bound every legitimate sequence to fewer requests,
so the budget is a backstop against a misbehaving server and is not reached
in production. Two
transitions are allowed at most once per path per job: the missing-reference
round, and declaring again after `unknown_upload`. A second occurrence of
either in the same job is `Retry(Transient)`. Renewing an identity after a
declaration answered `unknown_upload` (below) is a third such transition,
also at most once per path per job.

Declare (`POST uploads/<id>`, `Content-Type: application/json`, body
`UploadDeclaration` from the path-info entry: `store_path`, canonical
`nar_hash`, `nar_size`, `references` as basenames including any
self-reference, `deriver` as a basename, `ca`):

| Reply | Result |
| --- | --- |
| `Present` or `Published` | complete |
| `Open` | `mark_nar_sent`, read the credential, then send the NAR |
| `MissingReferences(m)` | the missing-reference round (below) |
| `Conflict`, `TooLarge`, `BadRequest`, `VerificationFailed` | `Rejected("<path>: <code>")` |
| `UnknownUpload` | the server forgot the identity: `Queue::renew_identity`, then declare again with the new identity (once per path per job; a second is `Retry(Transient)`) |
| `QuotaExceeded` | `Retry(QuotaExceeded)` |
| `Unauthorized` | the 401 rule above |
| `Unavailable`, a transport error, a timeout, `ReplyError` | `Retry(Transient)` |

Send the NAR (`PUT uploads/<id>/nar`, `Content-Type: application/x-nix-nar`,
`Content-Length` = `nar_size`): the body is the stdout of
`<nix> --extra-experimental-features nix-command store dump-path <P>`
(stdin and stderr null), read in 64 KiB chunks through a verifier that holds
back the final chunk. When the dump reaches end of file, the verifier checks
the byte count and SHA-256 against the declared `nar_size` and `nar_hash`
and that the dump exited 0, and only then releases the final chunk. On any
failure it returns a read error instead, so the request is aborted before
the server receives a complete body. On every exit before the dump has been
waited for (a failed check, an aborted or refused request, a timeout, an
early reply), the child is killed and reaped. Memory is bounded by two
chunks whatever the NAR size; no NAR is buffered whole. A size or hash
mismatch is `Rejected("<path>: local NAR does not match its NarHash")`; a
dump that fails to start or exits nonzero is `Retry(Transient)`.

| Reply | Result |
| --- | --- |
| `Present` or `Published` | complete |
| `VerificationFailed`, `Conflict`, `TooLarge`, `BadRequest` | `Rejected("<path>: <code>")` |
| `QuotaExceeded` | `Retry(QuotaExceeded)` |
| `MissingReferences(m)` | the missing-reference round, which then declares again |
| `UnknownUpload` | `clear_nar_sent` and declare again (once per path per job) |
| `Unauthorized` | the 401 rule above (the NAR is dumped again) |
| `Unavailable`, a transport error or timeout before the body was fully sent | `Retry(Transient)` |
| no reply, a transport error, a timeout or a `ReplyError` after the body was fully sent | `Retry(Uncertain)` |

"Fully sent" means the verifier released the final chunk.

Reconcile: when `upload_state` reports `nar_sent = true`, a NAR may have been
sent by an earlier attempt or process whose reply was lost, so the backend
asks first (`GET uploads/<id>`) and never re-sends a NAR without asking:

| Reply | Result |
| --- | --- |
| `Present` or `Published` | complete, with no `PUT` |
| `Open` | read the credential, then send the NAR |
| `UnknownUpload` | `clear_nar_sent` and declare again (once per path per job) |
| `VerificationFailed` | `Rejected("<path>: verification_failed")` |
| `Unauthorized` | the 401 rule above |
| `Unavailable`, a transport error, a timeout, `ReplyError` | `Retry(Uncertain)` |

Missing-reference round: every name in `m` must be one of `P`'s declared
references other than `P` itself; otherwise the result is
`Retry(Transient, "protocol violation")`. For each named path `M`, the
backend first removes `done/<M>` (the server no longer holds it, so the
ledger is wrong), then puts `M` and then `P` back at the front of the
worklist, with `M` in upload order. `M` is then uploaded with the same steps
and may itself have a round. The round uses no attempt of the record and
runs at most once per path per job.

## Server backend, protocol v2

With protocol v2 (see
[the protocol design](../../PROTO/design/proto.md#upload-and-lease-protocol-v2))
the server backend uploads the closures of several due records together and
replaces per-path requests by batches. Everything in "Server backend" above
still applies unless this section says otherwise: the endpoint, credential
and 401 rules, the closure query and its errors, the upload order, path-level
deduplication through the ledger, the `uploads/` identities and `nar_sent`
marks, the verified NAR stream with its child reaping and timeouts, the
outcome messages, and the rule that a NAR is never sent again without asking
the server first.

### Version selection

The backend's `protocol` setting is `auto` (default), `v1`, `v2` or `v3`
(see "Version selection, v3").

- `v1`: the backend never sends the probe and behaves exactly as above.
- `auto` and `v2`: before each `upload_batch` call the backend sends the
  protocol probe unless it holds a selected version younger than
  `PROBE_TTL_SECS = 3600`, and selects the version with `select_version`. The
  selection lives only in the uploader process, so the cache saves probes
  only for a long-running uploader (the module's service); a short-lived
  `stockhouse uploader` run probes once.
- A probe answered `Busy`, `Unavailable`, a transport error, a timeout or a
  `ReplyError` selects nothing: every job of the call is
  `Retry(Transient, "protocol probe: <reason>")` and no upload request is
  sent. The backend never falls back to v1 because a probe failed.
- `NoCommonVersion` (`auto`) is `Retry(Transient, "no common protocol
  version")` and `NotOffered` (`v2`) is
  `Retry(Transient, "server does not offer protocol v2")` for every job.
- A probe answered `Unauthorized` follows the 401 rule: after a successful
  `invalidate` the probe is sent once more with the new credential;
  otherwise, or if that is also `Unauthorized`, every job of the call is
  `Retry(Transient, "unauthorized")` and no upload request is sent. A
  credential error defers every job as usual.
- When any v2 request is answered `NotSupported`, the backend drops the
  selected version and starts no further v2 request in the call. Transfers
  already running finish and their results are recorded. A credential stop
  may abort them. Incomplete paths keep their `nar_sent` marks so a later
  job can reconcile them. The active group's jobs follow the precedence
  below. Later jobs that have yet to start all return
  `Retry(Transient, "<path>: protocol v2 not available")` without contact.
  The backend probes again before the next `upload_batch` call.

With version 1 selected, `upload_batch` uses the default one-job-at-a-time
behavior, so `auto` against a v1 server behaves exactly like `v1` after one
probe per hour.

### Groups

`upload_batch(jobs)` processes the jobs as groups, in job order:

1. After successful negotiation, a job whose root fails `lstat` with
   `ENOENT` is `Rejected("not in the local store")` without an upload
   request. A job whose closure cannot be queried or parsed is
   `Retry(Transient)` with the closure error. Neither stops the other
   jobs. A closure over `max_closure_paths` is `Rejected("closure too
   large")` as in v1.
2. Jobs are added to the current group while the union of their closures
   holds at most `max_closure_paths` paths; the next job starts a new group.
   A group is uploaded completely before the next starts.
3. The group's work set is the union in upload order (a topological order of
   the union's reference graph, references first, ties by store path
   bytewise), each path once. At the start of each group, check the current
   ledger for every path after applying any outstanding reference
   invalidations to the group's graph. A root completed as a dependency
   can be reused from the ledger, along with the other paths of its
   closure. Read the remaining paths' wire state with
   `Queue::upload_state(path)`, which uses the current pending record even
   when a root's `UploadJob` still carries an identity renewed earlier.

The group then runs at most three rounds of the four phases below. Within
a group every path either becomes complete, ends with a result (rejected,
quota, uncertain, transient or deferred, as the tables below say), is
reworked, or is held back (ready to publish, waiting for a reference). The
next round has two parts:

- **Reworked paths**: a NAR or publish `unknown_upload` (declared again, with
  `nar_sent` cleared), a declare `unknown_upload` (declared again under a
  fresh identity from `Queue::renew_identity`), a publish `open` (NAR sent again, without a status
  query: the server has just reported its state), and the paths named in a
  missing-reference round (reconciled if their `nar_sent` is true, else
  declared). Reworked paths run the phases that apply to them.
- **Carried paths**: a held-back path joins the next round when any of its
  references that is not complete is reworked or is itself carried into the
  next round, decided in upload order so a chain of held paths is carried
  together. Carried paths keep `nar_sent` and go straight to the publish
  phase; they are never queried with `v2/status` and never declared or sent
  again.

A held-back path that is not carried ends as below ("waiting for a
reference"). A path is reworked at most once per group; a path needing a
second rework, or any rework after the third round, ends as
`Retry(Transient, "<path>: upload round limit")`.

### Phases

1. **Reconcile.** In the first round, paths of the work set whose entry has
   `nar_sent = true`; in later rounds, only paths reworked by a
   missing-reference round whose entry has `nar_sent = true`. They are
   queried with `POST v2/status` in id batches of up to 1000, before any
   declare or NAR request for them. Carried paths and paths reworked for
   `unknown_upload` or a publish `open` are never queried, so a path is in
   at most two status entries per group:

   | Result | Effect |
   | --- | --- |
   | `present`, `published` | server-confirmed |
   | `verified` | ready to publish; no NAR is sent |
   | `open` | send the NAR (phase 3) |
   | `unknown_upload` | `clear_nar_sent`, then declare (phase 2) |
   | `verification_failed` | the path is rejected (`<path>: verification_failed`) |

2. **Declare.** The remaining paths are declared with `POST v2/declare` in
   upload order, in batches filled until `DeclareBatch::push` returns
   `DeclarePushError::BatchFull` (1000 entries or 8 MiB). Each entry is built
   from the path-info facts exactly as a v1 declaration. Only nonempty
   batches with distinct IDs and paths are sent:

   | Result | Effect |
   | --- | --- |
   | `present`, `published` | server-confirmed |
   | `verified` | durably set `nar_sent` if it was clear, then ready to publish |
   | `open` | `mark_nar_sent`, durable before its NAR's first byte, then send the NAR |
   | `conflict`, `too_large`, `verification_failed` | the path is rejected (`<path>: <code>`) |
   | `unknown_upload` | the server forgot the identity: `Queue::renew_identity`, and the path is reworked, declared in the next round with the new identity; no NAR is sent under the old identity. Once per path per group; a second ends as `Retry(Transient)`. |
   | `quota_exceeded` | the path ends as quota |

3. **Transfer.** Paths to send are transferred with `PUT v2/nar/<id>`, at
   most `max_inflight_nars` at a time. The client dispatches transfer work
   in upload order. Threads and network requests may run in a different
   order. Each worker uses the v1 stream: credential read just before the request,
   `Content-Length` = `nar_size`, the final chunk held back until size, hash
   and dump status verify, child killed and reaped on every early exit, and
   the v1 NAR timeout. The other transfers continue when one fails.

   | Result | Effect |
   | --- | --- |
   | `verified` | ready to publish |
   | `present`, `published` | server-confirmed |
   | `VerificationFailed`, `Conflict`, `TooLarge`, `BadRequest` | the path is rejected (`<path>: <code>`) |
   | `QuotaExceeded` | the path ends as quota |
   | `UnknownUpload` | `clear_nar_sent`; reworked in the next round (declared again) |
   | `Busy`, `Unavailable`, a transport error or timeout before the body was fully sent | the path ends as transient |
   | no reply, a transport error, a timeout or a `ReplyError` after the body was fully sent | the path ends as uncertain; `nar_sent` stays true |
   | a local NAR that does not match its NarHash | the path is rejected (`<path>: local NAR does not match its NarHash`) |

   A NAR transfer is not resent within the group except after the rework
   for `unknown_upload` or a publish `open` result, so each path has at most
   two NAR transfers per group.

4. **Publish.** A path is publishable when it is ready to publish and each
   of its references other than itself is complete or publishable and
   earlier in upload order. Publishable paths are published with
   `POST v2/publish` in upload order, in id batches of up to 1000, sent one
   after another, so every reference is published by an earlier batch or
   earlier in the same batch. Publishability is evaluated again before each
   publish batch, from the results of the batches before it. Paths that are
   not publishable (a reference ended with a result, is reworked or is held
   back) are not sent; they are held back.

   | Result | Effect |
   | --- | --- |
   | `published`, `present` | server-confirmed |
   | `open` | the server holds no verified NAR: reworked (NAR sent again) |
   | `unknown_upload` | `clear_nar_sent`; reworked (declared again) |
   | `missing_references` | classified per name (below): held back, the missing-reference round, or a protocol violation |
   | `conflict`, `verification_failed` | the path is rejected (`<path>: <code>`) |
   | `quota_exceeded` | the path ends as quota |

   A publish request whose reply is lost (a transport error or timeout after
   the request was sent, or `Busy`/`Unavailable`) is resent identically under
   the batch resend rule below; if it still has no reply its paths end as
   uncertain with `nar_sent` kept. The next job queries `v2/status`
   before taking any further action for those paths. It completes
   `published` or `present` paths under the completion rule and republishes
   `verified` paths without resending NARs. A new transfer follows the ordinary status rules only
   if the server reports an open or unknown upload.

For a publish result `missing_references`, validate every name against
rules 1 and 2 before changing the work set, path states or ledger for that
entry. Then classify the valid names under rules 3 and 4:

1. Every name must be one of that entry's declared references other than
   itself, whatever rule below applies; otherwise the entry's path ends as
   `Retry(Transient, "protocol violation")`.
2. A name that is an entry of the same publish request whose result was
   `published` or `present` contradicts that result: the entry's path ends
   as `Retry(Transient, "protocol violation")`.
3. A name that is a path of the group not complete at this point (an entry
   of the same request that did not end `published` or `present`, or a group
   path that ended, is reworked, is held back or was not yet published) is
   held back: the server reports, as the protocol requires, that a
   reference was not published. The referrer keeps `nar_sent`, is not
   reworked by this result, and its `done/` entry and those of the named
   paths are left alone; it is carried into the next round under the rule
   above or ends as below.
4. Any other name (a ledgered dependency outside the work set, or a path
   that became complete through an earlier request of the group) enters the
   missing-reference round (below).

When the names fall under both rules 3 and 4, only the rule 4 names enter
the missing-reference round, and the referrer is reworked by that round.

A path still ready to publish when the group ends (because a reference
ended with a result) ends as `Retry(Transient, "<path>: waiting for a
reference")`. Its `nar_sent` stays true, so the next job reconciles with
`v2/status` and reuses a NAR the server still holds.

A server confirmation of `present` or `published` establishes that the
server holds that path. A path becomes complete when it is server-confirmed
and all of its non-self references are complete or ledgered. Propagate this
in upload order after replies and before selecting the next publish batch.
For every newly complete path, including a root, call `Queue::complete_path`
with its current upload identity. This writes the ledger before clearing
the upload entry. A confirmed path whose references are still incomplete
keeps its upload entry and sends no further request for itself in the group,
unless the missing-reference round invalidates its confirmation. The
ledger then provides evidence that the path's closure was complete at the
time of recording. The worker removes the root's pending record when it
applies the outcome.

Missing-reference round: for each name `M` under rule 4, invalidate its
ledger entry and those of transitive referrers known from the closures in
this call. Remove referrer records before their references, in reverse
upload order, so a crash cannot leave a known referrer's done record
after its reference's removal. In the active group, invalidate `M`'s
confirmation. Affected referrers retain their path confirmations but are
incomplete until their references recover. Add `M` to the next round for
status or declare, and rework the requesting entry within its round and
path limits.

Keep the reference edges of closures seen in the call for this
invalidation. Apply any still-unrepaired missing-path invalidations to
newly known referrers when a later group loads its closure graph, before
using the ledger. Before returning outcomes, check that the root of each
`Uploaded` job still has its done record. If a later group removed the
record and it has not been restored, return
`Retry(Transient, "<path>: waiting for a reference")` instead.

A quota refusal ends only the refused path for the group. The server may
have enough quota for smaller paths even when it cannot admit a larger
one. Continue declaring, transferring and publishing unaffected paths,
including eligible rework in later rounds. A path whose reference is
quota-refused cannot publish. A verified referrer is held back with
`nar_sent` kept under the usual reference rule. Jobs whose closures
include the refused path use the normal outcome precedence and quota
backoff.

Declare and NAR admission use published quota independently of the server's
retained verified bytes (see the protocol design). This lets a dependency
transfer proceed after a referrer's NAR has verified out of order even when
other verified uploads are waiting to publish.

Batch resend rule: a `v2/status`, `v2/declare` or `v2/publish` request
answered `Busy`, `Unavailable`, a transport error or a timeout is resent
identically at most twice, waiting `min(retry_after, 30)` seconds or, without
`retry_after`, 2 and then 4 seconds. If the third attempt also fails, its
entries end as transient (status and declare) or uncertain (publish), and
the group continues with the paths that do not depend on them. Requests are
never overlapped: a resend starts only after the previous attempt ended, and
status, declare and publish batches are sent one at a time, so no two
requests carrying the same entry are ever in flight together. A request
answered `Refused(BadRequest)` rejects its entries' paths
(`<path>: POST v2 <request>: bad_request`); `Refused(TooLarge)` and a
`ReplyError` end them as transient (`protocol violation` or the reply
error). A conforming server never answers 413 to a request within the
protocol's limits, so the client never shrinks a batch; a server that does
keeps the records retrying until they fail by `max_attempts`. Every v2 request follows the 401 rule; concurrent transfers share
one invalidation, so a burst of 401s calls `CredentialSource::invalidate` at
most once per credential and each request is retried at most once.

A credential error at any read stops the group at once: no further request
is sent, running transfers finish or are aborted with their children
reaped. Record completed and definitive rejection results, including
results from transfers that finish during the stop. A job with a rejected
closure path is `Rejected`. Every other incomplete job is
`Deferred("credential unavailable: <error>")`. Existing `nar_sent` marks
for incomplete paths are kept.

Requests are bounded structurally: per group each path is in at most two
status entries, two declare entries, two NAR transfers and three publish
entries, besides identical resends and the single retry after a successful
invalidate.

### Job outcomes

Each job's outcome is computed from the paths of its own closure:

1. `Uploaded` when every path of its closure is complete (or was already in
   the ledger).
2. `Rejected` when a closure path was definitively rejected, naming the
   first rejected path in upload order, including during a credential stop.
3. `Deferred("credential unavailable: <error>")` for remaining incomplete
   jobs if a credential error stopped the group.
4. `Retry(Transient, "<path>: protocol v2 not available")` if a
   `NotSupported` reply stopped the call.
5. Otherwise the first of `Retry(QuotaExceeded)`, `Retry(Uncertain)` and
   `Retry(Transient)` among the closure paths. The message names the path
   and request, for example `<path>: POST v2 publish: quota_exceeded`.

A job whose closure shares a path with a failed job therefore fails with it,
while a job whose closure is complete is `Uploaded` even when other jobs of
the group failed. Groups of one call run one after another and are not
pipelined (one group's transfers do not overlap the next group's declares).

## Server backend, protocol v3

With protocol v3 (see
[the protocol design](../../PROTO/design/proto.md#upload-and-lease-protocol-v3))
the backend runs the protocol v2 group engine unchanged except for its
transfer phase. Grouping, rounds, reconcile (`v2/status`), declare
(`v2/declare`), publish (`v2/publish`), the missing-reference round, the
batch resend rule, the 401 rule, credential stops, quota handling,
completion and the ledger, job outcomes, and every bound in "Server
backend, protocol v2" still apply. The queue format, the `uploads/`
entries and the `nar_sent` mark are unchanged: v3 keeps no chunk state on
disk, because content addressing lets every retry ask the server what is
missing.

### Version selection, v3

`protocol` also accepts `v3`. In `auto` the backend uses 3 when the probe
offers it, otherwise 2, otherwise 1; in `v3`, a probe that does not offer 3
makes every job `Retry(Transient, "server does not offer protocol v3")`,
sending no upload request. `v2` keeps using v2 against a v3 server. All
other probe rules (the one-hour selection, probe failures, the 401 rule)
are those of v2.

A v3 route answered `NotSupported` (404, or 403 from an intermediary that
refuses the route or its content type, while the probe offered 3):

- in `auto`, the backend logs a warning naming the route and status, keeps
  the transfers already running, and selects version 2 for the rest of the
  current selection window (up to `PROBE_TTL_SECS` after the probe that
  offered 3). The path whose request was refused ends as
  `Retry(Transient, "<path>: protocol v3 not available")`, paths of the
  group not yet transferred are transferred with v2, and later calls use v2
  until the window ends and a new probe runs. A
  route an intermediary blocks therefore costs one failed request per hour,
  not a stopped uploader;
- in `v3`, it is handled as a v2 `NotSupported`: drop the selection, start
  no further request in the call, keep running transfer results and
  incomplete paths' `nar_sent` marks, return
  `Retry(Transient, "<path>: protocol v3 not available")` for later
  unstarted jobs, and probe again before the next call.

A server that offers only v1 and v2 is used with v2 in `auto`, and its
whole-NAR transfer applies; such a server cannot receive a NAR larger than
a proxy's body cap.

### Transfer phase, v3

The paths to send in a round are dispatched in upload order, with at most
`max_inflight_nars` transfers running at once:

- a path whose `nar_size` is at most `SMALL_NAR_MAX` (1 MiB) joins the
  current small batch, which is dispatched as one transfer when
  `SmallBatch::push` returns `BatchFull` or when no further path of the
  round remains to dispatch;
- any other path is one chunked transfer;
- a path whose recipe turns out to exceed 256 MiB is sent instead with the
  v2 NAR transfer (`PUT v2/nar/<id>`) and its v2 table, in the same slot,
  except that a 413 whose body is not the protocol's `too_large` JSON (a
  proxy's own refusal) is `Rejected("<path>: NAR exceeds the server's proxy
  body limit")` instead of an unexpected reply. Through a proxy that caps
  bodies, that fallback only works when the NAR fits.

Each path still has at most two transfers per group (the first, and one
after a rework for `unknown_upload` or a publish `open`), and every
transfer reads the credential just before each of its requests.

Client payload memory is bounded by `max_inflight_nars` transfer slots, each
holding either one small batch (at most 32 MiB of verified NARs) or at
most 18 MiB of payload for a chunked transfer. A chunked transfer reserves
room for dump reads, chunking, recipe assembly and its request and reply
buffers inside that total, so
its window holds at most 16 MiB of chunk and piece bytes. With the default
of four slots that is at most 128 MiB of payload. The chunked transfer also
keeps identities for deduplication and completion validation.

### Chunked transfer

A chunked transfer of path `P` makes one pass over a fresh dump:

1. Run `nix store dump-path P` as in v2 and read it through the NAR parser,
   the SHA-256 and size verifier, the profile chunker and the recipe
   builder, which emits each 1 MiB recipe piece as soon as it is complete and its literal
   lengths are known.
2. Collect chunks and finished recipe pieces into a window of at most
   `CHUNK_WINDOW = 16 MiB` of bytes or 1024 distinct identities. An
   identity already confirmed earlier in this pass (`stored`, or not listed
   missing) is not added, and a repeat within the window is kept once.
   While a window is flushed the dump is not read, so the pipe applies back
   pressure.
3. Flush a full window: send its identities in one
   `POST v3/chunks/missing`, then send exactly the missing ones, with their
   bytes, in one `POST v3/chunks`, and mark every identity of the window
   confirmed when its upload result is `stored` or it was not missing. A
   chunk is uploaded whenever the server reports it missing, even if this
   client uploaded it before: possession is the server's to decide (a
   forgotten or evicted staging entry, or content held only by another
   tenant, is missing).
4. At the end of the dump, wait for the child and check exit status 0, the
   byte count and the SHA-256 against the declaration, as v2 does before
   releasing a final chunk. A mismatch is
   `Rejected("<path>: local NAR does not match its NarHash")` and a dump
   that is not a NAR is `Rejected("<path>: local NAR is not a valid NAR")`;
   in either case no completion is sent (chunks already staged are left
   for the server to forget). A dump that fails to start or exits nonzero is transient.
5. Add the last, partial recipe piece to the window and flush it, so a
   NAR with a short recipe shares its only presence query and upload with
   its chunks.
6. `mark_nar_sent` if the mark is clear (the declare phase normally set it
   on `open`), durable before the completion request. Then send
   `POST v3/complete/<id>` with the recipe size and the piece identities,
   which are the only part of the recipe the transfer keeps.

The chunk requests' outcomes, besides `Results`:

| Reply | Effect |
| --- | --- |
| `hash_mismatch` for any entry | the path ends as `Retry(Transient, "<path>: protocol violation")` |
| `staging_full` for any entry | from now on in the group, start a chunked transfer only when no other is running; wait as the batch resend rule does, query those entries again and upload the ones still missing, at most twice; then the path ends as `Retry(Transient, "<path>: staging full")` |
| `Busy`, `Unavailable`, a transport error or a timeout | presence: resend identically under the batch resend rule; upload: wait as that rule does, query the request's identities again and upload only those still missing, at most twice; then the path ends as transient |
| `Refused(BadRequest)`, `Refused(TooLarge)`, a `ReplyError` | the path ends as `Retry(Transient, "<path>: POST v3 chunks: <code>")` (or `chunks/missing`) |
| `NotSupported`, `Unauthorized` | the v3 version rule above; the 401 rule |

A request-level 400 or 413 on a chunk route is transient, not a rejection,
by decision: the client's codecs only build requests within the limits
(their round trips are tested), chunk requests carry content of many files
rather than one path's facts, and the most likely cause is an intermediary
that rewrote or truncated the body or applied its own limit. Rejecting the
path would lose it for good over something outside its control; retrying
until `max_attempts` keeps it visible in `failed/` if the fault persists.

A presence or upload request has the per-request timeout
`request_timeout_secs + ceil(body / 256 KiB)` seconds. Each completion
request has a timeout of `request_timeout_secs`, with polls following
`Verifying` capped by the remaining verification deadline. A server answers
within 30 seconds and reports long work as `Verifying`.

Completion replies:

| Reply | Effect |
| --- | --- |
| `verified` | ready to publish |
| `present`, `published` | server-confirmed |
| `Verifying { retry_after }` | wait `clamp(retry_after, 1, 30)` seconds, or 5 without it, and send the identical completion again while time remains before the verifying deadline. If the requested wait reaches the deadline, wait only until the deadline; then the path ends as uncertain with `nar_sent` kept |
| `MissingChunks(ids)` | every identity must be a piece of this recipe or a chunk it names, else `Retry(Transient, "protocol violation")`; once per transfer, run the pass again from a fresh dump and complete again; a second `MissingChunks` ends the path as `Retry(Transient, "<path>: chunks missing after upload")` |
| `VerificationFailed`, `Conflict`, `TooLarge`, `BadRequest` | the path is rejected (`<path>: <code>`) |
| `QuotaExceeded` | the path ends as quota |
| `UnknownUpload` | `clear_nar_sent`; reworked in the next round (declared again) |
| `Busy`, `Unavailable`, a transport error or a timeout | resend identically under the batch resend rule; after the third consecutive failure (a `Verifying` reply resets the count) the path ends as uncertain with `nar_sent` kept |
| `ReplyError` | the path ends as uncertain with `nar_sent` kept |
| `NotSupported`, `Unauthorized` | the v3 version rule above; the 401 rule |

The verifying deadline is `request_timeout_secs + ceil(nar_size / 16 MiB)`
seconds of monotonic elapsed time after the first completion request (a
server rebuild rate of about 16 MiB/s), capped at 3600 seconds. Stopping at the deadline is safe: the
path keeps `nar_sent`, the next job's `v2/status` reports it `open` (or
`verified` if the rebuild finished), a fresh pass costs only presence
queries because the chunks are still possessed, and the repeated completion
attaches to a rebuild that is still running instead of starting another.

Resume needs nothing more. A job that ends during a chunked transfer (a
dropped connection, a restart, an outage) leaves the server holding the
chunks it received; the next job reconciles the path through `v2/status`
as for any marked path (`open` when no completion landed, `verified` when
one did), and for `open` dumps it again and uploads only the chunks still
missing.

### Small NAR transfer

A small batch transfer dumps each of its NARs (at most 1 MiB each) into
memory through the v2 verifier. A NAR that does not match its NarHash is
rejected and left out; one whose dump fails ends as transient and is left
out. If entries remain, it marks each `nar_sent` if clear (durable) and
reads the credential, then sends one `POST v3/nars` with the verified NARs
as payloads, so a mismatch never reaches the server and memory is bounded
by 32 MiB per batch. Its per-request timeout is
`request_timeout_secs + ceil(body / 256 KiB)` seconds.

| Reply | Effect |
| --- | --- |
| per-entry `verified` | ready to publish |
| per-entry `present`, `published` | server-confirmed |
| per-entry `verification_failed`, `conflict`, `too_large` | the path is rejected (`<path>: <code>`) |
| per-entry `quota_exceeded` | the path ends as quota |
| per-entry `unknown_upload` | `clear_nar_sent`; reworked in the next round |
| Before the body was fully sent: `Busy`, `Unavailable`, a transport error, a timeout or a `ReplyError` | every entry ends as transient with `nar_sent` kept |
| After the body was fully sent: `Busy`, `Unavailable`, no reply, a transport error, a timeout or a `ReplyError` | every entry ends as uncertain with `nar_sent` kept |
| `Refused(BadRequest)`, `Refused(TooLarge)` | every entry ends as `Retry(Transient, "<path>: POST v3 nars: <code>")`, for the reason given for chunk routes |
| `NotSupported`, `Unauthorized` | the v3 version rule above; the 401 rule (one resend after a successful invalidate) |

A small batch is not resent within the group; the next job queries its
entries with `v2/status` before any further transfer, as for a v2 NAR.

### Request bounds, v3

Per group a path is in at most two transfers; a chunked transfer makes at
most two passes. Each window makes at most three upload attempts. A
presence query precedes each attempt and has at most two identical resends.
Each transfer makes at most two logical completion requests besides the
`Verifying` repeats, which are bounded by the verifying deadline. An
availability resend of a completion consumes one of two resend
opportunities for that completion. All waits after a `Verifying` reply
are capped by the remaining deadline. Two
transfers may upload the same chunk concurrently; both are idempotent.

## Lease renewal, protocol v2

The lease client has the same `protocol` setting. After checking its
machine identity and reading a usable credential, it resolves the slots.
When every slot is skipped it succeeds without sending a probe or a
renewal. Otherwise, in `auto` and `v2` it sends the protocol probe once
per run. Probe failures (`Busy`,
`Unavailable`, a transport error, a timeout, a `ReplyError`,
`NoCommonVersion`, and `NotOffered` in `v2`) make every slot failed without
a renewal, exit 75. A probe answered `Unauthorized` follows the 401 rule
(one resend after a successful `invalidate`); if it is still unauthorized,
every slot is failed, exit 75. With version 2 it renews
every resolved slot in one `POST v2/leases` request of `(machine, slot,
store_path)` entries in slot order and maps each result as the v1 slot
table: `Renewed` renewed; `Refused(UnknownPath | Conflict)` refused, logged
with the code; `MachinesFull` failed. A request-level `Refused(BadRequest)`
makes every slot refused. `Busy`, `Unavailable`, a transport error or a
timeout follow the batch resend rule (two identical resends), then every
slot is failed. A `NotSupported` reply in `auto` makes the same run renew
each slot with v1 `PUT leases/<machine>/<slot>` instead; leases are few, so
falling back within the run costs little. In `v2` a `NotSupported` reply
makes every slot failed, exit 75, with no v1 request. Exit statuses are
unchanged.

Protocol v3 changes nothing about leases: with version 3 selected the lease
client renews with the same `v2/leases` batch. In `auto` it uses that batch
when the probe offers 2 or 3; `protocol = "v3"` uses it only when the probe
offers 3, and otherwise every slot is failed without a renewal, exit 75. A
lease batch answered `NotSupported` under `v3` is handled as under `v2`.

## Lease renewal

`stockhouse lease --config <file>` renews the server's named roots for this
machine so the server keeps the system closures it needs. It lives in the
`stockhouse-lease` crate and uses the same `ServerEndpoint` rules
(including the audience check), HTTP client, per-request timeout and 401
rule as the server backend. Any credential error makes every slot failed
without a request, and the run exits 75.

### Machine identity

The machine identity is a random 128-bit `MachineId` kept at
`machine_id_file` (the module uses `/var/lib/stockhouse/machine-id`). It is
not derived from `/etc/machine-id` or any hardware value, and it is never
printed or logged.

- If the file does not exist, 16 bytes from the operating system's random
  source (`getrandom`) are rendered as 32 lowercase hex characters plus
  `\n`, staged with mode `0600` in the same directory, `fsync`ed and
  hard-linked into place, so concurrent first runs agree on one identity (the
  first wins and is read back).
- An existing file is opened with `O_NOFOLLOW`, must be a regular file owned
  by the effective UID with no group or other permission bits, and must hold
  exactly 32 lowercase hex characters and `\n`. Otherwise the run fails with
  `LeaseError::MachineId` naming the failed check, sends no request, and
  never replaces the file: a new identity would orphan the machine's leases,
  so recovery is an operator decision.

### Slots

| Slot | Path |
| --- | --- |
| 1 | `current_system` (`/run/current-system`) resolved with `realpath` |
| 2 | the previous system: among `<system_profile>-<N>-link` entries, the one with the largest `N` whose resolved target differs from slot 1 |
| 3–10 | each configured `extra` entry's path, resolved |

A slot whose path does not resolve, or resolves to something that is not a
store path, is skipped with one log line; slot 2 is skipped silently when
there is no other generation. Under protocol v1 each remaining slot is one
`PUT leases/<machine-id>/<slot>` with `LeaseRequest { store_path }`:

| Reply | Slot result |
| --- | --- |
| `Renewed` | renewed |
| `Refused(UnknownPath \| Conflict \| BadRequest)` | refused, logged with the code |
| `Unauthorized` | the 401 rule; otherwise failed |
| `Unavailable` (including a server whose machine table is full), a transport error, a timeout, `ReplyError` | failed |

With protocol v1, slots are renewed in order even if an earlier slot
fails. A run keeps no state besides the machine identity, so it is idempotent and
safe to repeat: the next trigger simply renews again.

Exit status: 0 when every slot was renewed or skipped; 75 (`EX_TEMPFAIL`)
when any slot was refused or failed, including any credential error; 1 for
`LeaseError::MachineId`; 2 for a configuration error. The module treats 75
as success, so a server outage never marks a unit failed during boot or
activation.

## Rescan reconciliation

The hook can miss paths, for example on overflow, when the queue is
unavailable, or before the hook was installed. With a positive interval, a rescan runs when an overflow
marker exists and `pending/` has free capacity, and every
`rescan_interval_secs`:

1. Rename `overflow` to `overflow.rescan` unless `overflow.rescan` already
   exists. New overflow during the rescan recreates `overflow`. An append
   already in flight lands in `overflow.rescan`. That is safe, because its
   path was registered in the store before the hook ran, and so before the
   scan starts.
2. Ask the `Scanner` for candidates. On failure keep both markers and report
   `ScanError`; overflow stays visible.
3. Enqueue each candidate that is neither uploaded, pending nor failed,
   without touching the overflow markers. If capacity is reached, stop, keep
   `overflow.rescan`, and if no marker exists (an interval rescan) create
   `overflow` so the unhandled candidates stay visible.
4. If every candidate was handled, delete `overflow.rescan`. With the `none`
   scanner, which cannot recover anything, overflow is never cleared.

The uploader logs a warning when a pass first observes overflow and whenever
a rescan leaves overflow active.

The `nix-path-info` scanner runs
`<nix> --extra-experimental-features nix-command path-info --json --all`. It
reads stdout only, caps it at 256 MiB, and selects paths whose `ultimate` flag
is true (built locally; a missing flag counts as false), excluding `.drv`
files. It accepts two JSON shapes:

- an object keyed by full store path (Nix 2.31 and 2.34 with plain `--json`);
- `{"info": {<basename>: …}, "version": 2}` (`--json-format 2` on Nix 2.34,
  accepted so the later default does not break rescans).

Any other shape is `ScanError::Format`; output over the cap is
`ScanError::TooLarge`; a command that fails to start or exits nonzero is
`ScanError::Command`. The `none` scanner returns no candidates.

## Status

`Queue::status` and `stockhouse status --queue <dir>` report the pending,
failed and uploaded counts, the earliest `next_attempt_at`, and overflow as
`{active, dropped, truncated}`. `dropped` is the byte count across both
markers, and `truncated` means a marker reached its cap.

## Uploader configuration

```toml
version = 1
queue_dir = "/var/lib/stockhouse/queue"
max_pending = 10000
max_attempts = 20
batch_size = 64
backoff_base_secs = 5
backoff_max_secs = 3600
poll_interval_secs = 5
rescan_interval_secs = 3600
uploaded_ttl_secs = 86400     # optional

[backend]
kind = "deferred"            # or "nix-copy" with destination and optional nix,
                             # or "server" (below)

[scanner]
kind = "nix-path-info"       # or "none"; optional nix
```

Errors (`UploaderConfigError`): `Parse` (syntax, unknown field),
`UnsupportedVersion`, `RelativeQueueDir`, `InvalidLimit { field }` (a zero
limit except the disabled interval with scanner none, or base greater than max backoff) and `UnsupportedDestination`
(`nix-copy` without an absolute `file://` destination).

The `server` backend:

```toml
[backend]
kind = "server"
base_url = "https://cache.example.invalid/t/1/"
nix = "/run/current-system/sw/bin/nix"     # optional, default "nix"
request_timeout_secs = 60                  # optional, default 60
max_closure_paths = 50000                  # optional, default 50000
protocol = "auto"                          # optional: "auto", "v1", "v2" or "v3"
max_inflight_nars = 4                      # optional, 1–16, default 4

[backend.credential]
systemd = "private"                        # or file = "/abs/path", or
                                           # server = "/abs/auth.toml"
```

`UploaderConfig::parse` checks its structure (unknown fields are `Parse`; a
missing `credential` is `Parse`; `credential` is the shared
`CredentialSpec`), that `request_timeout_secs` is within 1–300 like the
sign-in configuration's, that `max_closure_paths` is not zero, and that
`max_inflight_nars` is within 1–16 (`InvalidLimit`). A `protocol` other than
`auto`, `v1`, `v2` or `v3` is `Parse`. The new keys are optional, so configuration
version 1 is unchanged. `max_inflight_nars` is used only with protocol v2;
four concurrent transfers let the server merge their commits without letting
one machine monopolize its upload capacity. The base URL is checked by
`ServerEndpoint::new` when the CLI builds the backend, and a failure there is
also a configuration error (exit 2), as is a credential source that
cannot be built or whose private tier differs from `base_url`.

## Lease configuration

```toml
version = 1
base_url = "https://cache.example.invalid/t/1/"
machine_id_file = "/var/lib/stockhouse/machine-id"
current_system = "/run/current-system"            # optional, this default
system_profile = "/nix/var/nix/profiles/system"   # optional, this default
request_timeout_secs = 60                         # optional, default 60
protocol = "auto"                                 # optional: "auto", "v1", "v2" or "v3"

[credential]
systemd = "private"                               # or file, or server

[[extra]]                                         # optional, slots 3–10
slot = 3
path = "/nix/var/nix/profiles/per-user/root/profile"
```

Errors (`LeaseConfigError`): `Parse` (syntax, unknown or missing field),
`UnsupportedVersion`, `RelativePath { field }` (`machine_id_file`,
`current_system`, `system_profile` or an `extra` path not absolute),
`InvalidSlot` (an `extra` slot outside 3–10 or repeated), a `protocol`
other than `auto`, `v1`, `v2` or `v3` (`Parse`), `InvalidLimit`
(a timeout outside 1–300 seconds) and `Endpoint(EndpointError)`.

## Upload diagnostics and v3 rate limits

Report structured observations per closure path to the pass. Log only hashes,
fixed labels and numbers. Warn on request retries and unsuccessful jobs,
including the final exhausted attempt. Rejections are errors. Sum successful
root NarSize values once per pass, counting unknown sizes separately.
These are logical bytes including deduplicated content.

For v3 transfer failures the batch resend rule uses backoff_max_secs in
place of 30 seconds. Verification polling retains its separate deadline.
Carry final busy and unavailable hints through closure grouping as a floor
on queue backoff for affected roots, including small batches. Account for
time elapsed since pass start. Use the latest deadline across dependencies,
including hints extending past a verification deadline. Keep the existing uncertainty and status
reconciliation rules. No sleep is shared by siblings.

A transfer 429 starts or extends a backend-wide 60 second monotonic window.
Admit at most half the configured slots (floor, minimum one) during it.
Existing work drains normally. Recheck on dispatch and retain staging-full
serialization independently.

## Explicit submission

CLIENT-INGEST-PUSH-001 through CLIENT-INGEST-PUSH-008 use a local Unix
stream. Send 1–1024 LF-delimited store paths of at most 256 bytes each,
then half-close. Accept a final unterminated line. Reject LF within individual arguments. Bound reads on both
sides. The queue owner validates the whole batch using StorePath and
lstat under the trusted store, rejecting symlinks. Never open a path
supplied by the client or resolve aliases. Only validated hashes enter
queue filenames. GC after validation has the normal missing-output handling.
Serialize push producers with an exclusive advisory lock on a private 0600 tmp/.push-lock after
reading input. Use Queue::open and Producer::enqueue with overflow recording.
Reply with one status line, ok only after all entries succeed. Queue failures
can leave an accepted prefix. Retrying is idempotent. Upload and closure
selection stay unchanged. A zero interval is valid only with scanner none
and bypasses all worker rescan scheduling, retaining overflow evidence.

CLIENT-INGEST-PUSH-009 reads SO_PEERCRED from the accepted stdin socket
before processing. Fail closed if the UID is unavailable. Before replying,
write one stderr line with the UID, entries read through the first error
and a fixed accepted or rejected outcome. Never log request text.
