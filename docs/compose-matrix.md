# Core Compose compatibility

Hatch reads local Compose files in the Linux worker. Run `hatch compose config` to validate the selected profiles and see the plan summary. Use `hatch compose up -d` to apply it.

| Area | Supported in Core | Limits |
| --- | --- | --- |
| Project | Multiple local files, automatic overrides, environment expansion, profiles, `-p`, `-f` | Local `include` (short form or a single `path` per entry). No remote sources, path lists or custom project directories. At most 32 included files and 128 active instances. |
| Lifecycle | Detached up, start, stop, restart, down, logs, ps, watch | Local replicas with `scale`, `deploy.replicas` or `up -d --scale SERVICE=N`. No Swarm scheduler. |
| Dependencies | `service_started`, `service_healthy`, `service_completed_successfully` | A missing or inactive dependency fails validation. |
| Local builds | `compose build [SERVICE ...]`, `up -d --build`, automatic rebuilds, build args, image labels, targets, base refresh, file grants and cache bypass | Hatch builds Dockerfile and Hatchfile inputs locally for Linux amd64. An unsupported instruction fails locally. |
| Files | Named local volumes, bind mounts, tmpfs, file-backed build secrets, runtime secrets and configs | Existing host file permissions apply. No external secret store, inline content or Compose grant UID/GID/mode overrides. |
| Resources | `mem_limit`, `cpus`, `deploy.resources.limits.memory` and `.cpus` | Use identical values if both spellings are present. No reservations or Swarm scheduling. |
| Exec | `compose exec [--index N] [-T\|-it] SERVICE COMMAND ...` | Uses the running Core container. TTY defaults to stdin detection. |
| One-shot jobs | `compose run --rm SERVICE [COMMAND ...]` | Requires `network_mode: none`, no dependencies and pre-existing mount sources. Builds or pulls a missing image. Reuses existing images. |
| Networking | Multiple bridges, aliases, no network, loopback TCP and UDP ports on IPv4 and IPv6 | Set `enable_ipv6: true` per bridge. Enable outbound traffic with `internal: false` and explicitly opt in to UDP egress with `x-hatch-udp: true`. |

## Running several instances

~~~yaml
include:
  - ./shared/compose.yaml
services:
  queue:
    image: busybox:1.37
    command: ["sleep", "3600"]
    deploy:
      replicas: 2
  consumer:
    image: busybox:1.37
    command: ["sleep", "3600"]
    depends_on: [queue]
~~~

Each included model keeps its own base directory for bind mounts, build contexts and file grants. Remove the `include` section for a standalone example. Duplicate resource definitions, include cycles and repeated files are errors.

~~~sh
hatch compose up -d --scale consumer=3
hatch compose exec --index 2 consumer cat /etc/hosts
hatch compose up -d --scale consumer=1
hatch compose down
~~~

A CLI count overrides the YAML for that update. Without either setting, Hatch keeps the previous count until `down`. Setting a count to zero retires all instances unless an enabled service depends on them. Scaling down keeps volumes until explicit `down -v`. Anonymous volumes are separate for each instance and named volumes are shared. A fixed host port or explicit container name prevents scaling above one.

Each instance waits for all required dependency instances. Peers sharing a bridge see all instance addresses under the service name and can address individual containers by name. This is static hosts-file discovery with updates during deployment, without load balancing.

## Native builds and credentials

~~~yaml
services:
  web:
    image: demo/web:local
    build:
      context: ./app
      dockerfile: Dockerfile
      target: release
      args: {MODE: production}
      labels: {org.example.component: web}
      network: none
      platforms: [linux/amd64]
      pull: false
      no_cache: false
      secrets:
        - source: package_token
          target: npm
secrets:
  package_token:
    file: ../private/npm-token
~~~

The target under `build.secrets` is a secret ID. In this example the release stage may request that ID for one command.

~~~dockerfile
FROM busybox:1.37 AS release
RUN --mount=type=secret,id=npm,required=true test -s /run/secrets/npm
~~~

Only the selected build receives this grant. Runtime secrets require a separate service-level grant. Keep credentials outside every build context. Hatch excludes granted secret files and their hard links from normal context copies and the file digest index. If a declared secret would otherwise be included by another selected build, move it outside that context or ignore it there. Never print a secret or write it into the image from a RUN command. Use trusted build files.

~~~sh
hatch compose build --pull --no-cache --build-arg MODE=test web
hatch compose build --secret id=npm,src=../private/test-token web
~~~

`compose build` accepts `--label KEY=VALUE`, `--target STAGE`, `--network none|outbound`, `--platform linux/amd64` and the options above. When services are named, overrides apply only to those services. Specify a single build service when supplying a CLI secret to a multi-service project. Its path is relative to the command's working directory. File-backed YAML grants resolve relative to their declaring Compose file.

Build steps have no network by default. Explicitly opt in with `build.network: outbound` or `--network outbound` where needed. A RUN instruction can still request `--network=none`. `build.pull` refreshes base images. `build.no_cache` bypasses build reuse. Builds with file grants bypass reuse so rotating an input takes effect without storing a digest of the secret.

## Build invalidation

The worker scans each selected local context and hashes files whose inode, size, modification time or change time changed. Its project index contains metadata and SHA-256 digests. It also tracks mode, ownership, symlink target, build settings, recipe and ignore file. The selected recipe's adjacent `.dockerignore` suffix takes precedence over `.dockerignore` in the context root. Ordered wildcards, recursive `**` and `!` exceptions are supported. Keep large unrelated folders outside the context or ignore them.

The first up after upgrading an existing project can rebuild it to establish this index. Explicit `--build` forces a build, including after a base image change. The scan covers the whole included context, so a change can trigger a build even if no COPY instruction references that file.

Independent builds share the dependency scheduler. The default worker limit is the smaller of the available CPU count and available GiB of RAM, clamped to 1–4. Set `HATCH_BUILD_JOBS` in the Linux worker environment to override it with a value from 1 to 16. Services building incompatible recipes for one tag are rejected.

## File grants

Keep credentials outside build contexts. Grant files only to services that need them. Hatch binds regular host files read-only and never copies their contents into the environment or Compose manifest. A bind mount provides no encryption. Use restrictive host permissions readable by the intended container user. Re-run `up -d` after atomically replacing a file to refresh the bind.

~~~yaml
services:
  job:
    image: busybox:1.37
    network_mode: none
    secrets: [token]
    configs:
      - source: settings
        target: /etc/job.ini
    deploy:
      resources:
        limits:
          cpus: "0.5"
          memory: 128m
    command: ["sh", "-c", "test -r /run/secrets/token && test -r /etc/job.ini"]
secrets:
  token:
    file: ../private/token
configs:
  settings:
    file: ./job.ini
~~~

Run the example with `hatch compose run --rm job`. The check reads no credential values.
