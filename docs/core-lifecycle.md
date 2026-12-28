# Core lifecycle in WSL 2

## What the two benchmarks measure

The [round 5 CSV](desktop-round5.csv) contains 30 Hatch trials per lifecycle
operation through a Windows named pipe. With the engines warm, the medians in
milliseconds were 4.96665 for create, 11.71165 for start, 16.5791 for their
per-trial sum, 1.71985 for inspect and 28.8127 for kill. See the
[round 5 setup](desktop-round5.md) for image and warmup details.

The following separate experiment measures the Linux API via a fresh Unix
socket per request in Ubuntu WSL 2 (x86-64, kernel 6.18.58.1, crun 1.32).
It excludes Windows transport. Both release workers were built with the
locked native manifest, starting from `9c6bd66`. Each run used a new isolated
catalog and the same locally installed BusyBox 1.37. The script creates,
starts, inspects and kills each named sleep container with networking disabled.
It retains stopped containers until the end of the run, so catalog size grows
from zero to 100 or 1,000. These counts describe total containers, with
one running at a time during latency sampling. No samples are discarded.
Create plus start is timed per trial. Percentiles use nearest rank.

## Results on 2026-12-28

Each timing cell is median / p95 in milliseconds. The first and last
columns of measurements use the same unmodified release binary. The control
after the change illustrates host variability. These are whole runs, not
paired requests or controlled measurements of individual code changes.

| Containers | Operation | Original before | Updated | Original afterwards | Median goal |
|---:|---|---:|---:|---:|---:|
| 100 | Create | 4.4282 / 6.3678 | 4.2402 / 5.7390 | 4.8856 / 5.8846 | 3 |
| 100 | Start | 8.2871 / 10.8709 | 8.7343 / 11.2573 | 9.7019 / 11.8160 | 8 |
| 100 | Create + start | 12.7554 / 16.0474 | 12.9802 / 16.1508 | 14.3939 / 17.2666 | 12 |
| 100 | Inspect | 0.9522 / 1.4092 | 0.7866 / 1.0438 | 1.0749 / 1.4430 | 1 |
| 100 | Kill | 25.8401 / 34.2805 | 23.0870 / 29.2805 | 22.3520 / 28.0546 | 15 |
| 1000 | Create | 14.1111 / 27.5062 | 8.6215 / 13.4096 | 14.3937 / 25.8975 | 3 |
| 1000 | Start | 8.6620 / 12.7270 | 9.4668 / 12.1967 | 9.3178 / 10.9468 | 8 |
| 1000 | Create + start | 23.1778 / 39.0291 | 18.3321 / 24.6002 | 23.7058 / 35.9780 | 12 |
| 1000 | Inspect | 0.9931 / 1.4157 | 0.8423 / 1.2101 | 1.0242 / 1.3474 | 1 |
| 1000 | Kill | 24.1607 / 35.4185 | 24.3576 / 29.9357 | 23.2626 / 29.7673 | 15 |

Inspect met its median goal at both sizes. Create and combined latency
improved most in the larger catalog. Checking a new name still requires
reading each metadata file, but skips materializing unrelated JSON fields.
Start and kill medians at 1,000 exceeded both controls. At 100, combined
latency was slightly above the first control. The runs do not establish a
speedup for start or kill. They include runtime setup and confirmed shutdown.

After latency sampling the script starts 24 containers and opens one wait
request per container, below the API limit of 32 connections. After one
second it samples user and system ticks for the API process including its
threads over ten seconds. These percentages refer to one logical CPU and
exclude the client, separate monitor processes, crun and WSL host overhead.
The benchmark then kills each workload and checks exit status 137.

| Catalog | Original before | Updated | Original afterwards |
|---:|---:|---:|---:|
| 100 | 7.799% | 0.200% | 8.100% |
| 1000 | 8.499% | 0.100% | 8.800% |

An earlier exploratory run of the original binary varied more, particularly
at 100 containers (17.8751 ms median start and 33.2681 ms kill). The table
uses the two repeat controls surrounding the final implementation to avoid
exaggerating gains from that slower run. These figures do not predict
Windows named-pipe latency or 1,000 simultaneously running workloads.

## Integration run

The final worker also passed the API and policy checks after incorporating
upstream changes through `5268480`. That revision includes a different
release profile and other optimizations. This additional run cannot isolate
the lifecycle patch. Timings are median / p95 in milliseconds.

| Containers | Create | Start | Create + start | Inspect | Kill | Idle API CPU |
|---:|---:|---:|---:|---:|---:|---:|
| 100 | 4.3967 / 5.3795 | 9.4346 / 11.4047 | 13.8129 / 16.1802 | 0.8232 / 1.0783 | 24.4633 / 29.8744 | 0.200% |
| 1000 | 8.8041 / 12.6234 | 8.8399 / 12.4298 | 17.9990 / 23.8620 | 0.7935 / 1.1747 | 23.8909 / 29.7718 | 0.200% |

## Reproduce

Run each command from the repository root in PowerShell. The Ubuntu Core
installation needs the pinned runtime and the local image. The test wrapper
uses a private mount namespace and deletes its own temporary catalog.

```powershell
cargo build --locked --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl --release
wsl.exe -d Ubuntu -u root --exec bash scripts/core-isolated.sh busybox:1.37 -- python3 scripts/core-lifecycle-bench.py 100
wsl.exe -d Ubuntu -u root --exec bash scripts/core-isolated.sh busybox:1.37 -- python3 scripts/core-lifecycle-bench.py 1000
```

For comparison, insert `env HATCH_BIN=native/target/baseline` before
`python3` to select an earlier release binary saved at that path. The
benchmark copies each binary into the private Linux runtime mount before
launch. Run the same script with both versions.

## Monitoring and diagnostics

Set `HATCH_TRACE_LIFECYCLE=1` on the API worker to log the operation, HTTP
status and handler duration in microseconds on stderr. This timer excludes
request body transfer, worker scheduling and response transfer.
`HATCH_TRACE_START=1` also splits start into preparation, spawn, monitor
and crun, and state commit. Both were off during measurements.

Each waiter subscribes before taking its snapshot. Notifications prompt a
fresh read of the state, exit journal or log. Timeouts reconcile dropped
events and enforce deadlines. If inotify setup fails the code retries with
bounded sleeps. A queue has a single reader. On drop, Hatch removes its watch
and drains any remaining events before returning it to a process-local pool
of up to 16 inactive queues. On this WSL host, closing a fresh inotify
instance watching /tmp took a median 15.95 ms across 100 calls to close.

Only unreaped children owned by the worker are passed to pidfd_open. Exit
readiness leads back to Child::try_wait or Child::wait, which supplies the
actual status. API starts reuse the server's Tokio reactor to reap monitors.
The synchronous CLI and systems without pidfds retain blocking child waits.
Health probes fall back to bounded checks. Container signals still go
through crun. Kill waits for the monitor to publish state for the same start
token. The API tests cover concurrent starts, early exits, simultaneous waiters, disconnected
clients, removal and killing a workload during a health probe.
