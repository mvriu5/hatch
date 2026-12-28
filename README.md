![Hatch — Linux containers on Windows](docs/images/hatch.svg)

# Hatch

Run Linux containers on Windows without installing Docker Desktop or Docker Engine. Hatch Core uses a Rust worker in WSL 2 and crun to run Linux amd64 images. It includes a native builder and supports [these Compose features](docs/compose-matrix.md).

**[Download HatchSetup.exe for Windows x64](https://github.com/mvriu5/hatch/releases/download/v0.4.0-preview.1/HatchSetup.exe)** · [Release notes and SHA-256](https://github.com/mvriu5/hatch/releases/tag/v0.4.0-preview.1)

**Preview** · [Windows setup](#windows-setup) · [Build from source](#build-from-source) · [Windows benchmarks](#windows-benchmarks) · [Commands](docs/commands.md) · [Roadmap](docs/roadmap.md)

## Windows setup

If you already use Hatch Core in Ubuntu, read the upgrade instructions below before running Setup. For a fresh install, run `HatchSetup.exe` on Windows 11 x64 with hardware virtualization enabled and internet access. This preview installer is unsigned. Use a trusted build. Docker, Git, Rust and a preinstalled Linux distribution are optional.

Setup requests Windows approval if WSL needs installing. Restart if prompted and sign back in to continue. Setup imports a dedicated Ubuntu 24.04 WSL 2 instance named `Hatch`, installs Linux packages and crun, and starts a BusyBox test container. It adds `%LOCALAPPDATA%\Hatch\bin` to your user PATH and sets `HATCH_DISTRO`. Open a new terminal and run:

~~~powershell
hatch doctor
hatch core run --rm busybox:1.37 echo ready
~~~

Close Hatch daemons before rerunning Setup. Updates reuse the recorded instance. For a first upgrade of an existing Core installation in Ubuntu, use `.\HatchSetup.exe --upgrade-ubuntu` to keep its catalog. Installing a separate instance does not copy existing images, containers or volumes. Setup leaves Docker untouched.

### Build the installer

Use the Windows build tools below, the Linux musl Rust target and the Windows .NET Framework 4.x compiler. Packaging does not require an installed Ubuntu distribution. Run `.\scripts\package.ps1` to build both Core binaries and produce `target\setup\HatchSetup.exe`. Only the EXE is needed for distribution. The installer downloads Ubuntu and verifies its SHA-256 against the pinned [WSL distribution manifest](https://github.com/microsoft/WSL/blob/master/distributions/DistributionInfo.json) value. Update the URL and digest together when changing Ubuntu releases.

For a separate provisioning test, run `.\target\setup\HatchSetup.exe --test-fresh` on a WSL-enabled test machine. This creates or reuses `Hatch-SetupTest` without publishing the CLI or changing the user PATH. The test instance persists for inspection.

## Build from source

Already running the original Hatch containerd backend? Use the [side-by-side instructions](#upgrade-an-existing-hatch-installation) before installing. The new worker does not read containerd records.

Use Windows x64, PowerShell 7.3 or newer, Git, Rust stable with the MSVC toolchain and an Ubuntu x64 distribution named `Ubuntu` on WSL 2. Ubuntu needs curl, iproute2 and working package indexes. The [installer](scripts/build.ps1) installs the worker and crun. See [dedicated WSL instances](docs/distribution.md) for a separate installation.

~~~powershell
git clone https://github.com/mvriu5/hatch.git
cd hatch
rustup target add x86_64-unknown-linux-musl
.\scripts\build.ps1 -InstallUbuntu
$hatch = (Resolve-Path .\target\release\hatch.exe).Path
& $hatch core pull busybox:1.37
& $hatch core run --rm busybox:1.37 echo ready
~~~

**Trust boundary** — Native operations run as root inside Ubuntu. Use trusted images, Compose files and build contexts. Containers share the Linux kernel. New containers default to read-only roots and dropped capabilities. Use `--writable` for a writable container root, `--cap-add` for [images that start as root](docs/core.md#images-that-start-as-root) and named volumes for persistent data. Imported containers retain their original OCI permissions.

## Core by default

`hatch ps`, `hatch core ps` and `hatch native ps` use the same Core catalog. Start a service with `hatch run -d --name web IMAGE`. Existing Docker containers remain separate. Check the catalog before updating scripts that stop or delete containers. The old positional `run NAME IMAGE` syntax is rejected.

Use [the local API](docs/api.md) via `hatch serve` or its [Windows pipe](docs/windows-api.md), [inspect disk usage](docs/storage.md) with `hatch system df`, or [configure image sources](docs/registry.md). The optional `-DockerCompat` build enables [the Docker bridge](docs/compatibility.md) via `hatch docker serve`. Only this explicit bridge targets Ubuntu Docker. The legacy import command requires `-LegacyMigration`.

## Develop with Core

See the [Compose support matrix](docs/compose-matrix.md). Start with the [Compose example](docs/core.md#compose-in-rust). Core starts independent services in parallel, waits for healthy dependencies or completed jobs, resolves service names and publishes [TCP and UDP ports](docs/networking.md) on IPv4 and IPv6 loopback. After an edit, `up -d` only recreates changed services. Variables, `.env`, profiles, override files, separate networks, bind mounts and build arguments work as in Docker Compose. `compose watch` [syncs edits](docs/core.md#sync-edits-into-containers) into running containers. Services can restart after an exit and resume after a WSL restart. Outbound traffic is opt-in. The [native builder](docs/native-build.md) supports multi-stage Dockerfiles and Hatchfiles. All builds run through Hatch Core. See [supported instructions and limits](docs/native-build.md).

~~~powershell
& $hatch core compose up -d
& $hatch core ps -a
& $hatch core compose logs -f
& $hatch core compose down
~~~

The [build cache](docs/native-build.md#reuse-a-build) recognizes identical HTTP uploads across temporary directories. If you change a late `COPY`, Hatch can restore a verified OCI checkpoint and skip an earlier `RUN`, even under a new tag. Check `tag_hit`, `step_hits`, `step_misses` and `bypass` in the build output. A full tag hit skips all steps, so both step counters are zero. Use `--no-cache` to force execution.

For files written for Docker, set [`x-hatch: compatible`](docs/core.md#compose-in-rust). It grants a writable root and Docker's default capabilities.

See the [command reference](docs/commands.md) for backups, project forks and the Node.js SDK. The [gateway guide](docs/gateway.md) covers local domains, HTTPS, sleep and wake, diagnostics and resource history.

## Upgrade an existing Hatch installation

Hatch now uses one native runtime. The Rust worker manages task state, logs, volumes, IP allocation, DNS and TCP forwarding. crun runs OCI workloads. Linux iproute2 configures private bridges and network namespaces. There is no containerd, ctr, nerdctl or CNI dependency in the native runtime. Docker clients still use their own Docker Engine.

**Existing projects need migration.** The [offline importer](docs/migration.md#import-a-stopped-overlayfs-catalog) copies stopped containers, writable layers, tagged images and volumes before switching catalogs. Keep the original worker and data for rollback. On an existing installation, run these commands from the repository in a separate PowerShell window.

~~~powershell
.\scripts\build.ps1 -InstallUbuntu -SideBySide
$env:HATCH_LINUX = '/opt/hatch/hatch-core-linux'
$env:HATCH_PIPE = 'hatch-core-preview'
$hatch = (Resolve-Path .\target\release\hatch.exe).Path
& $hatch native migrate plan
& $hatch native ps -a
~~~

For one-off checks in another shell, run `.\scripts\preview.ps1 native ps -a`. The wrapper sets both overrides only for that invocation. Both versions share the Core catalog. Old volumes stay in their original location. See [migration and rollback](docs/migration.md) for a safe offline copy and service cutover.

## Windows benchmarks

### Hatch Core performance updates · December 28, 2026

On Windows, the median time from starting Nginx to receiving a verified HTTP response on a published loopback port fell from **37.67 ms to 26.54 ms**. With 60 starts per version, p95 fell from 54.60 ms to 33.83 ms. The [Windows relay and WSL transport tests](docs/network-latency.md) used a running WSL instance and excluded container creation and WSL startup.

The [build tests](docs/build-path.md) ran directly inside WSL 2. Each row compares worker medians for the same workload. These timings exclude the Windows CLI and named pipe used in the Docker Desktop comparison below.

| Worker operation | Before | After |
| --- | ---: | ---: |
| Repeat HTTP build with the same tag and context | 136.25 ms | **2.57 ms** |
| HTTP build with `--no-cache` after migration | 142.85 ms | **79.61 ms** |
| Four parallel builds with a warm step cache, total elapsed time | 355.08 ms | **89.25 ms** |
| First build including migration to OCI | 1,199.08 ms | **846.05 ms** |

Core now uses inotify and pidfds where available. With 24 pending waits and 1,000 containers in the catalog, the API process used **0.2% of one logical CPU** in the [integrated worker test](docs/core-lifecycle.md#integration-run). The [lifecycle tests](docs/core-lifecycle.md) found no consistent speedup for start or kill.

See the [release profile measurements](docs/compiler-profiles.md) for the switch to Fat LTO in the Linux worker and instructions for optional profile-guided optimization.

### Hatch Core and Docker Desktop · December 27, 2026

Hatch Core 0.4.0 served the first valid Nginx response in **38.1 ms** and completed a repeat build without cache in **428.6 ms**. The first build took longer because Hatch automatically converted the legacy image to an OCI layer.

| Operation | Pairs | Hatch median | Docker Desktop median | Hatch time |
| --- | ---: | ---: | ---: | ---: |
| First build including migration | 5 | 1,352.5 ms | 1,084.7 ms | 24.7% longer |
| Subsequent build without cache | 10 | **428.6 ms** | 1,082.8 ms | 60.4% shorter |
| Create container | 30 | **5.0 ms** | 65.5 ms | 92.4% shorter |
| Start existing container | 30 | **11.7 ms** | 137.4 ms | 91.5% shorter |
| Create and start | 30 | **16.6 ms** | 202.0 ms | 91.8% shorter |
| Start to first valid HTTP response | 15 | **38.1 ms** | 200.5 ms | 81.0% shorter |
| Inspect | 30 | **1.7 ms** | 3.2 ms | 46.5% shorter |
| Kill acknowledgement | 30 | **28.8 ms** | 49.1 ms | 41.4% shorter |
| Remove | 30 | **1.5 ms** | 38.0 ms | 96.1% shorter |

Both engines were running on the same Windows host with the same local Linux amd64 Nginx image. The Windows client used named pipes for container operations. The HTTP test timed a separate Nginx container from the start request through a verified response on a published loopback port.

The build test used the Docker CLI with `--no-cache`, a small `COPY` and a `RUN cp` step. Docker Desktop used Engine 29.6.1 and BuildKit. Hatch used its native builder. [Automatic migration](docs/native-build.md#automatic-upgrade-of-local-images) took **888.7 ms** at the median, already included in the first build. Results apply to this workload.

[Method, p95 and reproduction](docs/desktop-round5.md) · [455 raw measurements](docs/desktop-round5.csv) · [Previous comparison](docs/desktop-round4.md)

### Earlier Windows CLI benchmarks · December 22, 2026

The following chart includes Windows CLI startup time. See also [worker performance](docs/core-comparison.md) and the [startup benchmark](docs/startup.md).

![Windows container starts, running ID queries, service memory and kill latency for Hatch, Docker Desktop and Docker in WSL 2](docs/images/benchmarks.svg)

**26.62 ms median Windows CLI start** for Hatch Core. All nine starts finished under 35 ms, with a range of 25.27–33.24 ms. Docker Desktop took 198.13 ms and Docker in WSL 2 took 235.80 ms at the median.

The comparison ran on December 22, 2026 with 29 stopped containers already in the Core inventory. CPU usage averaged 10.34% immediately before the 36 measured starts and 26.85% during the operations. Every pre-start CPU reading was below 20%. It predates shared image layers, which cut [container creation](docs/performance.md#container-creation-and-compose) from 191 to 7.6 ms and add about 1.3 ms to a start.

Each round starts a stopped container with networking disabled, verifies its ID and kills it. Hatch releases the stopped task during shutdown. The chart includes that cost in the kill measurement. CLI times include Windows process launch and end when each command returns. Engines are warm. The separate Hatch SDK row measures a start from an already running client over the Windows named pipe. Application readiness and WSL boot are outside this test.

**Hatch Core** reuses crun’s device filter program inside a private mount namespace after warm-up. It uses Rust and crun for the full lifecycle of a pre-created, read-only container with networking disabled. **Hatch + Docker** uses the Hatch daemon with Ubuntu Docker. **Docker in WSL 2** invokes the Linux Docker CLI through wsl.exe. Docker Desktop uses its Windows CLI with the desktop-linux context.

The memory chart shows Linux service RSS and Windows working sets separately after the test containers have been removed. The idle Core worker used 3.94 MiB on Linux and the Windows service used 7.32 MiB. The other rows include their respective containerd processes. The compatibility services can remain active alongside Core. Docker Desktop's Windows figure includes its UI. These figures exclude the VM and application workloads.

[Raw samples](docs/benchmarks.json) · [Method and reproduction](docs/performance.md)

[Build and test Hatch](docs/performance.md#development)
