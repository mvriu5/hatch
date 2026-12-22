#!/bin/bash
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
name=core-test-$(cat /proc/sys/kernel/random/uuid)
vol=$name-data
net=$name-net
ids=()
cleanup(){
    for id in "${ids[@]}"; do "$h" core rm -f "$id" || true; done
    "$h" core network rm "$net" || true
    "$h" core volume rm "$vol" || true
}
trap cleanup EXIT
"$h" core network create "$net"
"$h" core volume create "$vol"
create(){
    local id
    id=$("$h" core create "$@")
    ids+=("$id")
    "$h" core start "$id"
}
create --network "$net" -v "$vol:/data" busybox:1.37 sh -c 'echo hello >/data/index.html; exec httpd -f -p 8080 -h /data'
create --network "$net" -v "$vol:/mnt/share:ro" busybox:1.37 sleep 120
create busybox:1.37 sleep 120
get(){ "$h" core exec "$1" wget -T 2 -qO- http://127.0.0.1:8080/; }
test "$(get "${ids[1]}")" = hello
if get "${ids[2]}";then exit 1;fi
if "$h" core exec "${ids[1]}" touch /mnt/share/fail;then exit 1;fi
"$h" core kill "${ids[0]}"
"$h" core restart "${ids[1]}"
"$h" core exec "${ids[1]}" cat /mnt/share/index.html | grep -x hello
"$h" container inspect --format $'{{json .Name}}\t{{json .Mounts}}' "${ids[1]}" | grep -F "$vol"
"$h" core network inspect "$net" | grep -F "${ids[1]}"
if "$h" core volume rm "$vol";then exit 1;fi
if "$h" core network rm "$net";then exit 1;fi
if "$h" core create -v "$vol:/proc" busybox:1.37 true;then exit 1;fi
echo "Core resource checks passed"
