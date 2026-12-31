# Protocol design

`stockhouse-proto` is a pure library with no I/O. It encodes the public Nix
binary-cache facts the client relies on and nothing from the private server.
Every parser is strict: input that Nix itself might tolerate but that the
client cannot verify is rejected with a typed error rather than guessed at.

## Versioning

`PROTOCOL_VERSION` is the public client protocol version, currently `1`. It
versions the client's own formats (proxy and uploader configuration files,
queue records) independently of the Nix wire formats, which are fixed by Nix.
A reader accepts exactly the versions it knows; any other version is
rejected with `UnsupportedVersion { found, supported }`. Error enums are
`#[non_exhaustive]` so new variants are additive.

`UploadId` is the client's upload identity: a UUIDv7 rendered in lowercase
hyphenated form. Parsing accepts only that form with version 7; anything else
is `UploadIdError::Invalid`. Identities are opaque and carry no authorization.

## Store paths

Only the store directory `/nix/store` is supported. A store path is
`/nix/store/<hash>-<name>` where:

- `<hash>` is exactly 32 characters of the Nix base-32 alphabet
  `0123456789abcdfghijklmnpqrsvwxyz`;
- `<name>` is 1–211 bytes of `[A-Za-z0-9+\-._?=]` and does not start with `.`;
- there is no trailing slash or further path component.

Errors (`StorePathError`): `NotInStore` (prefix differs, including other store
directories), `InvalidHash` (length or alphabet), `InvalidName` (empty, too
long, bad character, leading dot, or a `/`). The same rules parse a store
path basename (`<hash>-<name>`, used by `References`) and a bare
`StorePathHash` (used by narinfo request routes).

## Hashes

A `Sha256` digest is parsed from `sha256:<52 Nix base-32 chars>` or
`sha256:<64 lowercase hex chars>`. Its canonical rendering is always
`sha256:<nix32>`, the form Nix uses inside signature fingerprints.
Errors (`HashError`): `UnsupportedAlgorithm` (prefix other than `sha256:`),
`InvalidEncoding` (wrong length or characters, or a non-canonical Nix base-32
string whose unused high bits are set).

`Sha256::parse_sri` separately accepts the SRI form `sha256-<base64>` that
`nix path-info --json` prints: exactly 44 characters of standard padded
base64 decoding to 32 bytes. Any other prefix is `UnsupportedAlgorithm`; any
other payload is `InvalidEncoding`. `Sha256::parse`, and therefore narinfo
parsing, does not accept SRI.

Nix base-32 follows Nix exactly: for `n` from `len-1` down to `0` it emits the
character for the 5-bit group starting at bit `5n` of the little-endian digest
bytes. A 32-byte digest yields 52 characters; `sha256("")` is
`0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73`.

## narinfo

A narinfo is UTF-8 text of `Key: value` lines, at most 1 MiB. Accepted keys:

| Key | Rule |
| --- | --- |
| `StorePath` | required; a valid store path |
| `URL` | required; a relative path of `[A-Za-z0-9+\-._/~=]`, no empty, `.` or `..` segment, no leading `/`, no scheme |
| `Compression` | optional; one of `none`, `xz`, `bzip2`, `zstd`, `br`, `gzip`; absent means `bzip2` as in Nix |
| `FileHash` | optional; `Sha256` |
| `FileSize` | optional; decimal `u64` |
| `NarHash` | required; `Sha256` |
| `NarSize` | required; decimal `u64` greater than zero |
| `References` | optional; space-separated store path basenames without duplicates, may be empty |
| `Deriver` | optional; a store path basename ending in `.drv`, or `unknown-deriver` |
| `Sig` | optional, repeatable; a signature |
| `System` | optional; free text without control characters |
| `CA` | optional; free text without control characters |

Every key except `Sig` appears at most once. `FileHash` and `FileSize` appear
together or not at all. Errors (`NarInfoError`): `TooLarge`, `NotUtf8`,
`MalformedLine { line }` (no `: ` separator or empty key; `Key:` with nothing after the colon is an empty value, as Nix writes `References: ` for none), `UnknownField`,
`DuplicateField`, `MissingField`, `InvalidField { field }` (a value that
violates its rule, including a lone `FileHash` or `FileSize`).

`NarInfo::render` emits the canonical text in the table order with one `Sig`
line per signature, so a parsed narinfo round-trips through `parse(render)`
to an equal value. The proxy relies on `with_url` to replace only `URL`.

## nix-cache-info

`nix-cache-info` uses the same line syntax, at most 4 KiB. `StoreDir` is
required and must equal `/nix/store`; `WantMassQuery` is optional `0` or `1`;
`Priority` is an optional decimal `u32`. Errors (`CacheInfoError`):
`TooLarge`, `NotUtf8`, `MalformedLine`, `UnknownField`, `DuplicateField`,
`MissingField`, `InvalidField`, `StoreDirMismatch { found }`.

## Keys and signatures

A public key is `<name>:<base64 of 32 bytes>` and a signature is
`<name>:<base64 of 64 bytes>`, using standard padded base64. Errors
(`KeyError`): `Malformed` when there is no `:`; `InvalidName` when the name is
empty or contains whitespace; `InvalidBase64` when the payload is not padded
base64; `InvalidLength` for any other byte count; and `InvalidKey` for key
bytes that are not a valid Ed25519 point.

The signed fingerprint is
`1;<StorePath>;<NarHash canonical>;<NarSize>;<References as full store paths, sorted bytewise, joined by ,>`.
References are sorted because Nix signs a sorted set, not narinfo order.

`TrustedKeys::verify(narinfo)` returns the name of the key that verified, or
a `SignatureError`:

1. If any signature names a trusted key and fails strict Ed25519 verification
   over the fingerprint: `InvalidSignature { key }`. A bad signature from a
   trusted name is evidence of tampering and is never outweighed by another
   good signature.
2. Otherwise, if a signature names a trusted key: success with that name.
3. Otherwise, if the narinfo has no signatures: `Unsigned`.
4. Otherwise: `UntrustedSigner`.

Two trusted keys with the same name are a configuration error,
`KeyError::DuplicateName`.

## Content integrity

`ContentVerifier::new(expected_size, expected_sha256)` consumes bytes
incrementally. `update` returns `IntegrityError::SizeExceeded` as soon as more
than the expected number of bytes arrive. `finish` returns
`IntegrityError::SizeMismatch { expected, actual }` if fewer bytes arrived and
`IntegrityError::HashMismatch` if the SHA-256 differs; otherwise `Ok`.

`NarInfo::served_integrity` returns what a proxy can check over the served
representation: `Some(FileHash, FileSize)` when present, otherwise
`Some(NarHash, NarSize)` when `Compression` is `none`, otherwise `None`.

This is a consistency check, not an authenticity check. The signature covers
only `StorePath`, `NarHash`, `NarSize` and `References`; `URL`, `Compression`,
`FileHash` and `FileSize` are unsigned, so a malicious tier can rewrite
`FileHash` to match altered bytes. Only the `Compression: none` case checks a
signed hash. Authenticity of compressed NARs rests on Nix, which verifies the
signed `NarHash` after decompression and rejects the path otherwise. The client
does not decompress.

## Upload and lease protocol v1

`stockhouse-wire` (`packages/rust/libs/wire`) owns the client-to-server
upload and lease wire protocol (`PROTOCOL_VERSION = 1`). It is split from
`stockhouse-proto` to keep both within the crate-size budget and builds on
its types. It is pure: it renders request bodies and request paths, and
classifies a response from its status code and body bytes. HTTP,
credentials and retries belong to `stockhouse-upload`. Servers implement this
protocol; nothing here comes from a server's code.

All request paths are relative to the private tier base URL `B` (for example
`https://cache.example.invalid/t/1/`). Upload paths are rendered from typed
values only, so they never contain `/`, `.` segments or escapes:

| Request | Path |
| --- | --- |
| declare | `uploads/<UploadId>` (`POST`) |
| send the NAR | `uploads/<UploadId>/nar` (`PUT`) |
| status | `uploads/<UploadId>` (`GET`) |
| renew a lease | `leases/<MachineId>/<slot>` (`PUT`) |

### Declarations

`UploadDeclaration` is the `POST` body:

```json
{"version":1,"store_path":"/nix/store/<hash>-<name>","nar_hash":"sha256:<nix32>",
 "nar_size":1234,"references":["<hash>-<name>"],"deriver":null,"ca":null}
```

`render` emits exactly these keys in this order, with `nar_hash` in canonical
`sha256:<nix32>` form, references as basenames in the given order (a
self-reference included, as Nix records it), `deriver` as a `.drv` basename or
`null`, and `ca` as a string or `null`. `parse` (used by test fixtures and any
server written against this crate) is strict and checks, in order:

1. More than 4 MiB of input: `DeclarationError::TooLarge`. Every declaration
   that rule 4 accepts renders to less than 3 MiB (10 000 references of at
   most 244 bytes each, plus a 1 KiB `ca`), so the cap never refuses a valid
   declaration.
2. Not a JSON object of exactly these keys with these JSON types (an unknown,
   missing or repeated key included): `DeclarationError::Malformed`.
