# Choosing upload roots on NixOS

With `services.stockhouse.uploader.enable = true`, the module puts
`stockhouse` on the system PATH. Choose the mode independently of the
backend. The default backend, `deferred`, leaves records pending. Keep
your existing server or local cache backend to transfer them.

| Uploader mode | New work |
| --- | --- |
| `"all"` (default) | The configured post-build hook, store rescans and explicit pushes |
| `"explicit"` | Only explicit pushes. The module omits its hook and disables startup, interval and overflow scans, even with `configureHook = true`. |

Changing modes preserves pending work, upload history and failures. To
avoid uploading previously queued builds, start with an empty queue.
Changing back to all can discover outputs built during explicit mode.

## Build tools

Set `services.stockhouse.uploader.pushUsers = [ "builder" ];` for an
existing local account and start a new login session or restart the build
service to pick up group membership. Run `stockhouse push` with your build
outputs after a successful build. For example, in Bash with a list of
output paths and an additional file containing one path per line, run

```bash
stockhouse push "${outputs[@]}" --stdin < more-outputs.txt
```

Supply 1–1024 absolute store paths per invocation. Arguments come first.
Use paths printed by Nix, without blank lines, result links or subpaths.
Each path must be an existing regular file or directory directly under
`/nix/store`. Keep outputs alive until upload completes.

Exit zero means every entry was queued, pending or in the upload ledger.
The uploader handles references and upstream caches as usual. Invalid
batches fail before queueing. A full or unavailable queue, an existing
failed record or a missing acknowledgement gives a nonzero exit. Earlier
entries may have succeeded. Retry the same batch after resolving the
problem. In explicit mode the overflow marker remains visible and no
rescan recovers rejected paths. A failed record of a path that was uploaded
before lasts `uploader.uploadedTtl` seconds or up to a quarter longer; after
that, pushing the path asks the server again. While the queue is half full such
paths are not queued and push reports `queue full, try again later`.

## Local access and limits

Only root and members of `stockhouse-push` can use the systemd socket
`/run/stockhouse-push.sock` (0660). Grant membership only to accounts
trusted to select **any** local output for upload and use queue capacity.
One member can deny service to others by holding all eight receiver slots
open and reconnecting as each 30-second connection limit expires. The
backlog holds 16 waiting connections. systemd's `MaxConnectionsPerSource`
does not apply to Unix sockets.

The receiver logs one journal line per batch with the peer UID, the number
of entries read through the first error and the outcome, without store paths.
The receiver runs as the queue owner without uploader credentials. It
reads a bounded stream, rejects paths over 256 bytes, validates entries
without following symlinks and serializes push batches under a private
lock. No caller-writable spool or queue permissions are required. Normal
queue capacity and ledger checks apply. Garbage collection can still remove
a path after validation.
