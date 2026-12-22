#!/bin/bash
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if [[ ${1:-} != inside ]]; then
    exec unshare --mount --propagation private bash "$0" inside "$(readlink /proc/self/ns/mnt)"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
if [[ -d /run/containerd ]];then mount -t tmpfs -o size=1m tmpfs /run/containerd;fi
if [[ -d /opt/hatch/tools-2.4.4 ]]; then
    mount -t tmpfs -o size=1m tmpfs /opt/hatch/tools-2.4.4
fi
img=docker.io/library/busybox:1.37
if "$h" core images | grep -qxF "$img";then echo "Already present, skipping download";else
    "$h" core pull "$img"
    new=1
fi
cleanup(){
    if [[ -n ${id:-} ]];then "$h" core rm -f "$id"; fi
    if [[ -n ${new:-} ]];then "$h" core rmi "$img"; fi
}
trap cleanup EXIT
id=$("$h" core create "$img" sleep 90)
"$h" core start "$id"
"$h" core exec "$id" echo Core
"$h" core running | grep -Fx "$id"
"$h" core kill "$id"
echo 'Standalone registry and lifecycle checks passed'