3. `version` other than 1: `DeclarationError::UnsupportedVersion`.
4. A value that breaks its rule: `DeclarationError::InvalidField { field }`.
   `store_path` must be a store path; `nar_hash` a `Sha256`; `nar_size`
   greater than zero; `references` at most `MAX_REFERENCES` (10 000) distinct
   basenames; `deriver` a basename ending in `.drv`; `ca` at most 1024 bytes
   without control characters.

The constructor `UploadDeclaration::new` applies rule 4, so a rendered
declaration always parses back to an equal value.

### Replies

Responses carry no `version` field. `parse_reply(kind, status, body)`, where
`kind` is `Declare`, `Nar` or `Status`, returns an `UploadReply`: either
`State(UploadState)` (`Open`, `Present`, `Published`) or
`Refused(UploadRefusal)`. A status and body pair outside its kind's row is
`ReplyError::Unexpected { status }`. A body over 4 MiB (room for the largest
valid `missing` list) is `ReplyError::TooLarge`. Bodies are objects with no
unknown keys.

| Status | Body | `Declare` | `Nar` | `Status` |
| --- | --- | --- | --- | --- |
| 200 | `{"state":"present"}` | `State(Present)` | `State(Present)` | `State(Present)` |
| 200 | `{"state":"published"}` | `State(Published)` | `State(Published)` | `State(Published)` |
| 200 | `{"state":"open"}` | `State(Open)` | unexpected | `State(Open)` |
| 400 | `{"error":"bad_request"}` | `BadRequest` | `BadRequest` | unexpected |
| 400 | `{"error":"verification_failed"}` | `VerificationFailed` | `VerificationFailed` | `VerificationFailed` |
| 404 | `{"error":"unknown_upload"}` | `UnknownUpload` | `UnknownUpload` | `UnknownUpload` |
| 409 | `{"error":"conflict"}` | `Conflict` | `Conflict` | unexpected |
| 413 | `{"error":"too_large"}` | `TooLarge` | `TooLarge` | unexpected |
| 422 | `{"error":"missing_references","missing":[…]}` | `MissingReferences` | `MissingReferences` | unexpected |
| 507 | `{"error":"quota_exceeded"}` | `QuotaExceeded` | `QuotaExceeded` | unexpected |
| 401 | any body | `Unauthorized` | `Unauthorized` | `Unauthorized` |
| 503 | any body | `Unavailable` | `Unavailable` | `Unavailable` |

A declaration or status request answered `verification_failed` names an
upload whose NAR already failed verification; it is permanent. The body of a
401 or 503 is not read as JSON, because an intermediary may
answer those. An upload's states are ordered `published` > `present` > `verified` >
`open`: a result reports the highest state that holds, so an upload that was
published reports `published` even though its path is also held, and a held
path reports `present` even when this upload's NAR was also verified.

`missing` must be a non-empty list of at most `MAX_REFERENCES`
distinct store path basenames; otherwise the reply is `Unexpected`. Whether
the missing names were actually declared is checked by the uploader, which
knows the declaration.

### Leases

`MachineId` is 16 bytes rendered as 32 lowercase hex characters.
`MachineId::parse` accepts only that form (`MachineIdError::Invalid`
otherwise) and `MachineId::from_bytes` builds one from 16 bytes; generating
the bytes is the caller's job, so the crate stays free of I/O and randomness.
`LeaseSlot::new(n)` accepts 1 to 10 (`LeaseSlotError::OutOfRange`
otherwise): slot 1 is the current system, slot 2 the previous system and 3 to
10 are operator defined.

`LeaseRequest` is the `PUT` body `{"version":1,"store_path":"/nix/store/…"}`,
rendered in that key order and parsed with the same strictness rules as a
declaration (`LeaseRequestError::{TooLarge, Malformed, UnsupportedVersion,
InvalidField}`, 4 KiB limit). `parse_lease_reply(status, body)` returns:

| Status | Body | Result |
| --- | --- | --- |
| 200 | `{"state":"renewed"}` | `LeaseReply::Renewed` |
| 422 | `{"error":"unknown_path"}` | `LeaseReply::Refused(UnknownPath)` |
| 409 | `{"error":"conflict"}` | `LeaseReply::Refused(Conflict)` |
| 400 | `{"error":"bad_request"}` | `LeaseReply::Refused(BadRequest)` |
| 401 | any body | `LeaseReply::Unauthorized` |
| 503 | any body | `LeaseReply::Unavailable` (also a full machine table) |

Anything else is `ReplyError::Unexpected { status }`, and a body over 64 KiB
is `ReplyError::TooLarge`.

### Server behaviors the client relies on

These are facts of the protocol as servers implement it, recorded so the
client's handling is explained:

- A 401 is a constant text response, never JSON; the client never parses it
  (UPLOAD-012) and only reports the rejected credential.
- `404 unknown_upload` from the NAR or status request means the server no
  longer knows the upload: the client declares the path again.
- Identity horizon: a server may forget an upload identity older than its
  retention horizon, which is at least 7 days after the identity's UUIDv7
  timestamp, and then answers a declaration or status of it with
  `404 unknown_upload`, never `conflict`. A declaration answered
  `unknown_upload` (v1 or v2) therefore means the identity itself is no
  longer usable: the client mints a fresh `UploadId` for that path and
  declares again with it, at most once per path per job, and never sends a
  NAR under the old identity.
- Uploads require a credential granted both `cache:read` and `cache:write`;
  the sign-in configuration requests both.
- A server whose table of machines is full answers lease renewals with 503,
  which the client treats as transient.
- A lease belongs to the account, not the grant: after signing in again under
  a new grant, the same machine identity's leases rebind to that account.

## Upload and lease protocol v2

Protocol v2 batches control requests and separates verified NAR transfer
from publication. It uses stable client `UploadId`s as idempotency keys,
strict bounded codecs, verified streaming and the same lease slot
semantics.

### Why v2

A server built on durable object storage makes every state-changing request
durable before it replies, so each such request costs one durable commit,
typically a few hundred milliseconds and sometimes about a second. A server
can merge concurrent commits, but v1 is per path and largely sequential: a
closure costs about one declaration, one NAR transfer that also publishes,
and later one lease per slot, so a system closure of thousands of paths
costs thousands of commits in series. Most paths of a rebuilt system are
already held, and in v1 learning that alone costs one request each.

v2 batches every step except the NAR bytes: one request declares up to 1000
paths, one publishes up to 1000 verified uploads, one queries up to 1000
upload states, and one renews all of a machine's lease slots. NAR bodies
still stream one NAR per request, because a stream cannot be batched, but
the client sends several at once and a NAR transfer no longer publishes on
its own. For a closure of `N` paths of which `M` are new, a v2 client sends
`ceil(N/1000)` declare requests, `M` NAR transfers (at most
`max_inflight_nars` at a time) and `ceil(M/1000)` publish requests, instead
of about `N + M` sequential requests in v1.

v2 lives in `stockhouse-wire-v2` (`packages/rust/libs/wire_v2`), a pure crate
over `stockhouse-wire` and `stockhouse-proto` with the same split of
responsibilities as v1: it renders request bodies and paths and classifies
replies; HTTP, credentials, concurrency and retries belong to the uploader
and the lease client. The client also supports protocol v1.

### Versions and negotiation

The wire versions a client speaks are `WIRE_VERSIONS = [1, 2]`. They are
independent of `PROTOCOL_VERSION`, which stays `1` and versions the client's
own formats (configuration files and queue records). Every v2 request body
carries `"version":2`; v1 bodies keep `"version":1`. As in v1, replies carry
no `version` key, and one is unexpected.

A client learns what a server speaks from the protocol probe,
`GET protocol` under the private tier base URL `B`, sent with the same
bearer as any other request:

| Status | Body | `ProbeReply` |
| --- | --- | --- |
| 200 | `{"versions":[1,2]}` | `Offered(versions)` |
| 404 | any body | `Offered([1])`: a server without the probe speaks only v1 |
| 401 | any body | `Unauthorized` |
| 429 | any body | `Busy { retry_after }` |
| 503 | any body | `Unavailable { retry_after }` |

The 200 body is an object that must hold the key `versions`: a non-empty
list of at most 16 distinct integers from 1 to 65535 in ascending order.
Other keys of the probe body are ignored, so a later protocol can advertise
more in the same document; this is the only open key set in the protocol,
and every other request and reply keeps a closed key set. A body without a
valid `versions` (a `version` key alone included), any other status, and a
body over 4 KiB are
`ReplyError::{Unexpected, TooLarge}`. Bodies of 401, 404, 429 and 503 are not
read, because an intermediary or a v1 server may answer them.

`select_version(mode, offered)` picks the version to use. The client's
`protocol` setting is `auto` (the default), `v1` or `v2`:

| Mode | Result |
| --- | --- |
| `v1` | 1, with no probe |
| `auto` | 2 when `offered` contains 2; otherwise 1 when it contains 1; otherwise `VersionError::NoCommonVersion` |
| `v2` | 2 when `offered` contains 2; otherwise `VersionError::NotOffered` |

