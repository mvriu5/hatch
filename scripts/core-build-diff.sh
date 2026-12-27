#!/bin/bash
# scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-build-diff.sh
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
cd "$d"
c(){ "$h" core "$@"; }
echo original >note
cat >Dockerfile <<'EOF'
FROM busybox:1.37
COPY note /note
EOF
c build --no-cache -t diff-base:1 .
echo updated >input
cat >Dockerfile <<'EOF'
FROM diff-base:1
COPY input /input
RUN cp /input /output
CMD ["cat","/note","/output"]
EOF
c build --no-cache -t diff-child:1 .
test "$(c run --rm diff-child:1)" = $'original\nupdated'
python3 - <<'PY'
import pathlib, json
root=pathlib.Path('/var/lib/hatch/core')
images={json.loads(p.read_bytes())['ref']:p.parent for p in (root/'images').glob('*/image')}
def layers(tag):
    return json.loads((images[tag]/'layers').read_bytes())
base=layers('diff-base:1')
child=layers('diff-child:1')
assert child[:-1]==base,(base,child)
upper=root/'layers'/child[-1]
assert (upper/'output').read_text().strip()=='updated'
assert not (upper/'note').exists()
PY
cat >Dockerfile <<'EOF'
FROM diff-child:1
RUN rm /note && echo replaced >/output
CMD ["sh","-c","test ! -e /note && cat /output"]
EOF
c build --no-cache -t diff-delete:1 .
test "$(c run --rm diff-delete:1)" = replaced
test "$(c run --rm diff-child:1)" = $'original\nupdated'
test "$(c run --rm diff-base:1 cat /note)" = original
echo "Shared build layers and removal fallback passed"
