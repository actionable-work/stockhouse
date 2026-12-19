# Split proxy upstream timeouts

The substitution proxy used one `request_timeout_secs` (default 30) for both
the connect timeout and the per-read timeout. Deployments that want fast
failure on a dead tier set it low (about 2 s); that also kills slow NAR
streams whose first byte takes longer behind a tunnel, and Nix then disables
the cache for 60 s.

## Change

- `packages/rust/libs/proxy/src/config.rs`: new `connect_timeout_secs`
  (default 5, range 1..=60) and `read_timeout_secs` (default 30, range
  1..=300). `request_timeout_secs` stays as a deprecated alias that sets
  both; combining it with either split key is `ConfigError::TimeoutConflict`
  and an out-of-range value is `ConfigError::InvalidTimeout(field)`.
- `packages/rust/libs/proxy/src/upstream.rs`, `lookup.rs`: the reqwest client
  gets the two timeouts separately. Connect applies to connection
  establishment only; read applies per read of narinfo and NAR bodies.
- `nix/module.nix`: `services.stockhouse.proxy.connectTimeout` and
  `readTimeout` (`nullOr ints.between`), emitted only when set, so unset
  keeps the proxy defaults.

## Requirements and tests

| Requirement | Test |
| --- | --- |
| CLIENT-PROXY-CONFIG-013 (defaults) | `split_timeout_defaults` |
| CLIENT-PROXY-CONFIG-014 (alias) | `deprecated_alias_sets_both_timeouts` |
| CLIENT-PROXY-CONFIG-015 (conflict) | `alias_conflicts_with_split_timeouts` |
| CLIENT-PROXY-CONFIG-016 (range) | `out_of_range_timeouts_are_rejected` |
| CLIENT-PROXY-LOOKUP-017 (time out) | `slow_upstreams_time_out` |
| CLIENT-PROXY-LOOKUP-018 (slow first byte succeeds) | `slow_first_byte_within_read_timeout_succeeds` |
| CLIENT-PROXY-LOOKUP-019 (unreachable fails within connect) | `unreachable_upstream_fails_within_connect_timeout` |

The timing tests run under a paused tokio clock
(`#[tokio::test(start_paused = true)]`). reqwest's connect timeout
(hyper-util) and both read-timeout paths (request level and body level) use
tokio timers, so the fixture delays and the deadlines are virtual seconds:
the outcomes are deterministic with no real sleeps and no wall-clock race.