Protocol v3 adds `v3` and extends this table and `WIRE_VERSIONS`; see
[its negotiation](#versions-and-negotiation-1).

The probe changes no server state and is cheap. It is not retried as v1 on
failure: a probe answered 429, 503, a transport error, a timeout or an
unexpected reply leaves the version unknown, and the client tries again
later rather than downgrading during an outage.

A v2 request answered 404 with any body (except the NAR route's
`unknown_upload`, below) is `NotSupported`: the server no longer offers v2,
for example after a rollback. The client then forgets the selected version
and probes again before its next job.

### Paths

All paths are relative to `B` and rendered from typed values only, as in v1:

| Request | Path |
| --- | --- |
| protocol probe | `protocol` (`GET`) |
| declare a batch | `v2/declare` (`POST`) |
| send one NAR | `v2/nar/<UploadId>` (`PUT`) |
| publish a batch | `v2/publish` (`POST`) |
| query a batch | `v2/status` (`POST`) |
| renew a batch of leases | `v2/leases` (`POST`) |

Batch requests are `Content-Type: application/json`; the NAR is
`application/x-nix-nar` with `Content-Length` equal to the declared
`nar_size`, exactly as in v1.

### Upload states

v2 adds one state to v1's `open`, `present` and `published`:

| State | Meaning |
| --- | --- |
| `open` | the server knows the declaration and waits for its NAR |
| `verified` | the server durably holds a NAR for this upload that matched its declared `nar_hash` and `nar_size`; it is not published yet |
| `present` | the server already holds this store path with this `nar_hash`, from any upload |
| `published` | this upload was published |

The split is deliberate: a NAR transfer ends in `verified`, and only a
publish request makes uploads visible. Publication is the state change that
needs the tenant's authority (reference checks, quota charging, catalog
entries), so batching it is what saves commits; the NAR transfer only has to
make its own bytes durable, which it must do in any design. It also removes
the ordering constraint from transfers: references need not be published
before a referrer's NAR is sent, only before the referrer is published, so
NARs of one closure can be sent concurrently in any order and the closure is
published in a few requests in reference order.

A `verified` upload stays `verified` until it is published or the server
forgets it. The server retains a verified, unpublished upload for at least
24 hours from verification. A forgotten upload is `unknown_upload` and
the client declares it again.

Tenant byte quota is charged at publish. Declare and NAR admission may
return `quota_exceeded` only if the path's incremental charge would exceed
the quota based on published usage alone. Retained verified bytes,
including those of the path's referrers, do not count toward that decision
or impose a separate tenant admission cap. A referrer can finish transfer
first and still needs its dependency to transfer before either can publish.
A configured cap on retained verified bytes cannot block dependencies at
any scope, even through a retryable reply. The server may return `Busy` or
`Unavailable` for a temporary staging outage.

### Declare batches

`DeclareBatch` is the `POST v2/declare` body:

```json
{"version":2,"uploads":[
 {"id":"<UploadId>","store_path":"/nix/store/<hash>-<name>","nar_hash":"sha256:<nix32>",
  "nar_size":1234,"references":["<hash>-<name>"],"deriver":null,"ca":null}]}
```

Each entry is a v1 declaration with `id` in front and no `version`: the keys
`id`, `store_path`, `nar_hash`, `nar_size`, `references`, `deriver` and `ca`
in that order, with the value rules of v1 (an `UploadDeclaration` built with
`UploadDeclaration::new`). `render` emits exactly the keys `version` and
`uploads`, in that order, and the entries in the order given.

Limits, enforced by the builder and by `parse`:

- `MAX_BATCH_ENTRIES = 1000` entries, at least one. A typical system closure
  has one to three thousand paths, so a closure needs one to three declare
  requests; a bounded entry count also bounds the server's work per commit
  and the reply size.
- `MAX_DECLARE_BODY = 8 MiB` of rendered JSON. The largest valid entry (at
  the 10 000-reference limit) renders to under 3 MiB, so a single entry
  always fits, and a thousand typical entries (about a kilobyte each) use a
  small fraction of it.

`DeclareBatch::new()` starts empty and `push(id, declaration)` rejects an
already used `id` or `store_path` with
`DeclarePushError::Duplicate { index }`, where `index` is the zero-based
position the entry would occupy. Otherwise, pushing an entry that would
exceed either limit returns `DeclarePushError::BatchFull`, so the client
starts the next batch with that entry. A failed push leaves the batch
unchanged. Rendering an empty batch returns `BatchError::Count`. Every
successful render therefore parses back to the same batch.

`parse` (for test fixtures and servers written against this crate) is
strict and checks, in order:

1. More than 8 MiB of input: `BatchError::TooLarge`, without parsing JSON.
2. Not an object of exactly `version` and `uploads`, an entry that is not an
   object of exactly the entry keys, or a value of the wrong JSON type
   (unknown, missing or repeated keys included): `BatchError::Malformed`.
3. `version` other than 2: `BatchError::UnsupportedVersion`.
4. No entries or more than 1000: `BatchError::Count`.
5. An entry value that breaks its v1 rule, or an `id` that is not an
   `UploadId`: `BatchError::InvalidField { index, field }`.
6. An `id` or a `store_path` equal to an earlier entry's:
   `BatchError::Duplicate { index }`.

Entries are independent: their order does not change their results, and an
entry's references need not be held or declared in the batch.

### Id batches

`IdBatch` is the body of `POST v2/publish` and `POST v2/status`:
`{"version":2,"uploads":["<UploadId>",…]}`, with 1 to 1000 distinct
identities in the given order and a 64 KiB cap (1000 identities render to
about 39 KiB). Its parse checks the same rules in the same order
(`TooLarge`, `Malformed`, `UnsupportedVersion`, `Count`,
`InvalidField { index, field: "uploads" }`, `Duplicate { index }`).

### Batch replies

Every batch request (declare, publish, status, leases) is classified first
at request level by `parse_batch_reply(kind, request, status, retry_after,
body)`:

| Status | Body | Result |
| --- | --- | --- |
| 200 | `{"results":[…]}` | `Results(Vec<EntryResult>)` |
| 400 | `{"error":"bad_request"}` | `Refused(BadRequest)` |
| 413 | `{"error":"too_large"}` | `Refused(TooLarge)` |
| 404 | any body | `NotSupported` |
| 401 | any body | `Unauthorized` |
| 429 | any body | `Busy { retry_after }` |
| 503 | any body | `Unavailable { retry_after }` |

A 200 means the request was processed and every state change it reports is
durable; it is 200 even when every entry was refused. A request-level 400 or
413 means the server refused the request as a whole and changed nothing. A
conforming server accepts every request within this protocol's limits, so a
client that respects them never sees 400 or 413; the client treats a 413 as
transient indefinitely and never shrinks its batches. A 401 or 404 changed
nothing. A 429, a 503, a transport error or a timeout says nothing about the
request: the server may have applied any subset of its entries, and the
client relies on per-entry idempotency when it resends. `retry_after` is the `Retry-After` header when it is
delta-seconds from 0 to 86400, and `None` otherwise (an HTTP date included).
Any other status or body is `ReplyError::Unexpected { status }`, and a body
over `MAX_BATCH_REPLY = 4 MiB` is `ReplyError::TooLarge`.

The `results` list must have exactly one result per request entry, in
request order, and each result must echo its entry's identity (`id` for
uploads; `machine` and `slot` for leases). A count or identity mismatch, an
unknown key or a `version` key is `Unexpected { status: 200 }`: the client
never guesses which result belongs to which entry, so a partial batch is
never ambiguous.

An upload result is `{"id":…,"state":<state>}` or `{"id":…,"error":<code>}`;
`missing_references` adds `"missing":[…]`. The allowed values depend on the
request:

| Result | `v2/declare` | `v2/publish` | `v2/status` |
| --- | --- | --- | --- |
| state `open` | send the NAR | NAR not verified: send it | send the NAR |
| state `verified` | publish | unexpected | publish |
| state `present` | complete | complete | complete |
| state `published` | complete | complete | complete |
| error `conflict` | permanent | permanent | unexpected |
| error `too_large` | permanent | unexpected | unexpected |
| error `verification_failed` | permanent | permanent | permanent |
| error `quota_exceeded` | quota | quota | unexpected |
| error `unknown_upload` | new identity, declare again | declare again | declare again |
| error `missing_references` | unexpected | the missing-reference round | unexpected |

`missing` must be a non-empty list of distinct store path basenames; the
lists of one reply hold at most `MAX_REFERENCES` (10 000) names in total,
so a server lacking more lists a subset and the client finds the rest in a
later round. Whether the names are the entry's declared references is
checked by the uploader, which knows the declaration. Any value outside its
column is `Unexpected { status: 200 }`.

Declare semantics, as the client relies on them: an entry whose `id` is new
opens the upload (`open`) or reports the path `present`; an entry repeating
an existing upload's declaration exactly reports that upload's current state
and changes nothing. `conflict` means one of exactly two things: the `id`
names an upload of `B`'s tenant with a different declaration, or the store
path is held for `B`'s tenant under a different `nar_hash`. `present` never
covers a different `nar_hash`. Upload identities are scoped per tenant: an
`id` that another tenant used is unknown here and never answers `conflict`.
Declaring never checks references.

