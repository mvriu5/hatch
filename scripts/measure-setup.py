#!/usr/bin/env python3
"""Measure what the start benchmark leaves out: creating containers and
bringing a Compose project to healthy. Run as Ubuntu root on an idle machine:

  core-isolated.sh busybox:1.37 nginx:1.31.10-alpine-otel -- \
      python3 measure-setup.py [--rounds N] WORKER [WORKER ...]

Several workers alternate within each round, so they see the same load.
"""
import json, os, statistics, subprocess, sys, tempfile, time

args = sys.argv[1:]
rounds = 7
if args[:1] == ["--rounds"]:
    rounds, args = int(args[1]), args[2:]
if not args or subprocess.call(["mountpoint", "-q", "/var/lib/hatch"]):
    sys.exit(__doc__)
IMAGE = "nginx:1.31.10-alpine-otel"

def core(worker, *a):
    return subprocess.run([worker, "core", *a], check=True, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True).stdout.strip()

def timed(f):
    begin = time.monotonic()
    value = f()
    return (time.monotonic() - begin) * 1000, value

def disk(key):
    out = subprocess.check_output(["du", "-sk", f"/var/lib/hatch/core/containers/{key}"], text=True)
    return int(out.split()[0]) / 1024

def project(worker, folder):
    with open(f"{folder}/compose.yaml", "w") as f:
        f.write("name: bench\nservices:\n")
        for n in range(4):
            f.write(f"""  web{n}:
    image: {IMAGE}
    command: [sh, -c, "touch /dev/shm/ok; exec sleep 60"]
    healthcheck: {{test: [CMD, test, -f, /dev/shm/ok], interval: 2s}}
""")
        f.write("  app:\n    image: busybox:1.37\n    command: [sleep, \"60\"]\n    depends_on:\n")
        for n in range(4):
            f.write(f"      web{n}: {{condition: service_healthy}}\n")
    file = f"{folder}/compose.yaml"
    took, _ = timed(lambda: core(worker, "compose", "-f", file, "up", "-d"))
    core(worker, "compose", "-f", file, "down")
    return took

def session(worker, key):
    """Warm starts through one resident worker, like the daemon does them."""
    with subprocess.Popen([worker, "core-session"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:
        def request(verb):
            p.stdin.write(f"{verb} {key}\n".encode())
            p.stdin.flush()
            reply = json.loads(p.stdout.read(int.from_bytes(p.stdout.read(4), "little")))
            assert reply.get("id") == key, reply
        out = []
        for n in range(6):
            took, _ = timed(lambda: request("core-start"))
            request("core-kill")
            if n:
                out.append(took)
        p.stdin.close()
        p.wait(timeout=5)
    return out

results = {w: {"create_ms": [], "disk_mib": [], "start_ms": [], "compose_ms": []} for w in args}
with tempfile.TemporaryDirectory() as folder:
    for n in range(rounds + 1):
        for w in args[n % len(args):] + args[:n % len(args)]:
            took, key = timed(lambda: core(w, "create", IMAGE, "sleep", "60"))
            size = disk(key)
            starts = session(w, key)
            core(w, "rm", "-f", key)
            up = project(w, folder)
            if n:  # The first round warms the page cache.
                r = results[w]
                r["create_ms"].append(took)
                r["disk_mib"].append(size)
                r["start_ms"] += starts
                r["compose_ms"].append(up)
for w, r in results.items():
    print(json.dumps({"worker": w, "rounds": rounds, **{
        k: {"median": round(statistics.median(v), 2), "min": round(min(v), 2), "max": round(max(v), 2)}
        for k, v in r.items()}}))
