![Hatch — Linux containers on Windows](docs/images/hatch.svg)

# Hatch

Run a Compose project, inspect its containers in Diffy and leave Docker Desktop closed. Hatch connects a Windows CLI to a Rust worker in Ubuntu on WSL 2. The worker uses containerd, nerdctl, CNI and BuildKit.

**Preview** · [Install](#quick-start) · [Diffy](#diffy-integration) · [CLI reference](docs/commands.md) · [Roadmap](docs/roadmap.md)

| Choose a workflow | Where containers live | Requires dockerd |
| --- | --- | --- |
| `hatch native ps -a` and Diffy | Hatch's own containerd namespace | No |
| `hatch ps` and `hatch client inventory` | Ubuntu Docker | Yes |

Existing Docker containers stay in their original engine. Hatch supports common Docker workflows. Some Engine API and Compose features are still missing.

## Windows benchmarks

![Start a stopped container and list running IDs from Windows across four backends, in milliseconds](docs/images/benchmarks.svg)

Each run starts a pre-created container, requests running IDs and verifies that the container appears. Times include Windows CLI launch and end when each command returns. Engines are warm. Application readiness and WSL boot are outside this test.

**Hatch native** uses containerd in the Hatch namespace. **Hatch + Docker** uses the Hatch daemon with Ubuntu Docker. **Docker in WSL 2** invokes the Linux Docker CLI through wsl.exe. Docker Desktop uses its Windows CLI with the desktop-linux context.

[Raw samples](docs/benchmarks.json) · [Method and reproduction](docs/performance.md)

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

## Everyday commands

~~~powershell
& $hatch builder start
& $hatch compose up -d
& $hatch native ps -a
& $hatch compose logs
& $hatch compose down
& $hatch builder stop
~~~

See the [command reference](docs/commands.md) for volume backups, project forks, idle services, the Node.js SDK and the optional Docker bridge. See [development and testing](docs/performance.md#development) to build and verify changes.
