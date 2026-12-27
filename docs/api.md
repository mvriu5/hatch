# Hatch Core HTTP API

Run `hatch api serve` in the foreground. From a root shell inside the selected WSL distribution, use the private Unix socket. There is no TCP listener. This is independent of the inventory pipe used by `hatch daemon`.

```sh
curl --unix-socket /run/hatch-core/api.sock http://localhost/v1/version
curl --unix-socket /run/hatch-core/api.sock http://localhost/v1/containers
```

The directory must belong to root and deny group and other access. The socket is mode 0600. The server checks peer UID. This API controls root-owned workloads and inspection may show environment secrets. Keep the socket out of containers and do not publish it to a network.

## Native routes

Paths below are relative to `/v1`. Most requests and responses use JSON. Image and build uploads use tar. Creation returns 201, actions and deletion return 204. Errors carry a `message`. The limit for JSON requests is 256 KiB. For timed-out writes, inspect state before deciding whether to retry.

| Method | Path | Result or input |
| --- | --- | --- |
| GET | /version | Worker version and platform |
| GET | /containers?all=true | Inventory including stopped containers by default |
| POST | /containers | `{"Image":"alpine:3.21","Name":"test-api","Cmd":["echo","ok"]}` with a locally available image |
| GET | /containers/{id} | Inspect by ID or name |
| POST | /containers/{id}/start, /stop, /restart, /pause, /unpause | No body. Stop and restart support `?t=10` in seconds |
| DELETE | /containers/{id} | Use `?force=true` to kill a running container before removal |
| GET | /images, /networks, /volumes | Core inventory |
| POST | /images/pull | `{"Image":"alpine:3.21"}` |
| GET | /build | Native build platform, encodings, limits and available slots |
| POST | /build?t=demo:1 | Upload a tar context. See below for options |
| POST | /build/prune | Remove idle build mount caches and report reclaimed bytes |
| POST | /images/load | Upload one named Linux amd64 image in an uncompressed OCI tar, up to 4 GiB |
| GET | /images/get?names=demo:1 | Download one cached image as an OCI tar |
| POST | /images/{ref}/tag?repo=demo&tag=2 | Add a fresh tag for an existing Core image |
| POST | /networks, /volumes | Create a resource using `{"Name":"example"}` and optional labels |
| GET, DELETE | /networks/{name}, /volumes/{name} | Inspect or remove unused resources |
| GET | /stats | Per-task memory bytes, process count and cumulative CPU microseconds. Missing counters are null |
| GET | /events?after=0 | Last 512 successful mutations made via this server, with an integer cursor |

Only `Image` is required on create. Optional fields are `Name`, `Cmd` and `Env` (arrays of strings for the latter two), `Labels` (string map), `WorkingDir` and `User`. The Core defaults for permissions, networking and filesystem apply. Unsupported create fields fail before dispatch. The journal is process-local. Refresh inventory after a server restart, on `reset: true`, and to discover changes made outside this API.

## Node.js client in WSL

```js
import {coreApi} from './sdk/hatch.mjs'
const api = coreApi({timeout: 120000})
console.log(await api.containers())
console.log(await api.events(0))
```

For the separate Windows inventory client, `HATCH_PIPE` overrides the pipe name. Otherwise the default Ubuntu pipe is `wsl-inventory-v1` and a custom `HATCH_DISTRO` appends a hyphen and distribution name. PowerShell's private session also respects `HATCH_DISTRO`.

## Build an image

Run inside WSL from a trusted project directory. The direct HTTP example sends every file in the current directory. Use a prepared context that excludes secrets.

```sh
tar --format=ustar -czf - . | curl --fail-with-body -sS \
  --unix-socket /run/hatch-core/api.sock \
  -H 'Content-Type: application/x-tar' -H 'Content-Encoding: gzip' \
  --data-binary @- 'http://localhost/v1/build?t=local-example:dev'
```

Alternatively, clients with legacy HTTP build support can use the Docker-format `POST /build` route.

```sh
DOCKER_BUILDKIT=0 docker -H unix:///run/hatch-core/api.sock build --compress -t local-example:dev .
```

Docker CLI may warn that its legacy transport is deprecated. Buildx uses a separate gRPC protocol that Hatch does not implement. Both HTTP endpoints invoke Hatch's native builder. They stream newline-delimited JSON with status, image ID and any errors. A 200 confirms that streaming began. Read through the final record and check for an `error` field. A build can finish after a client disconnect.

