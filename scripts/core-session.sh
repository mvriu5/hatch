#!/bin/bash
# Verify repeated starts through the real worker without altering host mounts.
set -euo pipefail
export HATCH_BIN=${HATCH_BIN:-/opt/hatch/hatch-core-linux}
python3 - <<'PY'
import json, os, statistics, subprocess, time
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
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0
        print("First start", timings[0], "warm median", statistics.median(timings[1:]), "ms")
finally:
    cli("rm", "-f", key)
assert mounts() == before
PY
