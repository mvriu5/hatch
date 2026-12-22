#!/bin/bash
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-linux}
dir=$(mktemp -d)
key=hatch-par-$(cat /proc/sys/kernel/random/uuid)
cd "$dir"
cleanup(){
 if [[ -n ${watcher:-} ]]; then kill "$watcher" 2>/dev/null || true; fi
 "$h" compose -p "$key" down >/dev/null 2>&1 || true
 rm -f -- "$dir/compose.yaml" "$dir/events"
 rmdir "$dir"
}
trap cleanup EXIT
cat >compose.yaml <<EOF
services:
  first:
    image: nginx:1.31.10-alpine-otel
    network_mode: none
  second:
    image: nginx:1.31.10-alpine-otel
    network_mode: none
EOF
"$h" follow >events &
watcher=$!
"$h" compose -p "$key" up -d
"$h" compose -p "$key" stop
if "$h" compose start-parallel "$key" first missing;then exit 1;fi
"$h" compose start-parallel "$key" first second
sleep 1
"$h" network endpoints | python3 -c '
import json,sys
events=[json.loads(x)["items"] for x in open("events")]
assert len(events)>1
ids={r["ID"] for r in events[-1] if r["Project"]==sys.argv[1] and r["State"]=="running"}
assert len(ids)==2,ids
assert ids<={r["id"] for r in json.load(sys.stdin) if 80 in r["tcp"]}
' "$key"
echo 'Native events, parallel start and endpoints OK'
