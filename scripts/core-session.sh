#!/bin/bash
# Verify repeated starts through the real worker without altering host mounts.
set -euo pipefail
export HATCH_BIN=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
python3 - <<'PY'
import json, os, statistics, subprocess, time
from pathlib import Path
h = os.environ["HATCH_BIN"]
def cli(*args):
    return subprocess.check_output([h, "core", *args], text=True).strip()
def mounts():
    with open("/proc/self/mountinfo") as f:
        return [line for line in f if " /sys/fs/bpf " in line]
before = mounts()
key = cli("create", "--memory", "64m", "busybox:1.37", "sleep", "120")
try:
    with subprocess.Popen([h, "core-session"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        def request(command):
            proc.stdin.write((command+" "+key+"\n").encode())
            proc.stdin.flush()
            size = int.from_bytes(proc.stdout.read(4), "little")
            result = json.loads(proc.stdout.read(size))
            assert result.get("core") == key, result
        timings = []
        for _ in range(10):
            start = time.perf_counter()
            request("core-start")
            timings.append(round(1000*(time.perf_counter()-start), 2))
            pid = json.loads(cli("inspect", key))[0]["State"]["Pid"]
            with open(f"/proc/{pid}/status") as f:
                status = dict(line.strip().split(":",1) for line in f if ":" in line)
            assert int(status["Seccomp"]) == 2 and int(status["NoNewPrivs"]) == 1
            assert int(status["CapEff"],16) == 0
            group = f"/sys/fs/cgroup/hatch-core/{key}"
            with open(group+"/memory.max") as f:
                assert int(f.read()) == 64*1024*1024
            request("core-kill")
        # An endpoint created *after* session init must still be visible to
        # the monitor. A failed cache clone must not weaken device policy.
        if os.environ.get("HATCH_TEST_BRIDGE"):
            net="core-session-"+key[:12]
            cli("network","create","--driver","bridge",net)
            first=key
            try:
                key=cli("create","--network",net,"busybox:1.37","sleep","90")
                try:
                    devices=[]
                    for _ in range(3):
                        request("core-start")
                        main_pid=json.loads(cli("inspect",key))[0]["State"]["Pid"]
                        assert Path(f"/proc/{main_pid}/ns/net").stat().st_ino != Path("/proc/self/ns/net").stat().st_ino
                        for task in Path(f"/proc/{proc.pid}/task").glob("*/children"):
                            try:
                                for child in task.read_text().split():
                                    base=Path("/proc")/child
                                    if key.encode() in (base/"cmdline").read_bytes().split(b"\0"):
                                        entries=(base/"mountinfo").read_text().splitlines()
                                        print("Monitor",child,[line for line in entries if " /sys/fs/bpf " in line])
                                        devices.extend(line.split()[2] for line in entries if " /sys/fs/bpf " in line and " - bpf " in line)
                            except FileNotFoundError:
                                continue
                        request("core-kill")
                    print("Bridge monitor bpffs devices",devices)
                    assert len(devices)==3 and len(set(devices))==1
                finally:
                    cli("rm","-f",key)
            finally:
                key=first
                cli("network","rm",net)
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0
        print("First start", timings[0], "warm median", statistics.median(timings[1:]), "ms")
finally:
    cli("rm", "-f", key)
assert mounts() == before
PY
