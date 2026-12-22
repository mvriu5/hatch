#!/usr/bin/env python3
"""Integration test for domains, sleep, HTTPS, insights and doctor.

Run as WSL root: python3 scripts/gateway-smoke.py [HATCH_LINUX_BINARY]
Creates two temporary Compose projects and private state directories, and
removes them after success and failure. It needs the preloaded images nginx
and busybox. The Docker socket is hidden from the gateway, and all other
containers are compared before and after the run.
"""
import json, os, shutil, signal, socket, ssl, subprocess, sys, tempfile, threading, time, uuid

BIN = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else "/opt/hatch/hatch-linux"
KEY = "hatch-test-" + uuid.uuid4().hex[:8]
OTHER = KEY + "-other"
PORT = 17080
work = tempfile.mkdtemp(prefix=KEY)
env = dict(os.environ, HATCH_STATE_DIR=work + "/state", HATCH_RUN_DIR=work + "/run")
COMPOSE = r"""
services:
  web:
    image: nginx:1.31.10-alpine-otel
    ports: ["127.0.0.1::80"]
    depends_on: [api]
    command:
      - sh
      - -c
      - |
        head -c 60000 /dev/zero > /usr/share/nginx/html/slow
        echo 'server { listen 80; root /usr/share/nginx/html;
          location = /slow { limit_rate 10k; limit_rate_after 1; }
          location = /post { return 200 "posted"; }
          location = /echo { return 200 "$$http_host|$$http_x_forwarded_for|$$http_x_forwarded_proto|$$http_forwarded|$$http_x_real_ip"; } }' > /etc/nginx/conf.d/default.conf
        exec nginx -g 'daemon off;'
  api:
    image: nginx:1.31.10-alpine-otel
    depends_on: [db]
  db:
    image: busybox:1.37
    stop_grace_period: 5s
    command: ["sh", "-c", "trap 'echo got-term; exit 0' TERM; httpd -p 5432; while :; do sleep 0.1; done"]
  # A minimal upgrade server. The payload after the 101 response is echoed.
  ws:
    image: busybox:1.37
    init: true
    ports: ["127.0.0.1::8080"]
    command:
      - sh
      - -c
      - |
        printf '#!/bin/sh\nwhile read -r l; do [ "$${#l}" -le 1 ] && break; done\nprintf "HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\n\\r\\n"\nexec cat\n' > /tmp/s
        chmod +x /tmp/s
        exec nc -lk -p 8080 -e /tmp/s
  broken:
    image: nginx:1.31.10-alpine-otel
    ports: ["127.0.0.1::80"]
  worker:
    image: busybox:1.37
    init: true
    command: ["sleep", "600"]
"""
OTHER_COMPOSE = """
services:
  web:
    image: nginx:1.31.10-alpine-otel
    ports: ["127.0.0.1::80"]
"""
CONFIG = {
    "version": 1,
    "domains": {"services": {"web": {"aliases": [KEY + ".localhost"]}}},
    "sleep": {
        "mode": "stop", "idle_seconds": 3, "wake_timeout_seconds": 20, "max_attempts": 2,
        "services": {"api": {"sleep": True, "health": {"path": "/", "port": 80}},
                     "db": {"sleep": True, "health": {"port": 5432}},
                     "broken": {"health": {"path": "/missing", "port": 80}}},
    },
}
gateway = None
timings = {}
started = time.monotonic()


def step(text):
    print(f"[{time.monotonic() - started:5.1f}s] {text}", flush=True)


def hatch(*args, cwd=None, ok=True):
    r = subprocess.run([BIN, *args], cwd=cwd or work, env=env, capture_output=True, text=True, timeout=120)
    if ok and r.returncode:
        raise SystemExit(f"hatch {' '.join(args)} failed: {r.stdout}{r.stderr}")
    return r