Publish semantics: the server processes entries in request order. An entry
is published when its upload is `verified`, it is within quota, and each of
its references other than itself is held for `B`'s tenant or is an earlier
entry of the same request whose result is `published` or `present`.
Otherwise it gets the matching result and is not published, and a later
entry that references it reports `missing_references` naming it. Whether a
reference can also be satisfied by another request merged into the same
server commit is server-defined and invisible to clients; a client never
relies on it. All the publications of one request are durable before the
reply. Publishing an already published upload reports `published` and
changes nothing. Quota is charged when an upload is published.

Status is read-only: it never opens, charges, extends or publishes an
upload, so it is safe during quota exhaustion and for reconciliation.
Publish and status, like declare and the NAR transfer, see only uploads of
`B`'s tenant: any other identity is `unknown_upload`.

### NAR transfer

`PUT v2/nar/<UploadId>` streams one NAR as in v1. `parse_nar_reply`:

| Status | Body | Result |
| --- | --- | --- |
| 200 | `{"state":"verified"}` | `State(Verified)` |
| 200 | `{"state":"present"}` | `State(Present)` |
| 200 | `{"state":"published"}` | `State(Published)` |
| 400 | `{"error":"bad_request"}` | `Refused(BadRequest)` |
| 400 | `{"error":"verification_failed"}` | `Refused(VerificationFailed)` |
| 404 | `{"error":"unknown_upload"}` | `Refused(UnknownUpload)` |
| 404 | any other body | `NotSupported` |
| 409 | `{"error":"conflict"}` | `Refused(Conflict)` |
| 413 | `{"error":"too_large"}` | `Refused(TooLarge)` |
| 507 | `{"error":"quota_exceeded"}` | `Refused(QuotaExceeded)` |
| 401 | any body | `Unauthorized` |
| 429 | any body | `Busy { retry_after }` |
| 503 | any body | `Unavailable { retry_after }` |

There is no 422: references are checked at publish. Anything else is
`Unexpected`. A body over 64 KiB is `TooLarge` for statuses with a parsed
body, except that an oversized 404 is `NotSupported` without parsing.
`verified` is durable
before the reply, so a client that received it never sends that NAR again.
Sending a NAR to an upload that is already `verified` reports `verified`
and changes nothing.

### Lease batches

`LeaseBatch` is the `POST v2/leases` body:

```json
{"version":2,"leases":[{"machine":"<MachineId>","slot":1,"store_path":"/nix/store/…"}]}
```

Keys in that order; 1 to `MAX_LEASE_ENTRIES = 64` entries (a machine has at
most ten slots, so one machine always fits and a client may renew several
machine identities it holds); distinct `(machine, slot)` pairs; a 64 KiB
cap. Parse errors are `LeaseBatchError::{TooLarge, Malformed,
UnsupportedVersion, Count, InvalidField { index, field }, Duplicate { index
}}`, checked in that order. Each entry means exactly what one v1
`PUT leases/<machine>/<slot>` means: the same account binding, rebinding and
slot semantics. Every successful renewal sets the current binding of that
`(machine, slot)` to the requested store path and renews its lifetime. A
repeat for the currently bound path renews the same lease. A request for
A, then B, then A again binds the slot to A after the third request. The
slot key identifies a single lease, and the latest successful application
determines its binding.

A lease result echoes its entry's `machine` and `slot`:
`{"machine":…,"slot":…,"state":"renewed"}` (`Renewed`) or
`{"machine":…,"slot":…,"error":<code>}` with `unknown_path` or `conflict`
(`Refused` with that reason, as in v1) or `machines_full` (`MachinesFull`:
the server's machine table is full, which is failed and transient like v1's
503). All renewals of one request are durable before the reply. Other
values are `Unexpected { status: 200 }`.

### Retries and backoff

There is no batch identity. For uploads, repeating an entry for the same
`UploadId` returns its current state and does not repeat a completed state
change or charge. For leases, applying an entry again renews its requested
binding in the same slot without creating a second lease. Lease lifetime
and binding changes follow the order in which successful renewals are
applied.

| Reply | Class | Client behavior |
| --- | --- | --- |
| `Results` | per entry | each entry by its result |
| `Refused(BadRequest)` | permanent | the client built an invalid request: reject the affected records |
| `Refused(TooLarge)` at request level | protocol violation | retry transiently; never reject a record for it |
| `NotSupported` | version | forget the version, retry transiently, probe again |
| `Unauthorized` | unauthorized | the v1 401 rule: invalidate, and resend once only after a successful invalidate |
| `Busy`, `Unavailable`, transport error, timeout | retryable | resend the identical request at most twice in the same job, waiting `min(retry_after, 30)` seconds, or 2 then 4 seconds without `retry_after`; then retry the job |

A batch request answered by a timeout or transport error after it was sent
may have been applied. Resends use the same per-entry rules. Because a
durable commit can take about a second and a server merges concurrent
commits, the client's per-request timeout (60 seconds by default) leaves
ample room. The client never has two requests carrying the same entry in
flight at once: a resend starts only after the previous attempt ended, and
the batches of one group are sent one after another.

### Limits and security

- No new authority. Every request needs the same credential as v1
  (`cache:read` and `cache:write`), is sent only under `B`, and is scoped to
  `B`'s tenant. An `UploadId`, `MachineId` or batch grants nothing: a server
  answers `unknown_upload` for an identity the requester's tenant did not
  declare, and never reveals another tenant's uploads.
- Bodies carry no credential, token or secret; identities and store paths
  are not secrets.
- Every request and reply has a fixed size cap and entry count, enforced
  before JSON parsing, and every key set is closed.
- v2 adds no redirect, range, resume or chunk mechanism; protocol v3
  (below) adds chunked, resumable transfer.

## Chunk profile `stockhouse-cdc-v1`

Protocol v3 transfers NAR contents as content-addressed chunks. For
deduplication to work, client and server must cut the same bytes at the
same places and name each chunk the same way, so the chunker and the chunk
identity are a public, frozen, versioned profile. `stockhouse-cdc-v1` is
the only profile; a different boundary rule, parameter or identity is a new
profile name and a new protocol version. A server is free to store content
however it likes; the profile only fixes what a client computes and sends.

`stockhouse-chunk` (`packages/rust/libs/chunk`) implements it: a pure crate
with no I/O, over `stockhouse-proto`.

### Scope: what is chunked

A NAR is parsed with the NAR grammar Nix writes (`nix-archive-1`, nodes of
type `regular`, `symlink` and `directory`; every string is a little-endian
`u64` length, the bytes, and zero padding to a multiple of 8). Only the
contents of each regular file are chunked: the bytes of the `contents`
string of a `regular` node, without its 8-byte length and without its
padding. The chunker restarts at the first byte of every file, so chunks
never span two files and never contain NAR framing. A file with empty
contents has no chunks. Everything else in the NAR (the magic, node
syntax, names, symlink targets, the `executable` marker, each contents
length and padding) is framing, which the recipe below carries literally.

### Boundaries

The boundary rule is FastCDC 2020 (Xia et al., "The Design of Fast
Content-Defined Chunking for Data Deduplication Based Storage Systems",
2020) with normalized chunking at level 1 and the two-bytes-per-iteration
scan, with these parameters:

| Parameter | Value |
| --- | --- |
| `CHUNK_MIN` | 65 536 bytes (2^16) |
| `CHUNK_AVG` | 262 144 bytes (2^18) |
| `CHUNK_MAX` | 1 048 576 bytes (2^20) |
| `MASK_S` (strict, used below `CHUNK_AVG`) | `0x0000d91707537000` |
| `MASK_L` (relaxed, used from `CHUNK_AVG` on) | `0x0000d90703537000` |
| gear seed | 0 (the table is used unmodified) |

`GEAR[i]` for `i` in 0..=255 is the first 8 bytes, read as a big-endian
`u64`, of the MD5 digest of 64 bytes that all equal `i`
(`GEAR[0] = 0x3b5d3c7d207e37dc`, `GEAR[255] = 0xaabd2b2a451504e1`).
`GEAR_LS[i] = (GEAR[i] << 1) mod 2^64`. `MASK_S` and `MASK_L` are the
published FastCDC masks for 2^19 and 2^17 bits (average 2^18, level 1).

The cut function takes the remaining bytes `src` of the current file and
returns the length of the next chunk (all arithmetic on `u64` wraps modulo
2^64). A returned value `a` is a length: the chunk is `src[0..a]` and ends
before byte `a`, even though byte `a` was already folded into `h`:

```text
cut(src):
  n = len(src)
  if n <= CHUNK_MIN: return n
  center = CHUNK_AVG
  if n > CHUNK_MAX: n = CHUNK_MAX
  elif n < center: center = n
  i = CHUNK_MIN / 2; h = 0
  for (limit, mask) in [(center / 2, MASK_S), (n / 2, MASK_L)]:
    while i < limit:
      a = 2 * i
      h = (h << 2) + GEAR_LS[src[a]]
      if h & (mask << 1) == 0: return a
      h = h + GEAR[src[a + 1]]
      if h & mask == 0: return a + 1
      i = i + 1
  return n
```

