#!/bin/bash
# Ubuntu root. Run the Core checks at the same time, each in its own catalog.
# HATCH_BIN selects the worker. Pass check names to run a subset.
set -uo pipefail
cd "$(dirname "$0")"
bb=busybox:1.37
ng=nginx:1.31.10-alpine-otel
pg=docker.io/library/postgres:16-alpine
declare -A images=([features]="$bb $ng" [smoke]=$ng [resources]=$bb [bridge]=$bb
    [compose]=$bb [policy]=$bb [session]=$bb [build]=$bb [cache]=$bb [postgres]=$pg
    [layers]=$bb [stack]=$bb [login]=$bb [steps]=$bb)
names=("$@")
if [[ ${#names[@]} = 0 ]];then names=("${!images[@]}");fi
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
declare -A jobs
for n in "${names[@]}";do
    # shellcheck disable=SC2086
    timeout -k 10 150 bash core-isolated.sh ${images[$n]} -- bash "core-$n.sh" >"$out/$n" 2>&1 </dev/null &
    jobs[$n]=$!
done
failed=0
for n in "${names[@]}";do
    if wait "${jobs[$n]}";then echo "PASS $n: $(tail -n 1 "$out/$n")"
    else echo "FAIL $n";tail -n 25 "$out/$n";failed=1;fi
done
exit $failed
