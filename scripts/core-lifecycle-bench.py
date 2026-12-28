"""Run via core-isolated.sh busybox:1.37 -- python3 scripts/core-lifecycle-bench.py 100."""
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import statistics
import subprocess
import sys
import time


live = Path("/run/hatch-core")
endpoint = live / "api.sock"
image = "busybox:1.37"


def request(method, path, body=None, wait=False):
    conn = http.client.HTTPConnection("localhost")
    conn.sock = socket.socket(socket.AF_UNIX)
    conn.sock.settimeout(30)
    conn.sock.connect(str(endpoint))
    conn.request(method, "/v1.48/containers/" + path,
                 None if body is None else json.dumps(body))
    response = conn.getresponse()
    if response.status not in (200, 201, 204):
        raise RuntimeError(path, response.status, response.read())
    if wait:
        return conn, response
    data = response.read()
    conn.close()
    return json.loads(data) if data else None


def ticks(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def bench(n, pid):
    times = {key: [] for key in ("create", "start", "createStart", "inspect", "kill")}
    ids = []
    for i in range(n):
        t = time.monotonic_ns()
        key = request("POST", f"create?name=core-bench-{i}", {
            "Image": image, "Cmd": ["sleep", "180"],
            "HostConfig": {"NetworkMode": "none"},
        })["Id"]
        end = time.monotonic_ns()
        times["create"].append((end - t) / 1e6)
        request("POST", key + "/start")
        started = time.monotonic_ns()
        times["start"].append((started - end) / 1e6)
        times["createStart"].append((started - t) / 1e6)
        state = request("GET", key + "/json")["State"]
        times["inspect"].append((time.monotonic_ns() - started) / 1e6)
        if not state["Running"]:
            raise RuntimeError(state)
        t = time.monotonic_ns()
        request("POST", key + "/kill")
        times["kill"].append((time.monotonic_ns() - t) / 1e6)
        ids.append(key)
    for key, values in times.items():
        print(f"n={n} {key} median_ms={statistics.median(values):.4f} "
              f"p95_ms={sorted(values)[n*95//100-1]:.4f}", flush=True)
    # Leave headroom under the 32-connection API limit.
    for key in ids[:24]:
        request("POST", key + "/start")
    waits = [request("POST", key + "/wait", wait=True) for key in ids[:24]]
    time.sleep(1)
    start = time.monotonic()
    before = ticks(pid)
    time.sleep(10)
    cpu = (ticks(pid) - before) / os.sysconf("SC_CLK_TCK")
    print(f"n={n} idle_wait_cpu_pct={100*cpu/(time.monotonic()-start):.3f}", flush=True)
    for key, (conn, response) in zip(ids, waits):
        request("POST", key + "/kill")
        status = json.loads(response.read())
        if status["StatusCode"] != 137:
            raise RuntimeError(status)
        response.close()
        conn.close()


def main():
    root = subprocess.check_output(["findmnt", "-n", "-o", "FSROOT", "-T",
                                    "/var/lib/hatch"], text=True).strip()
    if not Path(root).name.startswith("hatch-isolated.") or not live.is_mount():
        sys.exit("Use scripts/core-isolated.sh")
    n = int(sys.argv[1])
    if n not in (100, 1000):
        sys.exit("Use 100 or 1000")
    worker = live / "bench-worker"
    shutil.copy(os.environ.get("HATCH_BIN", "native/target/x86_64-unknown-linux-musl/release/hatch-linux"), worker)
    worker.chmod(0o700)
    with subprocess.Popen([worker, "core", "api", "serve"]) as api:
        try:
            for _ in range(500):
                if endpoint.exists():
                    break
                time.sleep(.01)
            bench(n, api.pid)
        finally:
            api.terminate()


if __name__ == "__main__":
    main()
