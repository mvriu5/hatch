![Hatch — Linux containers on Windows](docs/images/hatch.svg)

# Hatch

Run Linux containers on Windows with Docker Desktop closed. A small Windows CLI talks to a persistent Rust worker in Ubuntu on WSL 2. The default runtime, **Hatch Core**, uses crun to start OCI containers and manages their images, networks, volumes and lifecycle in Rust.

**Preview** · [Quick start](#quick-start) · [Windows benchmarks](#windows-benchmarks) · [Commands](docs/commands.md) · [Roadmap](docs/roadmap.md)

## Quick start

Already running the original Hatch containerd backend? Use the [side-by-side instructions](#upgrade-an-existing-hatch-installation) before installing. The new worker does not read containerd records.

Use Windows x64, PowerShell 7.3 or newer, Git, Rust stable with the MSVC toolchain and an Ubuntu x64 distribution named `Ubuntu` on WSL 2. Ubuntu needs curl, iproute2 and working package indexes. The [installer](scripts/build.ps1) installs the worker, crun, Skopeo and umoci. It leaves Docker installations in place.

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

## Choose a runtime

| Command | Inventory | Services required in Ubuntu |
| --- | --- | --- |
| `hatch core ps -a` | Core containers | Hatch worker |
| `hatch native ps -a` | Same Core catalog through the native CLI used by desktop clients | Hatch worker |
| `hatch ps` | Ubuntu Docker | Docker Engine |

The stores are separate. Installing Hatch does not move containers or change your Docker context. For Docker API clients, use `hatch serve` with Ubuntu Docker. Use `hatch docker compose up -d` for projects that need the full Docker Compose feature set. See [Docker clients and integration tests](docs/compatibility.md).

## Develop with Core

Start with the [Compose example](docs/core.md#compose-in-rust). Core starts independent services in parallel, waits for healthy dependencies or completed jobs, resolves service names and publishes TCP ports on loopback. After an edit, `up -d` only recreates changed services. Variables, `.env`, profiles, override files, separate networks, bind mounts and build arguments work as in Docker Compose. `compose watch` [syncs edits](docs/core.md#sync-edits-into-containers) into running containers. Services can restart after an exit and resume after a WSL restart. Outbound IPv4 TCP and DNS are opt-in. Local Dockerfile builds require [BuildKit](docs/core.md#local-builds).

~~~powershell
& $hatch core compose up -d
& $hatch core ps -a
& $hatch core compose logs -f
& $hatch core compose down
~~~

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

![Windows container starts, running ID queries, service memory and kill latency for Hatch, Docker Desktop and Docker in WSL 2](docs/images/benchmarks.svg)

**26.62 ms median Windows CLI start** for Hatch Core. All nine starts finished under 35 ms, with a range of 25.27–33.24 ms. Docker Desktop took 198.13 ms and Docker in WSL 2 took 235.80 ms at the median.

The comparison ran on December 22, 2026 with 29 stopped containers already in the Core inventory. CPU usage averaged 10.34% immediately before the 36 measured starts and 26.85% during the operations. Every pre-start CPU reading was below 20%. It predates shared image layers, which cut [container creation](docs/performance.md#container-creation-and-compose) from 191 to 7.6 ms and add about 1.3 ms to a start.

Each round starts a stopped container with networking disabled, verifies its ID and kills it. Hatch releases the stopped task during shutdown. The chart includes that cost in the kill measurement. CLI times include Windows process launch and end when each command returns. Engines are warm. The separate Hatch SDK row measures a start from an already running client over the Windows named pipe. Application readiness and WSL boot are outside this test.

**Hatch Core** reuses crun’s device filter program inside a private mount namespace after warm-up. It uses Rust and crun for the full lifecycle of a pre-created, read-only container with networking disabled. **Hatch + Docker** uses the Hatch daemon with Ubuntu Docker. **Docker in WSL 2** invokes the Linux Docker CLI through wsl.exe. Docker Desktop uses its Windows CLI with the desktop-linux context.

The memory chart shows Linux service RSS and Windows working sets separately after the test containers have been removed. The idle Core worker used 3.94 MiB on Linux and the Windows service used 7.32 MiB. The other rows include their respective containerd processes. The compatibility services can remain active alongside Core. Docker Desktop's Windows figure includes its UI. These figures exclude the VM and application workloads.

[Raw samples](docs/benchmarks.json) · [Method and reproduction](docs/performance.md)

[Build and test Hatch](docs/performance.md#development)
