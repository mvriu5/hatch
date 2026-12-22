# Hatch Core

Fresh installations use Hatch Core, a Rust backend for isolated workloads with read-only root filesystems. Hatch manages the image catalog, container filesystems, lifecycle, logs and exit state. It calls crun for OCI execution. Loading a local OCI image and running it require neither Docker Desktop nor containerd.

## Standalone installation

On Windows x64 with Ubuntu amd64 in WSL 2, use the Rust MSVC toolchain, Git, PowerShell 7.3+, curl, iproute2 and Ubuntu package indexes. Run these commands in the repository. The default installer sets up the Rust worker, crun, umoci and Skopeo without downloading nerdctl, CNI or the containerd shim. It leaves any installed compatibility backend in place.

```powershell
rustup target add x86_64-unknown-linux-musl
.\scripts\build.ps1 -InstallUbuntu -CoreOnly
$h = (Resolve-Path .\target\release\hatch.exe).Path
& $h core pull docker.io/library/busybox:1.37
& $h core images
```

Short image names resolve against Docker Hub. Use a fully qualified reference for other public registries. The pull uses Skopeo with anonymous access, verified HTTPS and Linux amd64 selection. It stores the converted OCI layout in a private temporary directory and imports the unpacked image under the supplied name. The recorded digest describes the OCI copy. Registry manifest conversion can change that digest. Use trusted images. Only the pull step needs registry access.

For a dedicated inventory session run `hatch daemon --core-only` in the foreground with the regular daemon stopped. Check `hatch client metrics` for `coreOnly: true`. This worker skips containerd event subscriptions and lists only Core workloads on the native inventory and task endpoints. Docker requests and the compatibility gateway need the default daemon. On mixed installations, launch the daemon and Diffy with `HATCH_CORE_ONLY=1` in their environment to route native CLI operations and the inventory to Core together. Setting it in one shell does not change running processes. Clear the variable and restart both for the combined inventory. The Docker CLI bridge remains separate. Existing containers and volumes are never migrated implicitly.

The standalone CLI supports detached `run -d` and synchronous, network-disabled `run --rm` jobs. Diffy can use these for file listings and TAR transfers. Only a single regular Windows archive file under `/mnt` can be staged at `/archive.tar`. Export requires an empty file. Core supports `backup VOLUME SNAPSHOT`, `clone VOLUME NEW_VOLUME` and `restore SNAPSHOT NEW_VOLUME`. Stop writers before copying. Use trusted local snapshots.

