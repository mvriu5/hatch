![Hatch for Windows and WSL 2. A chick peeks out of a shipping container next to a terminal showing running and stopped containers.](docs/images/hatch.svg)

# Hatch

Manage Linux containers from PowerShell or [Diffy](https://github.com/mvriu5/diffy) while Docker Desktop is closed. Hatch keeps connections to Docker Engine and containerd open inside Ubuntu on WSL 2, so repeated queries can skip launching a new WSL process.

[Quick start](#quick-start) · [Diffy integration](#diffy-integration) · [Commands](#commands) · [Benchmarks](#benchmarks) · [Development](#development)

## Quick start

Hatch is a Windows preview. You need Rust with the MSVC toolchain, PowerShell 7, and a WSL 2 distribution named **Ubuntu**. Inside Ubuntu, install Docker Engine, the Docker CLI, containerd, and Python 3. Configure Docker to start with Ubuntu. The default WSL user needs access to the Docker socket.

Check the backend from PowerShell with Docker Desktop closed.

~~~powershell
wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock info
~~~

If that fails, fix the Ubuntu installation before starting Hatch. Docker Desktop and Ubuntu have separate images, volumes, and containers. Hatch leaves the active Windows Docker context unchanged and does not migrate existing data.

~~~powershell
git clone https://github.com/mvriu5/hatch.git
cd hatch
cargo build --release --locked
$hatch = (Resolve-Path .\target\release\hatch.exe).Path
& $hatch status
Start-Process -FilePath $hatch -ArgumentList daemon -WindowStyle Hidden
~~~

Once the daemon is ready, list the Ubuntu containers and their current states.

~~~powershell
(& $hatch client inventory | ConvertFrom-Json).items |
    Format-Table Names, Image, State, Project
~~~

The daemon runs under your Windows account and can keep WSL awake. It does not register a Windows service or a login task. Run `& $hatch client shutdown` to stop it without stopping your containers.

## Diffy integration

The [Diffy patch](integrations/diffy.patch) adds a local inventory client and an optional startup hook. It targets the Windows build with the Ubuntu backend. If your checkout already includes this integration, skip the patch.

From the Hatch repository, point `$diffy` to a local Diffy checkout. Check compatibility before applying the patch.

~~~powershell
$diffy = '..\diffy'
$patch = (Resolve-Path .\integrations\diffy.patch).Path
git -C $diffy apply --check $patch
if ($LASTEXITCODE -eq 0) { git -C $diffy apply $patch }
~~~

Build Diffy using its own build instructions. Place `hatch.exe` beside the rebuilt `diffy.exe` in a trusted directory and enable Ubuntu in Diffy. The patched app looks for the `docker-ubuntu` marker in its configuration directory. On Windows this is usually `%APPDATA%\Diffy`, with `%APPDATA%\Gitboard` as a fallback for older installations.

Diffy reads names, states, ports, and Compose groups through Hatch. If the pipe is missing or the response takes longer than 1.2 seconds, Diffy queries the Ubuntu CLI instead. Stats, logs, images, volumes, and container actions still use Ubuntu Docker directly.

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

## How it works

- **Docker Engine** provides the container inventory and handles lifecycle changes. Keeping Docker in charge of writes preserves the state Diffy and Compose expect.
- **containerd** answers the gRPC Tasks/List request in the `moby` namespace. The client uses a Python relay running as root in Ubuntu to reach `/run/containerd/containerd.sock`. It leaves the socket permissions unchanged.
- **Windows named pipes** carry local requests. The daemon uses `wsl-inventory-v1` and the optional bridge uses `hatch-ubuntu`. Both restrict access to the current Windows user and reject remote clients. Neither opens a TCP port.

## Benchmarks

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

The [smoke test](scripts/smoke.ps1) requires the Windows Docker CLI and Compose plugin. Close any existing `hatch serve` process first. The [benchmark](scripts/benchmark.ps1) requires the Hatch daemon. Both use a local Ubuntu image and remove their own temporary containers.

~~~powershell
wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock pull nginx:1.31.10-alpine-otel
.\scripts\smoke.ps1
.\scripts\benchmark.ps1
~~~

Add `-CompareDesktop` with Docker Desktop running and the same image available there. To compare Docker and containerd over persistent connections, run `hatch bench`. It prints 51 samples in microseconds and stops if the running IDs differ.
