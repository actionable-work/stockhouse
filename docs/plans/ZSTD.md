# Plan for negotiated v3 zstd

The [wire contract](../../.bloomery/specs/CLIENT/PROTO/design/zstd.md)
and [uploader policy](../../.bloomery/specs/CLIENT/INGEST/design/zstd.md)
map the requirements to tests. Independent design review covered framing,
resource bounds, retry scope and test coverage.

## Implementation sequence

1. Extend the probe and frame codecs for CLIENT-PROTO-ZSTD-001 through
   009. Use the negotiated `v3_encodings` list and paired `enc` and `len`
   fields exactly as specified. Preserve the strict base profile.
2. Add opt-in verification on both fake routes for 010 through 017.
   Validate the window and size claim before decoding, bound output by
   the declaration and check identities before storage.
3. Carry the offer with the endpoint selection. Validate the CLI server
   config and NixOS option for CLIENT-INGEST-ZSTD-001 through 006.
4. Encode eligible entries inside transfer slots for 007 through 016.
   Limit the window to 1 MiB even at level 19 and use a static workspace
   capped at 32 MiB. Retain raw bytes on failure or no savings.
5. Exercise compatibility, mixed bodies, retries, bounds and publication.
   Sync locks, format, run the full Bloomery check and review summaries.
   Record interoperability in [the server note](../PROTOCOL_V3_SERVER.md)
   and implementation details in [the client record](../PROTOCOL_V3_CLIENT.md).
