#!/bin/bash
# Re-exec in a private namespace before hiding the host socket.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-linux}
if [[ ${1:-} != --inside ]];then
 unshare --mount --propagation private bash "$0" --inside "$(readlink /proc/self/ns/mnt)"
 if [[ -S /run/containerd/containerd.sock ]]; then
    id=$("$h" core create nginx:1.31.10-alpine-otel sleep 120)
    trap '"$h" core rm -f "$id"' EXIT
    stale=$("$h" core create nginx:1.31.10-alpine-otel sleep 120)
    "$h" core rm "$stale"
    "$h" container inspect --format $'{{json .Name}}\t{{json .Mounts}}' "$id" "$stale" | grep -F "core-${id:0:12}"
 fi
 exit 0
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
mount -t tmpfs -o size=1m tmpfs /run/containerd
test ! -S /run/containerd/containerd.sock
img=nginx:1.31.10-alpine-otel
key=core-check-$$
id=$("$h" core create --name "$key" --memory 64m "$img" sh -c 'echo alive; exec sleep 120')
trap '"$h" core rm -f "$id"' EXIT
for round in 1 2;do
 "$h" core start "$key"
 "$h" core running | grep -Fx "$id"
 "$h" core exec "$id" grep -qx 67108864 /sys/fs/cgroup/memory.max
 "$h" core exec "$id" grep -q '^NoNewPrivs:.*1' /proc/self/status
 "$h" core exec "$id" grep -q '^Seccomp:.*2' /proc/self/status
 "$h" core exec "$id" grep -q '^CapEff:.*0000000000000000' /proc/self/status
 "$h" core logs "$id" | grep alive
 "$h" core pause "$id"
 "$h" core unpause "$id"
 "$h" core kill "$id"
 test "$("$h" core wait "$id")" = 137
done
echo 'Core checks passed with the containerd socket hidden'
