#!/usr/bin/env python3
"""Measure sleep latency, released memory and the cost of collecting insights.

Run as WSL root: python3 scripts/measure-gateway.py [BINARY] [--rounds N] [--seconds N]
Uses one temporary Compose project and private state directories. Prints JSON.
Start, resume, first HTTP response and released memory are separate results.
"""
import http.client, json, os, shutil, statistics, subprocess, sys, tempfile, time, uuid

args = sys.argv[1:]


def option(name, default):
    if name in args:
        i = args.index(name)
        value = int(args[i + 1])
        del args[i:i + 2]
        return value
    return default


ROUNDS = option("--rounds", 7)
SECONDS = option("--seconds", 6)
BIN = os.path.abspath(args[0]) if args else "/opt/hatch/hatch-linux"
KEY = "hatch-test-" + uuid.uuid4().hex[:8]
work = tempfile.mkdtemp(prefix=KEY)
COMPOSE = """
services:
  web:
    image: nginx:1.31.10-alpine-otel
    ports: ["127.0.0.1::80"]
  ballast:
    image: busybox:1.37
    stop_signal: SIGKILL
    command: ["sh", "-c", "x=$$(head -c 67108864 /dev/zero | tr '\\\\0' x); echo ready; while :; do sleep 60; done"]
"""
MANY = """
services:
""" + "".join(f"""  s{i}:
    image: busybox:1.37
    init: true
    command: ["sleep", "600"]
""" for i in range(25))
gateways = []


def env(name):
    return dict(os.environ, HATCH_STATE_DIR=f"{work}/{name}/state", HATCH_RUN_DIR=f"{work}/{name}/run")


def hatch(*a, name="main", cwd=None):
    r = subprocess.run([BIN, *a], env=env(name), cwd=cwd or work, capture_output=True, text=True, timeout=120)
    if r.returncode:
        raise SystemExit(f"{a}: {r.stdout}{r.stderr}")
    return r.stdout


def gateway(name, *a):
    os.makedirs(f"{work}/{name}", exist_ok=True)
    log = open(f"{work}/{name}/log", "w")
    p = subprocess.Popen([BIN, "gateway", "run", "--port", "17180", "--https-port", "17543", *a], env=env(name), stdout=log, stderr=log)
    gateways.append(p)
    for _ in range(200):
        if os.path.exists(f"{work}/{name}/run/gateway.sock"):
            return p
        time.sleep(0.02)
    raise SystemExit(open(f"{work}/{name}/log").read())


def stop(p):
    p.terminate()
    p.wait(60)
    gateways.remove(p)


def ids():
    out = subprocess.run(["ctr", "-n", "hatch", "containers", "ls", "-q", f'labels."com.docker.compose.project"=={KEY}'], capture_output=True, text=True, check=True).stdout
    return out.split()


def task(name):
    cid = next(i for i in ids() if hatch("inspect", "--format={{.Name}}", i).strip().strip("/") == f"{KEY}-{name}-1")
    rows = subprocess.run(["ctr", "-n", "hatch", "tasks", "ls"], capture_output=True, text=True, check=True).stdout
    pid = next((l.split()[1] for l in rows.splitlines() if l.startswith(cid)), None)
    return cid, pid


def cgroup(pid):
    return "/sys/fs/cgroup" + open(f"/proc/{pid}/cgroup").read().split("::")[1].strip()


def rss(pid):
    return next(int(l.split()[1]) for l in open(f"/proc/{pid}/status") if l.startswith("VmRSS"))


def cpu(pid):
    """CPU milliseconds of all threads, with nanosecond resolution."""
    total = 0
    for thread in os.listdir(f"/proc/{pid}/task"):
        try:
            total += int(open(f"/proc/{pid}/task/{thread}/schedstat").read().split()[0])
        except OSError:
            pass
    return total / 1e6


def shim(cid):
    for p in filter(str.isdigit, os.listdir("/proc")):
        try:
            c = open(f"/proc/{p}/cmdline").read()
        except OSError:
            continue
        if "containerd-shim" in c and cid in c:
            return int(p)
    return None


def state(service):
    status = json.loads(hatch("gateway", "status"))
    return next(p for p in status["sleep"] if p["project"] == KEY), status["http_port"]


def wait(service, wanted):
    for _ in range(300):
        row, port = state(service)
        if row["services"][service]["state"] == wanted:
            return row, port
        time.sleep(0.1)
    raise SystemExit(f"{service} did not become {wanted}")


def request(host, port):
    begin = time.perf_counter()
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    c.request("GET", "/", headers={"Host": f"{host}:{port}"})
    r = c.getresponse()
    r.read()
    if r.status != 200:
        raise SystemExit(f"HTTP {r.status}")
    return (time.perf_counter() - begin) * 1000


def summary(values):
    return {"median_ms": round(statistics.median(values), 2), "min_ms": round(min(values), 2), "max_ms": round(max(values), 2), "samples": len(values)}


