#!/bin/bash
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
d=$(mktemp -d)
p="policy-$(head -c 10 /proc/sys/kernel/random/uuid)"
cat >"$d/compose.yaml" <<EOF
name: $p
services:
  first:
    image: busybox:1.37
    command: [sh, -c, 'exit 0']
  db:
    image: busybox:1.37
    read_only: false
    command: [sh, -c, 'if ! test -f /marker; then touch /marker; exit 1; fi; sleep 120']
    restart: on-failure:2
    healthcheck:
      test: [CMD, test, -f, /marker]
      interval: 200ms
      timeout: 1s
    depends_on:
      first: {condition: service_completed_successfully}
  app:
    image: busybox:1.37
    command: [sleep, "120"]
    restart: unless-stopped
    depends_on:
      db: {condition: service_healthy}
EOF
compose(){ "$h" compose -f "$d/compose.yaml" "$@"; }
trap 'compose down; unlink "$d/compose.yaml"; rmdir "$d"' EXIT
compose up -d
"$h" inspect "core-$p-db-1" | python3 -c 'import sys,json; c=json.load(sys.stdin)[0];assert c["RestartCount"]==1 and c["State"]["Health"]["Status"]=="healthy" and not c["HostConfig"]["ReadonlyRootfs"]'
compose stop
sleep 1
"$h" inspect "core-$p-app-1" | python3 -c 'import sys,json;assert not json.load(sys.stdin)[0]["State"]["Running"]'
echo "Restart, writable root, health, dependency gates and manual stop OK"
