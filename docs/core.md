# Hatch Core

Core is an opt-in Rust backend for isolated, read-only workloads. Hatch manages the image catalog, container filesystems, lifecycle, logs and exit state. It calls crun for OCI execution. Loading a local OCI image and running it require neither Docker Desktop nor containerd.

## Setup

Use the [development build](performance.md#development) on Ubuntu amd64 in WSL 2 with the Hatch worker, Windows service and pinned crun installed. The image unpacker is only needed when adding an image. Hatch can use an existing `/usr/bin/umoci`. Otherwise run the following from the repository in PowerShell to extract Ubuntu's package into `/opt/hatch`.

```powershell
wsl -d Ubuntu -u root --exec sh scripts/install-core.sh
```

Only use trusted local images and layouts. The worker runs as root. Digest checking does not authenticate the image publisher. The following example assumes an OCI layout with a matching tag in its index. Supply the absolute path inside Ubuntu.

```powershell
hatch core load nginx:1.31.10-alpine-otel /path/to/oci-layout 1.31.10-alpine-otel
```

Alternatively, use `hatch core import nginx:1.31.10-alpine-otel` to copy a tagged image already present in the native namespace. This one-time conversion uses nerdctl and containerd. Neither command pulls from a registry.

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
- Keep the compatibility backend for Compose, published ports, bridge networks, host mounts, health checks and restart policies. Existing containers stay on their original backend. Installing Core does not migrate data or stop any shared services.

Run `wsl -d Ubuntu -u root --exec bash scripts/core-smoke.sh` with the example image loaded to check lifecycle operations with the containerd socket hidden in a private mount namespace.
