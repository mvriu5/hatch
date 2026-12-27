# Native registry transfers

Hatch Core downloads Linux amd64 images over HTTPS with a Rust client. No
Docker CLI, Docker socket or Skopeo process is needed for a normal pull.
For an existing installation with Skopeo, setting
`HATCH_REGISTRY_BACKEND=skopeo` **in the Linux worker environment** selects
the older import backend before the transfer. There is no automatic fallback
after a failed digest or TLS check.

## Resolve a name

Create `/etc/hatch/registries.toml` in the worker distribution if needed.
A configuration might look like this.

```toml
default = "registry.example.org"

[aliases]
db = "registry.example.org/team/postgres"

[mirrors]
"docker.io" = ["mirror.example.org"]
```

Without this file, `alpine:3` expands to `docker.io/library/alpine:3`.
With this example, it expands to `registry.example.org/alpine:3` and
`db:16` expands to `registry.example.org/team/postgres:16`.
An explicit registry host with a dot, port or the name `localhost` overrides
the default. Aliases refer to repositories without tags.

Mirrors are trusted to resolve tags. They must implement the same repository
paths as the origin. A pull tries them in order and then the origin. Use
`repository@sha256:...` to pin a manifest or platform index. Mirror requests
use only that mirror's own saved authentication. Push and WinCred requests
always go directly to the given host.

## Authentication

```powershell
$token | hatch login ghcr.io -u USER --password-stdin
hatch auth list
hatch pull ghcr.io/team/app:1
hatch logout ghcr.io
```

The worker validates Basic or Bearer credentials over TLS and saves them
in `/var/lib/hatch/core/auth/config.json` for reuse by Core.
The file is root-only (0600). Its Base64 values are **not encrypted**.
Older Hub entries are recognized and consolidated on the next successful login or logout. Only hosts are listed. Interactive login without `--password-stdin` still
delegates to Skopeo. Password arguments are rejected. The native transport
accepts the system's configured `SSL_CERT_FILE` PEM bundle in addition to
the built-in public roots. Credentials can be sent to the registry itself
or Docker Hub's dedicated token server, never to a cross-origin blob CDN.
Other cross-origin token servers requiring credentials need the optional
Skopeo backend.

For a single pull with Windows Credential Manager, use the Windows CLI.

```powershell
$token | hatch auth save ghcr.io USER --password-stdin
hatch pull --wincred ghcr.io/team/app:1
hatch auth forget ghcr.io
```

The worker reads the credential via standard input, checks the registry
against the fully qualified image and skips both the Linux credential file
and registry mirrors. This path does not supply credentials to a later build.

## Cache and publishing

Up to four blobs per image transfer concurrently. Workers coordinate with
striped file locks, verify size and SHA-256 on cached and downloaded blobs,
and atomically publish verified files. Interrupted response bodies can be
resumed using HTTP Range within the current pull. If the registry ignores
Range, Hatch restarts the blob. Partial downloads do not persist after exit.

`hatch push registry.example.org/team/app:1` publishes the **local image
with that exact qualified destination**. It requires a locally stored
manifest and cached original blobs. Use a fresh pull if the cache has been
evicted. The command uploads missing blobs and then a single-platform
manifest. It does not recreate multi-platform indexes or export an
arbitrary unpacked root filesystem. Cross-origin upload locations are
rejected. Push can overwrite an existing remote tag.

## Local test

Run from the checkout as root inside the Linux worker distribution, with
the candidate worker selected through `HATCH_BIN`. A private mount namespace
isolates the test catalog and an ephemeral HTTPS registry listens on loopback.

```sh
bash scripts/core-isolated.sh -- bash scripts/core-login.sh
```
