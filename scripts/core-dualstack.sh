#!/bin/bash
# Only run under scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-dualstack.sh
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
h=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
core() { "$h" core "$@"; }
net=core-probe
core network create --driver bridge --ipv6 --subnet 10.89.17.0/24 "$net"
core network inspect "$net" | grep -F fd89:6861:7463:11::/64
port=$(python3 - <<'PY'
import socket
with socket.socket() as s:
    s.bind(("127.0.0.1",0))
    print(s.getsockname()[1])
PY
)
first=$(core run -d --network "$net" -p "$port:9898" -p "$port:9898/udp" -p "[::1]:$port:9898/tcp" -p "[::1]:$port:9898/udp" busybox:1.37 sleep 90)
second=$(core run -d --network "$net" busybox:1.37 sleep 90)
core port "$first"
core inspect "$first" | python3 -c 'import json,sys
data=json.load(sys.stdin)[0]["NetworkSettings"]
assert data["GlobalIPv6Address"]=="fd89:6861:7463:11::2",data
for p in ["9898/tcp","9898/udp"]:
    assert {k["HostIp"] for k in data["Ports"][p]}=={"127.0.0.1","::1"}'
python3 - "$first" "$second" "$port" <<'PY'
import socket as s, subprocess, sys
one,two,port=sys.argv[1:]
# Use Python only as a test peer. The process enters just the endpoint network.
server=subprocess.Popen(["ip","netns","exec","hatch-ep-"+one,"python3","-u","-c", """
import socket as s,selectors
sel=selectors.DefaultSelector()
for family,addr in [(s.AF_INET,"0.0.0.0"),(s.AF_INET6,"::")]:
    for kind in (s.SOCK_DGRAM,s.SOCK_STREAM):
        sock=s.socket(family,kind)
        if family==s.AF_INET6:sock.setsockopt(s.IPPROTO_IPV6,s.IPV6_V6ONLY,1)
        sock.bind((addr,9898))
        if kind==s.SOCK_STREAM:sock.listen(16)
        sel.register(sock,selectors.EVENT_READ,kind)
print("READY")
while True:
    for key,_ in sel.select():
        if key.data==s.SOCK_STREAM:
            with key.fileobj.accept()[0] as client:
                client.sendall(client.recv(8192))
        else:
            data,peer=key.fileobj.recvfrom(65535)
            key.fileobj.sendto(data,peer)
"""],stdout=subprocess.PIPE)
try:
    assert server.stdout.readline()==b"READY\n"
    for family,addr in [(s.AF_INET,"127.0.0.1"),(s.AF_INET6,"::1")]:
        with s.create_connection((addr,int(port)),timeout=3) as client:
            client.sendall(b"hello");assert client.recv(50)==b"hello"
        with s.socket(family,s.SOCK_DGRAM) as a,s.socket(family,s.SOCK_DGRAM) as b:
            for client in a,b:
                client.settimeout(3)
                client.connect((addr,int(port)))
            for data in [b"",b"udp",b"x"*16384]:
                a.send(data)
                b.send(b"other")
                assert b.recv(65535)==b"other" and a.recv(65535)==data
    subprocess.run(["ip","netns","exec","hatch-ep-"+two,"python3","-c","""
import socket as s
for kind in (s.SOCK_DGRAM,s.SOCK_STREAM):
    with s.socket(s.AF_INET6,kind) as c:
        c.settimeout(4)
        c.connect(("fd89:6861:7463:11::2",9898))
        c.send(b"peer")
        assert c.recv(50)==b"peer"
"""],check=True)
finally:
    server.terminate()
    server.wait(timeout=3)
PY
core rm -f "$second"
core rm -f "$first"
core network rm "$net"
echo 'IPv4 and IPv6, UDP and TCP, multiple clients and dual-stack bridge passed'
