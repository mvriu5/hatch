#!/bin/bash
# Ubuntu root. Hide competing runtimes only inside this private mount namespace.
set -euo pipefail
if [[ ${1:-} != inside ]];then
    exec unshare --mount --propagation private bash "$0" inside "$(readlink /proc/self/ns/mnt)"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
for path in /run/containerd /var/lib/containerd /etc/cni /opt/cni /usr/lib/cni /var/lib/cni /var/lib/hatch/cni /var/lib/hatch/nerdctl /opt/hatch/tools-2.4.4/libexec/cni;do
    if [[ -d $path ]];then mount -t tmpfs -o size=1m tmpfs "$path";fi
done
for tool in /usr/bin/ctr /usr/bin/containerd /usr/bin/nerdctl /opt/hatch/tools-2.4.4/bin/nerdctl /run/docker.sock; do
    if [[ -e $tool ]];then mount --bind /dev/null "$tool";fi
done
test ! -S /run/docker.sock
test ! -S /run/containerd/containerd.sock
test ! -x /usr/bin/ctr
test ! -x /opt/hatch/tools-2.4.4/libexec/cni/bridge
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
key=hatch-test-$(cat /proc/sys/kernel/random/uuid)
id=$("$h" create --name "$key" --network none --memory 64m --cpus 0.5 --label test=core busybox:1.37 sh -c 'echo ready; exec sleep 120')
trap '"$h" rm -f "$id"' EXIT
for action in native-start native-start-name;do
    ref=$id
    if [[ $action == native-start-name ]]; then ref=$key;fi
    printf '%s %s\n' "$action" "$ref" | "$h" session | tail -c +5 | grep -F '"direct":true'
    "$h" exec "${id:0:12}" grep -qx '50000 100000' /sys/fs/cgroup/cpu.max
    "$h" exec "$id" grep -qx 67108864 /sys/fs/cgroup/memory.max
    "$h" inspect "$key" | python3 -c 'import json,sys;assert json.load(sys.stdin)[0]["Config"]["Labels"]["test"]=="core"'
    "$h" logs "$key" | grep ready
    "$h" kill "$id"
    test "$("$h" wait "$id")" = 137
done
bash scripts/core-compose.sh
bash scripts/core-bridge.sh
bash scripts/core-resources.sh
echo 'Native API, CPU and memory limits, Compose, DNS, networks and volumes OK'
