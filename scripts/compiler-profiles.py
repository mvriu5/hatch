"""Build and measure Hatch Core release variants on the Windows packaging host."""
import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import time
import uuid
from multiprocessing.connection import Listener
from threading import Thread

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target/profiles"
WINDOWS = "x86_64-pc-windows-msvc"
WORKER = "x86_64-unknown-linux-musl"
TARGETS = {"windows": WINDOWS, "worker": WORKER}
VARIANTS = {
    "release": {},
    "thin": {"OPT_LEVEL": "3", "LTO": "thin"},
    "fat": {"OPT_LEVEL": "3", "LTO": "fat"},
    "pgo": {"OPT_LEVEL": "3", "LTO": "thin"},
}


def binary(directory, target):
    return directory / target / "release" / ("hatch.exe" if target == WINDOWS else "hatch-linux")


def build(directory, target, variant, flag=None):
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("CARGO_PROFILE_RELEASE_") or key in (
            "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "LLVM_PROFILE_FILE"
        ):
            del env[key]
    for key, value in VARIANTS[variant].items():
        env["CARGO_PROFILE_RELEASE_" + key] = value
    # Cargo's encoded form keeps profile paths with spaces in one argument.
    env["CARGO_ENCODED_RUSTFLAGS"] = flag or ""
    cmd = ["cargo", "build", "--locked", "--release", "--target", target,
           "--target-dir", directory]
    if target == WORKER:
        cmd.extend(["--manifest-path", "native/Cargo.toml"])
    start = time.perf_counter()
    subprocess.run(cmd, check=True, cwd=ROOT, env=env)
    seconds = time.perf_counter() - start
    exe = binary(directory, target)
    print(f"{exe}: {exe.stat().st_size} bytes, {seconds:.3f} s", flush=True)
    return exe, seconds


def windows_workload(exe, raw=None):
    """Exercise real client routing and IPC against a deterministic local peer."""
    name = "hatch-training-" + uuid.uuid4().hex
    env = dict(os.environ, HATCH_PIPE=name, HATCH_LINUX="/bin/false", HATCH_DISTRO=name)
    if raw:
        env["LLVM_PROFILE_FILE"] = str(raw / "%m-%p.profraw")
    key = "a" * 64
    # Hold back the larger reply for measurement.
    listing = json.dumps([{"Id": key, "Name": f"app-{i}"} for i in range(32 if raw else 64)])
    replies = [
        (b"core-running", {"ids": [key]}),
        (b"core-start " + key.encode(), {"core": key}),
        (b"features", {"exec": True, "windowsPid": 1, "coreOnly": True}),
        (b"core-exec", {"code": 0, "stdout": listing, "stderr": ""}),
        (b"core-kill " + key.encode(), {"core": key}),
    ]
    errors = []

    def serve(listener):
        try:
            for expected, reply in replies:
                with listener.accept() as pipe:
                    request = pipe.recv_bytes(65536).split(b"\n")[0]
                    if request != expected and not (
                        expected == b"core-exec" and request.startswith(b"core-exec ")
                    ):
                        raise ValueError(f"Unexpected pipe command: {request!r}")
                    data = json.dumps(reply).encode()
                    pipe.send_bytes(len(data).to_bytes(4, "little") + data)
        except Exception as error:
            errors.append(error)

    with Listener(rf"\\.\pipe\{name}", family="AF_PIPE") as listener:
        thread = Thread(target=serve, args=(listener,), daemon=True)
        thread.start()
        start = time.perf_counter_ns()
        for args, expected in [(["running"], key), (["start", key], key),
                               (["ps", "-a"], listing), (["kill", key], key)]:
            output = subprocess.check_output([exe, *args], env=env, timeout=15)
            if output.decode().strip() != expected:
                raise ValueError(f"Incorrect response for {args}")
        ms = (time.perf_counter_ns() - start) / 1e6
        thread.join(timeout=5)
        if errors:
            raise errors[0]
        if thread.is_alive():
            raise TimeoutError("Incomplete pipe workload")
    return {"cli_batch_ms": ms}


