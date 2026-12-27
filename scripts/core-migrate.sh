#!/bin/bash
# HATCH_BIN=... bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-migrate.sh
# Requires a pre-layer BusyBox image in the private catalog.
set -euo pipefail
trap 'echo "Migration test failed at line $LINENO" >&2' ERR
mountpoint -q /var/lib/hatch
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
mountpoint -q /run/hatch-core
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
cd "$d"
c(){ timeout 60 "$h" core "$@"; }
images=(/var/lib/hatch/core/images/*)
[[ ${#images[@]} == 1 ]]
img=${images[0]}
[[ -d $img/rootfs && ! -e $img/layers ]]
cp "$img/image" original.json
cp "$img/spec" original.spec
# The original fixture may only have whole-second mtimes. Force a fractional
# timestamp, a non-default owner, hardlinks and a user attribute in the copy.
python3 - "$img/rootfs" <<'PY'
import os, sys
from pathlib import Path
entry = Path(sys.argv[1]) / "migration-sentinel"
with entry.open("xb") as f:
    f.write(b"snapshot")
os.chown(entry, 123, 456)
entry.chmod(0o640)
os.setxattr(entry, "user.hatch", b"migration")
os.link(entry, entry.with_name("migration-link"))
os.utime(entry, ns=(978307200123456789, 978307200123456789))
PY
# Compare the whole BusyBox tree, including links, permissions and ownership.
cat >tree.py <<'PY'
import hashlib, json, os, stat, sys
from pathlib import Path
root = Path(sys.argv[1])
links = {}
for path in sorted(root.rglob("*")):
    st = path.lstat()
    name = str(path.relative_to(root))
    data = ""
    if stat.S_ISLNK(st.st_mode):
        data = os.readlink(path)
    elif stat.S_ISREG(st.st_mode):
        data = (hashlib.sha256(path.read_bytes()).hexdigest(), links.setdefault(st.st_ino, name))
    attrs = {k: os.getxattr(path, k, follow_symlinks=False).hex()
             for k in sorted(os.listxattr(path, follow_symlinks=False)) if k.startswith("user.")}
    print(json.dumps([name, st.st_mode, st.st_uid, st.st_gid, st.st_mtime_ns, data, attrs]))
PY
python3 tree.py "$img/rootfs" >before.tree
mkdir app
echo migrated >app/input
cat >app/Dockerfile <<'EOF'
FROM busybox:1.37
COPY input /input
RUN cp /input /result
CMD ["cat","/result"]
EOF
build(){ c build --no-cache -t "$1" app; }
legacy(){
    [[ -d $img/rootfs && ! -e $img/layers ]]
    cmp "$img/image" original.json
    cmp "$img/spec" original.spec
}

# Unsupported side directories must not be discarded by a conversion.
mkdir "$img/extra"
echo keep >"$img/extra/marker"
build deferred:1
legacy
test "$(cat "$img/extra/marker")" = keep
unlink "$img/extra/marker"
rmdir "$img/extra"
c rmi deferred:1

# Even a stopped container can still depend on the original lower directory.
cid=$(c create busybox:1.37 sleep 30)
build pinned:1
legacy
c start "$cid"
test "$(c exec "$cid" cat /etc/passwd)" = "$(cat "$img/rootfs/etc/passwd")"
c rm -f "$cid"
c rmi pinned:1

# Two independent builders race for the same flat base. Both results must run.
build first:1 & p=$!
build second:1 & q=$!
status=0
wait "$p" || status=1
wait "$q" || status=1
test "$status" = 0
test "$(c run --rm first:1)" = migrated
test "$(c run --rm second:1)" = migrated
test -s "$img/layers"
test ! -e "$img/rootfs"
test -s "$img/migrated-oci"
cmp "$img/image" original.json
layer=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))[0])' "$img/layers")
python3 tree.py "/var/lib/hatch/core/layers/$layer" >after.tree
diff -u before.tree after.tree
cmp "$img/spec" original.spec
before=$(stat -c '%d:%i:%y' "$img/layers")
build reuse:1
test "$(stat -c '%d:%i:%y' "$img/layers")" = "$before"
test "$(c run --rm reuse:1)" = migrated
c run --rm busybox:1.37 sh -c 'test ! -e /result && test ! -e /input'

python3 - <<'PY'
import json
from pathlib import Path
root = Path("/var/lib/hatch/core")
base = json.loads(Path("original.json").read_bytes())
images = {}
for file in (root / "images").glob("*/image"):
    obj = json.loads(file.read_bytes())
    assert obj["ref"] not in images
    images[obj["ref"]] = file.parent
    if obj["ref"] == base["ref"]:
        assert obj["info"] == base["info"]
assert set(images) == {"busybox:1.37", "first:1", "second:1", "reuse:1"}, images
def layers(name):
    return json.loads((images[name] / "layers").read_bytes())
lower = layers("busybox:1.37")
child = layers("reuse:1")
assert len(lower) == 1 and child[:-1] == lower, (lower, child)
upper = root / "layers" / child[-1]
assert (upper / "result").read_text() == "migrated\n"
assert not (upper / "bin" / "busybox").exists()
PY
echo 'Automatic migration passed with deferred conversion, parallel builds and shared layers'
