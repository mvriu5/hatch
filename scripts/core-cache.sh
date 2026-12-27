#!/bin/bash
# Run with scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-cache.sh
set -euo pipefail
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
# cache prune must never run against the user's catalog.
mountpoint -q /var/lib/hatch
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
cd "$d"
cat >dev.Dockerfile <<'DOCKER'
FROM busybox:1.37 AS tools
ARG WHAT=none
COPY note /note
RUN --mount=type=cache,id=probe,target=/hatch-cache --network=none if [ ! -f /hatch-cache/first ]; then cp /note /hatch-cache/first; fi; echo "$WHAT" >/what
RUN --mount=type=cache,id=probe,target=/hatch-cache --network=none cat /hatch-cache/first >/stamp
FROM tools AS app
CMD ["sh","-c","test ! -e /hatch-cache/first && cat /what /note /stamp"]
DOCKER
echo a >note
cat >compose.yaml <<'YAML'
name: cached
services:
  app:
    build: {context: ., dockerfile: dev.Dockerfile, target: app, args: {WHAT: special}}
    restart: "no"
YAML
key=core-cached-app-1
up(){ "$h" core compose up -d "$@"; }
id(){ "$h" core inspect --format '{{.Id}}' "$key"; }
expect(){
    test "$("$h" core wait "$key")" = 0
    test "$("$h" core logs "$key" | tr '\n' ' ')" = "special $1 $2 "
}
now(){ cut -d' ' -f1 /proc/uptime; }
t0=$(now); up; t1=$(now)
first=$(id)
expect a a
# A changed input triggers a rebuild. The mounted data survives between
# commands and builds, but is absent from the exported container filesystem.
echo b >note
t2=$(now); up; t3=$(now)
test "$(id)" != "$first"
expect b a
"$h" core compose down
"$h" core cache | grep -q '"mounts"'
test -d /var/lib/hatch/core/cache/mounts
test "$("$h" core cache prune-builds)" -gt 0
test -d /var/lib/hatch/core/cache/layers
test ! -e /var/lib/hatch/core/cache/mounts
# A fresh cache must no longer contain the first build's data.
up --build
expect b b
"$h" core compose down
awk "BEGIN{printf \"Native cache mounts OK, first %.1f s, rebuild %.1f s\\n\",$t1-$t0,$t3-$t2}"
