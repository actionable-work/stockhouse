# Test-only automatic refresh after rejection

[Normative behavior](../../.bloomery/specs/CLIENT/CREDS/design/oauth.md#test-only-invalidation-bypass)
and [EARS requirements](../../.bloomery/specs/CLIENT/CREDS/requirements/REFRESH.toml)
cover the client only. The goal is to remove three roughly 65 s waits
from tests that exercise a real 401 and automatic recovery.

## Where time matters

In `packages/rust/libs/auth/src/credential.rs`, a consumer calls
`ServerCredential::invalidate` after a 401. For a matching, refreshable
token, `INVALIDATE_GUARD_SECS` protects two timestamps independently.

- The store supplies `obtained_at`, shared across processes.
- This source remembers `forced_at` after a successful forced refresh in
  `settle`. Restarting a process clears only this second limit.

Until both ages reach 60 s the client checks for replacement under the
store lock and otherwise declines the retry. This prevents repeated
rotation when the server denies even a newly issued token. There is no
65 s timer. The harness waits past the boundary before provoking rejection.

The store persists timestamps and coordinates writers. It schedules no
refresh. On demand, `fresh` uses `SKEW_SECS` to refresh **early** when
at most 60 s remain. `refresh_locked` observes a separate 10 s transient
failure backoff. Neither limit should move. A held request, a transient
failure or a grant change without a 401 may still require separate
synchronization. A held identity answering 503 does not benefit from this override.
`resend.rs` waits 2 s then 4 s, or uses `Retry-After` capped at 30 s,
before the ingest job's backoff.

## Choice

| Option | Assessment |
| --- | --- |
| Inject time | Keep `Clock` and `ManualClock` for deterministic Rust tests. The factory and CLI use `SystemClock`. Exposing a clock offset across processes also changes expiry, backoff and timestamps written on refresh. |
| Explicit `stockhouse refresh --config` | Already skips the limits via `force_refresh`. Useful when only grant state matters. It misses the consumer's automatic 401 path. |
| Environment or CLI switch | Inherited environment can affect unrelated configurations. A flag needs plumbing through each consumer and service. Either still needs origin checks. |
| Test-only build | Strong separation, but requires a second artifact for end-to-end runs. |
| Guarded sign-in TOML boolean | Recommended. One existing parser covers every server source. A fixed bypass avoids timing races and a new range of tunable intervals. |

## Harness procedure after implementation

1. Use an isolated store and test hosts for both the server and private
   tier. For example use loopback IPs or HTTPS on `example.test` and
   `cache.example.test` with test routing and trust already configured.
   The host check covers configured origins only. Do not forward these
   endpoints to production.
2. Set `services.stockhouse.auth.testOnlyBypassInvalidationGuard = true;`
   on NixOS. For a standalone setup, before the first table in the version 1 sign-in file add exactly
   `test_only_bypass_invalidation_guard = true`. Point the consumer's
   `credential.server` at this file and restart the consumer. Check stderr
   for one line per constructed credential.

   ```text
   WARN stockhouse-auth: test-only automatic invalidation guard bypass active
   ```

3. Sign in with more than 60 s of access lifetime remaining. Warm the
   private tier, arrange rejection and immediately request an uncached
   object. Observe request counts and outcomes without recording tokens.
   For a valid grant expect one refresh and one retry. For `invalid_grant`
   expect sign-out and no authenticated retry. Synchronize on observable
   events with bounded timeouts. Repeat for each applicable wait.
4. Disable the option or remove the key and restart to restore defaults. Keep a control run
   without the key to verify that rejection of a young token still
   suppresses refresh.

## Implementation and verification

1. Parse a strict boolean defaulting to false. After normal validation,
   check both hosts once without DNS (CLIENT-CREDS-REFRESH-018/019).
   Accept loopback IPs, `test`, `invalid` and their subdomains, ignoring
   case and one trailing dot. Reject empty labels, `localhost`, suffix
   lookalikes, private addresses and deliberately even IPv4-mapped IPv6
   loopback. Keep HTTP loopback-only and preserve endpoint errors.
2. Warn once in the shared credential constructor only for an enabled
   configuration (020/021). Check the factory error and exact CLI
   diagnostic and exit 2 for all sign-in commands (022/023).
3. Gate only the two age checks. Exercise 59 and 60 s with omitted and
   false settings (017), then two same-second rejections with the setting
   enabled (024–026). Check replacement, missing refresh token, expiry
   skew, transient backoff and proxy 401 recovery and retry limits.
4. Render the module boolean and check generated TOML for both values
   (CLIENT-INTEGRATION-MODULE-030). Keep the VM expiry stories unchanged.
5. Format, run Bloomery validation, review summaries and implementation,
   and update the sign-in record. No protocol or store changes.
