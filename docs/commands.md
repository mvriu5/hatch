# Command reference

## Core commands

See [Hatch Core](core.md) for independent OCI loading, isolated execution and the PowerShell module.

| Command | Action |
| --- | --- |
| `hatch core build -t demo:v1 .` | Build a Linux amd64 image with Hatch Core. |
| `hatch core run -d --name core-demo demo:v1` | Create and start a detached container from the local catalog. |
| `hatch core run --rm busybox:1.37 echo ready` | Run a disposable job with networking disabled. |
| `hatch core login ghcr.io -u USER --password-stdin` | Log in to a [private registry](core.md#private-registries). `logout` removes the login. |
| `hatch core stop -t 5 core-demo` | Stop cleanly and kill after five seconds. |
| `hatch core compose watch` | Start a project and [sync edits](core.md#sync-edits-into-containers) into it. |
| `hatch core port core-demo` | Show loopback TCP mappings. |
| `hatch core clone core-source core-destination` | Copy a named volume to a fresh volume. Stop writers first. |
| `hatch core backup core-source snapshot1` | Create a local snapshot. |
| `hatch core restore snapshot1 core-new` | Restore a trusted snapshot into a fresh volume. |

Short commands such as `ps`, `images`, `inspect`, `create` and `rm` run in the worker of the Hatch daemon when it is active. Without a daemon, or with an older one, each call starts its own `wsl.exe`. Both ways give the same output.

## Native commands

The native and Core commands share a single runtime. Use `hatch core compose up -d` for [Rust Compose](core.md#compose-in-rust) and `hatch core network create --driver outbound core-net` for outbound IPv4 TCP and DNS. This is a preview of Docker-compatible workflows, not a full Docker Engine API implementation.

| Command | What it does |
| --- | --- |
| `hatch native run -d --name web IMAGE` | Start a Core workload from the local image catalog. |
| `hatch native start web` | Resolve a single container name through the worker and check its label against the reservation before starting it. Ambiguous hexadecimal names stay on the CLI path. |
| `hatch native ps --filter status=exited -q` | Show exited IDs, including containers whose stopped tasks have already been released. |
| `hatch native inspect --format='{{.State.Status}}' web db` | Print each container's state in argument order. |
| `hatch native ps -a` | List native containers. Use the same prefix for start, stop, exec, logs, stats, inspect and rm. |
| `hatch images`, `hatch pull IMAGE` | Manage native OCI images. Core pulls use anonymous registry access. |
| `hatch network create NAME` | Create a Core network. |
| `hatch volume create NAME` | Create local storage. |
| `hatch backup VOLUME SNAPSHOT` | Archive a local Hatch volume. Stop writers first for a consistent copy. |
| `hatch snapshots`, `hatch restore SNAPSHOT NEW_VOLUME` | List archives or restore to a new volume. |
| `hatch clone VOLUME NEW_VOLUME` | Copy data into a separate local volume. |
| `hatch builder status`, `hatch builder prune` | Report on-demand operation or clear native build mount caches. No daemon is required. |
| `hatch compose up -d` | Start a Core project. |
| `hatch fork PROJECT` | Start the current Compose file under another project name. Explicit volume names, bind mounts and fixed ports may still overlap. |
| `hatch sleep PROJECT`, `hatch wake PROJECT` | Stop or start that Compose project. `sleep plan` and `sleep enable` add an [automatic policy](gateway.md#sleep-and-wake). |
| `hatch gateway start`, `hatch domains list` | Serve [local domains](gateway.md#domains) such as `web.shop.localhost`. |
| `hatch https init` | Set up optional [local HTTPS](gateway.md#local-https). Trust stores change only with `--yes`. |
| `hatch insights [PROJECT] [--since 24h]` | Show [resource history](gateway.md#insights). Export it with `--json` or `--csv`. |
| `hatch rebuild SERVICE`, `hatch native watch SERVICE DIRECTORY` | Rebuild a service once or poll a source directory for changes and batch rebuilds. |
| `hatch doctor [--json]` | Check WSL, tools, the Core catalog, networking, storage, ports and certificates. [Repairs](gateway.md#doctor) need `--fix`. |

For Linux, use the static `hatch-linux` binary directly as root without the `native` prefix. For example, `/opt/hatch/hatch-core-linux ps -a` lists the same namespace. To run the optional Linux socket server, use `/opt/hatch/hatch-core-linux daemon`. Query it from another shell with `/opt/hatch/hatch-core-linux query tasks`. Windows starts its own worker over stdio.

## Windows service

~~~powershell
Start-Process -FilePath $hatch -ArgumentList daemon -WindowStyle Hidden
& $hatch client native
& $hatch client tasks
& $hatch client metrics
& $hatch client shutdown
~~~

The background process can keep WSL awake. The Windows pipe `wsl-inventory-v1` only accepts local connections from the current Windows user. The Linux worker tracks Core changes and caches inventories for up to two seconds. Read requests can retry a failed connection. Writes are never replayed automatically.

## Local SDK

The [Node.js module](../sdk/hatch.mjs) reads Hatch over a local pipe or socket without spawning a CLI process. No npm packages are required. Run this from the repository root while the daemon is up.

~~~js
import { query } from "./sdk/hatch.mjs"
console.table((await query("native")).items)
~~~

Use `await startNative(key)` from the same module to start a stopped container by full ID or unambiguous name without launching a CLI. The promise resolves after the worker replies. A name without a reservation may require the full ID. On timeout or disconnect inspect the current state before retrying. The SDK never replays a write.

## Core shortcuts

Use `hatch ps -a`, `hatch run -d --name web IMAGE`, and `hatch stop web` for Core. Use `hatch serve` for the [native API](api.md). The [storage commands](storage.md) include a safe prune preview.

### Optional Windows Docker CLI bridge

Build with `-DockerCompat`. For containers created by the old Docker-backed preview use `hatch docker managed ps` and `hatch docker managed stop NAME`.

Run `hatch docker serve` in a separate terminal. With a Windows Docker CLI installed, use an explicit endpoint for each command.

~~~powershell
$pipe = 'npipe:////./pipe/hatch-ubuntu'
docker -H $pipe ps -a
docker -H $pipe compose ls
~~~

The bridge grants the current Windows user access to the **entire Ubuntu Docker API**, including containers created outside Hatch. Compose requires the Windows Compose plugin. Bind mounts must use paths the Ubuntu engine can resolve. Press Ctrl+C to close the bridge. Diffy does not need it.
