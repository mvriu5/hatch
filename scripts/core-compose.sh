#!/bin/bash
# Ubuntu root. Run in a private mount namespace with neither compatibility tool.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if [[ ${1:-} != inside ]];then
    exec unshare --mount --propagation private bash "$0" inside "$(readlink /proc/self/ns/mnt)"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
for path in /run/containerd /opt/hatch/tools-2.4.4;do
    if [[ -d $path ]];then mount -t tmpfs -o size=1m tmpfs "$path";fi
done
test ! -e /opt/hatch/tools-2.4.4/bin/nerdctl
test ! -S /run/containerd/containerd.sock
d=$(mktemp -d)
project=check-$(head -c 12 /proc/sys/kernel/random/uuid)
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
cat >"$d/compose.yaml" <<EOF
name: $project
services:
  web:
    image: busybox:1.37
    init: true
    command: [sh, -c, 'printenv MESSAGE >/data/index.html; exec httpd -f -h /data -p 8080']
    environment: {MESSAGE: hatch}
    ports: ["127.0.0.1:$port:8080"]
    volumes: [cache:/data]
  worker:
    image: busybox:1.37
    init: true
    command: [sleep, "150"]
  client:
    image: busybox:1.37
    init: true
    command: [sleep, "150"]
    depends_on: [web]
    volumes: ["cache:/data:ro"]
volumes:
  cache: {}
networks:
  default: {internal: false}
EOF
compose(){ "$h" compose -f "$d/compose.yaml" "$@"; }
cleanup(){
    compose down
    "$h" core volume rm "core-$project-cache" || true
    rm -f "$d/compose.yaml"
    rmdir "$d"
}
trap cleanup EXIT
compose config
compose up -d
compose up -d
test "$(compose ps | wc -l)" = 3
key=core-$project-client-1
probe(){ curl --noproxy '*' -fsS --max-time 4 "http://127.0.0.1:$port/" | grep -qx hatch; }
probe
"$h" core exec "$key" wget -T 4 -qO- http://web:8080/ | grep -qx hatch
compose restart
probe
"$h" core exec "$key" wget -T 4 -qO- http://web:8080/ | grep -qx hatch
"$h" core exec "$key" cat /data/index.html | grep -qx hatch
if [[ ${HATCH_TEST_INTERNET:-0} == 1 ]];then
    "$h" core exec "$key" nslookup example.com
    "$h" core exec "$key" wget -T 10 -O /dev/null http://example.com/
fi
compose down
test -z "$(compose ps)"
echo 'Standalone Compose, DNS, private bridge, published TCP and persistent volume OK'
