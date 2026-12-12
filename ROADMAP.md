# Upstream tracking and open work
Last updated: 2026-12-12

## Reviewed references

| Project | Stable | Previously reviewed main |
|---|---|---|
| Go agent | 1.6.20, efe34d5dcb1ce831cffb2b534b9385d1768fbb1f | 0be05ea368fe9d64c1fdb221fefc5ca5bd7bf3b8 |
| Komari server | 1.6.2, ae1ae2a2e2df78dfdc262639f6d20734fd9dacbb | d47a0516fc73c0e30355ab7ac2836363cd2a2a38 |

The server's `protocol/v2` and its dispatcher/handlers define the active wire contract. A standalone protocol repository or an unused DTO does not establish an implemented feature.

## December main-branch review

The stable tags above are unchanged. The following is a targeted review of
[Go main through 495f1fb9](https://github.com/komari-monitor/komari-agent/compare/0be05ea368fe9d64c1fdb221fefc5ca5bd7bf3b8...495f1fb946eb6aa24a70c1905480e7abf126f769)
and [server main through 29d7b9e0](https://github.com/komari-monitor/komari/compare/d47a0516fc73c0e30355ab7ac2836363cd2a2a38...29d7b9e0cc2468d9b8be7695a9b2a89d01f47ed5),
not a release or a claim of full parity.

- The Rust sampler now follows [Go's counter rebound semantics](https://github.com/komari-monitor/komari-agent/commit/7c6684ddf53b882163dcb7d346325d52e0496ece).
  One fixed-size history drives rates and monthly totals. Active interfaces take
  precedence over absent ones; the server's traffic ledger is separate.
- Still open: macOS APFS container deduplication and racing dashboard TCP
  connections across IP families. Staggered DNS lookups do not race connections.

## Decisions through 0.7 / post-0.7 upstream reconciliation

- Follow v2 WS/HTTP reporting, events and acknowledgements; stop calling v1 routes removed by current servers.
- Follow the Go default 3-second report interval while preserving explicit configuration.
- Align Linux root/deduplicated filesystem accounting and AMD sysfs collection; correct CPU, Linux `HOST_PROC` uptime, and Windows/macOS NIC & disk ABI layouts.
- Preserve default-deny independent exec/WebSSH gates and redacted configuration snapshots. File control follows the WebSSH gate; version switching additionally follows the self-update/auto-update gate.
- Follow Komari 1.6 stable file metadata and streaming-transfer contracts with bounded workers, serialized per-session chunk merge/commit, enumeration-time 1 MiB cap, and same-filesystem atomic commit; bind persisted auto-discovery credentials to the normalized server endpoint and read with a strict size cap.
- Align Komari 1.6.2 / Go agent 1.6.20 + Snapshot terminal control protocol: handle `ready`/`resize`/`input`/`heartbeat`/`abort`/`terminate`/`close`, ignore unknown control types without leaking JSON into PTY, keep the same PTY across transient WS drops with a fixed 5-minute retention deadline, enforce 30-second WS Ping + 75-second transport liveness without bypassing the 30-minute user-idle limit, and stop retrying on structured 401/403/404/410 rejections.
- Preserve fractional GPU temperature precision (Komari server #710 / Go agent #139) while encoding integral readings as JSON integers so older integer-only servers continue to accept whole-number temperatures; upgrade server to 1.6.2+ before relying on decimal GPU temperatures.
- Server-side traffic ledger (`563e30dbe5`/`30d16c78b9`), admin terminal recovery RPCs, plugin WS, and WS online presence management live on the server and require no new agent RPC; per-interface saturating netstatic deltas prevent interface removal/reset from generating wraparound spikes.
- Upstream Go issue #133 is a Go-only gopsutil macOS CPU-frequency crash; this agent uses the macOS sysctl path directly and has no shared dependency.
- Keep synchronous collection and existing rustls/ring dependencies; apply bounded resources and targeted tests instead of an async/framework rewrite.
- Review community contributions individually and retain credit when an integrated fix supersedes a PR.

startupConfig and switchVersion are released server features in 1.6.0, not merely main-branch experiments. Supporting those event shapes does not authorize changing server notification configuration or enabling remote control.

## Remaining scope

[Btrfs quota support](https://github.com/komari-monitor/komari-agent/pull/130)
merged into Go main, not the Rust agent. The Go `--disk-total` override also
scans files to measure usage; changing only the denominator would be misleading.
Go's `--zfs-pools` reads pool stats, unlike our Linux mount deduplication.
Neither option is implemented here. Network-test/iperf/trace DTOs still do not
establish a live server contract.

Native FreeBSD execution, optional GPU hardware combinations and native terminal behavior require platform-specific testing beyond a successful release build. A lower fixed MSRV and universal RSS guarantee are not established.

Further upstream changes should be reviewed against this baseline, implemented with focused regression tests, then validated with actual supported server versions before release. Finished work is recorded in [CHANGELOG](CHANGELOG.md), not repeated as a permanent task backlog here.
