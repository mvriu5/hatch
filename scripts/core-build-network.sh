#!/bin/bash
# From the repository inside WSL as root:
# bash scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-build-network.sh
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
if [[ ${1:-} != --net ]]; then
    exec unshare --net --mount --propagation private bash "$0" --net "$(readlink /proc/self/ns/net)"
fi
test "$(readlink /proc/self/ns/net)" != "$2"
test "$(ip -o link show | wc -l)" = 1
test "$(findmnt -n -o PROPAGATION -T /etc/resolv.conf)" = private
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
ip link set lo up
ip address add 8.8.8.8/32 dev lo
ip address add 10.23.0.12/32 dev lo
d=$(mktemp -d)
trap 'rm -rf -- "$d"' EXIT
echo 'nameserver 127.0.0.1' >"$d/resolver"
mount --bind "$d/resolver" "$(readlink -f /etc/resolv.conf)"
cd "$d"
python3 - "$h" <<'PY'
from pathlib import Path
import http.server, socket, socketserver, struct, subprocess, sys, threading

class Dns(socketserver.BaseRequestHandler):
    def handle(self):
        query,sock=self.request
        name=b'\x05build\x04test\x00'
        if not query[12:].startswith(name):
            sock.sendto(query[:2]+struct.pack('!HHHHH',0x8183,1,0,0,0)+query[12:],self.client_address)
            return
        part=query[12:12+len(name)+4]
        record=b''
        if part[-4:]==b'\x00\x01\x00\x01':
            record=b'\xc0\x0c'+struct.pack('!HHIH',1,1,60,4)+socket.inet_aton('8.8.8.8')
        head=query[:2]+struct.pack('!HHHHH',0x8180,1,int(bool(record)),0,0)
        sock.sendto(head+part+record,self.client_address)

class Http(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Length','9')
        self.send_header('Connection','close')
        self.end_headers()
        self.wfile.write(b'filtered\n')

def build(tag,opts,body):
    Path('Dockerfile').write_text('FROM busybox:1.37\n'+body+'\n')
    subprocess.run([sys.argv[1],'core','build','--no-cache',*opts,'-t',tag,'.'],check=True,timeout=40)

with socketserver.UDPServer(('127.0.0.1',53),Dns) as dns, socketserver.TCPServer(('0.0.0.0',0), Http) as http:
    for server in [dns,http]:
        threading.Thread(target=server.serve_forever,daemon=True).start()
    port=http.server_address[1]
    offline=f'! wget -T 2 -O /dev/null http://8.8.8.8:{port}/'
    build('offline:local',[],'RUN '+offline)
    build('online:local',['--network=outbound'],f'''RUN grep -q 127.0.0.11 /etc/resolv.conf && wget -T 4 -O /probe http://build.test:{port}/
RUN ! wget -T 2 -O /dev/null http://10.23.0.12:{port}/
RUN --network=none {offline}
RUN --network=none grep -q filtered /probe && test ! -e /etc/resolv.conf''')
print('Native RUN passed with offline defaults, filtered TCP and DNS, offline override and resolver cleanup')
PY
