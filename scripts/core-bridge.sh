#!/bin/bash
# WSL root. Exercise a real bridge without access to the containerd socket.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if [[ ${1:-} != inside ]];then
    exec unshare --mount --propagation private bash "$0" inside "$(readlink /proc/self/ns/mnt)"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
if [[ -d /run/containerd ]];then mount -t tmpfs -o size=1m tmpfs /run/containerd;fi
test ! -S /run/containerd/containerd.sock
name=core-br-$$
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
ids=()
cleanup(){
    for id in "${ids[@]}"; do "$h" core rm -f "$id" || true; done
    "$h" core network rm "$name"
}
"$h" core network create --driver bridge "$name"
trap cleanup EXIT
create(){
    local id
    id=$("$h" core create --network "$name" "$@")
    ids+=("$id")
}
create -p "127.0.0.1:$port:8080" busybox:1.37 sh -c 'echo ready >/dev/shm/index.html; exec httpd -f -p 8080 -h /dev/shm'
create busybox:1.37 sleep 90
create -p "$port:8080" busybox:1.37 sleep 90
server=${ids[0]}
"$h" core start "$server"
"$h" core start "${ids[1]}"
if "$h" core start "${ids[2]}";then exit 1;fi
url="http://127.0.0.1:$port/"
probe(){ curl --noproxy '*' --retry 3 --retry-connrefused -fsS --max-time 3 "$url" | grep -qx ready; }
probe
"$h" network ls --format '{{json .}}' | grep -F "$name"
"$h" image ls -a --no-trunc --digests --format '{{json .}}' | grep -F '"Repository":"busybox"'
"$h" info --format '{{.NCPU}} {{.MemTotal}}' | grep -E '^[0-9]+ [0-9]+$'
"$h" system df -v --format '{{json .}}' | grep -F '"Volumes"'
addr=$("$h" core inspect "$server" | python3 -c 'import sys,json;print(json.load(sys.stdin)[0]["NetworkSettings"]["IPAddress"])')
"$h" core exec "${ids[1]}" wget -T 3 -qO- "http://$addr:8080/" | grep -qx ready
if "$h" core exec "${ids[1]}" wget -T 2 -qO- http://127.0.0.1:8080/;then exit 1;fi
"$h" core restart "$server"
probe
"$h" core kill "$server"
if curl --noproxy '*' -fsS --max-time 2 "$url" >/dev/null;then exit 1;fi
"$h" core start "${ids[2]}"
echo 'Bridge, isolation, port collision, restart and cleanup OK'