Core development services must work with a read-only root and no capabilities. For example, the standard nginx configuration writes to `/var/cache/nginx` and fails in this mode. Existing mixed installations keep the original `dev` implementation. Use `-Legacy` on the installer only when you need the older containerd integration. The adapter uses containerd, ctr and CNI directly. See the [migration limits](roadmap.md#legacy-compatibility).

## Local builds

Install `buildkitd` and `buildctl` under `/usr/bin`, `/usr/local/bin` or `/opt/hatch/buildkit/bin`. The existing compatibility bundle also provides both executables. They are optional and the Core installer does not fetch them.

```powershell
hatch core build -t demo:v1 .
hatch core run -d --name core-demo demo:v1
hatch core logs core-demo
hatch core rm -f core-demo
```

Use a fresh tag and a local directory containing a Dockerfile. Hatch starts a temporary BuildKit OCI worker with crun, exports Linux amd64 to an OCI layout and imports the result directly. The worker and its temporary cache are removed after the build. BuildKit may use host networking during builds. Only use trusted build contexts and Dockerfiles. Runtime network policy applies to the resulting containers.

Compose accepts a local `build: ./directory` or `build.context` and builds missing images. Existing tags are reused. Choose a new tag after edits. Custom Dockerfile paths, build arguments and automatic rebuilds remain outside this subset. Use `bash scripts/core-build.sh` as WSL root for a local scratch build and volume clone test.

## Adding Core to an existing installation

Use the [development build](performance.md#development) on Ubuntu amd64 in WSL 2 with the Hatch worker, Windows service and pinned crun installed. The image unpacker is only needed when adding an image. Hatch can use an existing `/usr/bin/umoci`. Otherwise run the following from the repository in PowerShell to extract Ubuntu's package into `/opt/hatch`.

```powershell
wsl -d Ubuntu -u root --exec sh scripts/install-core.sh
```

Use `wsl -d Ubuntu -u root --exec sh scripts/install-registry.sh` to add anonymous registry pulls to an existing installation.

Only use trusted local images and layouts. The worker runs as root. Digest checking does not authenticate the image publisher. The following example assumes an OCI layout with a matching tag in its index. Supply the absolute path inside Ubuntu.

```powershell
hatch core load nginx:1.31.10-alpine-otel /path/to/oci-layout 1.31.10-alpine-otel
```

Alternatively, use `hatch core import nginx:1.31.10-alpine-otel` to copy a tagged image already present in the native namespace. This one-time conversion uses Ubuntu's `/usr/bin/ctr` and containerd. Neither command pulls from a registry.

## Run a test process

```powershell
hatch core images
$id = hatch core create --name core-demo --memory 64m nginx:1.31.10-alpine-otel sleep 180
hatch core start core-demo
hatch core running
hatch core exec $id echo hello
hatch core pause $id
hatch core unpause $id
hatch core inspect $id
hatch core logs $id
hatch core stop $id
hatch core wait $id
hatch core rm $id
```

Names start with `core-`. Use full IDs when working across backends. For repeated starts of an existing stopped container in PowerShell 7.3+, import the module once and use the pipe directly.

```powershell
Import-Module ./sdk/Hatch.psm1
Start-HatchContainer core-demo
```

### Private PowerShell session

Use a persistent Linux worker directly from PowerShell 7.3+ to avoid launching another Windows CLI process for each operation. No Windows Hatch service or containerd is needed in this mode. The session keeps `wsl.exe` and one Linux worker running while open. It uses the installed Ubuntu worker as root and the shared Core catalog. Closing it leaves containers running.

```powershell
Import-Module ./sdk/Hatch.psm1
Open-HatchCore
try {
    Start-HatchContainer core-demo
    Get-HatchCore
    Stop-HatchCoreContainer core-demo
} finally {
    Close-HatchCore
}
```

Create the example container first. Use `-Kill` for immediate termination. Without an open private session, `Start-HatchContainer` continues to use the regular Windows named pipe. A disconnected start request is never automatically repeated.

## Compose in Rust

Save this as `compose.yaml` in a new directory. The extension selects Core for `hatch compose` on mixed installations. Docker Compose ignores the extension. Use `hatch core compose` to explicitly choose Core with any supported file. With the compatibility backend absent, `hatch compose` selects Core automatically.

```yaml
name: demo
x-hatch: core
services:
  web:
    image: busybox:1.37
    command: [sh, -c, 'echo hello >/data/index.html; exec httpd -f -p 8080 -h /data']
    volumes: [site:/data]
    ports: ["127.0.0.1:8181:8080"]
  client:
    image: busybox:1.37
    depends_on: [web]
    command: [sleep, "300"]
volumes:
  site: {}
networks:
  default: {internal: false}
```

```powershell
hatch core compose config
hatch core compose up -d
hatch core compose ps
hatch core exec core-demo-client-1 wget -qO- http://web:8080/
hatch core compose down
```

Core pulls missing images anonymously. It starts up to four services at a time in dependency order. Dependencies wait for process start, without application readiness checks. Service names resolve through a generated hosts file. Repeating `up -d` reuses containers. Use `down` before applying changes to the file. This removes project containers and their bridge and preserves named volumes such as `core-demo-site`.

Use `-f FILE` and `-p PROJECT` before the verb. Other verbs are `start`, `restart`, `stop` and `logs`. The preview accepts one file, a list-form command, environment values, named volumes, loopback TCP ports, memory limits and simple dependencies. Roots are read-only and capabilities are dropped. Advanced builds, interpolation, profiles, custom networks and health-based dependencies require the compatibility backend. Project names must be unique. Keep the file available for lifecycle commands.

## Outbound traffic

The default Core bridge stays private. To opt into outbound traffic, set `networks.default.internal` to `false` as above or use `hatch core network create --driver outbound core-net`. Ubuntu must provide iproute2 and iptables. Hatch sets a route and TCP redirect rules inside the container network namespace only. The Rust relay supports public IPv4 TCP and forwards UDP DNS to the WSL resolver. It excludes private and link-local TCP destinations outside the project bridge. IPv6 transport and general outbound UDP are unsupported. The relay reserves loopback TCP port 15001 and DNS at 127.0.0.11.

Run `HATCH_TEST_INTERNET=1 bash scripts/core-compose.sh` as Ubuntu root with BusyBox 1.37 loaded. The test hides the containerd socket and compatibility tools in a private mount namespace. Omit the variable for an offline check.

## Internal bridges and published TCP ports

```powershell
hatch core network create --driver bridge core-demo-net
$id = hatch core create --network core-demo-net -p 127.0.0.1:18080:8080 docker.io/library/busybox:1.37 sh -c 'echo hello >/dev/shm/index.html; exec httpd -f -p 8080 -h /dev/shm'
hatch core start $id
curl.exe http://127.0.0.1:18080/
hatch core inspect $id
hatch core rm -f $id
hatch core network rm core-demo-net
```

Each bridge gets its own Linux network namespace with a private switch and a separate 10.89.0.0/24 subnet. Each attached container gets a veth pair and a stable address for its lifetime. Other members connect by IP to applications listening on the bridge interface. No host routes, firewall rules, external routing or DNS are configured. Stopped containers reserve their addresses until removal.

The Rust monitor forwards up to 32 local TCP ports per container. Use `-p HOST:CONTAINER` or `-p 127.0.0.1:HOST:CONTAINER`. Both bind only WSL loopback. Windows access requires WSL localhost forwarding. It may take a few seconds for Windows to pick up a new listener. Retry the connection or wait for an application health check before sending traffic. The proxy connects to loopback inside the endpoint namespace, so the application must accept loopback connections. A busy port fails startup. The monitor releases listeners on exit. Test with `bash scripts/core-bridge.sh` as WSL root after adding `busybox:1.37` under that short local name.

## Private networks and volumes

Core manages named resources in Rust. The network driver uses Ubuntu's `iproute2` to create a Linux network namespace with loopback enabled. Containers in one network share localhost and the port space. Use separate networks for different trust boundaries. No bridge, host route, DNS service or published port is created. The default remains `--network none`. The next start after a WSL shutdown restores the named namespace.

Create the resources first. This example assumes `busybox:1.37` has been loaded into Core.

```powershell
hatch core network create core-lab
hatch core volume create core-files
$web = hatch core create --network core-lab -v core-files:/data busybox:1.37 sh -c 'echo hello >/data/index.html; exec httpd -f -p 8080 -h /data'
$reader = hatch core create --network core-lab -v core-files:/data:ro busybox:1.37 sleep 180
hatch core start $web
hatch core start $reader
hatch core exec $reader wget -qO- http://127.0.0.1:8080/
hatch core network inspect core-lab
hatch core volume inspect core-files
hatch core rm -f $reader
hatch core rm -f $web
hatch core network rm core-lab
```

Volumes start empty and survive container removal. Mounts use `nodev,nosuid,noexec` and support `:ro` and `:rw`. Paths must be absolute directories without symlinks or overlapping mounts. Core rejects host bind sources and protected destinations. A stopped container still holds its references. Run `hatch core volume ls` to see stored volumes. `hatch core volume rm core-files` permanently deletes the example data.

Use distinct names across backends. Diffy can list mount associations through the shared inventory. Manage Core resources through `hatch core`. Docker volume backup, restore and Compose workflows remain on their existing backend. Run `wsl -d Ubuntu -u root --exec bash scripts/core-resources.sh` for the isolated HTTP and persistence tests.

## Limits and storage

- By default each container has a private network namespace with no external networking, a read-only root, dropped capabilities, seccomp and no new privileges. Use `-e KEY=value` to override an environment variable.
- Core keeps images and container copies in `/var/lib/hatch/core` and runtime state in `/run/hatch-core`. Creating a container copies the root filesystem. When reflinks are unavailable this costs a full copy in disk space and time. Removing an image with `hatch core rmi IMAGE` preserves existing containers. Combined logs have no rotation.
- Diffy uses the shared Hatch inventory. Core supports basic lifecycle actions and a subset of inspect templates and statistics. Core does not expose a Docker Engine socket.
- Keep the compatibility backend for advanced Compose options, general UDP, host mounts, health checks and restart policies. Existing containers stay on their original backend. Installing Core does not migrate data or stop any shared services.

Run `wsl -d Ubuntu -u root --exec bash scripts/core-smoke.sh` with the example image loaded to check lifecycle operations with the containerd socket hidden in a private mount namespace.
