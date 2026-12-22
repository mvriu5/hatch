#!/bin/bash
set -euo pipefail
h=/opt/hatch/hatch-core-linux
log=$(mktemp)
"$h" dev "probe-$$" nginx:1.31.10-alpine-otel 80 1 >"$log" 2>&1 &
pid=$!
cleanup() {
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" || true
    cat "$log" >&2
    rm -f "$log"
}
trap cleanup EXIT
for i in {1..60}; do
    grep -q '127.0.0.1:' "$log" && break
    sleep .1
done
port=$(grep -o '127.0.0.1:[0-9]*' "$log" | head -1)
test -n "$port"
curl --noproxy '*' -fsS --max-time 5 "http://$port/" -o /dev/null
echo 'round,wake_http_seconds'
for i in {1..9}; do
    for j in {1..30}; do
        if [ "$(grep -c 'idle: paused' "$log")" -ge "$i" ]; then break; fi
        sleep .1
    done
    test "$(grep -c 'idle: paused' "$log")" -ge "$i"
    curl --noproxy '*' -fsS --max-time 5 -w "$i,%{time_total}\n" "http://$port/" -o /dev/null
done
