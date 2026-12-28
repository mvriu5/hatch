"""Offline musl workload. Invoke from compiler-profiles.py in a trusted WSL distro."""
import ctypes
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time


def main():
    # Python before 3.12 lacks os.unshare.
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(0x00020000) != 0:  # CLONE_NEWNS
        raise OSError(ctypes.get_errno(), "Cannot isolate mount namespace")
    subprocess.run(["/usr/bin/mount", "--make-rprivate", "/"], check=True)
    # No host catalog, runtime sockets, privileged container or external image.
    for path in ("/var/lib", "/run", "/tmp"):
        subprocess.run(["/usr/bin/mount", "-t", "tmpfs", "-o",
                        "mode=700,size=256m", "tmpfs", path], check=True)
    Path("/var/lib/hatch").mkdir(mode=0o700)
    exe = "/tmp/hatch-linux"
    shutil.copyfile(sys.argv[1], exe)
    os.chmod(exe, 0o700)
    env = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "HOME": "/tmp"}
    if len(sys.argv) == 3:
        env["LLVM_PROFILE_FILE"] = str(Path(sys.argv[2]).absolute() / "%m-%p.profraw")
    os.chdir("/tmp")
    context = Path("context")
    context.mkdir()
    (context / "Dockerfile").write_text(
        'FROM scratch\nCOPY . /app/\nENV MODE=offline\nCMD ["/app/program"]\n'
    )
    for i in range(32 if "LLVM_PROFILE_FILE" in env else 64):
        (context / f"part-{i}").write_bytes(bytes(range(256)) * 64)

    def run(*args):
        return subprocess.check_output(
            [exe, "--core-only", "core", *args], env=env, text=True, timeout=60
        ).strip()

    tag = "localhost/hatch-profile:1"
    start = time.perf_counter_ns()
    run("build", "--no-cache", "--network=none", "-t", tag, "context")
    built = time.perf_counter_ns()
    if "amd64" not in run("image", "inspect", tag):
        raise ValueError("Unexpected image")
    begin = time.perf_counter_ns()
    key = run("create", "--network", "none", tag)
    if not re.fullmatch("[0-9a-f]{64}", key) or key not in run("inspect", key):
        raise ValueError("Container inspection failed")
    if key not in run("ps", "-aq").splitlines():
        raise ValueError("Missing container")
    run("rm", key)
    end = time.perf_counter_ns()
    if run("ps", "-aq"):
        raise ValueError("Container removal failed")
    print(json.dumps({"build_ms": (built - start) / 1e6,
                      "catalog_ms": (end - begin) / 1e6}))


if __name__ == "__main__":
    main()
