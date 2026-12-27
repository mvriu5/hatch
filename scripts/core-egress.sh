#!/bin/bash
# Run in scripts/core-isolated.sh busybox:1.37 -- bash scripts/core-egress.sh.
# The simulated public endpoints exist solely in a new, loopback-only netns.
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
if [[ ${1:-} != --net ]]; then
    exec unshare --net bash "$0" --net "$(readlink /proc/self/ns/net)"
fi
test "$(readlink /proc/self/ns/net)" != "$2"
test "$(ip -o link show | wc -l)" = 1
h=$(realpath "${HATCH_BIN:-/opt/hatch/hatch-core-linux}")
ip link set lo up
ip address add 8.8.8.8/32 dev lo
ip -6 address add 2606:4700:4700::1111/128 dev lo nodad
for mode in tcp6 udp4 dual; do
    case "$mode" in
        tcp6) args=(--ipv6);;
        udp4) args=(--udp);;
        dual) args=(--ipv6 --udp);;
    esac
"$h" core network create --driver outbound "${args[@]}" core-egress
id=$("$h" core create --network core-egress busybox:1.37 sleep 90)
trap '"$h" core rm -f "$id"' EXIT
"$h" core start "$id"
python3 - "hatch-ep-$id" "$mode" <<'PY'
import socket, subprocess, sys
for family, address in [(socket.AF_INET, "8.8.8.8"), (socket.AF_INET6, "2606:4700:4700::1111")]:
    if family == socket.AF_INET6 and sys.argv[2] == "udp4":
        continue
    for typ in (socket.SOCK_DGRAM, socket.SOCK_STREAM):
        if typ == socket.SOCK_DGRAM and sys.argv[2] == "tcp6":
            continue
        print("testing", address, typ.name, flush=True)
        with socket.socket(family,typ) as s:
            s.bind((address,0))
            if typ==socket.SOCK_STREAM:
                s.listen(1)
            s.settimeout(4)
            script = """
import socket
with socket.socket(%d,%d) as c:
    c.settimeout(4)
    c.connect((%r,%d))
    for i in range(2):
        c.sendall(b'hello')
        assert c.recv(99)==b'reply'
""" % (family,typ,address,s.getsockname()[1])
            with subprocess.Popen(["ip","netns","exec",sys.argv[1],"python3","-c",script]) as peer:
                if typ==socket.SOCK_DGRAM:
                    sender=None
                    for i in range(2):
                        payload,src=s.recvfrom(99)
                        assert payload==b'hello'
                        assert sender is None or src==sender
                        sender=src
                        s.sendto(b'reply',src)
                else:
                    conn,_=s.accept()
                    with conn:
                        conn.settimeout(4)
                        for i in range(2):
                            assert conn.recv(5,socket.MSG_WAITALL)==b'hello'
                            conn.sendall(b'reply')
                assert peer.wait(timeout=5)==0
print("Isolated outbound",sys.argv[2],"passed")
PY
"$h" core rm -f "$id"
trap - EXIT
"$h" core network rm core-egress
done
# Combining independent egress grants must not enable IPv6 datagrams.
"$h" core network create --driver outbound --ipv6 core-six
"$h" core network create --driver outbound --udp --subnet 10.89.23.0/24 core-four
id=$("$h" core create --network core-six --network core-four busybox:1.37 sleep 90)
trap '"$h" core rm -f "$id"' EXIT
"$h" core start "$id"
ip -n "hatch-ep-$id" route get 8.8.8.8 | grep -F 'dev hatchudp src 10.89.23.'
ip -n "hatch-ep-$id" -6 route get 2606:4700:4700::1111 | grep -F 'dev lo'
echo 'Separate grants remain isolated'