def available():
    return next(int(l.split()[1]) for l in open("/proc/meminfo") if l.startswith("MemAvailable"))


def latency(result):
    open(work + "/compose.yaml", "w").write(COMPOSE)
    hatch("compose", "-p", KEY, "up", "-d", "--pull", "never")
    cid, _ = task("web")
    starts = []
    for _ in range(ROUNDS):
        hatch("stop", cid)
        begin = time.perf_counter()
        hatch("start", cid)
        starts.append((time.perf_counter() - begin) * 1000)
    result["cli_start_ms"] = summary(starts)
    config = {"version": 1, "sleep": {"idle_seconds": 1, "services": {"ballast": {"keep_alive": True}}}}
    host = f"web.{KEY}.localhost"
    p = gateway("main", "--no-insights")
    for mode in ("pause", "stop"):
        config["sleep"]["mode"] = mode
        json.dump(config, open(work + "/hatch.json", "w"))
        hatch("sleep", "enable", KEY)
        first, wake, warm = [], [], []
        for _ in range(ROUNDS):
            _, port = wait("web", "paused" if mode == "pause" else "stopped")
            first.append(request(host, port))
            warm.append(request(host, port))
            wake.append(state("web")[0]["last_wake_ms"])
        # The wake ends when the health probe succeeds, before the request is sent.
        result[f"{mode}_resume_or_start_ms"] = summary(wake)
        result[f"{mode}_first_http_ms"] = summary(first)
        result["warm_http_ms"] = summary(warm)
    # Ballast holds at least 64 MiB in anonymous memory.
    for mode in ("pause", "stop"):
        hatch("sleep", "disable", KEY)
        cid, pid = task("ballast")
        for _ in range(100):
            if "ready" in hatch("logs", "--tail", "1", cid):
                break
            time.sleep(0.1)
        group = cgroup(pid)
        before = int(open(group + "/memory.current").read())
        host_before = available()
        config["sleep"].update(mode=mode, services={"ballast": {"sleep": True}, "web": {"keep_alive": True}})
        json.dump(config, open(work + "/hatch.json", "w"))
        hatch("sleep", "enable", KEY)
        wait("ballast", "paused" if mode == "pause" else "stopped")
        time.sleep(1)
        after = int(open(group + "/memory.current").read()) if os.path.exists(group) else 0
        left = shim(cid)
        result[f"{mode}_memory"] = {"cgroup_before_mib": round(before / 2**20, 1), "cgroup_after_mib": round(after / 2**20, 1),
                                    "remaining_shim_rss_mib": round(rss(left) / 1024, 1) if left else 0,
                                    "host_available_change_mib": round((available() - host_before) / 1024, 1)}
    hatch("sleep", "disable", KEY)
    stop(p)
    hatch("compose", "-p", KEY, "down")


def overhead(result):
    open(work + "/compose.yaml", "w").write(MANY)
    daemon = int(subprocess.run(["pidof", "containerd"], capture_output=True, text=True).stdout.split()[0])
    result["overhead"] = []
    for count in (1, 10, 25):
        hatch("compose", "-p", KEY, "up", "-d", "--pull", "never", *[f"s{i}" for i in range(count)])
        time.sleep(3)
        # One sample per second instead of one in ten makes the cost measurable.
        for variant, options in (("no gateway", None), ("off", ["--no-insights"]), ("on", ["--insights-interval", "1"])):
            p = gateway(f"{variant}{count}", *options) if options else None
            time.sleep(2)
            # Threads that exit would lower the sum, so only the difference of long-lived ones counts.
            begin, base, clock = cpu(p.pid) if p else 0, cpu(daemon), time.monotonic()
            time.sleep(SECONDS)
            span = time.monotonic() - clock
            result["overhead"].append({
                "containers": count, "insights": variant,
                "gateway_cpu_ms_per_s": round((cpu(p.pid) - begin) / span, 3) if p else 0,
                "containerd_cpu_ms_per_s": round((cpu(daemon) - base) / span, 3),
                "gateway_rss_mib": round(rss(p.pid) / 1024, 1) if p else 0, "load": os.getloadavg()[0]})
            if p:
                stop(p)


def main():
    result = {"binary": BIN, "rounds": ROUNDS, "seconds": SECONDS, "date": time.strftime("%Y-%m-%d %H:%M"), "load_before": os.getloadavg()[0]}
    if "--overhead" not in args:
        latency(result)
    if "--latency" not in args:
        overhead(result)
    result["load_after"] = os.getloadavg()[0]
    print(json.dumps(result, indent=1))


try:
    main()
finally:
    for g in list(gateways):
        g.terminate()
        g.wait(60)
    if os.path.exists(work + "/compose.yaml"):
        subprocess.run([BIN, "compose", "-p", KEY, "down"], cwd=work, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for i in ids():
        subprocess.run([BIN, "rm", "-f", i], stdout=subprocess.DEVNULL)
    shutil.rmtree(work, ignore_errors=True)
