#!/bin/bash
# Shared layers must show the same files as one unpacked directory.
# Run through core-isolated.sh with busybox:1.37.
set -euo pipefail
trap 'echo "Failed in line $LINENO" >&2' ERR
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
c(){ "$h" core "$@"; }
base=/var/lib/hatch/core
d=$(mktemp -d);trap 'rm -rf "$d"' EXIT
cd "$d"
cat >make.py <<'PY'
# Write OCI layouts with unusual but valid layers, and one with a wrong digest.
import gzip,hashlib,io,json,os,sys,tarfile
def layer(*entries):
    raw=io.BytesIO()
    with tarfile.open(fileobj=raw,mode="w",format=tarfile.GNU_FORMAT) as t:
        for name,kind,mode,uid,data in entries:
            i=tarfile.TarInfo(name);i.mode=mode;i.uid=i.gid=uid
            if kind=="d":i.type=tarfile.DIRTYPE;t.addfile(i)
            elif kind=="l":i.type=tarfile.SYMTYPE;i.linkname=data;t.addfile(i)
            else:
                data=data.encode();i.size=len(data);t.addfile(i,io.BytesIO(data))
    return raw.getvalue()
def layout(path,layers,lie=None,config={}):
    blobs=path+"/blobs/sha256";os.makedirs(blobs)
    def put(data,media):
        name=hashlib.sha256(data).hexdigest();open(f"{blobs}/{name}","wb").write(data)
        return {"mediaType":media,"digest":"sha256:"+name,"size":len(data)}
    diffs=["sha256:"+hashlib.sha256(l).hexdigest() for l in layers]
    if lie:diffs[-1]="sha256:"+hashlib.sha256(lie).hexdigest()
    v="application/vnd.oci.image."
    conf=put(json.dumps({"architecture":"amd64","os":"linux","config":{"Entrypoint":["/bin/sh"],"Cmd":["-c","true"],**config},"rootfs":{"type":"layers","diff_ids":diffs}}).encode(),v+"config.v1+json")
    man=put(json.dumps({"schemaVersion":2,"mediaType":v+"manifest.v1+json","config":conf,"layers":[put(gzip.compress(l,1,mtime=0),v+"layer.v1.tar+gzip") for l in layers]}).encode(),v+"manifest.v1+json")
    man["annotations"]={"org.opencontainers.image.ref.name":"core"}
    json.dump({"schemaVersion":2,"manifests":[man]},open(path+"/index.json","w"))
    json.dump({"imageLayoutVersion":"1.0.0"},open(path+"/oci-layout","w"))
busybox=io.BytesIO()
root=sys.argv[1]
with tarfile.open(fileobj=busybox,mode="w",format=tarfile.GNU_FORMAT) as t:
    for n in sorted(os.listdir(root)):t.add(f"{root}/{n}",n)
busybox=busybox.getvalue()
one=layer(("app","d",0o755,7,""),("app/keep","f",0o640,7,"keep"),("app/gone","f",0o644,0,"x"),
    ("app/sub","d",0o711,8,""),("app/sub/old","f",0o644,0,"old"),("full","d",0o755,0,""),("full/a","f",0o644,0,"a"),
    ("swap","d",0o755,0,""),("swap/in","f",0o644,0,"in"),("link","l",0o777,0,"app"))
two=layer(("app/sub/new","f",0o600,9,"new"),("app/.wh.gone","f",0,0,""),("full/.wh..wh..opq","f",0,0,""),
    ("full/b","f",0o644,0,"b"),(".wh.swap","f",0,0,""),("swap","f",0o644,0,"file now"),("etc/passwd","f",0o644,0,"root:x:0:0::/root:/bin/sh\nsvc:x:50:51::/srv:/bin/sh\n"))
