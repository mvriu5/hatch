#!/bin/bash
# Pull from a private registry with a local TLS server.
# Run through core-isolated.sh with busybox:1.37.
set -euo pipefail
trap 'echo "Failed in line $LINENO" >&2' ERR
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
if ! mountpoint -q /var/lib/hatch;then echo 'Run through core-isolated.sh' >&2;exit 1;fi
d=$(mktemp -d);server=
trap 'if [[ -n $server ]];then kill "$server";fi;rm -rf "$d"' EXIT
root=$(ls -d /var/lib/hatch/core/images/*/rootfs)
cd "$d"
openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 1 \
    -subj /CN=localhost -addext subjectAltName=DNS:localhost 2>/dev/null
cat >server.py <<'PY'
import base64,gzip,hashlib,http.server,json,ssl,subprocess,sys
tar=subprocess.check_output(["tar","-C",sys.argv[1],"-c","."])
blobs={}
def put(data,media):
    name="sha256:"+hashlib.sha256(data).hexdigest();blobs[name]=(data,media)
    return {"mediaType":media,"digest":name,"size":len(data)}
v="application/vnd.oci.image."
conf=put(json.dumps({"architecture":"amd64","os":"linux","config":{"Cmd":["echo","private image"]},"rootfs":{"type":"layers","diff_ids":["sha256:"+hashlib.sha256(tar).hexdigest()]}}).encode(),v+"config.v1+json")
man=put(json.dumps({"schemaVersion":2,"mediaType":v+"manifest.v1+json","config":conf,"layers":[put(gzip.compress(tar,1),v+"layer.v1.tar+gzip")]}).encode(),v+"manifest.v1+json")
blobs["1"]=blobs[man["digest"]]
want="Basic "+base64.b64encode(b"alice:s3cret word").decode()
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.headers.get("Authorization")!=want:
            self.send_response(401);self.send_header("WWW-Authenticate",'Basic realm="test"');self.send_header("Content-Length","0");self.end_headers();return
        data,media=(b"{}","application/json") if self.path=="/v2/" else blobs.get(self.path.rsplit("/",1)[1],(None,None))
        self.send_response(200 if data is not None else 404)
        data=data or b""
        self.send_header("Content-Type",media or "text/plain");self.send_header("Content-Length",str(len(data)));self.end_headers()
        if self.command=="GET":self.wfile.write(data)
    do_HEAD=do_GET
    def log_message(self,*a):pass
s=http.server.ThreadingHTTPServer(("127.0.0.1",0),H)
c=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);c.load_cert_chain("cert.pem","key.pem")
s.socket=c.wrap_socket(s.socket,server_side=True)
open("port","w").write(str(s.server_port));s.serve_forever()
PY
python3 server.py "$root" & server=$!
for _ in $(seq 100);do if [[ -s port ]];then break;fi;sleep 0.1;done
reg=localhost:$(cat port)
export SSL_CERT_FILE=$d/cert.pem
if "$h" core pull "$reg/app:1" 2>/dev/null;then exit 1;fi
if printf wrong | "$h" core login "$reg" -u alice --password-stdin 2>/dev/null;then exit 1;fi
if "$h" core login "$reg" -u alice -p x 2>/dev/null;then exit 1;fi
# PowerShell ends piped text with a Windows line break.
printf 's3cret word\r\n' | "$h" core login "$reg" -u alice --password-stdin
auth=/var/lib/hatch/core/auth/config.json
test "$(stat -c %a "$auth")" = 600
"$h" core pull "$reg/app:1"
test "$("$h" core run --rm "$reg/app:1")" = 'private image'
"$h" core logout "$reg"
if grep -q "$reg" "$auth";then exit 1;fi
"$h" core rmi "$reg/app:1"
if "$h" core pull "$reg/app:1" 2>/dev/null;then exit 1;fi
echo 'Private registry checks passed'
