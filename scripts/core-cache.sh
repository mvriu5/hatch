#!/bin/bash
# Repeated builds reuse BuildKit's state. Run through core-isolated.sh.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
# A local base image avoids registry access.
d=$(mktemp -d);trap 'rm -rf "$d"' EXIT
cd "$d"
cp -a /var/lib/hatch/core/images/*/rootfs base
cat >dev.Dockerfile <<'DOCKER'
FROM scratch AS tools
COPY base /
ARG WHAT=none
RUN date +%N >/stamp; echo $WHAT >/what
FROM tools AS app
COPY note /note
CMD ["cat","/what","/note"]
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
up(){ "$h" core compose up -d "$@" 2>&1; }
id(){ "$h" core inspect --format '{{.Id}}' "$key"; }
stamp(){ cat /var/lib/hatch/core/images/"$(cat /var/lib/hatch/core/containers/"$(id)"/lower)"/rootfs/stamp; }
now(){ cut -d' ' -f1 /proc/uptime; }
t0=$(now);up >/dev/null;t1=$(now)
first=$(id);mark=$(stamp)
test "$("$h" core wait "$key")" = 0
"$h" core logs "$key" | tr '\n' ' ' | grep -q 'special a'
# Nothing changed: same image, same container.
up --build | grep -q 'up to date'
test "$(id)" = "$first"
echo b >note
t2=$(now);up --build >/dev/null;t3=$(now)
test "$(id)" != "$first"
# The RUN step came from the cache and the old image is gone.
test "$(stamp)" = "$mark"
test "$("$h" core wait "$key")" = 0
"$h" core logs "$key" | grep -qx b
test "$("$h" core images | wc -l)" = 2
test "$(ls /var/lib/hatch/core/images | wc -l)" = 2
"$h" core compose down
"$h" core cache | grep -q buildkit
"$h" core cache prune
test ! -e /var/lib/hatch/core/cache/buildkit
awk "BEGIN{printf \"Build cache OK, first %.1f s, rebuild %.1f s\n\",$t1-$t0,$t3-$t2}"
