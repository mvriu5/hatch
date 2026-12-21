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

The Windows CLI routes a single full container ID through the resident worker for both `hatch native start ID` and `hatch native container start ID`. Names, multiple IDs and commands with flags keep the direct WSL path. If the pipe cannot be opened, the CLI can still launch WSL. After sending a request it never retries a start. Check `hatch native ps -a` after an ambiguous failure. Restart the daemon after upgrading both binaries.

On the same Windows machine the median native start dropped from [303.77 ms](https://github.com/mvriu5/hatch/blob/868e900/docs/benchmarks.json) to 211.41 ms in the first nine-round comparison after this change. Both runs include CLI launch. The next revision calls containerd's task service directly for supported detached starts. It reads the stored overlayfs mounts, keeps OCI hooks and updates the explicitly-stopped label. Its Rust logger handles the default JSON file format. TTYs, restart policies, health checks, custom log configurations and shared namespace paths retain the nerdctl implementation. Use the pinned nerdctl build. A different state directory disables the optimization. For very long lines the logger emits bounded chunks around 64 KiB.

### Run-to-run variation

On 2026-12-21 the [first nine rounds](initial-starts.json) gave median Windows CLI starts of 247.72 ms for Hatch native and 233.43 ms for Docker Desktop. A longer run with the same build and 21 rounds gave 175.90 ms and 188.69 ms respectively. The ranges overlap. The chart uses the longer run. The order can change with host load.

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

The 75 ms true container start target and 50 ms Windows service start target remain open. The warm resume measurement is a separate operation. The observed Windows process working set was about 7.6 MiB plus about 2.6 MiB resident for the Linux worker. These values exclude WSL, containerd, BuildKit, the applications and their containers.

Run [measure-pipe.ps1](../scripts/measure-pipe.ps1) with the Windows daemon active. Run [measure-native.sh](../scripts/measure-native.sh) with the Linux socket server active and [measure-wake.sh](../scripts/measure-wake.sh) with the test image preloaded. The native smoke test uses a temporary Compose project and local test volumes.

## Development

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
~~~

The [Docker smoke test](../scripts/smoke.ps1) requires Windows Docker CLI and Compose. The [native smoke test](../scripts/native-smoke.sh) runs in Ubuntu.
