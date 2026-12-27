#!/bin/bash
# Inside scripts/core-isolated.sh only. CI uses a static local BusyBox. To test
# an existing catalog copy, pass busybox:1.37 to core-isolated and --preloaded here.
set -Eeuo pipefail
failure(){
    echo "Standalone Core test failed on line $1" >&2
    for cid in $("$h" core ps -aq); do "$h" core logs "$cid" 2>&1 | tail -10; done
}
trap 'failure $LINENO' ERR
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
mountpoint -q /var/lib/hatch
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
[[ $(findmnt -n -o PROPAGATION -T /run) == private ]]
[[ -x $h ]]
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
cd "$d"

# The external clients and daemon sockets may exist on the host. Mask both,
# including absolute paths, inside this private mount namespace only.
for socket in /run/docker.sock /run/containerd/containerd.sock /run/hatch-buildkit/buildkitd.sock; do
    if [[ -S $socket ]]; then mount --bind /dev/null "$socket"; fi
    test ! -S "$socket"
done
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
for exe in docker docker-compose dockerd containerd nerdctl buildkitd buildctl skopeo umoci; do
    while read -r path; do
        if [[ -x $path ]]; then mount --bind /dev/null "$path"; fi
        test ! -x "$path"
    done < <(type -aP "$exe" || true)
done
for path in /opt/hatch/tools-*/bin/nerdctl /opt/hatch/registry/usr/bin/skopeo /opt/hatch/umoci; do
    if [[ -x $path ]]; then mount --bind /dev/null "$path"; fi
done

core(){ "$h" core "$@"; }
# Hosted runners with AppArmor enabled cannot run the WSL-specific crun backend.
# Still exercise the real worker's catalog on every push, including socket tracing.
if [[ ${1:-} == --catalog ]]; then
    for kind in volume network; do
        core "$kind" create core-fixture
        core "$kind" ls | grep -Fx core-fixture
        core "$kind" inspect core-fixture | grep -F core-fixture
        core "$kind" rm core-fixture
        test -z "$(core "$kind" ls)"
    done
    core ps -a
    core images
    echo 'Offline Core catalog passed'
    exit 0
fi

image=busybox:1.37
if [[ ${1:-} != --preloaded ]]; then
    image=localhost/hatch-fixture:1
    python3 - "$(command -v busybox)" <<'PY'
import gzip, hashlib, io, json, sys, tarfile
from pathlib import Path

blobs = Path("layout/blobs/sha256")
blobs.mkdir(parents=True)
def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()

def put(data, media):
    if isinstance(data, dict):
        data = json.dumps(data).encode()
    key = digest(data)
    (blobs / key.split(":")[1]).write_bytes(data)
    return {"mediaType": "application/vnd.oci.image." + media, "size": len(data), "digest": key}

buf = io.BytesIO()
with tarfile.open(fileobj=buf, mode="w", format=tarfile.GNU_FORMAT) as archive:
    for name in ["bin", "etc", "dev", "proc", "sys", "tmp", "data"]:
        directory = tarfile.TarInfo(name)
        directory.type = tarfile.DIRTYPE
        directory.mode = 0o755
        archive.addfile(directory)
    archive.add(Path(sys.argv[1]).resolve(), "bin/busybox")
raw = buf.getvalue()
layer = put(gzip.compress(raw, mtime=0), "layer.v1.tar+gzip")
config = put({"architecture": "amd64", "os": "linux", "config": {"Cmd": ["/bin/busybox", "true"]},
              "rootfs": {"type": "layers", "diff_ids": [digest(raw)]}}, "config.v1+json")
manifest = put({"schemaVersion": 2, "config": config, "layers": [layer]}, "manifest.v1+json")
manifest["annotations"] = {"org.opencontainers.image.ref.name": "core"}
Path("layout/index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [manifest]}))
Path("layout/oci-layout").write_text(json.dumps({"imageLayoutVersion": "1.0.0"}))
PY
    core import "$image" layout core
fi
test "$(core run --rm "$image" /bin/busybox echo ready)" = ready
core network create core-ci-net
core volume create core-ci-data
id=$(core create --network core-ci-net -v core-ci-data:/data "$image" /bin/busybox sleep 120)
core start "$id"
core ps -q | grep -Fx "$id"
core exec "$id" /bin/busybox sh -c 'echo persisted >/data/check'
core rm -f "$id"
test "$(core run --rm -v core-ci-data:/data:ro "$image" /bin/busybox cat /data/check)" = persisted
core network rm core-ci-net
core volume rm core-ci-data
cat >compose.yaml <<EOF
name: standalone
services:
  worker:
    image: $image
    command: ["/bin/busybox", "sleep", "120"]
    init: true
EOF
core compose up -d
test "$(core compose ps | wc -l)" = 1
core compose down -v
test -z "$(core ps -aq)"
echo 'Core lifecycle, networking, volume persistence and Compose passed offline'
# The same fixture exercises native OCI export/import, offline RUN and context updates.
mkdir app
printf 'first\n' >app/message
cat >app/Dockerfile <<EOF
FROM $image
COPY message /message
RUN ["/bin/busybox", "cp", "/message", "/copied"]
CMD ["/bin/busybox","sleep","60"]
EOF
cat >compose.yaml <<EOF
name: buildcheck
services:
  test:
    build:
      context: ./app
      x-hatch-builder: native
    network_mode: none
EOF
core compose up -d
test "$(core compose exec -T test /bin/busybox cat /copied)" = first
printf 'second\n' >app/message
core compose up -d
test "$(core compose exec -T test /bin/busybox cat /copied)" = second
core compose down -v
core system df
core system prune --dry-run
echo 'Native build, execution and incremental rebuild passed'

# Verify a named intermediate stage, build arguments and an explicit target.
cat >app/Dockerfile <<EOF
FROM $image AS compile
ARG CONTENT=default
RUN --network=none ["/bin/busybox","sh","-c","echo \$CONTENT > /result"]
FROM $image AS app
COPY --from=compile /result /result
CMD ["/bin/busybox","cat","/result"]
FROM $image AS unused
RUN ["/bin/busybox","false"]
EOF
core build --builder native --target app --build-arg CONTENT=from-stage -t stagecheck:local ./app
test "$(core run --rm stagecheck:local)" = from-stage
cat >compose.yaml <<EOF
name: scaletest
services:
  worker:
    image: stagecheck:local
    network_mode: none
    command: ["/bin/busybox", "sleep", "90"]
EOF
core compose up -d --scale worker=3
test "$(core compose ps | wc -l)" = 3
core compose exec -T --index 2 worker /bin/busybox cat /result | grep -qx from-stage
core compose up -d --scale worker=1
test "$(core compose ps | wc -l)" = 1
core compose down -v
test -z "$(core ps -aq)"
echo 'Multi-stage build and Compose scaling passed'
