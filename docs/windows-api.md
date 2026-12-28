# Using Hatch Core from Windows HTTP clients

See [network latency measurements](network-latency.md) for the isolated
HTTP benchmark, transport diagnostics and safe WSL startup measurements.

`hatch api pipe` publishes the [Core HTTP API](api.md) through a local, user-only Windows named pipe. The standard Hatch build supports it without Docker Engine, Docker Desktop, Docker CLI or the optional compatibility feature.

## Start the service

Install a matching Windows CLI and Linux worker. In one PowerShell window start the private HTTP server in WSL.

```powershell
hatch api serve
```

In a second window start the Windows bridge.

```powershell
hatch api pipe
```

Both commands stay in the foreground. Use Ctrl+C in each window to stop them. Stopping the bridge leaves the API server and containers running. The bridge prints the Windows endpoint when its listener is ready. If the Linux service stops, existing requests can fail. Once it restarts, new connections work again.

Use the same `HATCH_DISTRO` in both windows and in the client. For Ubuntu the address is `npipe:////./pipe/hatch-core-api`. For a distribution named `Hatch`, it is `npipe:////./pipe/hatch-core-api-Hatch`. Windows clients using a raw pipe path use `\\.\pipe\hatch-core-api` or `\\.\pipe\hatch-core-api-Hatch` respectively. This pipe is separate from the `hatch daemon` inventory protocol, `HATCH_PIPE` and the optional `hatch docker serve` bridge.

## Query from Windows

Run this read-only check at the repository root with Node.js.

```powershell
node sdk/check-api.mjs
```

The SDK chooses the local Windows pipe or the Linux Unix socket automatically. Use a shared client for a burst of calls to avoid repeatedly starting the WSL relay.

```js
import {coreApi} from './sdk/hatch.mjs'

const api = coreApi({keepAlive: true})
try {
  console.log(await api.version())
  console.log(await api.containers())
} finally {
  api.close()
}
```

For a client that accepts Docker-format endpoints, provide the address explicitly for the command. For example, if a Docker CLI is already installed, try the following against the Ubuntu endpoint.

```powershell
docker --host npipe:////./pipe/hatch-core-api version
```

Only the [documented subset](api.md#docker-format-subset) is supported. Clients may send additional options or require unsupported API versions. No Docker context or global environment setting is changed.

## Access and limits

The Windows listener allows only the current user's SID, rejects remote connections and refuses to take over an existing pipe. Any process running as this user can manage Core workloads while the bridge is open. Only use trusted workers and distributions. No TCP service is opened. The bridge forwards HTTP bytes unchanged to the private root-only socket in WSL. Up to 32 connections run concurrently with one WSL relay per connection. A disconnected write may already have succeeded. Check the current state before retrying.
