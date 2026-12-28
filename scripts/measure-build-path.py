"""Run with core-isolated.sh nginx:1.31.10-alpine-otel -- python3 scripts/measure-build-path.py."""
import concurrent.futures
import http.client
import io
import json
import os
from pathlib import Path
import shutil
import socket
import statistics
import subprocess
import tempfile
import tarfile
import time

base = "nginx:1.31.10-alpine-otel"
catalog = Path("/var/lib/hatch")
if (not subprocess.check_output(["findmnt", "-n", "-o", "FSROOT", "-T", catalog],
                                text=True).strip().startswith("/var/tmp/hatch-isolated.")
        or os.readlink("/proc/self/ns/mnt") == os.readlink("/proc/1/ns/mnt")):
    raise SystemExit("Requires core-isolated.sh")

with tempfile.TemporaryDirectory() as work:
    worker = Path(work) / "worker"
    shutil.copyfile(os.getenv("HATCH_BIN", "native/target/x86_64-unknown-linux-musl/release/hatch-linux"), worker)
    worker.chmod(0o700)
    ctx = Path(work) / "context"
    ctx.mkdir()
    recipe = ctx / "Dockerfile"
    recipe.write_text(f'FROM {base}\nCOPY input /input\nRUN cp /input /output\nCMD ["cat","/output"]\n')
    (ctx / "input").write_bytes(b"Hatch comparison fixture\n" * 1024)

    def build(tag, *args):
        start = time.perf_counter_ns()
        result = subprocess.run([worker, "core", "build", *args, "-t", tag, ctx],
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        elapsed = (time.perf_counter_ns() - start) / 1e6
        if result.returncode:
            raise RuntimeError(result.stderr)
        for line in result.stderr.splitlines():
            if not line.startswith("Build cache "):
                print(line, flush=True)
        return elapsed

    def report(name, samples):
        print(name, "median_ms", round(statistics.median(samples), 3),
              "samples", [round(v, 3) for v in samples], flush=True)

    report("first", [build("bench:first", "--no-cache")])
    report("no-cache", [build(f"bench:n{i}", "--no-cache") for i in range(10)])

    upload = io.BytesIO()
    with tarfile.open(fileobj=upload, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name in ("Dockerfile", "input"):
            tar.add(ctx / name, arcname=name)
    sock = Path("/run/hatch-core/api.sock")

    def http_build(tag, flags=""):
        start = time.perf_counter_ns()
        client = http.client.HTTPConnection("localhost")
        client.sock = socket.socket(socket.AF_UNIX)
        client.sock.settimeout(30)
        try:
            client.sock.connect(str(sock))
            client.request("POST", f"/v1.48/build?t={tag}&networkmode=none{flags}",
                           upload.getvalue(), {"Content-Type": "application/x-tar"})
            reply = client.getresponse()
            body = reply.read()
            elapsed = (time.perf_counter_ns() - start) / 1e6
            if reply.status != 200 or b"Successfully built" not in body or b'"error"' in body:
                raise RuntimeError(body)
            return elapsed
        finally:
            client.close()

    with subprocess.Popen([worker, "core", "api", "serve"], stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL) as api:
        try:
            for _ in range(100):
                if sock.is_socket():
                    break
                time.sleep(.05)
            http_build("bench:http")
            report("http-repeat", [http_build("bench:http") for _ in range(5)])
            report("http-no-cache", [http_build(f"bench:http{i}", "&nocache=1") for i in range(10)])
        finally:
            api.terminate()

    recipe.write_text(recipe.read_text().replace("CMD", "COPY suffix /suffix\nCMD"))
    suffix = ctx / "suffix"
    suffix.write_text("warmup")
    build("bench:steps")
    timings = []
    for i in range(5):
        suffix.write_text(str(i))
        timings.append(build("bench:steps"))
    report("suffix", timings)
    report("warm", [build("bench:steps") for _ in range(5)])
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        timings = []
        for i in range(5):
            start = time.perf_counter_ns()
            list(pool.map(build, [f"bench:p{i}-{j}" for j in range(4)]))
            timings.append((time.perf_counter_ns() - start) / 1e6)
        report("parallel-4", timings)
    recipe.write_text('FROM scratch\nCOPY data /data\nCMD ["/data"]\n')
    (ctx / "data").write_bytes(bytes(24 << 20))
    report("24MiB-no-cache", [build("bench:large", "--no-cache") for _ in range(5)])
    build("bench:large")
    report("24MiB-warm", [build("bench:large") for _ in range(5)])
    tags = {json.loads(p.read_bytes())["ref"] for p in (catalog / "core/images").glob("*/image")}
    if not all(f"bench:p{i}-{j}" in tags for i in range(5) for j in range(4)):
        raise SystemExit("Missing parallel result")
    for tag in ("bench:n9", "bench:http", "bench:http9", "bench:steps", "bench:p4-3"):
        check = "test -s /input && cmp /input /output"
        if tag in ("bench:steps", "bench:p4-3"):
            check += ' && test "$(cat /suffix)" = 4'
        subprocess.run([worker, "core", "run", "--rm", tag, "/bin/sh", "-c", check], check=True)
