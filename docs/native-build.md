# Build images with Hatch Core

Hatch builds Linux amd64 images from a trusted local Dockerfile or Hatchfile. Its Rust frontend plans the steps, stages files in private directories, runs commands in crun and exports an OCI layout. The Linux distribution supplies GNU tar and GNU cp. Builds work without Docker Engine, Docker Desktop, containerd or BuildKit.

## Try a multi-stage Dockerfile

Save this as `Dockerfile` and place a plain text file named `hello.txt` in the same directory.

```dockerfile
ARG BASE=busybox:1.37
FROM ${BASE} AS prepare
ARG INPUT=hello.txt
WORKDIR /build
COPY $INPUT /build/input
RUN --network=none tr a-z A-Z <input >message

FROM ${BASE} AS release
COPY --from=prepare /build/message /message
CMD ["cat", "/message"]
```

```powershell
hatch core build --target release -t demo:local .
hatch core run --rm demo:local
```

Use `--build-arg INPUT=another.txt` to select a different input. To inspect an intermediate image, build with `--target prepare -t demo:prepare`. Only the target and its ancestors execute. A stage can inherit an earlier stage with `FROM prepare AS next`. Use a stage name, zero-based index or external image reference with `COPY --from`. Source paths start at that stage's or image's root. Independent stages can execute two at a time when two CPUs are available. Stages have separate writable roots.

## Build inputs and network access

Native execution is the default. `--builder native` and `--builder auto` select the same backend. Hatch rejects unsupported instructions. It does not retry failed commands in another engine.

- With all base images local and no remote ADD, no registry connection is needed. Use `--pull` to refresh bases. `--platform linux/amd64` is the supported target.
- RUN commands start with a private network namespace and dropped capabilities. Use `--network outbound` on the build command to explicitly enable outbound access. An individual `RUN --network=none` stays isolated. Host networking is unavailable.
- Use `--secret id=token,src=PATH` with `RUN --mount=type=secret,id=token,required=true ...`. Mounts also support tmpfs, persistent cache directories and bind sources from the build context or earlier stages. Mount targets must be distinct and non-overlapping.
- Keep credentials outside the build context and out of build arguments, labels and environment variables. A build command can copy its secret to the image or print it. Only use trusted build instructions, including inherited ONBUILD triggers.
- A recipe-specific ignore file such as `Dockerfile.dockerignore` takes precedence over `.dockerignore`. Exclusions apply to context copies. Copies from an earlier stage read its files.
- Use `--label team=dev` to set or replace a label on the final image.

For example, use a cache directory across RUN steps and builds.

```dockerfile
FROM busybox:1.37
RUN --mount=type=cache,id=example,target=/var/cache/demo,sharing=locked \
    echo build >> /var/cache/demo/history && wc -l /var/cache/demo/history
```

## Supported Dockerfile forms

| Area | Available forms |
| --- | --- |
| Instructions | Backslash continuation lines, comments, named stages, `ARG`, `FROM`, `WORKDIR`, `USER`, `ENV`, `LABEL` |
| Files | `COPY`, local `ADD`, local archive extraction, HTTPS ADD with `--checksum=sha256:HEX`, globs, JSON paths, `--chown`, `--chmod`, `--exclude`, `--parents` |
| Commands | Shell and JSON forms of `RUN`, `CMD` and `ENTRYPOINT`, JSON `SHELL`, single heredocs in RUN, COPY and ADD |
| Metadata | `EXPOSE`, `VOLUME`, `STOPSIGNAL`, `HEALTHCHECK CMD`, `HEALTHCHECK NONE`, `ONBUILD` |

Use `$NAME` or `${NAME}` for simple substitution. Redeclare global build arguments inside a stage to make them available there. Environment values take precedence. The selected shell processes shell commands. JSON command arrays pass arguments literally. Quote the heredoc marker in COPY or ADD for literal file contents.

Hatch accepts a subset of Dockerfile syntax. Custom frontends, SSH forwarding, Git ADD, independent `--link` layers and multiple heredocs in one instruction are unsupported. ONBUILD triggers run when the next stage uses the image as a base. Nested triggers, additional FROM instructions, external COPY sources and mounted RUN inputs are unavailable in these triggers.

## Build with a Hatchfile

Use a file named `Hatchfile`. When both files exist, choose it with `-f Hatchfile`. Hatchfiles are single-stage native builds.

```toml
[image]
from = "busybox:1.37"
workdir = "/app"

[[step]]
copy = ["hello.txt"]

[[step]]
run = "tr a-z A-Z <hello.txt >message"

[run]
command = ["cat", "/app/message"]
```

Optional fields include `image.user`, the `image.env` table, a destination named `to` for copy steps, and `run.entrypoint` and `run.ports` arrays.

## Automatic upgrade of local images

The first native build that needs a legacy flat Core image attempts to turn its root filesystem into one verified OCI base layer. This works for CLI, Compose and HTTP builds, including `--no-cache`. Only dependencies of selected stages participate. Starting a container alone does not trigger a conversion.

The original layer boundaries cannot be recovered from a flat filesystem. Hatch keeps the local image ID, reference, registry digests, configuration and runtime spec. It stores the new layer's manifest and configuration digests separately for the builder. The local conversion neither downloads nor pushes an image. Future builds can share this base layer and export a smaller change layer.

The first build needs extra time and temporary disk space for the archive, layer and cache copy. Hatch checks the source and metadata again under the catalog lock before exchanging the directories atomically. Containers referencing the old root, including stopped containers, defer the change. A competing conversion, unsupported metadata, reserved whiteout names, mount points or an export error leave the original usable. Later builds retry eligible images. The download cache remains bounded. If its blobs are pruned the unpacked base remains usable, but the builder may export a full image.

## Reuse a build

Hatch can reuse a tagged result when the context fingerprint, active ignore policy, selected recipe, arguments, labels, network mode, target and base image IDs still match and the OCI blobs remain available. An input change rebuilds the selected stages. Mounted RUN inputs, supplied secrets and bases with ONBUILD triggers bypass whole-image reuse. Use `--no-cache` to force execution. A mounted cache directory remains separate from the tagged result.

For a target based directly on a layered image, Hatch mounts an overlay and exports only the changed files when the original verified OCI blobs are available. This also works with `--no-cache`, which executes every requested step. The base layers are independent of the build result cache. Local OCI imports retain a verified copy of the original blobs in the download cache.

Hatch falls back to a flattened layer for deletions, incompatible overlay metadata, missing blobs, scratch images, bases with 100 or more layers, legacy root filesystems and targets derived from earlier stages. Intermediate roots are temporary. Plan sufficient disk space for the selected stage roots, the exported layer and its unpacked copy. Build outputs share the download cache so that a build tagged with an explicit registry and repository can be pushed while its blobs remain available. Rebuild after pruning the cache to restore the blobs.
