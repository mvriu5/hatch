#!/bin/bash
# Ubuntu root. Only exercises a new throwaway task and the read-only inventory.
set -euo pipefail
h=${HATCH_BIN:-/opt/hatch/hatch-linux}
if [[ ${1:-} != inside ]];then
    exec unshare --mount --propagation private bash "$0" inside "$(readlink /proc/self/ns/mnt)"
fi
test "$(readlink /proc/self/ns/mnt)" != "$2"
old=/opt/hatch/tools-2.4.4/bin/nerdctl
if [[ -f $old ]];then mount --bind /dev/null "$old";fi
test ! -x "$old"
name=hatch-compat-$(head -c 12 /proc/sys/kernel/random/uuid)
img=busybox:1.37
"$h" image inspect "$img" | grep -q 'amd64'
id=$("$h" create --network none --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges=true \
    --label "com.docker.compose.project=$name" --label com.docker.compose.service=app \
    "$img" sh -c 'echo ready; exec sleep 180')
[[ $id =~ ^[0-9a-f]{64}$ ]]
trap '"$h" rm -f "$id"' EXIT
# Inspect the exact stored executable paths. containerd is outside our private mounts.
ctr -n hatch containers info "$id" | python3 -c '
import json,sys
c=json.load(sys.stdin)
for event in ["createRuntime","poststop"]:
    h=c["Spec"]["hooks"][event]
    assert len(h)==1 and h[0]["path"]=="/opt/hatch/hatch-linux"
'
"$h" start "$name"
"$h" ps --no-trunc -q | grep -Fx "$id"
"$h" container inspect --format '{{.Id}}' "$name" | grep -Fx "$id"
"$h" exec "$id" grep -q '^NoNewPrivs:.*1' /proc/1/status
"$h" exec "$id" grep -q '^Seccomp:.*2' /proc/1/status
"$h" exec "$id" grep -q '^CapEff:.*0000000000000000' /proc/1/status
"$h" logs "$id" | grep ready
"$h" pause "$id"
"$h" unpause "$id"
"$h" kill "$id"
test "$("$h" wait "$id")" = 137
"$h" start "$id"
"$h" stop "$id"
dir=$(mktemp -d)
trap '"$h" rm -f "$id"; unlink "$dir/compose.yaml"; rmdir "$dir"' EXIT
printf 'name: %s\nservices:\n  app:\n    image: %s\n' "$name" "$img" > "$dir/compose.yaml"
compose=("$h" compose --project-directory "$dir" --file "$dir/compose.yaml")
"${compose[@]}" up --detach
"${compose[@]}" ps | grep -F "$id"
"${compose[@]}" stop
echo 'Legacy Rust adapter OK'
