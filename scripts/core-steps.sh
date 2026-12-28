#!/bin/bash
# Run with core-isolated.sh busybox:1.37 -- bash scripts/core-steps.sh
set -euo pipefail
trap 'echo "Failed at line $LINENO" >&2' ERR
mountpoint -q /var/lib/hatch
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
cd "$d"
mkdir ctx
cat >ctx/Dockerfile <<'EOF'
FROM busybox:1.37
ARG VERSION=1
COPY first /first
RUN echo "$VERSION" >/version && cp /first /output
COPY last /last
CMD ["cat","/version","/output","/last"]
EOF
echo a >ctx/first
echo b >ctx/last
build() { "$h" core build "$@" ctx; }
expect() { grep -qF "$1" log || { cat log >&2; return 1; }; }
run() { test "$("$h" core run --rm "$1" | tr '\n' ' ')" = "$2 "; }
# Race conversion of a legacy base, snapshot writes and OCI layer publication.
pids=()
for i in 1 2 3 4; do build -t steps:$i >out$i 2>&1 & pids+=("$!"); done
for i in "${pids[@]}"; do wait "$i" || { cat out*; exit 1; }; done
for i in 1 2 3 4; do run steps:$i '1 a b'; done
build -t steps:1 >log 2>&1
expect '"tag_hit":true'
echo c >ctx/last
build -t steps:1 >log 2>&1
expect '"step_hits":2'
expect '"step_misses":1'
run steps:1 '1 a c'
run steps:2 '1 a b'
build -t steps:1 --build-arg VERSION=2 >log 2>&1
expect '"step_hits":0'
run steps:1 '2 a c'
build -t steps:1 --no-cache >log 2>&1
expect '"bypass":true'
run steps:1 '1 a c'
cache=/var/lib/hatch/core/cache/steps
# Same-length corruption, including tar padding, must be detected.
for f in "$cache"/*/blobs/sha256/*; do
    printf X | dd of="$f" bs=1 seek=$(($(stat -c%s "$f")-1)) conv=notrunc status=none
done
build -t steps:repair >log 2>&1
expect '"step_hits":0'
run steps:repair '1 a c'
build -t steps:reused >log 2>&1
expect '"step_hits":3'
run steps:reused '1 a c'
# Failed commands must leave both the old tag and the shared cache intact.
count=$(find "$cache" -name layer | wc -l)
echo d >ctx/first
echo 'RUN false' >>ctx/Dockerfile
if build -t steps:1 >log 2>&1; then exit 1; fi
test "$count" = "$(find "$cache" -name layer | wc -l)"
run steps:1 '1 a c'
sed -i '$d' ctx/Dockerfile
echo a >ctx/first
test "$("$h" core cache prune-builds)" -gt 0
test ! -e "$cache"
build -t steps:1 >log 2>&1
expect '"tag_hit":false'
expect '"step_hits":0'
run steps:1 '1 a c'
# Each HTTP request extracts this same tar to an independent random directory.
"$h" core api serve >api.log 2>&1 &
api=$!
trap 'kill "$api" || true; wait "$api" || true; rm -rf -- "$d"' EXIT
for n in {1..100}; do test -S /run/hatch-core/api.sock && break; sleep .05; done
tar --format=ustar -cf input.tar -C ctx Dockerfile first last
for i in 1 2; do
    curl --fail --silent --show-error --unix-socket /run/hatch-core/api.sock \
        -H 'Content-Type: application/x-tar' --data-binary @input.tar \
        'http://localhost/v1.48/build?t=steps:http&networkmode=none' >log
    expect 'Successfully built'
done
expect 'tag_hit\":true'
run steps:http '1 a c'
# Hold a RUN open while another process changes its base tag.
sed -i 's/^FROM busybox:1.37/FROM steps:1/; s/^RUN .*/RUN echo waiting; sleep 2/' ctx/Dockerfile
build -t steps:race >log 2>&1 &
job=$!
for n in {1..100}; do if grep -q waiting log; then break; fi; sleep .05; done
expect waiting
if "$h" core cache prune-builds 2>/dev/null; then exit 1; fi
"$h" core rmi steps:1
if wait "$job"; then exit 1; fi
if "$h" core image inspect steps:race 2>/dev/null; then exit 1; fi
echo 'Concurrent migration, step reuse, corruption, prune and revalidation OK'
