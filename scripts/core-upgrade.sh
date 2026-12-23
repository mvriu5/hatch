#!/bin/bash
# Containers and projects of an older worker have to keep working.
# OLD_BIN selects that worker. Run through core-isolated.sh.
set -euo pipefail
trap 'echo "Failed in line $LINENO" >&2' ERR
new=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
old=${OLD_BIN:?Set OLD_BIN to an earlier worker}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
d=$(mktemp -d);trap 'rm -rf "$d"' EXIT
cat >"$d/compose.yaml" <<'YAML'
name: older
services:
  db: {image: "busybox:1.37", command: [sleep, "60"], volumes: ["data:/data"]}
  app: {image: "busybox:1.37", command: [sleep, "60"], depends_on: [db]}
volumes: {data: }
YAML
id=$("$old" core create --writable busybox:1.37 sh -c 'echo kept >>/file; sleep 60')
"$old" core start "$id";sleep 0.3;"$old" core kill "$id"
"$old" core compose -f "$d/compose.yaml" up -d
"$old" core exec core-older-db-1 sh -c 'echo kept >/data/file'
"$new" core start "$id";sleep 0.3
test "$("$new" core exec "$id" grep -c kept /file)" = 2
"$new" core rm -f "$id"
inspect(){ "$new" core inspect --format '{{.Id}}' "core-older-$1-1"; }
db=$(inspect db);app=$(inspect app)
"$new" core compose -f "$d/compose.yaml" up -d
test "$(inspect db)" = "$db" && test "$(inspect app)" = "$app"
"$new" core compose -f "$d/compose.yaml" restart >/dev/null &
wait $!
sed -i 's/app: {image/app: {environment: {A: b}, image/' "$d/compose.yaml"
"$new" core kill core-older-app-1
"$new" core compose -f "$d/compose.yaml" up -d
test "$(inspect db)" = "$db" && test "$(inspect app)" != "$app"
"$new" core exec core-older-db-1 grep -qx kept /data/file
"$new" core compose -f "$d/compose.yaml" down
"$new" core volume ls | grep -qx core-older-data
echo 'Containers, projects and volumes of the older worker were kept'
