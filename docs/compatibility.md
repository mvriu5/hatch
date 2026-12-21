# Native workflows and Docker clients

## Hatch Native

```powershell
hatch native follow
hatch network endpoints
hatch compose start-parallel demo web worker
```

- `follow` emits the initial inventory, then newline-delimited JSON snapshots on containerd events. It coalesces bursts for 60 ms and reconciles every 30 seconds. Snapshot construction still uses nerdctl. The worker caches encoded replies and invalidates them on events and local writes. Linux caches inventory for up to two seconds and native tasks for up to 100 ms. A Windows reader can reuse the last reply for an additional 10 ms between writes. Use a fresh inspect for decisions that require the current state.
- `network endpoints` reads TCP listeners from Linux network namespaces and checks task identity against containerd twice. It excludes host networking. A listener may be bound to loopback or shared by containers in one namespace. This command does not publish ports or change CNI.
- `start-parallel` starts existing, independent services by exact project and service labels. It validates the selection first, skips running containers, and starts up to four at once through containerd with a nerdctl fallback. It does not parse dependencies or wait for readiness. Use ordinary Compose for builds, ordered starts, migrations and health checks. On failure, inspect already started services before retrying.

## Docker clients on Windows

Ubuntu Docker must be running. Install the Windows Docker CLI and the Compose and Buildx plugins. Start `hatch serve` in another terminal. Its local user-only named pipe grants full access to the Ubuntu Docker daemon. Keep it open only for trusted local clients.

```powershell
hatch docker info
hatch docker compose up -d --wait
hatch docker buildx build --load -t app:dev .
hatch docker login registry.example.com
hatch docker pull registry.example.com/team/app:dev
```

The wrapper sets the endpoint and Docker configuration for the child process. The default Docker context is unchanged. It uses `%LOCALAPPDATA%\Hatch\docker\config.json` and the Windows wincred helper. Credentials for the same registry can be shared with other wincred clients. Use interactive login or `--password-stdin`. Native registry credentials remain separate. To copy an authenticated image into Native, pull through the wrapper and use the migration script with `-FromBridge`.

For external clients set the following only in a dedicated shell with no conflicting Docker context or TLS overrides.

```powershell
# Docker CLI and Dev Containers
$env:DOCKER_HOST = 'npipe:////./pipe/hatch-ubuntu'
# Node Testcontainers 12.2.3, whose URL parser removes /./
$env:DOCKER_HOST = 'npipe:////.\pipe\hatch-ubuntu'
```

Docker API requests go to Ubuntu Docker. These clients do not manage Hatch Native containers. A bind mount must refer to a path visible to the Ubuntu daemon. The Dev Containers test uses a named workspace volume. Windows source bind mounts, all third-party plugins and full API parity are outside this test.

## Copy selected data into Native

Run PowerShell 7.4 or newer at the repo root after building the release CLI. Start the source engine for the copy. The default source is the Docker Desktop Linux context. Use `-FromBridge` for Ubuntu Docker with `hatch serve` running.

```powershell
./scripts/migrate.ps1
./scripts/migrate.ps1 -Image app:dev -Volume appdata
./scripts/migrate.ps1 -Image app:dev -Volume appdata -Apply
```

With no selection the script lists available images and volumes. A selection produces a plan by default. Use explicit tags and plain local named volumes. Stop all writers, back up databases separately and keep source and target names stable during the copy. The helper image `nginx:1.31.10-alpine-otel` must already exist in both stores for volume copies. Trusted images and data only. Temporary tar files use the Windows user temp directory. Allow enough free disk space. Network volumes, ACLs, extended attributes, secrets, containers and running state are outside the migration scope. Recreate services from Compose files. A failed copy can leave partial targets. Check data before any manual cleanup. The source is retained.

## Repeatable checks

Run from the repository root. Preload the nginx image above. Stop a separate compatibility bridge before starting the PowerShell checks. Each test uses unique names. The client test disables Ryuk in its own process and performs explicit cleanup.

```powershell
pwsh -File scripts/smoke.ps1
pwsh -File scripts/compatibility.ps1
# Optional, install testcontainers@12.2.3 and @devcontainers/cli@0.93.0 in a scratch folder first
pwsh -File scripts/compatibility.ps1 -ClientModules C:\scratch\node_modules
wsl -d Ubuntu -u root --exec bash scripts/parallel-smoke.sh
```

The compatibility check compares engine IDs, builds a scratch Dockerfile, starts a Compose service and checks health and restart policy configuration. The optional tests exercise Node Testcontainers logs and exec plus Dev Containers up and exec.