A file is chunked by calling `cut` on its contents from offset 0, taking
that many bytes as a chunk, and repeating on the rest until none remain.
Consequences a test can check: a file of 1 to 65 537 bytes is exactly one
chunk (the scan starts at `CHUNK_MIN` and an odd last byte is never a
candidate); the earliest possible cut is at 65 537, never 65 536, because no
single byte `b` has `GEAR_LS[b] & (MASK_S << 1) == 0`, and the only byte pair
that cuts at the first iteration under `MASK_S` is `eb 59`; every chunk is 1
to `CHUNK_MAX` bytes; only a file's last chunk can be shorter than
`CHUNK_MIN`; runs of zero bytes cut at exactly `CHUNK_MAX`.

The public crate `fastcdc` version `=5.0.0`,
`fastcdc::v2020::FastCDC::with_level_and_seed(contents, 65536, 262144,
1048576, Normalization::Level1, 0)`, yields exactly these boundaries; the
client may use it, and its tests compare it with an independent
implementation of the pseudocode above (CHUNK-007).

### Chunk identity

A `ChunkId` is the 32-byte BLAKE3 key-derivation output
`BLAKE3::derive_key(context, chunk bytes)` with the context string fixed by
the profile, these 26 ASCII bytes, without a terminator:

```text
hw-content-blake3-v1 chunk
```

The context is an opaque constant of the profile; it is shared with servers
so that client and server name a chunk identically, and it carries no other
meaning. It is rendered everywhere (JSON, logs, fixtures) as 64 lowercase
hexadecimal characters. `ChunkId::parse` accepts exactly that form and
returns `ChunkIdError::Invalid` for anything else (uppercase, a prefix,
another length). A `ChunkId` is not a secret and grants nothing.

### Test vectors

Computed with the `fastcdc` and `blake3` crates and checked against an
independent implementation of the cut pseudocode. `X` is the first
4 194 304 bytes of the BLAKE3 extendable output of the plain (unkeyed)
BLAKE3 hash of the 29 ASCII bytes `stockhouse-cdc-v1 test vector`; its
first 16 bytes are `cdf57238ae6c273d59ae301ca79b5ba2`.

| Input | Chunks as `offset length ChunkId` |
| --- | --- |
| empty | none |
| `abc` | `0 3 57f77d41a4cc4407a393ab61e4e0000a5c06fa67422394473d48803cc9a2c79c` |
| one byte `0x00` | `0 1 5c96f7964c9208640b2424ca6b43d8e5e88ad208d7407f3b9ba3097e62a7086b` |
| `X[..65536]` | `0 65536 4541ae9168cdf44ebba27b031f3a71acb482286d18b32a6ab2b2ad03e34ed1d5` |
| `X[..65537]` | `0 65537 ca76f92974962cf69ee73892da52bb7056bd9148d435c2b1222eb0728682051e` |
| 3 MiB of `0x00` | three times `1048576` at offsets 0, 1048576, 2097152, each `57f430a755457cc9dc4933e1bf27aeed14c359658359d96956909fd16fbb68a3` |
| 65 536 × `0x00`, then `eb 59 00` | `0 65537 506e807c2bc6f9e7d5c7888c04a31ecb48e5745fc03860c4708ed8a14e045560`, `65537 2 9a0c02486f7a116b57ba2221ac9a3c0ce915d4b967f4c6dc659ceff033fb5389` |
| 1 048 577 × `0x00` | `0 1048576 57f430a7…68a3`, `1048576 1 5c96f796…086b` (the full identities above) |
| 2 097 153 × `0x00` | `0 1048576 57f430a7…68a3`, `1048576 1048576 57f430a7…68a3`, `2097152 1 5c96f796…086b` |

`X` (4 MiB) cuts into 14 chunks:

```text
0       294339 3f1caf4e68b6262ade23fee785713fb74beb3701c85a049ea75e078af2cf12c6
294339  747985 62e0813bd0733692269b6612be57194ba37e916a623af8e1acf0c064c9b86d9a
1042324 326457 4c86f2cea72100c223c038102a4cd94614ac2b3e65a8d0a9ea70181845bae455
1368781 308132 97050940a9860a0db856d5e4e683475f338b14a440a6b47015bb9bfff2cd9678
1676913 378468 8c0223180a3d307eb4b60e103998947feae68a8d9b6ed90b0f5f5e6f0408b53b
2055381 260554 d86af35d34fde71b37ad94bdec2b147bd857281d807af52e5195f9ae932df1b8
2315935 271379 057e35bd9f12aa1efcd95eb06fafdd7e08fec223e7abebdf75f3e8d9796206d9
2587314  76658 78b7e6f22e93b4571479f99d787a3f935afce4b95458920a320d0d16b0f69f70
2663972 284177 4e5ccba0a3c4d42852bc82dff322b50fb02392ecab09b73d4a31a3400884aa94
2948149 287331 4d6b098a0f54ab197b35116f2e98290efea29ba332dfbbf4974f24f1c45770ab
3235480 281637 51df7a6fda60059f3dd483cd0afd02050afb6a5737a733762363d4222e85538e
3517117 290354 5eb8b644c483c5f7e9cbc2847132e1297c43ad2c700e46ae172a203ba494b2b7
3807471 228235 25f51aeed5a1468bd22ada083afadd51783d97ffa95a11bd7d42c346fe56d99a
4035706 158598 9f405189ebdf0baae0b951457ceb9a26bb801173b8fb9a4abb365b21d255c516
```

The tests regenerate `X` rather than committing it, and keep these values
as constants.

## NAR recipes

A recipe describes how to rebuild one NAR byte for byte from framing
literals and chunks; it is what a v3 completion names. Format
`stockhouse-nar-recipe-v1`, all integers big-endian:

```text
recipe   = magic segment+
magic    = "SHRECIP1"                         ; 8 ASCII bytes
segment  = literal / chunk
literal  = 0x4c u32:len  len*OCTET            ; 'L', len 1..=1 048 576
chunk    = 0x43 u32:len  32OCTET:ChunkId      ; 'C', len 1..=1 048 576
```

Rebuilding concatenates the literals' bytes and the bytes of each named
chunk in order; the sum of all `len` values is the NAR size. A recipe is at
most `MAX_RECIPE_SIZE = 256 MiB` (about a million files).

`NarParser` is a streaming parser that accepts exactly the grammar Nix
writes: the magic `nix-archive-1`; nodes `( type regular [executable ""]
contents <bytes> )`, `( type symlink target <bytes> )` and `( type
directory entry* )` with `entry ( name <name> node <node> )`; zero padding
to 8 bytes after every string; entry names non-empty, without `/` or NUL,
not `.` or `..`, and in strictly ascending byte order; and nothing after the
root node. It never buffers file contents.

`NarRecipe::from_nar` (streaming, over `NarParser`) builds the client's
canonical recipe: every
non-empty regular file's contents become chunk segments in profile order,
and everything else becomes literals, where adjacent framing is merged
into one literal and a literal longer than 1 MiB is split into 1 MiB
literals plus a shorter last one. A server never requires this canonical
form: any well-formed recipe whose rebuild has the declared `nar_hash` and
`nar_size` is acceptable, and a client that cut differently only loses
deduplication.

`NarRecipe::parse` (for test fixtures and servers written against this
crate) checks, in order: more than 256 MiB (`RecipeError::TooLarge`, without
reading further); a wrong magic (`BadMagic`); a tag other than `L` or `C`
(`InvalidTag { offset }`); a `len` of 0 or over 1 MiB (`InvalidLength {
offset }`); a segment cut off by the end of input, or no segment at all
(`Truncated`). `NarParser` errors (`NarError::{BadMagic, Malformed {
offset }, Truncated, TrailingData}`) describe a dump that is not a NAR.

Recipe pieces: the recipe travels as chunks too, so that no request body
has to hold it. Its bytes are split at fixed 1 MiB offsets into
`n = ceil(len / 1 MiB)` pieces (at most 256): every piece but the last is
exactly 1 MiB and the last is `len − (n − 1) · 1 MiB` bytes. Each is named
by its `ChunkId` under the same profile context. Pieces are uploaded and
queried like any other chunk and, once stored, are chunks the tenant
possesses like any other, reusable by a later completion whose recipe
repeats them. They are not content-defined, because recipes rarely repeat.
The client keeps recipe pieces only in the current window and assembly
scratch. `RecipeBuilder` emits each full piece as soon as its literal
lengths are known. During framing, it can hold an unfinished literal of
at most 1 MiB plus its five-byte header, and the preceding partial output
piece of at most 1 MiB. No file chunk is in progress during framing.

Recipe vectors (NARs checked against `nix-store --dump` of the same tree):

