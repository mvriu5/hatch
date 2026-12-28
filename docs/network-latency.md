# First HTTP response on Windows

The [Round 5 samples](desktop-round5.csv) measure from the start request on
an open API connection through HTTP 200 **and** the complete expected UUID
from Nginx. Across 15 Hatch samples the median was 38.09 ms and nearest-rank
p95 was 47.33 ms. The same starts were acknowledged in 19.21 ms median.
Creating the container and starting WSL are outside that timer.

## Local results, 2026-12-28

Windows, AMD Ryzen 7 5700X, Ubuntu WSL 2, Node.js 25.8.1. Both releases
used the locked dependencies and the same image as Round 5. Each series ran
four batches of 15 trials in baseline / changed / changed / baseline order.
The baseline was 9c6bd66. [Raw samples](network-latency.tsv) are in ms.
Series 1 ran before the remaining default-feature builds and integration
tests, series 2 after them. Other workloads were left running. CPU load
was not controlled. Medians use both middle values and p95 uses nearest rank.

| Metric | Baseline median | Changed median | Baseline p95 | Changed p95 |
| --- | ---: | ---: | ---: | ---: |
| Series 1 first HTTP, 30 per version | 39.85 | 29.02 | 54.89 | 41.38 |
| Series 2 first HTTP, 30 per version | 32.41 | 22.12 | 48.87 | 26.41 |
| First HTTP, all 60 per version | 37.67 | 26.54 | 54.60 | 33.83 |
| Start acknowledgement | 20.04 | 18.96 | 33.42 | 23.51 |
| Start acknowledgement to verified HTTP | 15.61 | 7.39 | 28.36 | 11.45 |
| Successful client TCP connect | 0.99 | 0.98 | 1.53 | 1.39 |
| Fresh connection to ready server | 2.16 | 1.98 | 3.28 | 3.05 |

43/60 baseline trials required multiple HTTP requests, versus 0/60 after.
8/60 baseline responses and 25/60 changed responses met 25 ms. Only
series 2 reached the median target. The gap after acknowledgement includes
Nginx initialization, guest handshakes, client retries and transport.
The series do not isolate the effect of individual code changes.
An additional baseline-only pilot (15 trials) measured 24.90 ms median.
Two separate fallback checks with `HATCH_DISABLE_PORT_RELAY=1` succeeded
in 1004.63 and 1031.52 ms, outside these comparisons.

Three additional API startup comparisons used one measured web trial per
invocation and alternating order. From pipe readiness to the first successful
`/version` the median was 90.57 ms before and 90.46 ms after. A fresh API
connection following the web trial took 4.07 ms before and 1.70 ms after.
The small sample does not establish a change in initial startup cost.

Ubuntu remained active. The cold-only guard declined the run. No cold
distribution or cold VM time was measured. Two independent six-launch
series of the WSL marker on running Ubuntu took 166.87, 246.84, 201.64,
186.06, 180.84, 171.52 ms and 213.31, 182.84, 183.62, 155.89, 157.45,
173.11 ms. The marker does not execute Hatch.

## Reproduce

Use Windows with Ubuntu WSL 2, the installed Core runtime tools, Node.js,
and the local Round 5 image `nginx:1.31.10-alpine-otel`. The client checks
the image ID. Leave the user-only `hatch-core-api` named pipe available.
Run from the checkout root. The worker uses a private mount namespace,
catalog and runtime paths. Each trial uses a new Windows loopback port and
a random response token. No Docker daemon, pulls or global cleanup are needed.

```powershell
cargo build --locked --release
cargo build --locked --release --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl
wsl.exe -d Ubuntu -u root --exec bash scripts/core-isolated.sh -- bash scripts/core-dial-stdio.sh
node scripts/desktop-benchmark.mjs 15 --network-only
node --test scripts/measure-wsl.test.mjs
node scripts/measure-wsl.mjs Ubuntu 5
```

For comparison, save the trusted baseline releases as `target/before.exe`
and `native/target/before-linux` before rebuilding. Add `--reference` to
the same network benchmark to select both. The script discards one warmup
per invocation. It preserves Round 5's 150 ms request timeout and 5 ms
delay after failed attempts. The first-response time includes those retries.
`connect_ms` measures client request creation to TCP connect for the winning
attempt. `warm_http_ms` measures a second verified response over a **new**
connection while the server is ready. Both include client overhead.
The benchmark prints separate API timings to stderr, including time to
open the pipe listener and the two `/version` calls.

For a cold distribution, run `node scripts/measure-wsl.mjs Ubuntu 5 --require-cold`
after a natural stop. It refuses to run against an active target. Each row
records the distribution state and count of active distributions just before
launch. The timer includes launching wsl.exe, running a marker command and
waiting for exit. Another running distribution can keep the WSL VM warm.
This measures WSL process startup independently of the Hatch relay.

## Diagnostics

Set `HATCH_TRACE_NETWORK=1` on Windows and pass it to the worker via
`WSLENV` for a diagnostic run. Leave tracing off for timings. Windows logs
the API child handoff (including spare use), time from listener task start
to first accept, and accept to first successful reply write. The worker
logs port snapshot and announcement queue time. The monitor records TCP
handshake duration, attempts and success on its redirected stderr. Times
are in microseconds on local monotonic clocks. A child handoff alone does
not establish API readiness. A TCP handshake alone does not establish HTTP
readiness. Use the checked response for the end-to-end result.

Only IPv4 loopback TCP publications can use the tunnel. Windows still
refuses to take over occupied listeners. WSL localhost forwarding can serve
requests when the tunnel is absent or loses a bind race. Check Windows
per-stream diagnostics to confirm tunnel use. Only refused guest handshakes
are retried, before any application bytes have been sent.
