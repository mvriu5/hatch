#!/bin/bash
# WSL root, BusyBox 1.37 in Core, crun installed. No external builder needed.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if [[ ${1:-} != --inside && $(findmnt -n -o FSROOT -T /var/lib/hatch) != */hatch-isolated.* ]]; then
    exec bash "$(dirname "$0")/core-isolated.sh" busybox:1.37 -- bash "$0" --inside
fi
mountpoint -q /var/lib/hatch
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
[[ $(findmnt -n -o PROPAGATION -T /run) == private ]]
name=core-check-$(head -c 12 /proc/sys/kernel/random/uuid)
tag=$name:local
if [[ -d /run/containerd ]];then mount -t tmpfs tmpfs /run/containerd;fi
if [[ -e /opt/hatch/tools-2.4.4/bin/nerdctl ]];then
    mount --bind /dev/null /opt/hatch/tools-2.4.4/bin/nerdctl
fi
test ! -x /opt/hatch/tools-2.4.4/bin/nerdctl
test ! -S /run/containerd/containerd.sock
# Only alter visibility in the private mount namespace above.
for dir in /usr/bin /usr/local/bin /opt/hatch/buildkit/bin /opt/hatch/tools-2.4.4/bin; do
    for exe in buildctl buildkitd docker; do
        if [[ -x $dir/$exe ]]; then mount --bind /dev/null "$dir/$exe"; fi
        test ! -x "$dir/$exe"
    done
done
for socket in /run/docker.sock /run/hatch-buildkit/buildkitd.sock; do
    if [[ -S $socket ]]; then mount --bind /dev/null "$socket"; fi
    test ! -S "$socket"
done
d=$(mktemp -d)
cleanup(){
    if [[ -n ${watcher:-} ]];then
        kill "$watcher" 2>/dev/null || true
        "$h" core compose -f "$d/w/compose.yaml" down || true
        "$h" core rmi "$name-app:latest" || true
        rm -rf "$d/w"
    fi
    if [[ -n ${id:-} ]]; then "$h" core rm -f "$id" || true;fi
    for v in "$name" "$name-copy";do "$h" core volume rm "$v" || true;done
    if [[ -n ${built:-} ]];then "$h" core rmi "$tag";fi
    rm -f "$d/Dockerfile" "$d/hello" "$d/watch.log"
    rmdir "$d"
}
trap cleanup EXIT
"$h" volume create "$name"
id=$("$h" run -d -v "$name:/data" busybox:1.37 sleep 90)
"$h" core exec "$id" sh -c 'echo test >/data/item'
"$h" core rm -f "$id"
id=
"$h" clone "$name" "$name-copy"
id=$("$h" run -d -v "$name-copy:/data:ro" busybox:1.37 sleep 90)
"$h" core exec "$id" cat /data/item | grep -qx test
"$h" core rm -f "$id"
id=
echo hello >"$d/hello"
printf 'FROM scratch\nCOPY hello /hello\nCMD ["/hello"]\n' >"$d/Dockerfile"
"$h" build -t "$tag" "$d"
built=1
"$h" core image inspect "$tag" | grep -q "amd64"
# A watched file starts a new build and replaces the container.
mkdir "$d/w"
echo first >"$d/w/stamp"
printf 'FROM busybox:1.37\nCOPY stamp /stamp\nCMD ["sleep", "90"]\n' >"$d/w/Dockerfile"
cat >"$d/w/compose.yaml" <<YAML
name: $name
services:
  app:
    build: .
    init: true
    develop: {watch: [{action: rebuild, path: ./stamp}]}
YAML
"$h" core compose -f "$d/w/compose.yaml" watch >"$d/watch.log" 2>&1 &
watcher=$!
stamp(){ "$h" core exec "core-$name-app-1" cat /stamp 2>/dev/null || true; }
for _ in $(seq 300);do if grep -q Watching "$d/watch.log";then break;fi;sleep 0.1;done
test "$(stamp)" = first
echo second >"$d/w/stamp"
for _ in $(seq 300);do if [[ $(stamp) == second ]];then break;fi;sleep 0.1;done
if [[ $(stamp) != second ]];then cat "$d/watch.log";exit 1;fi
echo "Standalone detached run, clone and local OCI build OK"
