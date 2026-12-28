#!/bin/bash
# Run under core-isolated.sh with a private /run/hatch-core.
set -euo pipefail
[[ $(findmnt -n -o FSROOT -T /var/lib/hatch) == */hatch-isolated.* ]]
[[ $(readlink /proc/self/ns/mnt) != "$(readlink /proc/1/ns/mnt)" ]]
mountpoint -q /run/hatch-core
python3 - "${HATCH_BIN:-native/target/x86_64-unknown-linux-musl/release/hatch-linux}" <<'PY'
import os, select, socket, subprocess, sys, threading

with socket.socket(socket.AF_UNIX) as server:
    server.settimeout(5)
    server.bind('/run/hatch-core/api.sock')
    server.listen()
    with subprocess.Popen([sys.argv[1], '--core-only', 'core', 'api', 'dial-stdio'],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as child:
        watchdog = threading.Timer(15, child.kill)
        watchdog.start()
        try:
            with server.accept()[0] as peer:
                peer.settimeout(5)
                for data in (b'ping', b'\x00\xff\n', b'a'*4096):
                    assert child.stdin.write(data) == len(data)
                    assert peer.recv(len(data), socket.MSG_WAITALL) == data
                    peer.sendall(data)
                    # The next request waits for the response. No EOF or
                    # newline is available to flush the transport.
                    got = b''
                    while len(got) < len(data):
                        assert select.select([child.stdout], [], [], 5)[0], 'relay stalled'
                        chunk = os.read(child.stdout.fileno(), len(data)-len(got))
                        assert chunk
                        got += chunk
                    assert got == data
            assert child.wait(timeout=5) == 0
        finally:
            watchdog.cancel()
            if child.poll() is None:
                child.kill()
PY
