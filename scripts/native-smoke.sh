#!/bin/bash
# Uses a preloaded local image. Never stops Docker or touches existing projects.
set -euo pipefail
h=/opt/hatch/hatch-linux
img=nginx:1.31.10-alpine-otel
key=hatch-test-$(cat /proc/sys/kernel/random/uuid)
work=$(mktemp -d)
cd "$work"
cleanup(){
 "$h" compose -p "$key" down >/dev/null 2>&1 || true
 "$h" rm -f "$key" >/dev/null 2>&1 || true
 "$h" volume rm "$key" "$key-copy" >/dev/null 2>&1 || true
 rm -f -- "$work/compose.yaml"
 rmdir -- "$work" || true
}
trap cleanup EXIT
cat > compose.yaml <<EOF
services:
  test:
    image: $img
    command: ["sleep", "120"]
    network_mode: none
    read_only: true
EOF
"$h" compose -p "$key" config >/dev/null
"$h" compose -p "$key" up -d
"$h" compose -p "$key" ps
"$h" compose -p "$key" exec -T test echo compose-ok
"$h" compose -p "$key" down
"$h" volume create "$key"
"$h" run --rm --pull=never --net=none -v "$key:/data" "$img" sh -c 'echo hatch-volume > /data/check'
"$h" clone "$key" "$key-copy"
"$h" run --rm --pull=never --net=none -v "$key-copy:/data:ro" "$img" grep -qx hatch-volume /data/check
id=$("$h" run --pull=never --name "$key" -d --network none --read-only --cpus 0.5 --memory 64m "$img" sleep 60)
"$h" exec "$key" echo native-exec-ok
"$h" inspect "$key" >/dev/null
"$h" stats --no-stream --format '{{json .}}' "$key"
if [ -S /run/hatch/api.sock ]; then
 "$h" query tasks | grep -F "$id"
 "$h" query native | grep -Fq "$id"
fi
"$h" kill "$key"
"$h" start "$key"
"$h" exec "$key" echo restarted
"$h" rm -f "$key"
echo 'Native runtime checks passed.'
