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
# Exercise the same direct start RPC used by the Windows daemon.
id=$("$h" create --pull=never --name "$key" --network none --read-only "$img" sh -c 'echo ready; printf last >&2')
for round in 1 2; do
 result=$(printf 'native-start %s\n' "$id" | "$h" session | tail -c +5)
 [[ "$result" == *'"direct":true'* && "$result" == *"$id"* ]]
 for _ in {1..40}; do
   logs=$("$h" logs "$id" 2>&1)
   if [[ "$logs" == *ready* && "$logs" == *last* ]] && [[ $(grep -o last <<<"$logs" | wc -l) -eq $round ]]; then break; fi
   sleep .1
 done
 [[ $(grep -o last <<<"$logs" | wc -l) -eq $round ]]
 [[ $(grep -o ready <<<"$logs" | wc -l) -eq $round ]]
done
"$h" rm -f "$id"
# An explicit stop frees the isolated task without losing status or logs.
id=$("$h" create --name "$key" --network none --pull=never --read-only --cap-drop ALL --security-opt no-new-privileges=true --memory 64m "$img" sh -c 'echo alive; exec sleep 60')
for action in kill stop; do
 if [ "$action" = stop ]; then
   result=$(printf 'native-start-name %s\n' "$key" | "$h" session | tail -c +5)
   [[ "$result" == *"$id"* ]]
 else
   result=$(printf 'native-start %s\n' "$id" | "$h" session | tail -c +5)
 fi
 [[ "$result" == *'"started"'* ]]
 "$h" exec "$id" grep -q '^NoNewPrivs:.*1' /proc/self/status
 "$h" exec "$id" grep -q '^Seccomp:.*2' /proc/self/status
 "$h" exec "$id" grep -q '^CapEff:.*0000000000000000' /proc/self/status
 "$h" exec "$id" grep -qx '67108864' /sys/fs/cgroup/memory.max
 if [ "$action" = kill ] && [ -f "/var/lib/hatch/nerdctl/1935db59/containers/hatch/$id/hatch-isolated" ]; then
   result=$(printf 'native-kill %s\n' "$id" | "$h" session | tail -c +5)
   [[ "$result" == *'"killed"'* ]]
   [[ ! -d "/run/containerd/io.containerd.runtime.v2.task/hatch/$id" ]]
 else
   "$h" "$action" "$id"
 fi
 "$h" logs "$id" | grep -q alive
 [[ $("$h" inspect --format '{{.State.Status}}' "$key") == exited ]]
 "$h" ps -a --no-trunc --format '{{json .}}' | grep -F "$id" | grep -q 'Exited'
 [[ $("$h" inspect --format='{{.State.Status}}' "$id") == exited ]]
 "$h" ps -a | grep -F "$key" | grep -q Exited
 "$h" ps --filter=status=exited --no-trunc -q | grep -Fxq "$id"
 if "$h" ps --filter status=created -q --no-trunc | grep -Fxq "$id"; then exit 1; fi
 "$h" ps -a --format '{{.Names}} {{.Status}}' | grep -Fq "$key Exited"
 if [ "$action" = kill ]; then
   [[ $("$h" wait "$id") == 137 ]]
   [[ $("$h" inspect --format '{{.State.ExitCode}}' "$id") == 137 ]]
 fi
done
"$h" rm "$id"
echo 'Native runtime checks passed.'
