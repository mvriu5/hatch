# Hatch Core

Fresh installations use Hatch Core, a Rust backend for isolated workloads with read-only root filesystems by default. Hatch manages the image catalog, container filesystems, lifecycle, logs and exit state. It calls crun for OCI execution. Loading a local OCI image and running it require neither Docker Desktop nor containerd.

## Standalone installation

On Windows x64 with Ubuntu amd64 in WSL 2, use the Rust MSVC toolchain, Git, PowerShell 7.3+, curl, iproute2 and Ubuntu package indexes. Run these commands in the repository. The default installer sets up the Rust worker, crun, umoci and Skopeo without downloading nerdctl, CNI or the containerd shim. Use the [side-by-side installer](migration.md) if an existing installation still owns containerd workloads.

```powershell
rustup target add x86_64-unknown-linux-musl
.\scripts\build.ps1 -InstallUbuntu -CoreOnly
$h = (Resolve-Path .\target\release\hatch.exe).Path
& $h core pull docker.io/library/busybox:1.37
& $h core images
```

Short image names resolve against Docker Hub. Use a fully qualified reference for other registries and [log in](#private-registries) for private ones. The pull uses Skopeo with verified HTTPS and Linux amd64 selection. It stores the converted OCI layout in a private temporary directory and imports the unpacked image under the supplied name. The recorded digest describes the OCI copy. Registry manifest conversion can change that digest. Use trusted images. Only the pull step needs registry access.

Use `hatch daemon --core-only` to disable Docker operations on the inventory pipe. Both daemon modes serve the Core inventory. The explicit Docker CLI bridge is separate.

The standalone CLI supports detached `run -d` and synchronous, network-disabled `run --rm` jobs. Diffy can use these for file listings and TAR transfers. Only a single regular Windows archive file under `/mnt` can be staged at `/archive.tar`. Export requires an empty file. Core supports `backup VOLUME SNAPSHOT`, `clone VOLUME NEW_VOLUME` and `restore SNAPSHOT NEW_VOLUME`. Stop writers before copying. Use trusted local snapshots.

New Core services default to a read-only root and no capabilities. Use `--writable` for a private writable container root, or `read_only: false` in Compose. See [migration](migration.md) for the supported transition.

### Private registries

```powershell
$env:REGISTRY_TOKEN | hatch core login ghcr.io -u USER --password-stdin
hatch core pull ghcr.io/USER/app:1
hatch core logout ghcr.io
```

Without `--password-stdin`, Hatch asks for the password. Passwords on the command line are rejected. Omit the registry for Docker Hub. Pulls, builds and Compose use the login. It is stored unencrypted in `/var/lib/hatch/core/auth/config.json`, readable by Ubuntu root only. Use a token with read access.

### Stopping containers

`stop` sends the image's stop signal and waits up to 10 seconds before it kills the container. Change this with `stop -t SECONDS` or `--stop-timeout` and `--stop-signal` at creation. A program that runs as the first process ignores TERM unless it handles the signal. `--init` starts a small process in front of it that passes signals on and cleans up finished child processes. `-i` keeps standard input open for programs that exit at the end of their input.

### Images that start as root

Many official images start as root, change file ownership and then switch to a service user. The default settings block this. For example, nginx and Postgres exit with `chown: Operation not permitted`. Grant only what the image needs, or Docker's default set at once.

```powershell
hatch core run -d --writable --cap-add CHOWN --cap-add SETUID --cap-add SETGID nginx:1.31.10-alpine-otel
hatch core run -d --writable --cap-add DEFAULT nginx:1.31.10-alpine-otel
```

`--cap-add` accepts the 14 capabilities in Docker's default set. Broader ones such as `SYS_ADMIN` are rejected. `--cap-drop NAME` removes one from `DEFAULT`. Seccomp and no-new-privileges stay active. Use `--user USER[:GROUP]` to run as another user from the image or a numeric ID. `--entrypoint`, `--workdir` and `--tmpfs` are also available.

## Local builds

Install `buildkitd` and `buildctl` under `/usr/bin`, `/usr/local/bin` or `/opt/hatch/buildkit/bin`. The optional `-WithBuildKit` installer flag downloads pinned BuildKit tools.

```powershell
hatch core build -t demo:v1 .
hatch core run -d --name core-demo demo:v1
hatch core logs core-demo
hatch core rm -f core-demo
```

Use a local directory containing a Dockerfile. `-f FILE`, `--build-arg KEY=value` and `--target STAGE` are supported. Hatch starts a temporary BuildKit OCI worker with crun, exports Linux amd64 to an OCI layout and imports the result directly. The worker stops after the build. Its cache stays in `/var/lib/hatch/core/cache` so that the next build only repeats changed steps. BuildKit limits it to about 10 GB. Building an existing tag moves the tag. Containers keep the image they were created from. One build runs at a time. BuildKit may use host networking during builds. Only use trusted build contexts and Dockerfiles. Runtime network policy applies to the resulting containers.

Compose accepts `build: ./directory` or a mapping with `context`, `dockerfile`, `args` and `target`. It builds missing images and rebuilds when these settings change. Run `up -d --build` after editing source files. An unchanged result keeps the running container.

Pulled layers are cached as well, up to 5 GB. `hatch core cache` prints both sizes and `hatch core cache prune` deletes them.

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

`hatch core import IMAGE DIRECTORY TAG` accepts the same local OCI layout. Use `hatch core pull IMAGE` for a registry.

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

Use unambiguous names or full IDs. Hexadecimal prefixes of 12 or more characters must be unique. For repeated starts of an existing stopped container in PowerShell 7.3+, import the module once and use the pipe directly.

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

Save this as `compose.yaml` in a new directory. The optional extension identifies Core projects. Docker Compose ignores the extension. Use `hatch core compose` to explicitly choose Core with any supported file. With the compatibility backend absent, `hatch compose` selects Core automatically.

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

Core pulls missing images. Each service starts as soon as its own dependencies are ready, with up to four starts at a time. Service names and network aliases resolve through a generated hosts file.

Repeating `up -d` compares every service with its running container. Only services with changed settings or a new image are stopped and recreated. `up -d SERVICE` limits this to a service and its dependencies. Services that disappeared from the file keep running until you add `--remove-orphans`. `down` stops and removes project containers and their networks and preserves volumes such as `core-demo-site`. `down -v` also **deletes the project's volumes**.

`stop` and `down` stop dependent services first and unrelated ones at the same time. Each service gets its `stop_grace_period`, 10 seconds by default. Use `init: true` for commands that ignore TERM, or `-t SECONDS` after `stop`, `restart` or `down` for a shorter wait.

Repeat `-f FILE` to combine files. Later files override earlier ones with Compose's merge rules. Without `-f`, Core also reads `compose.override.yaml` next to `compose.yaml`.

Use `-f FILE`, `-p PROJECT`, `--env-file FILE` and `--profile NAME` before the verb. Other verbs are `start`, `restart`, `stop` and `logs [-f] [--tail N] [SERVICE]`. Unknown keys are errors.

| Area | Supported |
| --- | --- |
| Process | `command` and `entrypoint` as list or string, `user`, `working_dir`, `cap_add`, `cap_drop`, `init`, `stdin_open`, `stop_signal`, `stop_grace_period` |
| Networks | several `networks` per service, `aliases`, `internal` |
| Development | `develop.watch` with `sync`, `restart`, `sync+restart` and `rebuild` |
| Variables | `.env`, `env_file`, `environment`, `$VAR`, `${VAR:-default}`, `${VAR:?message}`, `${VAR:+value}` |
| Files | named volumes, bind mounts such as `./src:/app`, unnamed volumes such as `/app/node_modules`, long mount syntax, `tmpfs` |
| Selection | `profiles`, `--profile`, `COMPOSE_PROFILES` |
| Reuse | YAML anchors, merge keys and `x-` extensions |

Variables come from Ubuntu's environment first, then from `.env`. Variables of your PowerShell session are not passed on. Bind mounts resolve relative to the Compose file. Missing directories inside the project are created. System paths such as `/etc` and `/run` cannot be mounted. A mounted Windows folder works, but file access is slower than inside Ubuntu. Volumes that an image declares are created automatically as `core-PROJECT-SERVICE-PATH`.

Set `x-hatch: compatible` to run a file written for Docker. Its services then get a writable root and Docker's default capabilities unless they set `read_only: true` or `cap_drop: [ALL]`. Use it for trusted images only.

```yaml
x-hatch: compatible
services:
  db:
    image: postgres:16-alpine
    environment: {POSTGRES_PASSWORD: "${DB_PASSWORD:-local}"}
    healthcheck: {test: pg_isready -U postgres}
```

Core supports `restart`, `healthcheck` with `CMD` or `CMD-SHELL`, and `depends_on` with `service_started`, `service_healthy` or `service_completed_successfully`. Dependency waits time out after 180 seconds. Until the first regular interval has passed, Core probes more often to notice a healthy service early. Failed early probes do not count. Secrets and configs require Docker Compose. Project names must be unique. Keep the file available for lifecycle commands.

### Separate networks

```yaml
services:
  proxy: {image: "nginx:1.31.10-alpine-otel", networks: [front]}
  app: {image: "demo:v1", networks: [front, back]}
  db: {image: "postgres:16-alpine", networks: {back: {aliases: [store]}}}
networks:
  front: {internal: false}
  back:
```

Services only reach each other through a network they share. Here `proxy` cannot connect to `db`. Networks are private unless you set `internal: false`. Changing a network recreates its members only.

### Sync edits into containers

```yaml
services:
  app:
    build: .
    read_only: false
    develop:
      watch:
        - {action: sync, path: ./src, target: /app/src, ignore: ["*.log"]}
        - {action: rebuild, path: ./package.json}
```

`hatch core compose watch` starts the services and copies later edits into them until you press Ctrl+C. The files end up in the container's own filesystem, so programs read them faster than through a mounted Windows folder. Syncing needs a writable target. Hatch scans the folders about three times a second, or less often if a scan is slow. Ignore large folders such as `node_modules`. A rule covers up to 50,000 files. Edits made before `watch` starts are not copied.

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

Each bridge gets its own Linux network namespace with a private switch and a 10.89.0.0/24 subnet, or another one with `--subnet 10.89.N.0/24`. Each attached container gets a veth pair and a stable address for its lifetime. Other members connect by IP to applications listening on the bridge interface. No host routes, firewall rules, external routing or DNS are configured. Stopped containers reserve their addresses until removal.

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

Volumes start empty and survive container removal. An empty volume takes over the owner and mode of its directory in the image. Volume mounts use `nodev,nosuid,noexec` and support `:ro` and `:rw`. Bind mounts with an absolute source path use `nodev,nosuid`. Destinations must be absolute paths without symlinks. Core rejects system directories as bind sources and protected destinations. A stopped container still holds its references. Run `hatch core volume ls` to see stored volumes. `hatch core volume rm core-files` permanently deletes the example data.

Use distinct names across backends. Diffy can list mount associations through the shared inventory. Manage Core resources through `hatch core`. Docker volume backup, restore and Compose workflows remain on their existing backend. Run `wsl -d Ubuntu -u root --exec bash scripts/core-resources.sh` for the isolated HTTP and persistence tests.

## Limits and storage

- By default each container has a private network namespace with no external networking, a read-only root, dropped capabilities, seccomp and no new privileges. Use `-e KEY=value` to override an environment variable.
- Images share identical layers on disk. A pull only unpacks layers that are missing. Hatch checks every layer against the digest in the image and deletes it with the last image or container that uses it. Images from older versions stay unpacked separately until you pull or build them again. Older workers cannot use images in the new format. Images with unusual layers, or more than 100, are still unpacked as a whole.
- Core keeps images and container copies in `/var/lib/hatch/core` and runtime state in `/run/hatch-core`. A container only stores its changes above the shared image. The overlay mount exists in the private mount namespace of the container and ends with it. Filesystems without overlay support fall back to a full copy. Containers created by older versions keep their copy. Removing an image with `hatch core rmi IMAGE` preserves existing containers. Its files are deleted with the last of them.
- Logs rotate at 10 MiB and keep one older part. Change this with `--log-max-size SIZE`. Follow a log with `hatch core logs -f [--tail N] NAME`.
- Diffy uses the shared Hatch inventory. Core supports basic lifecycle actions and a subset of inspect templates and statistics. Core does not expose a Docker Engine socket.
- Use `--restart no|always|unless-stopped|on-failure[:N]` and `--health-cmd`, `--health-interval`, `--health-timeout` and `--health-retries` for supervised services. Duration flags take integer ms, s or m. Manual stops cancel automatic restart. After a WSL restart, the worker resumes containers with `always` or `unless-stopped` that were running before. This happens when the Hatch daemon or a private session starts. Containers last started by an older version have to be started once first. Test with `bash scripts/core-policy.sh`.
- Use Docker Compose for advanced Compose options and general UDP. Existing containers stay on their original backend. Installing Core does not migrate data or stop any shared services.

Run `wsl -d Ubuntu -u root --exec bash scripts/core-smoke.sh` with the example image loaded to check lifecycle operations with the containerd socket hidden in a private mount namespace.
