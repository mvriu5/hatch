# Domains, sleep, HTTPS, insights and doctor

The Hatch gateway is one Linux process in the `hatch` containerd namespace. It routes local domains to Compose services, applies the optional sleep policy and records resource history. It needs neither Docker Desktop nor dockerd. The Docker compatibility layer does not use it.

~~~powershell
& $hatch gateway start
& $hatch domains list
& $hatch gateway status
& $hatch gateway stop
~~~

`gateway start` creates a transient systemd unit named `hatch-gateway`. Nothing starts at boot. Use `gateway run` for a foreground process. Options are `--port N` (default 7080), `--https-port N` (7443), `--insights-interval SECONDS` (10) and `--no-insights`. If a port is taken, Hatch uses the next free one and prints it. No elevated Windows rights are required.

## Configuration

Put an optional `hatch.json` next to the Compose file, or pass `--config FILE`. `domains apply` and `sleep enable` store a copy for the project, so repeat the command after an edit. Unknown fields and invalid values are rejected.

~~~json
{
  "version": 1,
  "domains": {
    "services": {
      "web": { "port": 3000, "aliases": ["shop.localhost"] },
      "admin": { "disabled": true }
    }
  },
  "sleep": {
    "mode": "pause",
    "idle_seconds": 900,
    "stop_after_seconds": 3600,
    "wake_timeout_seconds": 60,
    "max_attempts": 3,
    "busy_cpu_percent": 5,
    "services": {
      "web": { "health": { "path": "/health", "port": 3000 } },
      "api": { "sleep": true, "depends_on": ["db"] },
      "queue": { "keep_alive": true }
    }
  }
}
~~~

## Domains

Every Compose service with a web port gets `service.project.localhost`. Names are converted to lowercase and characters outside `a-z`, `0-9` and `-` become hyphens. If two services would share a name, all of them get a name with a stable hash suffix and `domains list` reports the conflict. Aliases must end in `.localhost`. `hatch.localhost` belongs to the gateway.

| Command | Effect |
| --- | --- |
| `hatch domains list [--json]` | Show domains, targets and conflicts. |
| `hatch domains apply PROJECT [--config FILE]` | Store ports, aliases and disabled services. |

The gateway listens on `127.0.0.1` and `::1` only. It accepts a request only if the Host header is a configured name with the right port. It is not a forward proxy. Incoming `Forwarded`, `X-Forwarded-*` and `X-Real-IP` headers are replaced. Streaming and HTTP upgrades such as WebSockets pass through. HTTP/2 is not offered.

## Sleep and wake

The policy is off until you enable it for a project. Look at the plan first.

| Command | Effect |
| --- | --- |
| `hatch sleep plan PROJECT` | Show what would happen to each service and why. Changes nothing. |
| `hatch sleep enable PROJECT` | Store the configuration and enable the policy. |
| `hatch sleep disable PROJECT` | Disable the policy and wake everything it put to sleep. |
| `hatch sleep status PROJECT` | Show states, open requests and the last error. |
| `hatch sleep hold PROJECT SECONDS` | Keep the project awake for a while. Use 0 to end it. |
| `hatch sleep PROJECT` | Stop the project now, as before. Traffic does not bring it back. |
| `hatch wake PROJECT` | Wake services the policy put to sleep. Otherwise start the project, as before. |

Only web services with a domain sleep by default. Databases, workers and services Hatch does not recognize stay awake unless `sleep` is `true`. `keep_alive` always wins. Services with host networking are exempt.

A service is idle after `idle_seconds` without a request, open HTTP connection, WebSocket, inbound TCP client, `exec` process or CPU use above `busy_cpu_percent` of one core. If activity cannot be read, the service counts as busy. A service also stays awake while a dependent is awake.

| Mode | Behavior | Memory |
| --- | --- | --- |
| `pause` | Freezes the processes. Resumes in tens of milliseconds. | Stays allocated |
| `stop` | Stops dependents first and honors the stop signal and grace period. | Released, except for a containerd shim of about 12 MiB per container |

With `pause`, `stop_after_seconds` stops a service that stayed paused for that long.

The first request wakes the service and its dependencies. Independent services start in parallel. Other requests wait for the same wake, so there is one per project at a time. Dependencies come from the Compose file when you run `sleep enable` and from `depends_on` in the configuration. Hatch waits for the container health check, then for `health`, or for an open port. Each request is sent at most once, including POST. A client that disconnects does not cancel the wake.

After `max_attempts` failures for one service, Hatch waits 30 seconds before the next attempt. The delay doubles up to 5 minutes. `hatch wake PROJECT` resets it. Other services are not affected.

Before each action Hatch writes its intent to disk atomically. After a crash it compares that record with containerd. Containers you stopped, paused or recreated yourself are left alone.

### Error responses

Errors are JSON with `error` and `message`. Retryable errors include `Retry-After`.

| Status | `error` | Meaning |
| --- | --- | --- |
| 400 | `invalid_host` | The Host header is missing, malformed or has the wrong port. |
| 404 | `unknown_host` | No service uses this domain. |
| 405 | `connect_refused` | CONNECT is not supported. |
| 502 | `connect_failed` | The service runs but refuses connections. |
| 502 | `upstream_failed` | The service closed the connection early. Hatch did not repeat the request. |
| 503 | `service_stopped`, `service_paused` | Someone stopped or paused it outside the policy. |
| 503 | `wake_failed`, `wake_backoff` | The wake failed, or Hatch is waiting before another attempt. |
| 503 | `service_unavailable` | The container has no usable address. |

