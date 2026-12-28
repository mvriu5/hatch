#!/bin/bash
# Private API worker for the paired Windows benchmark. Keep stdin open until complete.
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
mountpoint -q /run/hatch-core
if [[ -S /run/docker.sock ]];then mount --bind /dev/null /run/docker.sock;fi
d=$(mktemp -d /tmp/hatch-compare.XXXXXXXX)
api=
finish(){
    if [[ -n $api ]];then kill "$api" 2>/dev/null || true; wait "$api" || true;fi
    rm -f -- "$d/worker" "$d/dial"
    rmdir "$d"
}
trap finish EXIT
profile=release
if [[ ${1:-} == --debug-worker ]];then profile=debug; shift; fi
binary=native/target/x86_64-unknown-linux-musl/"$profile"/hatch-linux
if [[ ${1:-} == --reference ]];then binary=native/target/before-linux; shift; fi
install -m755 "$binary" "$d/worker"
if [[ $# == 1 ]];then
    "$d/worker" core import nginx:1.31.10-alpine-otel "$1" 1.31.10-alpine-otel >&2
fi
"$d/worker" core api serve </dev/null >&2 &
api=$!
for n in {1..120};do test -S /run/hatch-core/api.sock && break; sleep .05;done
test -S /run/hatch-core/api.sock
cat >"$d/dial" <<EOF
#!/bin/bash
set -eu
[[ \$(readlink /proc/$api/exe) == "$d/worker" ]]
[[ "\$*" == "--core-only core api dial-stdio" || "\$*" == "--core-only core api port-stdio" ]]
exec nsenter -t $api -m -- "$d/worker" "\$@"
EOF
chmod 700 "$d/dial"
echo "$d/dial"
read -rt 600 _ || true