three=layer(("other","f",0o644,0,"other"))
layout("good",[busybox,one,two],config={"User":"svc","Env":["A=1"],"WorkingDir":"/app"})
layout("sibling",[busybox,one,three])
# Claims the digest of a shared layer for different content.
layout("lie",[busybox,layer(("evil","f",0o644,0,"evil"))],lie=one)
layout("forged",[busybox,layer(("evil","f",0o644,0,"evil"))],lie=b"never seen")
# Writing through a link of the layer below needs one common directory.
layout("through",[busybox,one,layer(("link/extra","f",0o644,0,"extra"))])
PY
python3 make.py "$(ls -d "$base"/images/*/rootfs)"
cat >tree.py <<'PY'
import hashlib,os,stat,sys
root=sys.argv[1]
def show(p):
    s=os.lstat(p);k=stat.S_IFMT(s.st_mode)
    data=os.readlink(p) if stat.S_ISLNK(k) else hashlib.sha256(open(p,"rb").read()).hexdigest() if stat.S_ISREG(k) else ""
    print(os.path.relpath(p,root),oct(s.st_mode),s.st_uid,s.st_gid,data)
for d,ds,fs in os.walk(root):
    ds.sort()
    if d!=root:show(d)
    for n in sorted(fs+[x for x in ds if os.path.islink(f"{d}/{x}")]):
        if n not in ("dev",):show(f"{d}/{n}")
PY
merged(){
    # Read the image the way a container sees it.
    local dir=$1 low=
    for n in $(python3 -c 'import json,sys;print(*reversed(json.load(open(sys.argv[1]))))' "$dir/layers");do low+=$n:;done
    mkdir -p empty view
    (cd "$base/layers" && mount -t overlay overlay -o "lowerdir=$low$d/empty" "$d/view")
    python3 tree.py view;umount view
}
image(){ grep -lF "\"ref\":\"$1\"" "$base"/images/*/image | xargs dirname; }
c import good:1 good core
dir=$(image good:1)
test -s "$dir/layers"
merged "$dir" >shared
/opt/hatch/umoci unpack --image good:core flat >/dev/null 2>&1 || umoci unpack --image good:core flat
python3 tree.py flat/rootfs >flat.txt
diff flat.txt shared
python3 - "$dir/spec" flat/config.json <<'PY'
import json,sys
a,b=(json.load(open(p))["process"] for p in sys.argv[1:])
for p in (a,b):p["user"].setdefault("additionalGids",[])
for k in ("args","cwd","user"):assert a[k]==b[k],(k,a[k],b[k])
assert sorted(e for e in b["env"] if not e.startswith("TERM="))==sorted(a["env"]),(a["env"],b["env"])
PY
count(){ find "$base/layers" -mindepth 1 -maxdepth 1 -type d | wc -l; }
test "$(count)" = 3
test "$(c run --rm good:1 -c 'id -u; pwd; cat keep sub/new 2>/dev/null; ls' | head -n 2 | tr '\n' ' ')" = '50 /app '
c import sibling:1 sibling core
test "$(count)" = 4
# The shared base has the same files on disk, not copies.
test "$(c run --rm sibling:1 -c 'cat /app/gone /other')" = xother
if c import forged:1 forged core 2>forged.log;then exit 1;fi
grep -q 'digest mismatch' forged.log
test "$(count)" = 4
# A known digest uses the verified files and ignores the forged ones.
c import lie:1 lie core
test "$(count)" = 4
if c run --rm lie:1 -c 'test -e /evil' 2>/dev/null;then exit 1;fi
c rmi lie:1
test "$(c run --rm sibling:1 -c 'ls /evil 2>/dev/null; cat /app/gone')" = x
c import through:1 through core 2>through.log
grep -q 'Cannot share layers' through.log
test "$(c run --rm through:1 -c 'cat /app/extra; ls -l /link | grep -c ^l')" = extra1
# Containers keep the layers of a removed image. The last one frees them.
id=$(c create good:1 -c 'sleep 60')
c rmi good:1
test "$(count)" = 4
c start "$id";c rm -f "$id"
test "$(count)" = 3
c rmi sibling:1
test "$(count)" = 0
echo 'Shared layers match unpacked images'
