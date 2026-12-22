# Performance

## Reproduce the chart

Use PowerShell 7.3+ and Node.js 20+ from the repository root. Build and install both binaries from this checkout. Start Docker Desktop, Ubuntu Docker and the Hatch daemon. Make the same amd64 image available in all three stores.

~~~powershell
docker --context desktop-linux pull nginx:1.31.10-alpine-otel
wsl -d Ubuntu --exec /usr/bin/docker pull nginx:1.31.10-alpine-otel
.\target\release\hatch.exe pull nginx:1.31.10-alpine-otel
.\scripts\benchmark.ps1 -CompareDesktop -Rounds 21 -PublishResults
node scripts/chart.mjs --check
~~~

The script checks the repository digest and architecture, rotates the order every round and discards one warm-up per backend. It uses a read-only root, no network and a sleep command. Hatch queries running IDs through the daemon. Docker clients use `ps -q --no-trunc`. Existing background workloads and inventory sizes can differ.

Commit [the samples](benchmarks.json) and [the SVG](images/benchmarks.svg) together. CI checks that the image matches the samples. Measurements run on the Windows test machine, never on a shared CI runner.

## Native start path

The Windows CLI routes a single full container ID through the resident worker for both `hatch native start ID` and `hatch native container start ID`. For a single unambiguous name up to 78 ASCII characters, the worker resolves the Hatch name reservation and verifies the container label before starting the task. Hex-only names, multiple IDs and commands with flags retain the CLI path. The worker can decline an unsupported request before mutation. If the pipe cannot be opened, the CLI can still launch WSL. After sending a request it never retries a start. Check `hatch native ps -a` after an ambiguous failure. Restart the daemon after upgrading both binaries.