def workload(target, exe, distro, raw=None):
    if target == WINDOWS:
        return windows_workload(exe, raw)
    if (not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}", distro)
            or distro.lower() in {"docker-desktop", "docker-desktop-data"}):
        raise ValueError("Invalid training distro")
    cmd = ["wsl.exe", "-d", distro, "-u", "root", "--cd", str(ROOT),
           "--exec", "/usr/bin/python3", "-I", "-B", "scripts/profile-worker.py",
           exe.relative_to(ROOT).as_posix()]
    if raw:
        cmd.append(raw.relative_to(ROOT).as_posix())
    return json.loads(subprocess.check_output(cmd, timeout=180))


def profdata():
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    default = sysroot / "lib/rustlib" / WINDOWS / "bin/llvm-profdata.exe"
    tool = Path(os.environ.get("LLVM_PROFDATA", default)).resolve(strict=True)
    version = subprocess.check_output(["rustc", "-vV"], text=True)
    llvm = re.search(r"LLVM version: ([\d.]+)", version).group(1)
    actual = subprocess.check_output([tool, "--version"], text=True)
    if not re.search(r"LLVM version " + re.escape(llvm) + r"(?![\d.])", actual):
        raise RuntimeError(f"Need llvm-profdata from Rust's LLVM {llvm}")
    return tool


def merge(tool, raw):
    files = list(raw.glob("*.profraw"))
    if not files or any(path.stat().st_size == 0 for path in files):
        raise RuntimeError("Missing or empty training profiles")
    merged = raw.parent / "hatch.profdata"
    subprocess.run([tool, "merge", "--failure-mode=any", "-o", merged, raw], check=True)
    summary = subprocess.check_output([tool, "show", merged], text=True)
    print(summary, flush=True)
    if not re.search(r"Maximum function count: [1-9]", summary):
        raise RuntimeError("Training recorded no execution counts")
    return merged


def compile_variant(name, variant, distro):
    target = TARGETS[name]
    directory = OUT / f"{name}-{variant}"
    if variant != "pgo":
        return build(directory, target, variant)[0]

    tool = profdata()
    directory.mkdir(parents=True, exist_ok=True)
    # Unique paths also invalidate Cargo's fingerprint when only the data changes.
    training = Path(tempfile.mkdtemp(dir=directory, prefix="training-"))
    raw = training / "raw"
    raw.mkdir()
    instrumented, _ = build(directory / "instrumented", target, variant, "-Cprofile-generate")
    for _ in range(3):
        workload(target, instrumented, distro, raw)
    merged = merge(tool, raw)
    optimized, _ = build(directory, target, variant, f"-Cprofile-use={merged}")
    workload(target, optimized, distro)
    return optimized


def measure(name, variants, rounds, distro):
    target = TARGETS[name]
    paths = {v: binary(OUT / f"{name}-{v}", target) for v in variants}
    results = {v: [] for v in variants}
    for path in paths.values():
        workload(target, path, distro)
    for i in range(rounds):
        offset = i % len(variants)
        for v in variants[offset:] + variants[:offset]:
            results[v].append(workload(target, paths[v], distro))
    report = OUT / f"{name}-samples.json"
    report.write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(report)
    for v, samples in results.items():
        print(v, paths[v].stat().st_size, "bytes")
        for key in samples[0]:
            values = sorted(row[key] for row in samples)
            print(f"  {key} median {statistics.median(values):.3f}, "
                  f"p95 {values[(95 * rounds - 1) // 100]:.3f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["build", "measure"])
    parser.add_argument("platform", choices=TARGETS)
    parser.add_argument("variants", choices=VARIANTS, nargs="+")
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--distro", default="Ubuntu")
    args = parser.parse_args()
    if args.rounds < 1 or len(args.variants) != len(set(args.variants)):
        parser.error("Choose positive rounds and distinct variants")
    if args.action == "build":
        for variant in args.variants:
            compile_variant(args.platform, variant, args.distro)
    else:
        measure(args.platform, args.variants, args.rounds, args.distro)


if __name__ == "__main__":
    main()