def ctr(*args):
    return subprocess.run(["ctr", "-n", "hatch", *args], capture_output=True, text=True, check=True).stdout


def ids(project):
    return set(ctr("containers", "ls", "-q", f'labels."com.docker.compose.project"=={project}').split())


def tasks():
    return {l.split()[0]: (l.split()[1], l.split()[2]) for l in ctr("tasks", "ls").splitlines()[1:]}


def foreign():
    mine = ids(KEY) | ids(OTHER)
    everything = set(ctr("containers", "ls", "-q").split()) - mine
    # The other project belongs to the test but must stay untouched as well.
    return everything, {k: v for k, v in tasks().items() if k in everything}


def start_gateway():
    global gateway
    log = open(work + "/gateway.log", "a")
    hidden = "mount --bind /dev/null /run/docker.sock 2>/dev/null; exec \"$0\" \"$@\""
    gateway = subprocess.Popen(
        ["unshare", "-m", "sh", "-c", hidden, BIN, "gateway", "run", "--port", str(PORT), "--https-port", "17443", "--insights-interval", "1"],
        env=env, cwd="/", stdout=log, stderr=log)
    for _ in range(100):
        if gateway.poll() is not None:
            raise SystemExit("gateway exited: " + open(work + "/gateway.log").read())
        # A crash leaves the socket file behind, so ask instead of looking for it.
        if os.path.exists(work + "/run/gateway.sock") and status()["running"]:
            return
        time.sleep(0.05)
    raise SystemExit("gateway did not start")


def status():
    return json.loads(hatch("gateway", "status").stdout)


def service(name):
    return next(p for p in status()["sleep"] if p["project"] == KEY)["services"][name]


def wait(name, state, limit=25):
    end = time.monotonic() + limit
    while time.monotonic() < end:
        if service(name)["state"] == state:
            return
        time.sleep(0.2)
    raise SystemExit(f"{name} is {service(name)}, expected {state}")


def http(host, path="/", method="GET", headers=(), port=None, raw_host=None, tls=None, limit=30, body=b""):
    s = socket.create_connection(("127.0.0.1", port or status_port), timeout=limit)
    if body:
        headers = [*headers, f"Content-Length: {len(body)}"]
    if tls:
        s = tls.wrap_socket(s, server_hostname=host)
    value = raw_host if raw_host is not None else f"{host}:{port or status_port}"
    s.sendall((f"{method} {path} HTTP/1.1\r\nHost: {value}\r\nConnection: close\r\n" + "".join(h + "\r\n" for h in headers) + "\r\n").encode() + body)
    data = b""
    while chunk := s.recv(65536):
        data += chunk
    s.close()
    head, _, body = data.partition(b"\r\n\r\n")
    return int(head.split()[1]), head.decode().lower(), body.decode(errors="replace")


def expect(value, wanted, text):
    if value != wanted:
        raise SystemExit(f"{text}: got {value!r}, expected {wanted!r}")