| NAR | `nar_size` | SHA-256 of the NAR (hex) | recipe size | single piece `ChunkId` |
| --- | --- | --- | --- | --- |
| a regular file `abc` | 120 | `11a71b4754d812f4aea20161c533bdaa112ac5c853013e65d3aa9640b5735230` | 172 | `abc78bb08bda6acfa5e6df6f10a2e402f1f79aeb8da83d75a2e6e92a35aee326` |
| a directory of `a` (file `abc`), `b` (empty executable file), `l` (symlink to `a`) | 696 | `77d293f9df4411522615051c7f887a22cb184dd55f17c20816ace7521b3870ee` | 748 | `d2f3aaeb4c02ab3c06b0574d9b9dbdeffb7b6822b78e7cdd7be6b9c1b437f215` |

The first recipe is `SHRECIP1`, a literal of 96 bytes (the NAR up to and
including the 8-byte contents length 3), the chunk segment
`43 00000003 57f77d41…c79c`, and a literal of 21 bytes (5 bytes of padding
and the closing `)` string). In the second, `b` is empty and so has no
chunk segment: the recipe has exactly one chunk segment, for `abc`. The
full hex of both recipes is kept in the crate's test constants.

A larger vector covers multi-chunk files, a non-empty executable, nested
directories, a framing literal that splits and a recipe of several pieces.
Its tree is `big` (the first 2 621 440 bytes of `X`), `bin/tool`
(executable, contents `#!/bin/sh\necho hi\n`, 18 bytes) and `links/`
holding 7000 symlinks `l00000` … `l06999`, where `lNNNNN` points to
`../big/` followed by 113 `x` and the five digits `NNNNN`:

| Fact | Value |
| --- | --- |
| `nar_size`, SHA-256 (hex) | 4 806 296, `4669d3e0ff4cc0de642dc99025cd52d7ca23f5f3aff11b9623410b24cbaa8e2c` |
| segments | `L 232`, eight `C` for `big` (294339, 747985, 326457, 308132, 378468, 260554, 271379, 34126; the first seven equal the first seven chunks of `X`, and the last is `386f0f1e78b6411c22bc0b3d39cc1ebce6d135603f8576d94ee0b38009a9f7b1`), `L 352`, `C 18` for `tool` (`a3b1252d6b9bc141f7cf471fdadb45a1de14fa3cc1c0c28a0ac9b03effc32527`), then the 2 184 254-byte framing run as `L 1048576`, `L 1048576`, `L 87102` |
| recipe size, plain BLAKE3 of the recipe | 2 185 204, `aa84a966c45be63ccee75df807c847cc4ec4abf9ebc0aeaaacf01387e137a929` |
| pieces | `1048576 463ddaa7c4162eb9db261c548605e95f6c6c928609182f794013602785d256ad`, `1048576 0c5d57c4bb68e9b4cd6c109223614a3d3f8d4480b704fd2e905fa23edf1ed699`, `88052 dd21d7baf4073a2186e0c429f03ee2bf760f6fa511604f1a9d34037ba7339758` |

The NAR was checked against `nix-store --dump` of the same tree when the
vector was computed; the tests build it in memory.


## Upload and lease protocol v3

Protocol v3 replaces the NAR transfer of v2 with content-addressed chunk
transfer and adds a batched transfer of small NARs. Every other part of v2
stays: negotiation, `v2/declare`, `v2/publish`, `v2/status` and
`v2/leases` with their bodies (still `"version":2`), limits, per-entry
results and resend rules; the identity namespace and horizon; quota charged
at publish; and highest-state reporting. A v3 client uses those v2 routes
unchanged and the new v3 routes below for transfer only.

### Why v3

- Proxies. A server behind a proxy that caps request bodies (100 MB on
  common CDN plans) cannot receive a v2 NAR larger than the cap, because
  v2 sends a NAR as one body of exactly `nar_size` bytes. The proxy answers
  413 with its own body. No v2 client can send such a NAR through such a
  proxy; v3 is the remedy. Such proxies also limit how long an origin may
  take to answer (about 100 seconds), so no v3 request waits for work
  proportional to a NAR's size.
- Resume. A v2 transfer that drops at 90 % starts over. In v3 every byte
  travels in a chunk that the server keeps once received, so a retry sends
  only what is still missing, with no client-side transfer state.
- Deduplication. A rebuilt path usually differs from its previous version
  in a few files; v3 sends only chunks the tenant does not already hold.
- Small paths. Most paths of a system closure are small, and in v2 each
  costs one request; v3 sends up to 256 of them in one body.

### Design decisions

| Decision | Choice | Rationale |
| --- | --- | --- |
| Body cap | every v3 request body at most `MAX_V3_BODY = 32 MiB` | about a third of a 100 MB proxy cap, so headers and proxy overhead never matter; large enough that per-request overhead is small |
| Chunk upload | up to 1024 chunks per request in one length-prefixed body | one request per 256 KiB chunk would cost thousands of requests per GiB; 1024 entries keeps a request's server work (hashing, tenant-scoped writes) well under 30 seconds |
| Chunk names | `ChunkId` as 64 lowercase hex in JSON only, never in URLs | no per-chunk routes, no path-length limits, nothing chunk-specific in proxy logs |
| Presence | a separate read-only batch query before upload | avoids sending bytes the tenant already holds; read-only, so safe to resend and never a way to keep content alive |
| Completion | a separate request after declare, per NAR, naming the recipe by its pieces | declare stays the cheap v2 batch; completion needs every chunk present first; a per-NAR request bounds the server's work per request |
| Long verification | completion may answer `202 verifying`; the client repeats it | the server need not hold a request open while it rebuilds and hashes a large NAR, which a proxy's origin timeout would cut |
| Check order | completion checks run in a fixed normative order, possession before anything that depends on a chunk's size | any other order would let a reply reveal something about a chunk the tenant does not possess |
| Small NARs | NARs of at most `SMALL_NAR_MAX = 1 MiB` go whole in a framed batch body, 256 per request | a NAR that small is at most a few chunks, so chunking would cost more requests than it saves |
| Framing | one shared framing: a `u32` header length, a JSON header listing entry sizes, then the payloads | sizes are known before the bytes, so a bad entry never desynchronizes the rest; JSON keeps the strict closed-key codecs of v2 |
| Compression | none in v3 | deduplication removes most repeated bytes; it keeps verification to one step and keeps decompression bombs out of the server. A later version may add per-chunk zstd advertised through the probe document, with the decompressed size bounded by the declared chunk size |
| Resume | none needed beyond presence: after a dropped body the client asks again which chunks are missing | content addressing makes retries idempotent, so the queue format is unchanged |

### Versions and negotiation

`WIRE_VERSIONS = [1, 2, 3]`. A v3 server's probe answers
`{"versions":[1,2,3]}`. The `protocol` setting gains `v3`, and
`select_version(mode, offered)` becomes:

| Mode | Result |
| --- | --- |
| `v1` | 1, with no probe |
| `v2` | 2 when `offered` contains 2; otherwise `VersionError::NotOffered` |
| `v3` | 3 when `offered` contains 3; otherwise `VersionError::NotOffered` |
| `auto` | 3 when offered; otherwise 2 when offered; otherwise 1 when offered; otherwise `VersionError::NoCommonVersion` |

A server offering only v1 and v2 is therefore used with v2 (and its
whole-NAR transfer) in `auto`. Every v3 request body carries
`"version":3`; the v2 routes keep `"version":2` bodies under every
version.

A v3 route answered 404 with any body (except completion's
`unknown_upload`) or 403 with any body is `NotSupported`: the server has
withdrawn v3, or an intermediary refuses the route or its content type
although the probe offers 3. The client's reaction depends on its mode
(see the ingestion design): `auto` uses v2 for the rest of the selection
window, `v3` stops and probes again.

### Paths

All relative to `B`, rendered from typed values only:

| Request | Path | Body |
| --- | --- | --- |
| chunk presence | `v3/chunks/missing` (`POST`) | `application/json` |
| chunk upload | `v3/chunks` (`POST`) | `application/x-stockhouse-chunks` (framed) |
| NAR completion | `v3/complete/<UploadId>` (`POST`) | `application/json` |
| small NAR batch | `v3/nars` (`POST`) | `application/x-stockhouse-nars` (framed) |

### Framed bodies

Chunk upload and small NAR batch bodies share one framing:

```text
body = u32:H  H*OCTET:header  payload_0 payload_1 … payload_{n-1}
```

`H` is a big-endian `u32`, the length of the JSON header, 1 up to the
route's header cap. The header lists the entries in order, each with its
payload size; the payloads follow back to back, with no separators or
padding. `Content-Length` is exactly `4 + H + Σ sizes` and at most
`MAX_V3_BODY`. A server refuses a declared `Content-Length` over 32 MiB
with 413 before reading the body, reads and checks the whole header before
the first payload byte, and checks the framing against the body it
actually receives: a body that ends early is a transport failure, and one
that continues past the computed length is a 400. An entry whose payload is
bad is refused on its own and the following entries stay in step.

### Chunk presence

`POST v3/chunks/missing` with `{"version":3,"chunks":["<ChunkId>",…]}`: 1
to `MAX_QUERY_ENTRIES = 4096` distinct identities, in the order given, at
most 512 KiB (4096 identities render to about 270 KiB). `ChunkQuery`'s
builder and `parse` follow the v2 id-batch rules and order (`TooLarge`
before parsing, `Malformed`, `UnsupportedVersion`, `Count`,
`InvalidField { index, field: "chunks" }`, `Duplicate { index }`), and its
push reports `BatchFull` at 4096.

