# Performance

See [Rust release profiles and local PGO](compiler-profiles.md) for the Windows CLI and musl worker build comparison, isolated workloads and training commands.

## Reproduce the chart

The comparison covers Core and three Docker clients. Both the native CLI and SDK now use Core. See [443ea3f](https://github.com/mvriu5/hatch/tree/443ea3f) for the previous five-backend comparison.

Use PowerShell 7.3+ and Node.js 20+ from the repository root. Build and install both binaries from this checkout. Start Docker Desktop, Ubuntu Docker and the Hatch daemon. Make the same amd64 image available in all three stores.

~~~powershell
docker --context desktop-linux pull nginx:1.31.10-alpine-otel
wsl -d Ubuntu --exec /usr/bin/docker pull nginx:1.31.10-alpine-otel
wsl -d Ubuntu -u root --exec sh scripts/install-core.sh
.\target\release\hatch.exe core pull nginx:1.31.10-alpine-otel
.\scripts\benchmark.ps1 -LowLoad -CompareDesktop -Rounds 9 -MeasureLauncher -PublishResults
node scripts/chart.mjs --check
~~~

The script checks the repository digest and architecture, rotates the order every round and discards one warm-up per backend. It uses a read-only root, no network and a sleep command. Hatch queries running IDs through the daemon. Docker clients use `ps -q --no-trunc`. Existing background workloads and inventory sizes can differ.

Commit [the samples](benchmarks.json) and [the SVG](images/benchmarks.svg) together. CI checks that the image matches the samples. Measurements run on the Windows test machine, never on a shared CI runner.

## Core measurements

For a local check without the Docker or containerd backends, run `./scripts/benchmark.ps1 -CoreOnly -LowLoad -Rounds 9` with the benchmark image already in Core. It reports the median and nearest-rank p95 for a new Windows CLI process starting a stopped container. The target is a median below 35 ms. This mode leaves the comparison chart unchanged.

The chart compares nine measured starts per backend. With `-LowLoad`, the script waits for a five-second CPU average of at most 20% before setup, then a one-second average of at most 20% immediately before **each** timed CLI start. The script checks Windows system times. In gated runs the chart shows both the mean before the starts and utilization during the timed start, query and kill sequences. These active intervals include all system activity. Waits between runs are excluded. The SDK and RAM checks are separate. When recorded, the raw CPU background array follows the same order as the timing samples.

### Windows CLI results on 2026-12-22

All nine Core starts finished under 35 ms. The median was **26.62 ms**, with a range of 25.27–33.24 ms. Each measurement used a fresh Windows CLI process, a warm worker and a pre-created container. The Core catalog already held 29 stopped containers.

| Backend | Start | Running IDs | Kill |
| --- | ---: | ---: | ---: |
| Hatch Core | 26.62 ms | 17.61 ms | 37.82 ms |
| Hatch + Docker | 133.25 ms | 30.39 ms | 193.99 ms |
| Docker Desktop | 198.13 ms | 94.48 ms | 134.68 ms |
| Docker in WSL 2 | 235.80 ms | 153.00 ms | 196.76 ms |

System CPU averaged 10.10% at preflight, 10.34% before the 36 timed starts and 26.85% during the operations. The highest pre-start sample was 19.53%. The idle worker used 3.94 MiB RSS. The Windows service used 7.32 MiB of working set, above the 5 MiB goal.

The chart's persistent Node.js SDK client measured median starts of 8.70 ms by ID and 8.66 ms by name. A separate persistent PowerShell client measured 9.42 ms by ID and 9.82 ms by name. Both omit CLI launch and use nine samples per mode without per-call CPU gating.

The [preceding high-load comparison](https://github.com/mvriu5/hatch/blob/1392300/docs/benchmarks.json) recorded 110.85 ms for Core at 99.89% active CPU. The different system load prevents attributing the entire difference to code changes.

### Container creation and Compose

The chart starts existing containers. Creating them and waiting for health checks took far longer in practice. [measure-setup.py](../scripts/measure-setup.py) alternates two workers in one run on an idle Ubuntu, inside a private catalog. It compared 1c01e3a with the version that introduced overlay roots on 2026-12-23. The table shows medians of five rounds. The range is in parentheses.

| Operation | Before | After |
| --- | ---: | ---: |
| Create an nginx container (107 MiB image) | 191 ms (185–233) | 7.6 ms (6.6–32) |
| Disk space of that container | 106 MiB | 0.04 MiB |
| Compose `up` of four services with health checks and one dependent | 3089 ms (3061–3192) | 487 ms (486–582) |
| Warm start through a Linux session, 25 samples | 6.1 ms (5.7–9.5) | 7.4 ms (7.2–9.3) |

A start now mounts the overlay, which adds about 1.3 ms. The Compose health checks use a two-second interval. Much of that gain comes from the early probes and grows with the interval. The Windows chart predates this change and was not measured again.

The next version was compared with b17a800 on 2026-12-24 in the same way, again with five rounds. It sets up network interfaces directly in their target namespace, uses one lock per network and shares image layers. The services now handle TERM, so the Compose row differs from the table above.

| Operation | Before | After |
| --- | ---: | ---: |
| First start on an outbound network | 103 ms (97–122) | 42 ms (41–42) |
| Compose `up` of eight services | 595 ms (534–638) | 130 ms (129–136) |
| Compose `up` of four services with health checks and one dependent | 559 ms (506–591) | 212 ms (211–214) |
| Create an nginx container | 7.7 ms (7.5–7.9) | 7.3 ms (7.1–7.8) |
| Warm start through a Linux session, 25 samples | 7.5 ms (7.4–7.6) | 7.5 ms (7.4–7.6) |

Single pulls from Docker Hub depend on the connection. Pulling `python:3.13-slim` took 5.9 s after 6.9 s before, and 1.9 s after 3.5 s with cached downloads. Adding `python:3.12-slim` took 3.6 s after 5.1 s. Both images and BusyBox together use 177 MiB instead of 252 MiB.

Short Windows commands run in the daemon's worker instead of a new `wsl.exe`. `hatch core ps -a` took 16 ms (16–17) through the daemon and 100 ms (98–104) without it, over 15 calls with 29 containers in the catalog.

~~~bash
# Ubuntu root, in the scripts directory
bash core-isolated.sh busybox:1.37 nginx:1.31.10-alpine-otel -- python3 "$PWD/measure-setup.py" OLD_WORKER NEW_WORKER
~~~

### Device filter caching

The worker creates a private mount namespace for isolated Core starts. Inside it, crun can reuse its cgroup device program between starts while applying each container's own rules. The host mount table stays unchanged. Named networks retain their existing mount path. Hosts that cannot create the private mount continue with ordinary crun setup. Stopping the worker releases its namespace reference.

Run `sudo bash scripts/core-session.sh` in Ubuntu with `busybox:1.37` in Core. The script starts a fresh session, checks the first start and nine warm starts and verifies the memory limit, Seccomp, effective capabilities, no-new-privileges and the host mount table. The Linux-only probe measured 33.58 ms for the first start and 7.52 ms for the warm median. It excludes Windows launch and transport time. The first start of a worker is distinct from booting WSL.

### Earlier measurements

On the Core Compose build (cbe89e7), the 45 pre-start samples averaged 16.64% and peaked at 20%. Active CPU use averaged 40.96%. Other builds ran on the same computer during the session. Median CLI start times were 58.23 ms for Core, 71.18 ms for native, 150.61 ms for Hatch with Ubuntu Docker, 225.71 ms for Docker Desktop and 262.04 ms for Docker through WSL. Core's Linux worker used 5.02 MiB RSS and its Windows daemon used 8.24 MiB of working set.

The median Core start was 4.84 ms slower than the previous run. This test starts one isolated container and does not exercise the parallel Compose scheduler or outbound relay. Nine additional warm PowerShell starts per mode took 39.59 ms by ID and 38.73 ms by name at the median, without CPU gating. The CLI and Windows memory targets were still open in that run.

On the earlier bridge release (99ec2b5), the Core median was 53.39 ms from a new CLI process. Nine separate warm named-pipe calls using `Start-HatchContainer` took 34.08 ms by ID and 33.60 ms by name at the median. These additional checks used an existing PowerShell session after the chart run, without per-call CPU gating. Neither the 35 ms CLI goal nor the 5 MiB Windows working set goal was met in that run. That run preceded the fallback inventory formatting for hosts missing the containerd socket.

Run `pwsh -File scripts/measure-core.ps1 -Direct` for a private Core session via WSL. This skips the shared Windows daemon. PowerShell, the WSL relay and the Linux process still consume memory. The chart represents the default mixed daemon. A private session had a 9.1 MiB Windows working set for its WSL relay in one sample. A separate nine-round check of the private session during concurrent activity gave medians of 50.76 ms by ID and 76.83 ms by name without CPU gating. This mode is intended for standalone use. It does not establish an improvement over the shared daemon.

In the previous release (42fc084) the 45 pre-start CPU samples averaged 14.09% and peaked at 19.90%. Active CPU use was 34.46%. Core took 47.69 to 53.56 ms by ID with five of nine starts below 50 ms. The median was 49.99 ms. The samples include a 13.78 s WSL Docker start and a 1.21 s Docker Desktop start. This was a shared machine with other workloads. Comparing separate runs cannot isolate the effect of the code changes.

The previous release's separate name-based CLI run used the same Core creation flags, image, command and CPU gate, one warm-up, a fresh Windows process per start and running-ID verification before each kill. Its median was 48.91 ms. The nine samples in milliseconds were 47.7338, 52.6479, 48.0958, 52.2727, 48.5649, 47.3499, 48.9143, 49.0377 and 52.7991. The SDK row in the chart measures a different client.

The earlier 21-round run used concurrent background activity. A CPU utilization spot check reached 97%. Core took 148.96 ms by ID. A separate nine-start CLI check by name took 233.87 ms (median). Both exceed the CLI targets. A previous attempt that failed during an Ubuntu Docker kill was discarded.

In an [earlier complete 21-round run](core-first-run.csv) before the mixed inventory and monitor upgrade fixes, the Core median was 60.14 ms, native was 77.69 ms and Docker Desktop was 240.50 ms. System load varied substantially. The difference between runs cannot be attributed to the code changes alone. During separate checks the cached task median was 0.16 ms across 101 requests and the HTTP resume median was 4.037 ms across nine requests.

Core uses the same executable, image digest, isolation settings, process command and rotating test order. It reads running IDs from its own catalog. The native inventory can include both backends. The SDK series uses the containerd-backed native path. CLI measurements exclude image import and container creation. At that time Core copied the filesystem at creation.

Run `pwsh -File scripts/measure-core.ps1` separately for the PowerShell command in an existing shell. It measures through the validated pipe response and verifies the running ID after each sample. Use `bash scripts/core-smoke.sh` as Ubuntu root to verify execution with the containerd socket hidden inside a private mount namespace.

## Native start path

The following sections describe the retired containerd path and earlier experiments. They are historical results. For current runtime setup see [Hatch Core](core.md).

The Windows CLI routes a single full container ID through the resident worker for both `hatch native start ID` and `hatch native container start ID`. For a single unambiguous name up to 78 ASCII characters, the worker resolves the Hatch name reservation and verifies the container label before starting the task. Hex-only names, multiple IDs and commands with flags retain the CLI path. The worker can decline an unsupported request before mutation. If the pipe cannot be opened, the CLI can still launch WSL. After sending a request it never retries a start. Check `hatch native ps -a` after an ambiguous failure. Restart the daemon after upgrading both binaries.

On the same Windows machine the median native start dropped from [303.77 ms](https://github.com/mvriu5/hatch/blob/868e900/docs/benchmarks.json) to 211.41 ms in the first nine-round comparison after this change. Both runs include CLI launch. The next revision calls containerd's task service directly for supported detached starts. It reads the stored overlayfs mounts, keeps OCI hooks and updates the explicitly-stopped label. Its Rust logger handles the default JSON file format. Earlier releases delegated complex starts to nerdctl. The current adapter checks supported OCI configurations before starting. For very long lines the logger emits bounded chunks around 64 KiB.

### Hatch runtime launcher

The Ubuntu installer adds a Hatch-only runtime entry at `/opt/hatch/containerd-shim-hatch-v2`. For supported tasks the Rust worker passes a runtime path in containerd's [CreateTaskRequest](https://github.com/containerd/containerd/blob/main/api/services/tasks/v1/tasks.proto). The launcher binds a private socket, passes it to the existing runc-v2 task server on file descriptor 3 and returns a [bootstrap response](https://github.com/containerd/containerd/blob/main/api/runtime/bootstrap/v1/bootstrap.proto). The server still supervises crun, handles exec, reports task events and removes its socket on shutdown. Each start creates a fresh task. Docker and the system containerd configuration remain unchanged.

The optimized launcher recognizes the tested containerd 2.4.3 bootstrap message, the Hatch namespace, the pinned crun options, isolated networking and Hatch hooks. It delegates unrecognized requests and cleanup to the system launcher. To disable selection for future starts, create `/etc/hatch/disable-shim` in Ubuntu. Keep the runtime entry installed while tasks reference it. An absent entry selects the ordinary path. Hatch launches the task server directly. The shared daemon remains resident. Socket cleanup follows the [upstream shim lifecycle](https://github.com/containerd/containerd/blob/main/pkg/shim/util_unix.go).

The optional `-MeasureLauncher` check requires Node 20+ on Windows and the installed launcher. It runs a separate series through the Node SDK using the same image and isolation flags. It measures the full Windows pipe request through confirmed start, alternates names and IDs, discards one warm-up per key and checks the task after every start. It also checks the native inventory schema, exec, the selected socket and cleanup. The CLI rows still include process launch. Omit this switch on unsupported hosts.

### Isolated containers

For new `hatch native create --network none` containers on the tested WSL host, Hatch selects the pinned crun 1.32 binary with cgroupfs. The standard containerd runc-v2 shim launches crun. Hatch keeps the stored OCI security settings. With AppArmor enabled or an explicit runtime override, the original runtime selection remains in effect. The installer leaves the system runtime and Docker configuration untouched.

Hatch upgrades recognized legacy hooks on start. Rust handles name ownership, lifecycle timestamps and CNI execution. The isolated benchmark excludes Compose dependencies, networking and automatic restarts.

Hatch reuses the worker's gRPC connection and skips redundant restart-label writes. For a running isolated task without a restart policy, a full-ID `hatch native kill ID` sends SIGKILL through that same connection. This test measures the return of each CLI command. Other engines may complete their cleanup asynchronously. The compatibility row uses the Ubuntu Docker CLI to terminate the test container.

A single explicit `kill` or `stop` writes exit metadata to the private container directory before releasing the task and its shim. This moves work into shutdown and frees the shim's memory while the container is stopped. Start creates a fresh task. No process is paused or prestarted. `HATCH_TRACE=1` on the Linux session prints each startup phase on stderr.

Hatch restores saved exits in the inventory, default `ps` and `inspect`, common JSON output, single-line state fields across multiple inspect targets and single-target wait. The `status=created` and `status=exited` filters account for reaped tasks, including quiet output. Tools reading containerd directly, complex Go template expressions and filters combined with result limits can still reflect the underlying created state. Use `--runtime io.containerd.runc.v2` at creation if you rely on raw task state.

### Earlier full-ID comparison

An earlier 21-round run after the task lookup and transport changes measured 81.28 ms at the native median and 89.16 ms at the 95th percentile. All four backends were slower than in the prior comparison. The separate name-based optimization below was added afterward.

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
| Hatch Core | Active hatch-linux worker | hatch.exe daemon |
| Hatch native | Ubuntu containerd and hatch-linux workers | hatch.exe |
| Hatch + Docker | Ubuntu containerd, dockerd and hatch-linux workers | hatch.exe |
| Docker Desktop | Desktop containerd and dockerd | Docker Desktop UI, com.docker.backend and com.docker.build |
| Docker in WSL 2 | Ubuntu containerd and dockerd | No persistent Windows CLI |

The Linux and Windows worker PIDs come from the same daemon session to avoid counting other previews. Core needs neither containerd nor dockerd to run an imported image. Its idle cost is the shared Hatch worker, with no Core workload or supervisor running. The comparison leaves containerd and Docker running for the other backends. Their memory remains allocated on the test machine. The native and Ubuntu Docker rows include the full shared containerd RSS. The rows overlap and cannot be added together. Shared pages can appear in several processes. Windows and Linux use different memory accounting. The chart excludes WSL infrastructure, VM memory, unrelated services, the Linux page cache outside these processes, and application containers. Desktop's Windows figure includes its UI. These are process footprints after a test, not system-wide savings or peak RAM. Inventory sizes and daemon history differ across engines.

## Burst reads and idle resume

The Windows daemon reuses a single successful native inventory, Docker inventory or native task response for up to 10 ms, with a 256 KiB limit. A write through the daemon invalidates it before dispatch. A change from another client can take up to this additional interval to appear. Run `scripts/measure-pipe.ps1 -Rounds 101` to measure bursts. The chart instead includes a new CLI process and a query immediately after each start.

On hosts with the pinned crun binary and AppArmor disabled, disposable `hatch dev` containers use crun with cgroupfs. Other hosts keep the default runtime. Wake includes the HTTP response over Linux loopback. With Docker Desktop closed, nine requests took 3.903, 5.772, 3.954, 4.827, 5.015, 4.496, 3.620, 3.579 and 3.491 ms (median 3.954 ms). These measurements cover a paused nginx container on a warm host.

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

The Windows service startup target is 50 ms. The earlier native container start goals were under 50 ms by ID and under 55 ms by name, including Windows CLI launch. The warm resume measurement is a separate operation. The observed Windows process working set was about 7.6 MiB plus about 2.6 MiB resident for the Linux worker. These values exclude WSL, containerd, BuildKit, the applications and their containers.

Run [measure-pipe.ps1](../scripts/measure-pipe.ps1) with the Windows daemon active. Run [measure-native.sh](../scripts/measure-native.sh) with the Linux socket server active and [measure-wake.sh](../scripts/measure-wake.sh) with the test image preloaded. The native smoke test uses a temporary Compose project and local test volumes.

## Gateway

Measured on 2026-12-22 on the development PC with [measure-gateway.py](../scripts/measure-gateway.py). Start, resume, first response and released memory are separate results. Latency rows show the median of 5 rounds from inside Ubuntu, taken before the merge with Hatch Core.

| Operation | Median | Range |
| --- | ---: | ---: |
| Start a stopped web container with the Linux CLI, bridge network | 730 ms | 692 to 1056 ms |
| Resume a paused service until its port answers | 44 ms | 43 to 53 ms |
| First HTTP response from a paused service | 46 ms | 44 to 55 ms |
| Start a stopped service until its port answers | 743 ms | 672 to 1145 ms |
| First HTTP response from a stopped service | 744 ms | 674 to 1146 ms |
| HTTP response from a running service, new connection | 0.76 ms | 0.60 to 0.97 ms |

These services have no dependencies. A chain of three stopped services usually woke in 2 to 3 seconds, for one request as well as for 50 concurrent ones. While other work kept the disk and CPU busy, single wakes took up to 24 seconds. A trace put nearly all of that time in the container starts of containerd, runc and CNI. After the merge, on a busier system, the medians were 80 ms to resume and 928 ms to start.

The wall clock of the WSL instance used here jumped by about 3.3 seconds every 30 seconds. The scripts therefore use the monotonic clock. Timings taken with the wall clock on such a system are wrong.

| Mode | Container memory before | After | Remaining shim |
| --- | ---: | ---: | ---: |
| Pause | 64.9 MiB | 64.9 MiB | 11.8 MiB |
| Stop | 64.9 MiB | 0 MiB | 12.1 MiB |

The test container holds 64 MiB of anonymous memory. The memory is released inside WSL. Windows gets it back only when WSL returns it, which depends on `autoMemoryReclaim`. The script also prints the change in `MemAvailable`, but unrelated processes dominate that number.

Insights ran with one sample per second, ten times the default rate. The table shows CPU milliseconds per second in the gateway process over 6 seconds. 10 ms per second equal 1% of one core.

| Containers | Without insights | With insights | Gateway RSS |
| ---: | ---: | ---: | ---: |
| 1 | 0.08 | 1.03 | 4.3 MiB |
| 10 | 0.07 | 3.05 | 4.4 MiB |
| 25 | 0.07 | 5.10 | 4.4 MiB |

The highest value is about 0.5% of one core. The default interval should cost about a tenth of that. Each sample also makes containerd query its tasks. That share was too small to separate from unrelated work on the same PC: containerd used 39 to 60 ms per second without a gateway and 40 to 77 with insights.

### Before and after

[compare-builds.ps1](../scripts/compare-builds.ps1) alternates both builds in one run, so they see the same load. It measured commit `05d05aa` and commit `4fd3047`, before the merge with Hatch Core, with 25 samples each through the Windows CLI and daemon. The baseline was compiled with a private pipe name and worker path.

| Operation | Before, median (P95) | After, median (P95) |
| --- | ---: | ---: |
| Start an isolated container | 64.3 ms (71.6) | 67.1 ms (79.8) |
| Query tasks | 23.4 ms (29.3) | 24.5 ms (33.7) |
| Kill | 46.3 ms (68.5) | 46.8 ms (70.1) |

The medians differ by 0.5 to 2.8 ms, which is within the spread of each build. The Linux worker grew from 2.4 to 6.7 MB, mostly because of TLS. The charts above were not measured again.

## Development

Run the Core checks as Ubuntu root with `bash scripts/core-checks.sh`. They need the images `busybox:1.37`, `nginx:1.31.10-alpine-otel` and `docker.io/library/postgres:16-alpine` in Core. Each check runs in its own temporary catalog, so existing containers stay untouched. Set `HATCH_BIN` to test a worker before installing it. `core-upgrade.sh` compares against an earlier worker in `OLD_BIN`.

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
~~~

The [Docker smoke test](../scripts/smoke.ps1) requires Windows Docker CLI and Compose. The [native smoke test](../scripts/native-smoke.sh) runs in Ubuntu.
