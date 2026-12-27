#!/bin/bash
# Optional real Docker CLI tests against an isolated Hatch worker, without Docker Engine.
# bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-api-client.sh
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
mountpoint -q /run/hatch-core
if [[ -S /run/docker.sock ]];then mount --bind /dev/null /run/docker.sock;fi
test ! -S /run/docker.sock
unset DOCKER_CONTEXT DOCKER_API_VERSION DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_CONFIG=/run/hatch-core/test-docker
mkdir -m 700 "$DOCKER_CONFIG"
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
id=$("$h" core create --name test-terminal busybox:1.37 sleep 100)
"$h" core start "$id"
"$h" core api serve &
api=$!
trap 'kill $api || :; "$h" core rm -f "$id"' EXIT
export DOCKER_HOST=unix:///run/hatch-core/api.sock
for i in {1..100};do test -S /run/hatch-core/api.sock && break; sleep .05;done
timeout 8 docker -H "$DOCKER_HOST" exec -t test-terminal sh -c 'test -t 0 && test -t 1 && test -t 2 && echo tty-ok && grep ^NoNewPrivs /proc/self/status && stty size'

python3 - <<'PY'
import http.client, socket, json, time
class Local(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(7)
        self.sock.connect('/run/hatch-core/api.sock')
def post(path,data=None):
    conn=Local('local')
    conn.request('POST',path,body=json.dumps(data).encode() if data else None)
    resp=conn.getresponse()
    assert resp.status in (200,201),resp.read()
    return conn,resp
c,r=post('/containers/test-terminal/exec',dict(Tty=True, ConsoleSize=[31,99], AttachStdout=True, AttachStderr=True, Cmd=['sh','-c','stty size; sleep 1; stty size']))
key=json.loads(r.read())['Id']
c,r=post('/exec/'+key+'/start',dict(Tty=True))
before=r.readline().strip()
print('Start:',before)
assert before==b'31 99'
resize,resp=post('/exec/'+key+'/resize?h=34&w=112')
print('resize status',resp.status)
after=r.read().strip()
print('Resized:',after)
assert after==b'34 112'
PY
python3 - <<'PY'
import pty, os, select, time
pid,master=pty.fork()
if pid==0:
    os.execl('/usr/bin/docker','docker','-H',os.getenv('DOCKER_HOST'),'exec','-it','test-terminal','sh','-c','echo ready; read message; printf "answer=%s" "$message"')
deadline=time.monotonic()+5
log=b''
sent=False
while time.monotonic()<deadline:
    if not select.select([master],[],[],.25)[0]:
        continue
    try:
        chunk=os.read(master,8192)
    except OSError:
        break
    if not chunk:
        break
    log+=chunk
    if not sent and b'ready' in log:
        os.write(master,b'hatch-input\r')
        sent=True
print('interactive',log)
os.close(master)
assert b'answer=hatch-input' in log
assert os.waitpid(pid,0)[1]==0
PY
export DOCKER_BUILDKIT=0
ctx=/run/hatch-core/build-test
mkdir -p "$ctx"
printf '%s\n' 'FROM scratch' 'COPY hello /hello' 'CMD ["/hello"]' >"$ctx/Dockerfile"
echo hi >"$ctx/hello"
d(){ timeout 40 docker -H "$DOCKER_HOST" "$@"; }
d build -t local-test:one "$ctx"
d inspect --format '{{.Id}}' local-test:one
d build -q --no-cache -t local-test:two "$ctx"
d image inspect --format '{{.Id}}' local-test:two
printf '%s\n' 'FROM busybox:1.37' 'COPY hello /hello' 'ENTRYPOINT ["/bin/cat"]' 'CMD ["/hello"]' >"$ctx/Dockerfile"
d build -t local-test:three "$ctx"
d create --name build-run local-test:three
d start build-run
d wait build-run | grep -qx 0
d logs build-run | grep -qx hi
d rm build-run
printf '%s\n' 'FROM scratch' 'ADD https://invalid.example/file /bad' >"$ctx/Dockerfile"
if d build -t local-test:bad "$ctx";then exit 1;fi
echo 'Unsupported instructions rejected'