A 200 reply is `{"missing":["<ChunkId>",…]}`: the subset of the request's
identities that the tenant does not possess, in request order, without
duplicates, possibly empty. An identity that was not in the request, a
duplicate, a different order, an unknown key or a body over 512 KiB is
`Unexpected { status: 200 }` (or `TooLarge`). Other statuses follow the v2
request-level table (400 `bad_request`, 413 `too_large`, 404
`NotSupported`, 401, 429 and 503 with `Retry-After`), plus 403
`NotSupported`.

The query is read-only: it never stores, retains, extends or charges
anything, so it is safe to resend and to answer during quota exhaustion. A
chunk reported present may still be forgotten before it is used (rule 9);
completion then reports it missing and the client uploads it again.

### Chunk upload

`POST v3/chunks`, framed. The header is
`{"version":3,"chunks":[{"id":"<ChunkId>","size":<n>},…]}` with keys in
that order: 1 to `MAX_UPLOAD_ENTRIES = 1024` entries, distinct `id`s, each
`size` 1 to `CHUNK_MAX`, header at most 128 KiB, body at most 32 MiB.
Payload `i` is the chunk's bytes. `ChunkBody::push(id, bytes)` returns
`ChunkPushError::{Duplicate, InvalidSize, BatchFull}` and leaves the body
unchanged on error; `render_header` returns the header and the exact
`Content-Length`, and the payloads are streamed from the caller's buffers.
`ChunkBody::parse_header` (fixtures and servers) checks, in order: more
than 128 KiB of header (`TooLarge`), an `H` of 0 or a header that is not
the closed JSON object (`Malformed`), `UnsupportedVersion`, `Count`,
`InvalidField { index, field }` (an `id` that is not a `ChunkId`, a `size`
out of bounds), `Duplicate { index }`, and a `Content-Length` other than
the computed one or over 32 MiB (`LengthMismatch`).

A 200 reply is `{"results":[…]}` with one result per entry in request
order echoing `id`:

| Result | Meaning | Client |
| --- | --- | --- |
| `{"id":…,"state":"stored"}` | the bytes hashed to `id` and the server made the chunk durable and the tenant possesses it; the server may forget it later (rule 9) | done with the chunk for this pass |
| `{"id":…,"error":"hash_mismatch"}` | the payload does not hash to `id`; nothing stored | protocol violation (the client hashed its own bytes) |
| `{"id":…,"error":"staging_full"}` | the entry cannot fit in the tenant's staging allowance even after eviction; nothing stored for this entry | back off and narrow concurrency |

`stored` is produced the same way, at the same cost, whether or not the
server already held those bytes for anyone (rule 3 below), so neither the
reply nor its timing reveals anything about other tenants. Other results,
a count or identity mismatch, or a body over 256 KiB are
`Unexpected`/`TooLarge`. Request-level statuses follow the v2 table plus
403 `NotSupported`. A header rejection or an oversized declared
`Content-Length` stores nothing. An overrun discovered after reading
payloads (400 or, when exceeding the body cap, 413), a 429, a 503, a
transport error or a timeout may follow storage of a prefix of the
entries. The server makes each chunk durable as soon as its bytes verify,
and the client finds out which were stored with a presence query.

### NAR completion

`POST v3/complete/<UploadId>` with
`{"version":3,"recipe_size":<n>,"recipe":["<ChunkId>",…]}`, keys in that
order: `recipe_size` 14 (the magic plus the smallest segment) to 256 MiB,
and `recipe` exactly `ceil(recipe_size / 1 MiB)` piece identities, which
need not be distinct; at most 32 KiB (256 pieces render to about 17 KiB).
Parse errors are `CompleteError::{TooLarge, Malformed, UnsupportedVersion,
InvalidField { field }}`, in that order.

The server processes a completion in this normative order and answers with
the first rule that fails (rule 5 below); every step before the last uses
only the tenant's own possession index and recipe bytes, never another
tenant's holdings and never chunk content:

0. Admission, in this order: the request caps and the completion body's
   parse (`bad_request`, `too_large`); the upload's state (`unknown_upload`
   for an identity the tenant does not know; the current state for an upload
   that is `verified`, `present` or `published`; and `verifying` for a
   repeat while this upload's rebuild runs, which is never limited, charged
   or started again); then the rebuild limiter of rule 8 (429). Only an
   admitted completion reaches step 1.
1. Pieces: every piece identity must be possessed by the tenant, else
   `missing_chunks` naming the missing pieces. Piece geometry: every piece
   but the last is exactly 1 MiB, the last is
   `recipe_size − (n − 1) · 1 MiB` bytes, and the concatenation is
   `recipe_size` bytes, else `bad_request`. The concatenation must parse as
   `stockhouse-nar-recipe-v1`, else `bad_request`.
2. Possession: every chunk the recipe names must be possessed by the
   tenant, else `missing_chunks` naming them (up to 4096). A chunk the
   tenant does not possess is reported missing whatever its `len` says.
3. Segment sizes: each chunk segment's `len` must equal the size of the
   possessed chunk, else `bad_request`.
4. Size: the sum of all segment lengths must equal the declared
   `nar_size`, else `verification_failed`. This is decided from the parsed
   recipe, before any chunk content is read.
5. Rebuild: the server rebuilds the NAR from the tenant's possessed chunks
   and checks that it parses under the NAR grammar Nix writes and that its
   SHA-256 and size equal the declaration, else `verification_failed`.
   Only then is the upload `verified`.

The possession checks of steps 1 and 2 take the pins of rule 7 atomically
with the check (or pin first, then check), so no chunk found possessed can
be evicted or expire before the outcome. A chunk that is nevertheless
unavailable after admission (lost storage) is `missing_chunks`, or 503,
never `verification_failed`, which is reserved for a recipe that does not
rebuild the declared NAR. How long a rebuild takes is not part of any
reply's contract.

`parse_complete_reply`:

| Status | Body | Result |
| --- | --- | --- |
| 200 | `{"state":"verified"}` | `State(Verified)` |
| 200 | `{"state":"present"}` | `State(Present)` |
| 200 | `{"state":"published"}` | `State(Published)` |
| 202 | `{"state":"verifying"}` | `Verifying { retry_after }` |
| 400 | `{"error":"bad_request"}` | `Refused(BadRequest)`: piece geometry, recipe grammar or a segment size (steps 1 and 3) |
| 400 | `{"error":"verification_failed"}` | `Refused(VerificationFailed)`: steps 4 and 5 (permanent, as in v2) |
| 404 | `{"error":"unknown_upload"}` | `Refused(UnknownUpload)` |
| 404, 403 | any other body | `NotSupported` |
| 409 | `{"error":"conflict"}` | `Refused(Conflict)` |
| 413 | `{"error":"too_large"}` | `Refused(TooLarge)` |
| 422 | `{"error":"missing_chunks","missing":[…]}` | `MissingChunks(ids)` (steps 1 and 2) |
| 507 | `{"error":"quota_exceeded"}` | `Refused(QuotaExceeded)` |
| 401 | any body | `Unauthorized` |
| 429 | any body | `Busy { retry_after }` (also the rebuild limits of rule 8) |
| 503 | any body | `Unavailable { retry_after }` |

`missing` is 1 to 4096 distinct `ChunkId`s. Whether each name is a piece or
a chunk of the recipe is checked by the uploader, which knows the recipe.
Anything else is `Unexpected`; a body over 512 KiB is `TooLarge`, except
that an oversized 404 is `NotSupported`.

Completion is idempotent. `verified` is durable before the reply, as a v2
NAR's is, and completing a `verified`, `present` or `published` upload
reports that state and changes nothing. `verifying` means the server has
accepted the completion and is rebuilding; it is not durable. A server
answers within 30 seconds, with `verifying` if the work is not finished,
and a completion of an upload that is verifying answers `verifying` (or the
outcome, once known) without starting a second rebuild. If the server loses
an in-progress rebuild (a restart), the upload is `open` again and the next
completion starts over. While an upload is verifying, `v2/status` and a
repeated `v2/declare` report it `open`, so v2 tables need no new state.

### Small NAR batches

`POST v3/nars`, framed. The header is
`{"version":3,"nars":[{"id":"<UploadId>","nar_size":<n>},…]}`: 1 to
`MAX_SMALL_ENTRIES = 256` entries, distinct `id`s, each `nar_size` 1 to
`SMALL_NAR_MAX = 1 MiB` and equal to that upload's declared `nar_size`,
header at most 64 KiB, body at most 32 MiB. Payload `i` is that upload's
complete NAR. `SmallBatch::push(id, nar_size)` returns
`SmallPushError::{Duplicate, InvalidSize, BatchFull}`; `parse_header`
checks as the chunk header does (`TooLarge`, `Malformed`,
`UnsupportedVersion`, `Count`, `InvalidField`, `Duplicate`,
`LengthMismatch`).