On the same Windows machine the median native start dropped from [303.77 ms](https://github.com/mvriu5/hatch/blob/868e900/docs/benchmarks.json) to 211.41 ms in the first nine-round comparison after this change. Both runs include CLI launch. The next revision calls containerd's task service directly for supported detached starts. It reads the stored overlayfs mounts, keeps OCI hooks and updates the explicitly-stopped label. Its Rust logger handles the default JSON file format. TTYs, restart policies, health checks, custom log configurations and shared namespace paths retain the nerdctl implementation. Use the pinned nerdctl build. A different state directory disables the optimization. For very long lines the logger emits bounded chunks around 64 KiB.

### Isolated containers

For new `hatch native create --network none` containers on the tested WSL host, Hatch selects the pinned crun 1.32 binary with cgroupfs. The standard containerd runc-v2 shim launches crun. Hatch keeps the stored OCI security settings. With AppArmor enabled or an explicit runtime override, the original runtime selection remains in effect. The installer leaves the system runtime and Docker configuration untouched.

Hatch replaces the two recognized nerdctl hooks only for eligible isolated containers. The Rust hooks manage name ownership and lifecycle timestamps. A change to network configuration routes hook work back to nerdctl. Existing containers keep their original spec. Compose services, networked containers and automatic restarts are outside this benchmark.

Hatch reuses the worker's gRPC connection and skips redundant restart-label writes. For a running isolated task without a restart policy, a full-ID `hatch native kill ID` sends SIGKILL through that same connection. This test measures the return of each CLI command. Other engines may complete their cleanup asynchronously. The compatibility row uses the Ubuntu Docker CLI to terminate the test container.

A single explicit `kill` or `stop` writes exit metadata to the private container directory before releasing the task and its shim. This moves work into shutdown and frees the shim's memory while the container is stopped. Start creates a fresh task. No process is paused or prestarted. `HATCH_TRACE=1` on the Linux session prints each startup phase on stderr.

Hatch restores saved exits in the inventory, default `ps` and `inspect`, common JSON output, single-line state fields across multiple inspect targets and single-target wait. The `status=created` and `status=exited` filters account for reaped tasks, including quiet output. Tools reading containerd directly, complex Go template expressions and filters combined with result limits can still reflect the underlying created state. Use `--runtime io.containerd.runc.v2` at creation if you rely on raw task state.

### Latest full-ID comparison

The chart uses the completed 21-round run after the task lookup and transport changes. The native median was 81.28 ms, above the 75 ms target. The 95th percentile was 89.16 ms. All four backends were slower than in the prior comparison. The separate name-based optimization below was added afterward. A repeat comparison could not start Docker Desktop, so the chart retains the complete run.

### Service requests

In a separate name-based test, the old WSL path took 197.98 ms and the new path took 111.55 ms (medians of nine starts after one warm-up). Each run verified the expected running ID. The two series ran at different times with background workloads, including image imports. These samples are separate from the chart, which measures full-ID starts.

The worker uses containerd Tasks/Get for individual starts, kills and cleanup. Only an explicit gRPC NOT_FOUND means that no previous task exists. Reading a named pipe command is bounded to 96 bytes plus the newline, and each reply is serialized with its length in one buffer.

Run `pwsh -File scripts/measure-pipe.ps1` to measure service calls independently of Windows CLI startup. A local 51-call comparison before and after buffering produced these medians.

| Pipe request | Before | After |
| --- | ---: | ---: |
| Cached native inventory | 0.80 ms | 0.44 ms |
| Native tasks | 1.25 ms | 0.71 ms |
| Cached compatibility inventory | 1.05 ms | 0.51 ms |
| Compatibility running IDs | 1.15 ms | 0.73 ms |

Inventory size and background activity varied between measurements. These timings exclude client rendering.

### Earlier isolated start results

The [previous 21-round run](https://github.com/mvriu5/hatch/blob/a0bf3e6/docs/benchmarks.json) measured 175.90 ms for a native start. The first isolated build measured 77.83 ms. After connection reuse and direct termination, the [median was 73.00 ms](https://github.com/mvriu5/hatch/blob/11ab8db/docs/benchmarks.json), with 13 of 21 samples below 75 ms and a nearest-rank p95 of 81.43 ms. The measured interval excludes container creation, image pulls and application readiness.

The Windows Hatch process used 7.3 MiB. Linux service RSS rose from 75.8 to 81.5 MiB in that earlier comparison. The worker accounted for about 2.4 MiB in that run. Most of the Linux total belongs to the shared containerd service. A separate single-container check found 11,408 KiB of shim RSS 400 ms after a plain nerdctl kill. After a native kill the shim had exited by the same checkpoint. This is process RSS, not a guaranteed amount of free system RAM.

### Earlier run-to-run variation

On 2026-12-21 the [first nine rounds](initial-starts.json) gave median Windows CLI starts of 247.72 ms for Hatch native and 233.43 ms for Docker Desktop. A longer run with the same build and 21 rounds gave 175.90 ms and 188.69 ms respectively. The ranges overlap. The order can change with host load.

## Service memory

After all benchmark containers are removed, [measure-memory.ps1](../scripts/measure-memory.ps1) takes five samples on the same machine. Each bar shows the median sum for one service group in MiB. Raw values are recorded in KiB. No engines are stopped between samples.

| Path | Linux RSS | Windows working set |
| --- | --- | --- |
| Hatch native | Ubuntu containerd and hatch-linux workers | hatch.exe |
| Hatch + Docker | Ubuntu containerd, dockerd and hatch-linux workers | hatch.exe |
| Docker Desktop | Desktop containerd and dockerd | Docker Desktop UI, com.docker.backend and com.docker.build |
| Docker in WSL 2 | Ubuntu containerd and dockerd | No persistent Windows CLI |

Each Ubuntu row includes the full shared containerd RSS. The rows overlap and cannot be added together. Shared pages can appear in several processes. Windows and Linux use different memory accounting. The chart excludes WSL infrastructure, VM memory, unrelated services, the Linux page cache outside these processes, and application containers. Desktop's Windows figure includes its UI. These are process footprints after a test, not system-wide savings or peak RAM. Inventory sizes and daemon history differ across engines.

## Earlier component measurements

Local preview results, not performance guarantees. The Linux tests used a running Ubuntu distribution. The timings do not include booting Windows or WSL.

| Operation | Observed time | Method |
| --- | ---: | --- |
| Start containerd and the Linux service | 111.5 ms | One systemd start through the first empty native inventory |
| Start only the Linux service | 12.34 ms | Median of 5 systemd starts through a task query |
| Start the Windows service | 193.17 ms | Median of 5 launches through a full compatibility inventory with 18 entries |
| List native tasks from Windows | 1.02 ms | Median of 51 named-pipe calls without launching a CLI |
| Start a stopped native container | 167.46 ms | Median of 9 starts in Ubuntu using nerdctl |
| Resume a paused local web server | 6.32 ms | Median of 9 loopback HTTP requests measured through the full response |

The Windows service startup target is 50 ms. The 75 ms container start target applies to the median Windows CLI latency in the chart. The warm resume measurement is a separate operation. The observed Windows process working set was about 7.6 MiB plus about 2.6 MiB resident for the Linux worker. These values exclude WSL, containerd, BuildKit, the applications and their containers.

Run [measure-pipe.ps1](../scripts/measure-pipe.ps1) with the Windows daemon active. Run [measure-native.sh](../scripts/measure-native.sh) with the Linux socket server active and [measure-wake.sh](../scripts/measure-wake.sh) with the test image preloaded. The native smoke test uses a temporary Compose project and local test volumes.

## Gateway

Measured on 2026-12-22 on the development PC with [measure-gateway.py](../scripts/measure-gateway.py). Start, resume, first response and released memory are separate results. Latency rows show the median of 5 rounds from inside Ubuntu.

| Operation | Median | Range |
| --- | ---: | ---: |
| Start a stopped web container with the Linux CLI, bridge network | 730 ms | 692 to 1056 ms |
| Resume a paused service until its port answers | 44 ms | 43 to 53 ms |
| First HTTP response from a paused service | 46 ms | 44 to 55 ms |
| Start a stopped service until its port answers | 743 ms | 672 to 1145 ms |
| First HTTP response from a stopped service | 744 ms | 674 to 1146 ms |
| HTTP response from a running service, new connection | 0.76 ms | 0.60 to 0.97 ms |

These services have no dependencies. In the integration test, waking a chain of three stopped services for 50 concurrent requests took about 2.1 seconds on a quiet system and 18 seconds under heavy unrelated load.

| Mode | Container memory before | After | Remaining shim |
| --- | ---: | ---: | ---: |
| Pause | 64.9 MiB | 64.9 MiB | 11.8 MiB |
| Stop | 64.9 MiB | 0 MiB | 12.1 MiB |

The test container holds 64 MiB of anonymous memory. The memory is released inside WSL. Windows gets it back only when WSL returns it, which depends on `autoMemoryReclaim`. The script also prints the change in `MemAvailable`, but unrelated processes dominate that number.

Insights ran with one sample per second, ten times the default rate. The table shows CPU milliseconds per second in the gateway process over 6 seconds. 10 ms per second equal 1% of one core.

| Containers | Without insights | With insights | Gateway RSS |
| ---: | ---: | ---: | ---: |
| 1 | 0.87 | 2.34 | 4.4 MiB |
| 10 | 1.71 | 1.92 | 4.4 MiB |
| 25 | 0.08 | 3.81 | 4.3 MiB |

Even the highest value is below 0.4% of one core. The default interval should cost about a tenth of the difference. Each sample also makes containerd query its tasks. That share could not be isolated: containerd used 51 to 226 ms per second without a gateway because of unrelated work on the same PC.

### Before and after

[compare-builds.ps1](../scripts/compare-builds.ps1) alternates both builds in one run, so they see the same load. It measured commit `05d05aa` and this change with 25 samples each through the Windows CLI and daemon. The baseline was compiled with a private pipe name and worker path.

| Operation | Before, median (P95) | After, median (P95) |
| --- | ---: | ---: |
| Start an isolated container | 64.3 ms (71.6) | 67.1 ms (79.8) |
| Query tasks | 23.4 ms (29.3) | 24.5 ms (33.7) |
| Kill | 46.3 ms (68.5) | 46.8 ms (70.1) |

The medians differ by 0.5 to 2.8 ms, which is within the spread of each build. The Linux worker grew from 2.4 to 6.7 MB, mostly because of TLS. The charts above were not measured again.

## Development

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
~~~

The [Docker smoke test](../scripts/smoke.ps1) requires Windows Docker CLI and Compose. The [native smoke test](../scripts/native-smoke.sh) runs in Ubuntu.
