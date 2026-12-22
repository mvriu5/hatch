![Hatch — Linux containers on Windows](docs/images/hatch.svg)

# Hatch

Build images and run Linux containers from Windows with Docker Desktop closed. Hatch connects a Windows CLI to a Rust worker in Ubuntu on WSL 2. Hatch Core manages isolated containers directly with crun. New installations use Core. Existing installations can keep the legacy containerd backend.

**Preview** · [Install](#quick-start) · [Benchmarks](#windows-benchmarks) · [CLI reference](docs/commands.md) · [Roadmap](docs/roadmap.md)

| Choose a workflow | Where containers live | Requires dockerd |
| --- | --- | --- |
| `hatch core ps -a` | Rust-managed OCI containers, independent of containerd | No |
| `hatch native ps -a` | Core and the Hatch containerd namespace | No |
| `hatch ps` and `hatch client inventory` | Ubuntu Docker | Yes |

Existing Docker containers stay in their original engine. Use `hatch serve` and `hatch docker compose up -d` for Docker API clients backed by Ubuntu Docker. Native projects use a separate namespace. See [parallel starts, event streams, Docker clients and migration](docs/compatibility.md).

Run a supported multi-service project with `hatch core compose up -d`. Core schedules independent services in parallel, publishes TCP ports on localhost and persists named volumes without nerdctl or containerd. [Try the Compose example](docs/core.md#compose-in-rust) for service discovery and opt-in outbound IPv4 TCP and DNS.

## Windows benchmarks

![Windows container starts, running ID queries, service memory and kill latency for Hatch, Docker Desktop and Docker in WSL 2](docs/images/benchmarks.svg)

**High-load comparison.** System CPU usage averaged 99.89% during the measured operations. The table covers nine rounds per backend on a busy Windows machine. The [earlier low-load run](docs/performance.md#earlier-measurements) used different conditions. Use this chart to compare backends within this run.

Each round starts a stopped container with networking disabled, verifies its ID and kills it. Hatch releases the stopped task during shutdown. The chart includes that cost in the kill measurement. CLI times include Windows process launch and end when each command returns. Engines are warm. The separate Hatch SDK row measures a start from an already running client over the Windows named pipe. Application readiness and WSL boot are outside this test.

**Hatch Core** reuses crun’s device filter program inside a private mount namespace after warm-up. It uses Rust and crun for the full lifecycle of a pre-created, read-only container with networking disabled. **Hatch native** uses containerd in the Hatch namespace. **Hatch + Docker** uses the Hatch daemon with Ubuntu Docker. **Docker in WSL 2** invokes the Linux Docker CLI through wsl.exe. Docker Desktop uses its Windows CLI with the desktop-linux context.

The memory chart shows Linux service RSS and Windows working sets separately after the test containers have been removed. The Core row counts the idle Hatch worker. The other rows include their respective containerd processes. The compatibility services can remain active alongside Core. Docker Desktop's Windows figure includes its UI. These figures exclude the VM and application workloads.

[Raw samples](docs/benchmarks.json) · [Method and reproduction](docs/performance.md)

## Quick start

For the [default setup](docs/core.md#standalone-installation), run `./scripts/build.ps1 -InstallUbuntu`. Core runs without Docker Desktop, containerd or nerdctl. Local Dockerfile builds need the BuildKit executables. [Learn how to build an image](docs/core.md#local-builds).

Upgrades keep existing stores separate. Set `$env:HATCH_CORE_ONLY = '1'` before starting the daemon and its clients to use only Core on a mixed installation. Existing legacy projects stay on disk and are hidden in this mode.

### Optional legacy installation

This preview targets Windows x64 with PowerShell 7.3+, Rust stable (MSVC), Git, and a WSL 2 distribution named **Ubuntu** with systemd, curl, tar, iptables, containerd, ctr and runc. The current version was tested on Ubuntu 24.04 with containerd 2.4.3. The native runtime does not require Docker Desktop or Python.

~~~powershell
git clone https://github.com/mvriu5/hatch.git
cd hatch
rustup target add x86_64-unknown-linux-musl
.\scripts\build.ps1 -InstallUbuntu -Legacy
$hatch = (Resolve-Path .\target\release\hatch.exe).Path
& $hatch doctor
& $hatch native ps -a
~~~

Review the [installer](scripts/install-tools.sh) before running it. It checks pinned SHA-256 digests and installs crun, nerdctl, CNI plugins, BuildKit and the Rust worker under `/opt/hatch`. No system Docker packages are replaced. The compatibility backend uses the existing containerd socket, a separate `hatch` namespace and data under `/var/lib/hatch`. Native operations run as **WSL root**. Only run trusted projects, images and build contexts. Namespaces separate inventories but share the host kernel and containerd daemon.

Start a disposable web server using a free loopback port.

~~~powershell
& $hatch pull nginx:1.31.10-alpine-otel
& $hatch dev demo nginx:1.31.10-alpine-otel 80 30
~~~

Open the printed address. If the browser cannot resolve the subdomain, use the printed 127.0.0.1 address. Hatch pauses the container after 30 seconds without open proxy connections and resumes it on the next connection. Pausing retains memory and stops all processes in the container, including background jobs. Ctrl+C removes the disposable container on a normal shutdown. Use this mode only for stateless development services.

## Everyday commands

~~~powershell
& $hatch builder start
& $hatch compose up -d
& $hatch native ps -a
& $hatch compose logs
& $hatch compose down
& $hatch builder stop
~~~

See [domains, sleep, HTTPS, insights and doctor](docs/gateway.md) for the optional gateway.

See the [command reference](docs/commands.md) for volume backups, project forks, idle services, the Node.js SDK and the optional Docker bridge. See [development and testing](docs/performance.md#development) to build and verify changes.
