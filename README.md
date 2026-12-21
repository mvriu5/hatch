![Hatch for Windows and WSL 2. A chick peeks out of a shipping container next to a terminal showing running and stopped containers.](docs/images/hatch.svg)

# Hatch

Run Linux containers from Windows with Docker Desktop closed. The native backend uses containerd in Ubuntu on WSL 2 and works with **dockerd stopped**. A separate compatibility path is available for existing Docker projects.

[Quick start](#quick-start) · [Diffy](#diffy-integration) · [Native commands](#native-commands) · [Measurements](#measurements) · [Roadmap](docs/roadmap.md)

## Quick start

This preview targets Windows x64 with PowerShell 7.3+, Rust stable (MSVC), Git, and a WSL 2 distribution named **Ubuntu** with systemd, curl, tar, iptables, containerd, ctr and runc. The current version was tested on Ubuntu 24.04 with containerd 2.4.3. The native runtime does not require Docker Desktop or Python.

~~~powershell
git clone https://github.com/mvriu5/hatch.git
cd hatch
rustup target add x86_64-unknown-linux-musl
.\scripts\build.ps1 -InstallUbuntu
$hatch = (Resolve-Path .\target\release\hatch.exe).Path
& $hatch doctor
& $hatch native ps -a
~~~

Review the [installer](scripts/install-tools.sh) before running it. It checks a pinned archive digest and installs nerdctl, CNI plugins, BuildKit and the Rust worker under `/opt/hatch`. No system Docker packages are replaced. The worker uses the existing containerd socket, a separate `hatch` namespace and data under `/var/lib/hatch`. Native operations run as **WSL root**. Only run trusted projects, images and build contexts. Namespaces separate inventories but share the host kernel and containerd daemon.

Start a disposable web server using a free loopback port.

~~~powershell
& $hatch pull nginx:1.31.10-alpine-otel
& $hatch dev demo nginx:1.31.10-alpine-otel 80 30
~~~

Open the printed address. If the browser cannot resolve the subdomain, use the printed 127.0.0.1 address. Hatch pauses the container after 30 seconds without open proxy connections and resumes it on the next connection. Pausing retains memory and stops all processes in the container, including background jobs. Ctrl+C removes the disposable container on a normal shutdown. Use this mode only for stateless development services.

## Diffy integration

Diffy's container page uses **Hatch only**. Without Hatch, the page shows a single [Get Hatch on GitHub](https://github.com/mvriu5/hatch) link. There is no automatic switch to Docker Desktop, a Docker context or Ubuntu Docker. Other Diffy features stay available.

The [integration patch](integrations/diffy.patch) targets Diffy commit `4f51fb0`. Skip it if your copy already includes Hatch support. From the Hatch checkout, run the following in PowerShell.

~~~powershell
$diffy = '..\diffy'
$patch = (Resolve-Path .\integrations\diffy.patch).Path
git -C $diffy apply --check $patch
if ($LASTEXITCODE -eq 0) { git -C $diffy apply $patch }
~~~

Build Diffy using its own instructions. Place `hatch.exe` beside `diffy.exe` or in `%LOCALAPPDATA%\Hatch`. Keep both locations trusted. On first opening the Hatch page, Diffy starts the user daemon and reads native inventory over a local named pipe. The Hatch CLI handles actions, logs, stats, images, volumes, and inventory if the pipe is unavailable. The Docker compatibility inventory is intentionally separate. To reuse a locally cached image from the Docker containerd store, run `hatch native import-docker docker.io/library/nginx:1.31.10-alpine-otel`. This copies the image reference, not running containers or volumes.

## Native commands

Run `hatch native help` for the full command list. The native CLI delegates OCI execution and Compose operations to nerdctl. This is a preview of Docker-compatible workflows, not a full Docker Engine API implementation.

| Command | What it does |
| --- | --- |
| `hatch native run -d --name web IMAGE` | Run an image in Hatch. Standard nerdctl flags include memory and CPU limits, restart policies, health checks and port mappings. |
| `hatch native ps -a` | List native containers. Use the same prefix for start, stop, exec, logs, stats, inspect and rm. |
| `hatch images`, `hatch pull IMAGE` | Manage native OCI images. Use `hatch native login` for a private registry. |
| `hatch network create NAME` | Create a CNI network for native containers. |
| `hatch volume create NAME` | Create local storage. |
| `hatch backup VOLUME SNAPSHOT` | Archive a local Hatch volume. Stop writers first for a consistent copy. |
| `hatch snapshots`, `hatch restore SNAPSHOT NEW_VOLUME` | List archives or restore to a new volume. |
| `hatch clone VOLUME NEW_VOLUME` | Copy data into a separate local volume. |
| `hatch builder start`, `hatch build -t TAG .` | Start a transient BuildKit service and build a Dockerfile. Use `hatch builder stop` when finished. |
| `hatch compose up -d` | Start a Compose project in the current directory. |
| `hatch fork PROJECT` | Start the current Compose file under another project name. Explicit volume names, bind mounts and fixed ports may still overlap. |
| `hatch sleep PROJECT`, `hatch wake PROJECT` | Stop or start that Compose project. |
| `hatch rebuild SERVICE`, `hatch native watch SERVICE DIRECTORY` | Rebuild a service once or poll a source directory for changes and batch rebuilds. |
| `hatch doctor` | Check binary paths, optional sockets and runtime versions. |

For Linux, use the static `hatch-linux` binary directly as root without the `native` prefix. For example, `/opt/hatch/hatch-linux ps -a` lists the same namespace. To run the optional Linux socket server, use `/opt/hatch/hatch-linux daemon`. Query it from another shell with `/opt/hatch/hatch-linux query tasks`. Windows starts its own worker over stdio.

## Windows service

~~~powershell
Start-Process -FilePath $hatch -ArgumentList daemon -WindowStyle Hidden
& $hatch client native
& $hatch client tasks
& $hatch client metrics
& $hatch client shutdown
~~~

The background process can keep WSL awake. The Windows pipe `wsl-inventory-v1` only accepts local connections from the current Windows user. The Linux worker subscribes to containerd events and caches inventories for up to two seconds. Read requests can retry a failed connection. Writes are never replayed automatically.

## Local SDK

The [Node.js module](sdk/hatch.mjs) reads Hatch over a local pipe or socket without spawning a CLI process. No npm packages are required. Run this from the repository root while the daemon is up.

~~~js
import { query } from "./sdk/hatch.mjs"
console.table((await query("native")).items)
~~~

## Measurements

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

Run [measure-pipe.ps1](scripts/measure-pipe.ps1) with the Windows daemon active. Run [measure-native.sh](scripts/measure-native.sh) with the Linux socket server active and [measure-wake.sh](scripts/measure-wake.sh) with the test image preloaded. The native smoke test uses a temporary Compose project and local test volumes. The older Docker measurements below refer to version 0.3.

## Docker compatibility

The following original Windows commands operate on **Ubuntu Docker**, independently of Diffy. They need a working Docker service in Ubuntu, the Linux Docker CLI and permission to use its Unix socket. `hatch client inventory` returns the compatibility inventory. Use `hatch client native` for Diffy's inventory.

## Commands

Run these with `hatch.exe` on your PATH or use the PowerShell variable from the quick start.

| Command | Purpose |
| --- | --- |
| `hatch status` | Check the Ubuntu engine and report connection time. |
| `hatch daemon` | Keep Docker and containerd connections open until shutdown. |
| `hatch client inventory` | Return a JSON inventory of all Ubuntu Docker containers. |
| `hatch client running` | List running task IDs through the daemon. |
| `hatch client start ID` | Start a Hatch-managed container by its full 64-character ID. |
| `hatch client shutdown` | Stop the background process. |
| `hatch tasks` / `hatch running` | Query containerd directly for task details or running IDs. |
| `hatch watch` | Refresh task details every two seconds until Ctrl+C. |
| `hatch ps` | List Hatch-managed containers, including stopped ones. |
| `hatch run NAME IMAGE [COMMAND ...]` | Create and start a restricted test container from a local image. |
| `hatch start NAME` / `hatch stop NAME` / `hatch rm NAME` | Manage a container created by Hatch. Stop it before removal. |

### Try a disposable container

~~~powershell
wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock pull alpine:3.22
& $hatch run hatch-demo alpine:3.22 sleep 60
& $hatch ps
& $hatch stop hatch-demo
& $hatch rm hatch-demo
~~~

Hatch preserves the image entrypoint. The test container has no network, a read-only root filesystem, no Linux capabilities, and no new privileges. Volumes declared by the image can persist after removal. Management commands recognize the Hatch label and the original preview label. Labels are an ownership convention, not an access control mechanism.

### Optional Windows Docker CLI bridge

Run `hatch serve` in a separate terminal. With a Windows Docker CLI installed, use an explicit endpoint for each command.

~~~powershell
$pipe = 'npipe:////./pipe/hatch-ubuntu'
docker -H $pipe ps -a
docker -H $pipe compose ls
~~~

The bridge grants the current Windows user access to the **entire Ubuntu Docker API**, including containers created outside Hatch. Compose requires the Windows Compose plugin. Bind mounts must use paths the Ubuntu engine can resolve. Press Ctrl+C to close the bridge. Diffy does not need it.

## Version 0.3 Docker measurements

A local Windows test used the same pre-created container image and command for each backend. The table shows median wall time over nine runs after one warm-up, including CLI startup.

| Windows invocation | Start a container | List running IDs |
| --- | ---: | ---: |
| Docker Desktop CLI | 205.11 ms | 101.95 ms |
| Ubuntu Docker CLI via WSL | 272.02 ms | 183.53 ms |
| Hatch without the daemon | 296.75 ms | 181.94 ms |
| **Hatch with the daemon** | **160.30 ms** | **22.63 ms** |

Start time ends when the command returns. It excludes application readiness. Each run checks that the running list contains the expected ID. The ID query does less work than refreshing the full Diffy dashboard.

In separate startup tests, Docker Desktop took **13.91 s** to return its first inventory of 29 containers. Starting containerd, Docker Engine, and Hatch in an already running Ubuntu distribution took **2.04 s** for 18 containers. Each was measured once. Starting only Hatch with Ubuntu Docker ready took **0.29 s** across five starts (median). Windows and WSL stayed up throughout. The different starting conditions limit direct comparison.

## Development

~~~powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
~~~

The [smoke test](scripts/smoke.ps1) requires the Windows Docker CLI and Compose plugin. Close any existing `hatch serve` process first. The [benchmark](scripts/benchmark.ps1) requires the Hatch daemon and Ubuntu Docker. Both use a local Ubuntu image and remove their own temporary containers.

~~~powershell
wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock pull nginx:1.31.10-alpine-otel
.\scripts\smoke.ps1
.\scripts\benchmark.ps1
~~~

Add `-CompareDesktop` with Docker Desktop running and the same image available there. To compare Docker and containerd over persistent connections, run `hatch bench`. It prints 51 samples in microseconds and stops if the running IDs differ.
