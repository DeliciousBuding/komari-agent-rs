# Testing
Last updated: 2026-12-12

CI is the primary validation path. Local development uses `cargo check --locked` and focused regressions; full release validation runs on the workflow matrix.

```sh
cargo fmt --check
cargo check --locked --all-features
cargo test --locked --all-features
cargo clippy --locked --all-features -- -D warnings
```

PR CI checks individual features, runs tests on Linux, Windows and both macOS architectures, and measures Linux test coverage. It builds all eight release variants and checks each binary against the strict 2 MiB limit. Linux arm64 musl and FreeBSD x86_64 are cross-built. Windows also runs `tests/installers.ps1` offline under PowerShell 7 and 5.1 with mocked download and task operations. RustSec scans run weekly and on changes to `Cargo.lock` or the audit workflow.

## Regression coverage

| Area | Cases |
|---|---|
| Protocol | v2 report envelope, nested event parameters, RPC errors, WS/HTTP fallback, HTTP-only, long intervals and permission gates |
| JSON/config | UTF-8, escapes/surrogates, malformed fields, duplicate keys, bounded input/nesting, precise GPU float encoding, deterministic fuzzing and redacted diagnostics |
| Processes | Timeout, inherited pipes, large stdin/both output streams, output cap, exit code, Unicode, spawn errors and descendant cleanup |
| NIC selection | Go prefix/include/exclude priority, whole-name globs, Unicode/classes; Windows aliases, inactive counters, NDIS/LUID de-duplication, `MIB_IF_ROW2` and `IP_ADAPTER_ADDRESSES` SDK offsets, counter-reset saturation |
| NIC counters | Synthetic drops and rebounds, independent TX/RX deltas, resets after 30 active samples, missing adapters (24h in spare slots), clock skew and Windows LUID reordering |
| Linux CPU | ARM IDs/heterogeneous names, topology, guest accounting, checked jiffy/meminfo overflow, `HOST_PROC` uptime, streaming `/proc/net/*` counts and successful-read caching |
| Linux disk/GPU | Synthetic mount tables, decoded paths passed to `statfs` on temporary directories, mount filters and device deduplication, synthetic sysfs trees and decimal NVIDIA temperatures |
| Updates | API formatting, exact assets/checksums, HTTPS redirects, authentication stripping, framing/caps and rollback |
| Authenticated control | Endpoint-bound auto-discovery persistence, capability gates, stable version selectors, file metadata, enumeration budget, serialized upload merge/commit, terminal control frames/heartbeat/fixed retention/idle limits, and structured permanent-reject status handling |
| DNS | Connected UDP peer binding, random txid, QR/OPCODE/question/owner/CNAME validation, compression pointer loop rejection and deterministic fuzzing |
| Persistence | Atomic replacement, failed replacement/locked Windows target, strict month/u64, Unix symlink referent safety |
| WS reads | Partial header/length/payload across real socket timeouts, compressed continuations/control interleaving, message caps, reset/EOF/truncation classification |
| TLS | Normal chain, wrong name, expiry, unknown issuer and all eight distrusted public keys |

The subprocess test executable contains an ignored child-process fixture invoked by the parent tests. Its ignored marker is intentional, not a skipped behavior assertion.

## CPU collector microbenchmark

Run `cargo test --release --locked --all-features cpu_hot_path_benchmark -- --ignored --nocapture`
on the same host and compiler for both revisions. The test warms the native collector
and reports median/P90 of 11 batches, plus per-sample scratch bytes. Use identical
release profile overrides if comparing revisions. This is collector timing, not
full-agent CPU or dashboard latency.

## NIC replay and monthly totals

```sh
cargo test --locked --all-features reported_network_replay -- --nocapture
cargo test --release --locked --all-features network_replay_benchmark -- --ignored --nocapture
```

The same synthetic byte counters enter the Windows MIB table reader or Linux
`/proc/net/dev` parser. The replay checks all four integer `network` fields
and reloads a private temporary ledger at every tick. It includes a transient
reset, a missing adapter returning with its old counters, and UTC rollover.
Raw totals (monthly accounting disabled) still reflect the current adapters.

The benchmark measures collector parsing, accounting and JSON encoding for
1, 4 and 16 synthetic interfaces, with and without monthly accounting. It
does not time native I/O, ledger writes or the whole agent. Keep the compiler,
profile overrides and host fixed and alternate revisions when comparing.

## TLS fixtures

[Fixture sources and generation](../tests/fixtures/tls/README.md) describe public SPKI provenance and synthetic certificates. Tests use a fixed validation time, contain no private keys and assert the exact distrust error. An independent old-library control demonstrates the regression; generic self-signed rejection does not establish explicit public-key distrust.

These tests verify certificate validation. Runtime deployment must also restart the process and validate a normal TLS connection because roots are loaded at startup.

## Integration acceptance

Use isolated fresh Komari servers with synthetic admin/node credentials and local temporary data. Test each claimed server version and transport independently:

1. Register a node and verify basicInfo plus fresh ingested metrics, not merely HTTP 200.
2. Check ping results, nested parameters, event acknowledgement and permitted/denied control behavior.
3. Test WebSocket compression both ways and recovery after a server restart. For 1.5.1 use the normal 3-second cadence for sustained WS, and verify long intervals fall back to HTTP; its 11-second deadline is not Ping-aware. For 1.6.0 use a 120-second report interval and observe actual Ping/Pong maintaining WS beyond its 75-second idle deadline without a new report.
4. Verify startup-config responses redact synthetic credentials. With default gates, file and version-switch capabilities are absent and requests are rejected without changing the filesystem or binary.
5. On Komari 1.6 only, run file list/stat/create/move/copy/search/chmod, streamed upload/download/range and cancel/commit against a synthetic run directory; then open both remote-control and auto-update gates and verify an already-active exact version is accepted without replacing the binary.
6. Stop only the processes/resources created by that run and keep a report naming exact server/agent digests.

Do not run production replacement recipes as tests or post raw config/tokens in CI logs. Compile success and unit tests alone are not a claim of complete Go-agent feature parity, native hardware coverage or deployment success.