- Use `t` or `tag` up to 16 times. The first tag names the result. Additional tags must be fresh aliases. Without a tag Hatch creates a `hatch-untagged:` name with a random suffix.
- Options include `dockerfile` (relative path), `target`, `platform=linux/amd64`, `nocache=1`, `pull=1`, `q=1` and URL-encoded JSON string maps for `buildargs` and `labels`. Native RUN has isolated networking unless explicitly given `networkmode=outbound`. Base pulls use Hatch registry credentials.
- Requests accept plain, gzip, bzip2 or single-frame Zstandard tar. Limits are 32 MiB each for upload and unpacked tar, 8,192 entries, 64 path components, a 1 MiB Dockerfile, 90 seconds for upload and two concurrent uploads or builds per server. Only regular files and directories are allowed. Extended tar entries, remote contexts, host networking and secret file paths are unsupported.
- `POST /build/prune` and `POST /v1/build/prune` remove build mount caches when the build lease is free. The response reports `SpaceReclaimed` in bytes. Image tags and download caches remain intact. Filters and nonzero quotas are unsupported.

## Docker-format subset

Point an existing Docker client at the same socket. The client speaks HTTP directly to Hatch. The Docker Engine and Docker Desktop can stay stopped. Use `-H` per invocation to preserve the default Docker context.

```sh
docker -H unix:///run/hatch-core/api.sock version
docker -H unix:///run/hatch-core/api.sock ps -a --filter label=test=one
```

For Windows, keep `hatch api serve` running and start `hatch api pipe` in another terminal. The user-only pipe forwards bytes via `core api dial-stdio`. Use the printed endpoint, for example `docker -H npipe:////./pipe/hatch-core-api ps -a` for Ubuntu. Treat access to this pipe as root access to the corresponding WSL distribution.

The adapter advertises 1.48 via `HEAD /_ping` and `GET /version`. It accepts unversioned paths and prefixes from `/v1.40` through `/v1.48`. The protocol version identifies the wire format. The supported operations are listed below.

| Area | Available operations and limits |
| --- | --- |
| Discovery | Ping, version, info |
| Containers | List, inspect, create, start, stop, restart, pause, unpause, signal, wait, delete, rename, top, restart-policy updates and prune. Top supports the standard process listing. Container prune covers stopped Docker API containers outside Compose and accepts label filters only. Filters include ID, status, labels, image, network, published ports, health and literal name with optional anchors. |
| Creation | Local images, entrypoint, command, environment, labels, user, working directory, init, restart policy, memory, CPU quota, loopback ports, binds and capability drops. Explicit bridge mode or publishing fixed ports creates an internal dual-stack network by default. Dynamic host port 0 is unsupported. Other containers start isolated. Use ?v=1 on Docker-format delete for anonymous volume cleanup. Automatic removal is supported. Core root filesystems default to read-only. |
| Process I/O | Exec create/start/inspect with multiplexed output, optional stdin and detached mode. Attached exec also supports a PTY and resize. Attach accepts stdin for containers created with OpenStdin. Docker API logs support tail, follow, separate stdout/stderr, timestamps and time bounds. Existing Core logs are merged without historical timestamps. |
| Monitoring | One-shot or streaming per-container CPU, memory and PID counters. Network and block I/O are included when available. `GET /events` streams the API mutation journal as newline-delimited JSON, with event, type and ID filters and Unix-second bounds. |
| Images | List, inspect, pull, push, tag, remove tag, filter and OCI save/load. History uses cached OCI metadata and can be empty. Transfers use Hatch registry credentials and report completion synchronously. Use a fresh tag for pull. Sizes come from manifest layer bytes or allocated storage for older imports. Shared bases can be counted across images. |
| Networks and volumes | List, inspect, create, delete, filter and prune. Internal bridges support IPv6 and a single 10.89.N.0/24 pool. Resource prune requires a positive label and skips in-use resources and nonempty volumes. No custom mount driver options. |

To verify builds, interactive terminals and resize against a local Docker CLI, run `bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-api-client.sh` as root in the WSL checkout. Set `HATCH_BIN` to the absolute path of the candidate worker. The test hides the Docker socket and uses a temporary client configuration.

This preview leaves out BuildKit sessions, arbitrary host configuration and full manifest detail. Existing Docker Compose or Testcontainers workflows can require additional operations. Streaming connections have a 15-minute lifetime. Reconnect after disconnection and inspect state before retrying writes.