Each NAR is verified against its own declaration and answered on its own. A
200 reply is `{"results":[…]}`, one per entry in order echoing `id`, each
the state or error a v2 NAR transfer of that NAR alone would report:
`verified`, `present`, `published`, or `verification_failed`,
`unknown_upload`, `conflict`, `too_large`, `quota_exceeded`. `open` and any
other value are `Unexpected`; a body over 64 KiB is `TooLarge`. A
`nar_size` that differs from the declaration is that entry's
`verification_failed`. Every `verified` result is durable before the 200.
Request-level statuses follow the v2 table plus 403 `NotSupported`. A 429,
a 503, a transport error or a timeout says nothing about which entries were
verified; the client learns that from `v2/status`.

### Upload states

Unchanged from v2, ordered `published` > `present` > `verified` > `open`.
`verifying` exists only as a completion reply and is reported below
`verified`: a completion of an upload whose NAR is already verified reports
`verified`, never `verifying`.

### Server rules

These rules are normative for a v3 server. The client is designed around
them, the test fakes implement them, and their conformance tests trace
`CLIENT-PROTO-SERVER-*`; `docs/PROTOCOL_V3_SERVER.md` lists them with
those IDs so that a server can trace them too.

1. **Possession comes only from the tenant's own bytes.** A tenant
   possesses a chunk when the server holds its bytes on that tenant's
   behalf because that tenant sent them (in a chunk upload, as a recipe
   piece, or inside a NAR the tenant sent by any version) and still retains
   them for that tenant: staged and not yet forgotten (rule 9), pinned by a
   running completion, or referenced by an upload or path held for the
   tenant. Chunks held in the content of the tenant's own verified uploads
   count as possessed, and a server may answer presence queries and
   completions from that content after staging has forgotten them.
   Nothing else makes a chunk possessed, in particular not another
   tenant's upload. A server may, but need not, index the profile chunks
   of whole NARs the tenant sent by v2 or small batches as possessed;
   clients must not assume that deduplication.
2. **No presence oracle.** A presence answer reflects only the tenant's
   possession, and a chunk the tenant does not possess is reported missing
   even when the server stores it. Each lookup goes to a tenant-scoped
   possession index, never to a global index filtered afterwards, so its
   cost does not depend on other tenants' holdings. The query is read-only
   and never makes the server keep a chunk longer.
3. **Tenant-scoped `stored`.** Every `stored` result makes durable, before
   the reply, a tenant-scoped copy of the bytes the tenant sent (or a write
   of equal size and cost) together with its possession record. Whether
   another tenant holds the same bytes changes nothing before the reply:
   not the write, not the entry's staging accounting, and not a 503
   capacity decision. Cross-tenant deduplication and compaction happen
   only afterwards, asynchronously.
4. **No claim by hash.** A completion reads chunks only through the
   tenant's possession index; any chunk not possessed is `missing_chunks`.
5. **Completion order.** Completion applies step 0 and its five steps in
   the order above and answers with the first that fails. Every lookup of
   steps 1 to 4 goes to the tenant-scoped index, so a chunk the tenant does
   not possess gives `missing_chunks` whatever its `len`, a chunk another
   tenant holds, with a right or wrong `len`, is answered exactly as a chunk
   the server has never seen, and the size sum is checked before any chunk
   content is read.
6. **The server never trusts client chunking.** It hashes every uploaded
   chunk and stores nothing whose bytes do not match the identity. It
   accepts any recipe that passes the five steps, so a client using
   different boundaries only loses deduplication, and it may store content
   in its own layout and re-chunk it.
7. **Pinning.** Pins are taken atomically with the possession checks of
   steps 1 and 2 (or before them). From then until the outcome is durable
   or the rebuild is abandoned, every chunk and piece the recipe references
   stays possessed by the tenant, across `verifying` replies, staging
   eviction and forgetting.
8. **Bounded rebuilds.** A completion is admitted through a per-tenant
   rebuild limiter before step 1 (step 0). The limiter allows at least one
   concurrent rebuild per tenant and a rebuild byte budget per time window
   of at least the largest admitted `nar_size` plus the 256 MiB recipe cap;
   an admitted completion is charged its `recipe_size`, plus its `nar_size`
   if it reaches step 5. A completion over either limit is answered 429
   with `Retry-After` and not started; a repeat of a running rebuild is
   never limited or charged.
9. **Staging.** Staged chunks that no verified upload references count
   against a per-tenant staging allowance, measured in the bytes the tenant
   sent (not the net new bytes the server stored), of at least the largest
   `nar_size` the server admits at declare plus 256 MiB. When an entry
   would not fit, the server first evicts the tenant's least recently
   stored staged chunks that no running completion pins; it answers
   `staging_full` only when the entry still cannot fit. How long a server
   keeps a staged chunk is its own decision. After `stored` it should keep
   the chunk long enough for the transfer it belongs to (recommended: at
   least 12 hours), but it may forget it at any earlier time, except while
   a running completion pins it. A forgotten chunk is simply missing again:
   a presence query lists it, a completion answers `missing_chunks`, and
   the client sends it again. A client must never rely on a retention
   time. A server-wide capacity shortage is 503 for every entry
   alike, whether or not another tenant holds its bytes, and never
   `staging_full`. Staging and verified bytes are not charged to quota,
   which is charged at publish as in v2. A server that keeps chunks for the
   transfer they belong to thereby lets a tenant with one chunked transfer
   in flight across all its clients make progress.
   Several machines of one tenant transferring at once can evict each
   other's staged chunks and repeat passes; v3 has no fairness mechanism
   for that, and the client's narrowing after `staging_full` only narrows
   within one client.
10. **Request limits.** A declared body over 32 MiB is 413 before the
    body is read. The JSON and framed header byte caps apply before
    parsing. A body without `Content-Length` (chunked transfer coding) is
    read with a hard 32 MiB cap, 413 beyond it. Framing is checked against
    the body actually received; a streamed chunk upload may retain the
    verified prefix as described above. Rate limits and temporary overload are per tenant and
    answered 429 or 503 as in v2.
11. **v2 equivalence.** An upload completed by v3 (either transfer) is the
    same upload, in the same identity namespace, as for v1 and v2: it is
    published with `v2/publish` and queried with `v2/status`. A v2 NAR
    transfer to an upload that a v3 completion is verifying is processed as
    in v2.
12. **Path-level presence is tenant-scoped too.** v2 defines `present` as
    the store path held with this `nar_hash` "from any upload". A server
    that offers v3 narrows it for every route a v3 client uses
    (`v2/declare`, `v2/status`, `v2/publish`, completion and small NAR
    batches): `present` reflects only paths held for the requesting tenant,
    or paths the server already serves publicly to that tenant, so a
    path-level answer never reveals what another tenant uploaded and does
    not undercut rules 2 to 5.

Known limitation inherited from v2: verified but unpublished bytes are not
capped per tenant (v2 forbids a retained-byte cap that could block
dependencies); they are bounded only by the verified retention.

### Retries and resends

Presence queries and chunk uploads are idempotent: a resend can only store
again or report again. Completion is idempotent (above). A small NAR batch
entry repeated for a `verified` upload reports `verified`. The client
never has two requests carrying the same upload identity in flight, but
two of its transfers may upload the same chunk concurrently, which a server
handles as two idempotent stores.

### Limits and security

The v2 rules hold: no new authority (the same credential with `cache:read`
and `cache:write`, sent only under `B`, scoped to `B`'s tenant); bodies
carry no credential, token or secret; every request and reply has a fixed
size cap and entry count. JSON byte caps apply before parsing, and streamed
payload caps apply while reading. Every key set is closed except the
probe document. In addition:

| Limit | Value |
| --- | --- |
| any v3 request body | 32 MiB (413 before reading when declared larger; a body without `Content-Length` is read with a hard 32 MiB cap) |
| entries per presence query | 4096 (512 KiB body) |
| entries per chunk upload | 1024 (128 KiB header) |
| chunk size | 1 to 1 MiB |
| recipe | 256 MiB, at most 256 pieces of 1 MiB (the last shorter) |
| completion request | 32 KiB |
| small NAR batch | 256 entries, each NAR at most 1 MiB, 64 KiB header |
| presence and completion replies | 512 KiB |
| chunk upload reply | 256 KiB |
| small NAR batch reply | 64 KiB |
| staging retention | the server's choice (recommended: at least 12 hours after `stored`); a client relies on none (rule 9) |
| staging allowance | per tenant, at least the largest admitted `nar_size` plus 256 MiB, in bytes sent |
| concurrent rebuilds | per tenant, at least 1; beyond the limit 429 |
| rebuild byte budget | per tenant per time window, at least the largest admitted `nar_size` plus 256 MiB; beyond it 429 |

Security summary: identities and chunk hashes are not secrets and grant
nothing; possession comes only from bytes the tenant itself sent (rule 1);
no reply, and no reply's timing, discloses whether another tenant holds a
chunk or a path, because every lookup goes to a tenant-scoped index and
every `stored` makes a tenant-scoped write of the bytes sent (rules 2, 3, 5
and 12); every byte is verified before it counts (rule
6); and every request's work is bounded (rules 8 to 10). v3 adds no
redirect, no range request and no per-chunk URL; its only resume mechanism
is the presence query.
