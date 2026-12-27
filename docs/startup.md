# Startup latency in the second Core release candidate

Local Ubuntu x64 on WSL 2. The two workers ran alternately on the same machine with the same pre-created BusyBox 1.37 containers, a private catalog, and the Docker socket masked. Both release binaries were copied to a Linux filesystem before measurement. The baseline is the first Core patch applied to 2af980f. Its original measurements were made at a different time. Use this paired comparison for the change between builds.

| Request | N per binary | Before (ms) | After (ms) | Median change | Before p95 | After p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| ps | 100 | 0.16266 | 0.16668 | 2.5% | 0.19338 | 0.29606 |
| inspect | 100 | 0.45700 | 0.46779 | 2.4% | 0.56289 | 0.59685 |
| images | 100 | 0.24301 | 0.24524 | 0.9% | 0.36868 | 0.35672 |
| volume | 100 | 0.22058 | 0.22064 | 0.0% | 0.29580 | 0.32755 |
| network | 100 | 0.21723 | 0.21881 | 0.7% | 0.34203 | 0.33807 |
| core-running | 100 | 0.18151 | 0.18123 | -0.2% | 0.30155 | 0.27511 |
| ps-new-process | 50 | 0.64631 | 0.65411 | 1.2% | 0.79201 | 0.82577 |
| start | 100 | 7.45720 | 6.48006 | -13.1% | 7.67873 | 7.40406 |
| start-name | 40 | 7.42091 | 6.43621 | -13.3% | 7.53504 | 6.83187 |
| start-http | 30 | 28.53894 | 6.61607 | -76.8% | 32.30836 | 7.50897 |
| http-ready | 30 | 55.55301 | 9.48856 | -82.9% | 59.42012 | 10.57227 |

[CSV including approximate paired bootstrap intervals](startup.csv). Lower is faster. The local IPC tests start at the request and end at the complete response. The two HTTP rows measure the same trials. The first measures the Core start reply for a container with a bridge and a loopback TCP mapping. The second measures time from the start request until a full HTTP response with the expected body. Each instance is checked and killed before reuse. Three start warm-ups and five query warm-ups per build are excluded. New-process ps includes spawning Linux userspace. Neither cold WSL startup, first-time device policy setup, creation, pulling nor a Windows CLI invocation is measured.

The p95 uses nearest rank. The 95% intervals resample the old/new pairs within a single run 1,000 times with a fixed seed. They do not include between-machine or different-day variability. The small ps and inspect regressions and the higher ps tail are included. The new inspect payload includes additional network fields.

## Implementation

* Wait for crun PID publication via inotify with a bounded fallback. Reuse validated name hints and launch log rotation after spawning crun.
* A networked monitor copies only the worker's private bpffs into its own mount namespace. It keeps current network endpoints and reuses the device policy compiled by crun. On unsupported hosts crun retains normal per-start compilation. Tests verify unchanged parent mounts, cgroup limits, seccomp and no-new-privileges.
* Retry refused TCP handshakes at 1, 2, 4, 8, 16 and then 25 ms up to the existing timeout. Payloads are never replayed.

## Reproduce

Run as root inside WSL from the checkout with the fixture image present. HATCH_TRACE_START is optional and writes microseconds to stderr. Leave it unset during timed runs.

~~~sh
bash scripts/compare-core.sh /absolute/path/to/previous/hatch-linux /absolute/path/to/current/hatch-linux
export HATCH_BIN="$PWD/native/target/x86_64-unknown-linux-musl/release/hatch-linux"
HATCH_TEST_BRIDGE=1 HATCH_TRACE_START=1 bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-session.sh
~~~

SHA-256 for the previous binary was E0B8DD8582E8992056697CD82D11F9B56443DC1105C54752BA1EF27B03CE9379. For this build it was 50D290121C02FCA2B1BA181D24459D66229C422E0EB2395D4EC6424687D8CE25.
