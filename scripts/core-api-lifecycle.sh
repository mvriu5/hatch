#!/bin/bash
# Inside scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-api-lifecycle.sh
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
"$h" core api serve &
api=$!
trap 'kill "$api" || true; wait "$api" || true' EXIT
python3 - <<'PY'
import socket,http.client,json,time,os
sock="/run/hatch-core/api.sock"
for _ in range(250):
    if os.path.exists(sock): break
    time.sleep(.02)
def req(method,path,body=None):
    c=http.client.HTTPConnection("localhost",timeout=6)
    c.sock=socket.socket(socket.AF_UNIX)
    c.sock.settimeout(6)
    c.sock.connect(sock)
    c.request(method,"/v1.48/containers/"+path,json.dumps(body) if body is not None else None)
    r=c.getresponse()
    data=r.read()
    assert r.status in (200,201,204),(r.status,path,data)
    c.close()
    if data:return json.loads(data)
volspec={"Image":"busybox:1.37","Cmd":["true"],"Volumes":{"/data":{}}}
key=req("POST","create",volspec)["Id"]
mount=req("GET",key+"/json")["Mounts"][0]
assert mount["Name"].startswith("anon-") and os.path.isdir(mount["Source"])
req("DELETE",key+"?v=1")
assert not os.path.exists(mount["Source"])
host={"PortBindings":{"1234/udp":[{"HostIp":"::1","HostPort":"41829"}]},"NetworkMode":"bridge","PidsLimit":64}
key=req("POST","create?name=dualcheck",{"Image":"busybox:1.37","Cmd":["sleep","60"],"HostConfig":host})["Id"]
req("POST",key+"/rename?name=renamed")
req("POST",key+"/update",{"RestartPolicy":{"Name":"no"}})
req("POST",key+"/start")
assert req("GET","renamed/json?size=1")["NetworkSettings"]["Ports"]==host["PortBindings"]
assert req("GET",key+"/top")["Processes"]
stats=req("GET",key+"/stats?stream=false&one-shot=true")
assert "eth0" in stats["networks"] and "blkio_stats" in stats
req("POST",key+"/kill?signal=KILL")
assert req("POST","prune")["ContainersDeleted"]==[key]
key=req("POST","create",{"Image":"busybox:1.37","Cmd":["sh","-c","exit 42"],"HostConfig":{"AutoRemove":True}})["Id"]
req("POST",key+"/start")
for _ in range(200):
    if not os.path.exists("/var/lib/hatch/core/containers/"+key):break
    time.sleep(.02)
assert json.load(open("/run/hatch-core/"+key+".exit"))["StatusCode"]==42
print("Docker lifecycle, port inspection, stats and automatic removal OK")
PY