## Local HTTPS

| Command | Effect |
| --- | --- |
| `hatch https init` | Create a local CA, valid for 365 days and only for `localhost` names. |
| `hatch https status`, `hatch https export` | Show the CA or print its public certificate. |
| `hatch https rotate` | Replace the CA. Trust the new one and remove trust for the old one. |
| `hatch https trust [--yes]`, `untrust [--yes]` | Change the trust store in Ubuntu. |
| `hatch https trust --windows [--yes]`, `untrust --windows [--yes]` | Change the store of the current Windows user. |

Creating a CA does not change a trust store. Without `--yes`, the trust commands only print what they would do. Remove trust before you rotate, or remove the old certificate in `certmgr.msc` later. Changes are logged in `/var/lib/hatch/gateway/tls/trust.log`. The CA key has mode 0600 in a directory with mode 0700. Certificates for single domains exist only in memory and are renewed every 30 days. Firefox may use its own trust store.

## Insights

~~~powershell
& $hatch insights
& $hatch insights shop --since 24h
& $hatch insights shop --since 7d --csv --output usage.csv
~~~

History covers CPU, RSS, memory limit, network, block I/O, restarts and time asleep. Windows look like `30m`, `24h` or `7d`, up to 30 days. Data comes from one containerd task query per interval, containerd events and cgroup v2 files. Hatch does not start a CLI for each container.

Minute values are kept for 24 hours and hourly values for 30 days, with a limit of 64 MiB. A missing counter is `null` in JSON and `unknown` in CSV. Hatch stores names, IDs and numbers, but no command lines, environment variables or labels. Nothing leaves the computer.

### Interface for a UI

The pipe and the [SDK](../sdk/hatch.mjs) accept these read-only requests while `hatch daemon` runs. Replies contain `"version": 1`. New fields can appear within a version.

~~~js
import { query } from "./sdk/hatch.mjs"
await query("gateway")
await query("insights 3600 shop")
await query("doctor")
~~~

## Doctor

`hatch doctor` only reads. Each check has a stable code, an area, a severity (`ok`, `info`, `warning`, `error`) and a hint. The exit code is nonzero if there is an error. `hatch doctor --json` returns `version`, `ok`, `errors`, `warnings` and `checks`.

| Command | Effect |
| --- | --- |
| `hatch doctor --dry-run` | Preview repairs. |
| `hatch doctor --fix` | Apply them and print a repair ID. |
| `hatch doctor --rollback ID` | Undo that repair. |

Repairs only cover Hatch's own files. They move unreadable gateway state aside and correct file modes. They delete nothing and never change containers, Docker or WSL.

| Codes | Area |
| --- | --- |
| W001 to W006 | WSL, the Windows service, optional Docker Desktop, the Linux worker, access from Windows |
| L001 to L004 | Kernel, systemd, root rights, cgroup v2 |
| T001 to T006 | Pinned tools and versions |
| C001, C002 | containerd |
| N001, N002 | CNI networks, iptables |
| B001 | BuildKit |
| S001 | Free storage |
| P001, P002 | Permissions of private directories |
| G001 to G005 | Project settings, sleep state, gateway process and ports |
| D001, D002 | Domain conflicts and name resolution |
| H001, H002 | Certificates |
| O001 | Optional Docker in Ubuntu |

Codes are printed with the prefix `HATCH-`.

## Limits

- Without a running gateway, nothing wakes a sleeping service. `gateway stop` lists projects that are still asleep. Use `hatch wake PROJECT`.
- Published ports bypass the gateway. They cannot wake a service, although open TCP clients still count as activity.
- A wake that times out delays other wakes in the same project until the timeout.
- Insights only cover time with a running gateway. New values appear after up to a minute. A crash of the gateway can lose the current minute.
- The gateway does not keep WSL running. If WSL shuts down, start the gateway again.
- HTTPS needs an x86-64 CPU with AES, PCLMULQDQ, BMI2, ADX and AVX2. HTTP works on every CPU.
- Docker containers and [Hatch Core](core.md) containers have no domains, sleep or insights. The gateway only sees Compose services in the `hatch` namespace.

## Remove everything

~~~powershell
& $hatch sleep disable PROJECT
& $hatch https untrust --windows --yes
& $hatch https untrust --yes
& $hatch gateway stop
wsl -d Ubuntu -u root rm -r /var/lib/hatch/gateway
~~~

Disable sleep for every project first, so that no service stays asleep. The untrust commands are only needed if you added trust. The last command deletes settings, certificates and history. Containers, images and volumes stay.

## Tests and measurements

~~~powershell
.\scripts\test-linux.ps1
wsl -d Ubuntu -u root python3 scripts/gateway-smoke.py /opt/hatch/hatch-linux
wsl -d Ubuntu -u root python3 scripts/measure-gateway.py /opt/hatch/hatch-linux
~~~

The scripts need the images `nginx:1.31.10-alpine-otel` and `busybox:1.37`. They use temporary projects and private state directories and clean up after failures. To test a second build next to an installed one, set `HATCH_LINUX` and `HATCH_PIPE` on Windows, and `HATCH_STATE_DIR` and `HATCH_RUN_DIR` in Linux.

See [performance](performance.md#gateway) for results.