def cleanup():
    if gateway and gateway.poll() is None:
        gateway.terminate()
        try:
            gateway.wait(60)
        except subprocess.TimeoutExpired:
            gateway.kill()
    jobs = [subprocess.Popen([BIN, "compose", "-p", p, "down", "-v"], cwd=d, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            for p, d in ((KEY, work), (OTHER, work + "/other")) if os.path.exists(d + "/compose.yaml")]
    for j in jobs:
        j.wait(120)
    left = ids(KEY) | ids(OTHER)
    for i in left:
        subprocess.run([BIN, "rm", "-f", i], env=env, stdout=subprocess.DEVNULL)
    shutil.rmtree(work, ignore_errors=True)
    print(f"cleanup: {len(left)} containers needed a forced removal", flush=True)


def main():
    global status_port
    before = foreign()
    os.mkdir(work + "/other")
    open(work + "/compose.yaml", "w").write(COMPOSE)
    open(work + "/other/compose.yaml", "w").write(OTHER_COMPOSE)
    json.dump(CONFIG, open(work + "/hatch.json", "w"))
    ups = [subprocess.Popen([BIN, "compose", "-p", p, "up", "-d", "--pull", "never"], cwd=d, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
           for p, d in ((KEY, work), (OTHER, work + "/other"))]
    for u in ups:
        expect(u.wait(90), 0, "compose up")
    other = {i: tasks()[i] for i in ids(OTHER)}
    step("two projects are up")

    plan = json.loads(hatch("sleep", "plan", KEY, "--json").stdout)
    actions = {s["service"]: s["action"] for s in plan["services"]}
    expect(actions, {"web": "stop", "api": "stop", "db": "stop", "ws": "stop", "broken": "stop", "worker": "keep"}, "plan")
    expect(plan["enabled"], False, "plan must not enable the policy")
    expect({s["service"]: s["depends_on"] for s in plan["services"]}["web"], ["api"], "Compose dependencies")
    # A broken configuration changes nothing.
    open(work + "/bad.json", "w").write('{"version":1,"sleep":{"idle_seconds":"x"}}')
    assert hatch("sleep", "enable", KEY, "--config", "bad.json", ok=False).returncode
    assert not os.path.exists(work + "/state/projects")
    hatch("sleep", "enable", KEY)
    # Another program on the preferred port.
    blocker = socket.create_server(("127.0.0.1", PORT))
    start_gateway()
    status_port = status()["http_port"]
    expect(status_port, PORT + 1, "port fallback")
    web = f"web.{KEY}.localhost"
    step("policy enabled, gateway runs without a Docker socket")

    code, _, body = http(web, "/echo", headers=["X-Forwarded-For: 8.8.8.8", "Forwarded: for=8.8.8.8", "X-Real-IP: 8.8.8.8"])
    expect((code, body), (200, f"{web}:{status_port}|127.0.0.1|http|for=127.0.0.1;host=\"{web}:{status_port}\";proto=http|"), "forwarded headers")
    expect(http(KEY + ".localhost")[0], 200, "alias")
    expect(http(f"web.{OTHER}.localhost")[0], 200, "automatic domain")
    for bad in ("example.com", "127.0.0.1", web.upper(), web + "."):
        expect(http(bad)[0], 400, "host " + bad)
    expect(http(web, raw_host=web)[0], 400, "missing port")
    expect(http(web, headers=["Host: other.localhost"])[0], 400, "two hosts")
    expect(http(web, "http://example.com/")[0], 400, "absolute target")
    expect(http(web, "example.com:443", "CONNECT")[0], 405, "CONNECT")
    expect(http("nothing.localhost")[0], 404, "unknown name")
    step("domains and header checks")

    begin = time.monotonic()
    code, _, body = http(web, "/slow")
    expect((code, len(body)), (200, 60000), "stream")
    assert time.monotonic() - begin > 4, "stream was not slow"
    assert service("web")["state"] == "awake", "service slept during a stream"
    step("a slow stream outlives the idle period")

    # Hold an upgraded connection while everything else goes to sleep.
    ws = socket.create_connection(("127.0.0.1", status_port), timeout=20)
    ws.sendall(f"GET / HTTP/1.1\r\nHost: ws.{KEY}.localhost:{status_port}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\n".encode())
    assert ws.recv(4096).startswith(b"HTTP/1.1 101"), "upgrade failed"
    for name in ("web", "api", "db", "broken"):
        wait(name, "stopped")
    expect((service("ws")["state"], service("ws")["active"]), ("awake", 1), "open WebSocket")
    ws.sendall(b"ping")
    expect(ws.recv(16), b"ping", "tunnel")
    ws.close()
    expect(service("worker")["state"], "awake", "worker")
    log = hatch("logs", KEY + "-db-1").stdout
    expect(log.count("got-term"), 1, "orderly stop signal")
    step("idle services stopped in order, the WebSocket stayed open")

    # 50 requests at once. Every POST must run exactly once.
    results = [None] * 50
    def call(i):
        results[i] = http(web, "/post", "POST", [f"User-Agent: probe-{i}-end"], body=b"data")[0]
    wakes = next(p for p in status()["sleep"] if p["project"] == KEY)["wakes"]
    begin = time.monotonic()
    threads = [threading.Thread(target=call, args=(i,)) for i in range(50)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    timings["stop_wake_50_requests_s"] = round(time.monotonic() - begin, 3)
    row = next(p for p in status()["sleep"] if p["project"] == KEY)
    expect(results, [200] * 50, "results")
    expect(row["wakes"] - wakes, 1, "wakes for 50 requests")
    expect(row["services"]["broken"]["state"], "stopped", "unrelated service")
    time.sleep(0.3)
    log = hatch("logs", KEY + "-web-1").stdout
    expect([log.count(f"probe-{i}-end") for i in range(50)], [1] * 50, "each POST runs once")
    step(f"50 concurrent POST requests woke the project once in {row['last_wake_ms']} ms")

    # A wake that never becomes healthy.
    stored = json.load(open(work + "/hatch.json"))
    stored["sleep"]["wake_timeout_seconds"] = 3
    json.dump(stored, open(work + "/hatch.json", "w"))
    hatch("sleep", "enable", KEY)
    codes = [http(f"broken.{KEY}.localhost") for _ in range(3)]
    expect([c[0] for c in codes], [503] * 3, "failed service")
    expect([json.loads(c[2])["error"] for c in codes], ["wake_failed", "wake_failed", "wake_backoff"], "failure codes")
    assert "retry-after" in codes[2][1]
    expect(http(web, "/")[0], 200, "other services keep working")
    # The short limit is only for the failing service.
    stored["sleep"]["wake_timeout_seconds"] = 20
    json.dump(stored, open(work + "/hatch.json", "w"))
    hatch("sleep", "enable", KEY)
    step("a failing service returns 503 and backs off")

    # Leave without waiting for the answer, then crash the gateway.
    wait("web", "stopped")
    s = socket.create_connection(("127.0.0.1", status_port))
    s.sendall(f"GET / HTTP/1.1\r\nHost: {web}:{status_port}\r\n\r\n".encode())
    time.sleep(0.2)
    s.close()
    wait("web", "awake")
    expect(service("web")["active"], 0, "abandoned request")
    wait("db", "stopped")
    gateway.kill()
    gateway.wait()
    start_gateway()
    expect(service("db")["state"], "stopped", "state after a crash")
    # The crash dropped the open minute of the history, so record some sleep now.
    time.sleep(2.5)
    begin = time.monotonic()
    expect(http(web, "/")[0], 200, "wake after a crash")
    timings["stop_wake_first_response_s"] = round(time.monotonic() - begin, 3)
    # A manual stop is final until the user starts the service again.
    hatch("stop", KEY + "-web-1")
    wait("web", "off")
    code, _, body = http(web, "/")
    expect((code, json.loads(body)["error"]), (503, "service_stopped"), "manual stop")
    time.sleep(1.5)
    expect(service("web")["state"], "off", "manual stop stays")
    hatch("start", KEY + "-web-1")
    wait("web", "awake")
    step("abandoned request, crash recovery and manual stop")

    # Pause keeps memory and resumes quickly.
    stored["sleep"].update(mode="pause", wake_timeout_seconds=20, idle_seconds=2)
    json.dump(stored, open(work + "/hatch.json", "w"))
    hatch("sleep", "enable", KEY)
    http(web, "/")
    wait("db", "paused")
    begin = time.monotonic()
    expect(http(web, "/")[0], 200, "resume")
    timings["pause_wake_first_response_s"] = round(time.monotonic() - begin, 3)
    step("pause and resume")

    info = hatch("https", "init").stdout
    assert "No trust store was changed" in info
    pem = work + "/ca.pem"
    open(pem, "w").write(hatch("https", "export").stdout)
    tls = ssl.create_default_context(cafile=pem)
    port = status()["https_port"]
    expect(http(web, "/echo", port=port, tls=tls)[2].split("|")[2], "https", "HTTPS")
    try:
        http("nothing.localhost", port=port, tls=tls)
        raise SystemExit("certificate for an unknown name")
    except ssl.SSLError:
        pass
    hatch("https", "rotate")
    try:
        http(web, port=port, tls=tls)
        raise SystemExit("old certificate still in use")
    except ssl.SSLCertVerificationError:
        pass
    open(pem, "w").write(hatch("https", "export").stdout)
    expect(http(web, port=port, tls=ssl.create_default_context(cafile=pem))[0], 200, "rotated HTTPS")
    assert "Nothing was changed" in hatch("https", "trust").stdout
    expect(os.stat(work + "/state/tls/ca.key").st_mode & 0o777, 0o600, "key permissions")
    step("local HTTPS with rotation")

    report = json.loads(hatch("doctor", "--json").stdout)
    expect(report["ok"], True, "doctor " + json.dumps([c for c in report["checks"] if c["severity"] == "error"]))
    assert any(c["code"] == "HATCH-G004" and c["severity"] == "warning" for c in report["checks"]), "port conflict not reported"
    open(f"{work}/state/projects/{OTHER}.json", "w").write("{broken")
    r = hatch("doctor", ok=False)
    assert r.returncode and "HATCH-G001" in r.stdout
    assert "Nothing was changed" in hatch("doctor", "--dry-run").stdout
    assert os.path.exists(f"{work}/state/projects/{OTHER}.json")
    fixed = hatch("doctor", "--fix").stdout
    assert not os.path.exists(f"{work}/state/projects/{OTHER}.json")
    hatch("doctor", "--rollback", fixed.split()[-1])
    expect(open(f"{work}/state/projects/{OTHER}.json").read(), "{broken", "rollback")
    step("doctor reports, repairs and rolls back")

    # disable leaves nothing asleep.
    wait("db", "paused")
    time.sleep(2.5)
    hatch("sleep", "disable", KEY)
    mine = ids(KEY)
    states = {i: t[1] for i, t in tasks().items() if i in mine}
    assert "PAUSED" not in states.values(), states
    gateway.terminate()
    expect(gateway.wait(60), 0, "shutdown")
    data = json.loads(hatch("insights", KEY, "--json", "--since", "10m").stdout)
    expect([p["project"] for p in data["projects"]], [KEY], "insights filter")
    rows = {c["service"]: c["total"] for c in data["projects"][0]["containers"]}
    assert rows["web"]["cpu_seconds"] > 0 and rows["web"]["network_rx_bytes"] > 0, rows["web"]
    assert rows["db"]["stopped_seconds"] > 0 and rows["db"]["paused_seconds"] > 0, rows["db"]
    # Only the manual stop and start counts. Policy wakes do not.
    expect((rows["web"]["restarts"], rows["db"]["restarts"]), (1, 0), "restarts")
    assert hatch("insights", KEY, "--csv").stdout.count("\n") > 5
    history = "".join(open(f"{work}/state/insights/{f}").read() for f in os.listdir(work + "/state/insights"))
    assert "nginx" not in history and "got-term" not in history, "commands in the history"
    step("insights")

    expect({i: tasks()[i] for i in ids(OTHER)}, other, "project without a policy")
    expect(foreign(), before, "foreign containers")
    blocker.close()
    print(json.dumps(timings))
    print("Gateway checks passed.")


signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
try:
    main()
except BaseException:
    try:
        print(open(work + "/gateway.log").read()[-3000:], file=sys.stderr)
    except OSError:
        pass
    raise
finally:
    cleanup()
