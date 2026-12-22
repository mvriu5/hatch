#!/bin/bash
# Run inside Ubuntu as root with only the native benchmark image preloaded.
set -euo pipefail
h=/opt/hatch/hatch-core-linux
key=hatch-bench-$(cat /proc/sys/kernel/random/uuid)
img=nginx:1.31.10-alpine-otel
id=$("$h" create --net none --pull=never --name "$key" --cap-drop ALL --read-only --security-opt no-new-privileges=true "$img" sleep 180)
trap '"$h" rm -f "$id" >/dev/null' EXIT
echo 'round,start_ms,task_ids_ms'
for round in {0..9}; do
 before=$EPOCHREALTIME
 "$h" start "$id" >/dev/null
 started=$EPOCHREALTIME
 result=$("$h" query tasks)
 listed=$EPOCHREALTIME
 [[ "$result" == *"$id"* ]] || exit 1
 "$h" kill "$id" >/dev/null
 if (( round > 0 )); then
   LC_ALL=C awk -v i="$round" -v a="$before" -v b="$started" -v c="$listed" 'BEGIN {printf "%d,%.3f,%.3f\n",i,(b-a)*1000,(c-b)*1000}'
 fi
done
