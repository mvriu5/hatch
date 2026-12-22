![Hatch — Linux containers on Windows](docs/images/hatch.svg)

# Hatch

Run Linux containers on Windows with Docker Desktop closed. A small Windows CLI talks to a persistent Rust worker in Ubuntu on WSL 2. The default runtime, **Hatch Core**, uses crun to start OCI containers and manages their images, networks, volumes and lifecycle in Rust.

**Preview** · [Quick start](#quick-start) · [Windows benchmarks](#windows-benchmarks) · [Commands](docs/commands.md) · [Roadmap](docs/roadmap.md)

## Quick start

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

**Trust boundary** — Native operations run as root inside Ubuntu. Use trusted images, Compose files and build contexts. Containers share the Linux kernel. Core starts isolated workloads with read-only roots and dropped capabilities. Mount a volume for writable data.

## Choose a runtime

| Command | Inventory | Services required in Ubuntu |
| --- | --- | --- |
| `hatch core ps -a` | Core containers | Hatch worker |
| `hatch native ps -a` | Core plus existing Hatch containers on mixed installs | Hatch worker and containerd for legacy records |
| `hatch ps` | Ubuntu Docker | Docker Engine |

The stores are separate. Installing Hatch does not move containers or change your Docker context. For Docker API clients, use `hatch serve` with Ubuntu Docker. Use `hatch docker compose up -d` for projects that need the full Docker Compose feature set. See [Docker clients and integration tests](docs/compatibility.md).

## Develop with Core

Start with the [Compose example](docs/core.md#compose-in-rust). Core starts independent services in parallel, resolves service names and publishes TCP ports on loopback. Outbound IPv4 TCP and DNS are opt-in. Local Dockerfile builds require [BuildKit](docs/core.md#local-builds).

~~~powershell
& $hatch core compose up -d
& $hatch core ps -a
& $hatch core compose down
~~~

See the [command reference](docs/commands.md) for backups, project forks and the Node.js SDK. The [gateway guide](docs/gateway.md) covers local domains, HTTPS, sleep and wake, diagnostics and resource history.

## Upgrade an existing Hatch installation

Neither backend invokes nerdctl. The optional compatibility backend still needs systemd, containerd, ctr, iptables and CNI. Use `.\scripts\build.ps1 -InstallUbuntu -Legacy` to install both backends. The [tool installer](scripts/install-tools.sh) checks pinned downloads and reuses existing tools and bridge configuration.

Hatch reads the existing `hatch` namespace through containerd. On start it replaces recognized legacy OCI hooks with Hatch hooks. Existing labels and storage paths remain valid. Keep older tools available for workloads that still reference them outside Hatch. Set `$env:HATCH_CORE_ONLY = '1'` before starting both daemon and CLI to hide legacy records without deleting them.

Existing Compose projects reuse stored service definitions. An `up -d` on such a project will not rebuild or apply configuration edits. The [compatibility adapter](docs/roadmap.md#legacy-compatibility) supports a subset of commands and flags. It has no generic CLI fallback.

## Windows benchmarks

![Windows container starts, running ID queries, service memory and kill latency for Hatch, Docker Desktop and Docker in WSL 2](docs/images/benchmarks.svg)

**27.50 ms median Windows CLI start** for Hatch Core, compared with 65.02 ms for Hatch on containerd, 195.41 ms for Docker Desktop and 265.68 ms for Docker in WSL 2. Seven of nine Core starts finished under 35 ms. The slowest took 46.68 ms.

The comparison ran on December 22, 2026. Before each of the 45 measured starts, the script waited for CPU usage to fall to 20% or lower. CPU averaged 14.66% immediately before starts and 35.35% during the measured operations.

Each round starts a stopped container with networking disabled, verifies its ID and kills it. Hatch releases the stopped task during shutdown. The chart includes that cost in the kill measurement. CLI times include Windows process launch and end when each command returns. Engines are warm. The separate Hatch SDK row measures a start from an already running client over the Windows named pipe. Application readiness and WSL boot are outside this test.

**Hatch Core** reuses crun’s device filter program inside a private mount namespace after warm-up. It uses Rust and crun for the full lifecycle of a pre-created, read-only container with networking disabled. **Hatch native** uses containerd in the Hatch namespace. **Hatch + Docker** uses the Hatch daemon with Ubuntu Docker. **Docker in WSL 2** invokes the Linux Docker CLI through wsl.exe. Docker Desktop uses its Windows CLI with the desktop-linux context.

The memory chart shows Linux service RSS and Windows working sets separately after the test containers have been removed. The idle Core worker used 5.03 MiB on Linux and the Windows service used 7.44 MiB. The other rows include their respective containerd processes. The compatibility services can remain active alongside Core. Docker Desktop's Windows figure includes its UI. These figures exclude the VM and application workloads.

[Raw samples](docs/benchmarks.json) · [Method and reproduction](docs/performance.md)

[Build and test Hatch](docs/performance.md#development)
