"""Offline importer for trusted Hatch overlayfs catalogs. See docs/migration.md.

Only the importer reads the legacy namespace. Keep all writers stopped through
cutover. Run each phase in a fresh private mount namespace as Ubuntu root.
"""

import collections
import ctypes
import fcntl
import json
import os
import pathlib
import re
import secrets
import shlex
import shutil
import subprocess
import sys

P = pathlib.Path


def ctr(*a):
    return subprocess.check_output(["ctr", "-n", "hatch", *a], text=True)


def records():
    for id in ctr("c", "ls", "-q").split():
        c = json.loads(ctr("c", "info", id))
        l = c["Labels"]
        s = c["Spec"]
        yield id, c, l, s


def require(ok, msg):
    if not ok:
        raise RuntimeError(msg)


require(
    __name__ == "__main__"
    and len(sys.argv) > 1
    and sys.argv[1] in ("capture", "prepare", "images", "commit"),
    "expected capture | images WORKER | prepare PROJECTS | commit PROJECTS",
)
require(
    os.geteuid() == 0
    and os.readlink("/proc/self/ns/mnt") != os.readlink("/proc/1/ns/mnt"),
    "run as root with unshare -m --propagation private",
)
os.umask(0o077)
base = P("/var/lib/hatch")
old = base / "nerdctl/1935db59"
stage = base / ".offline-core-v1"
live = base / "core"
new = stage / "core"
stage.mkdir(exist_ok=True)
require(
    stage.stat().st_uid == 0
    and stage.stat().st_mode & 0o077 == 0
    and not stage.is_symlink(),
    "unsafe staging",
)
lock = (stage / "lock").open("a")
fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
require(not (stage / "committed").exists(), "already migrated")


def run(*args):
    subprocess.run(args, check=True)


def copy(a, b, verify=False):
    if not verify:
        b.mkdir(parents=True, exist_ok=True)
        run("rsync", "-aHAXx", "--numeric-ids", str(a) + "/", str(b) + "/")
    delta = subprocess.check_output(
        ["rsync", "-aHAXxnic", "--delete", "--numeric-ids", str(a) + "/", str(b) + "/"]
    )
    require(not delta, "checksum or attributes differ: " + str(b))


def check():
    require(
        all(
            line.split()[-1] == "STOPPED"
            for line in ctr("t", "ls").splitlines()[1:]
            if line.strip()
        ),
        "stop legacy tasks first",
    )
    for sub in ["containers", "networks", "volumes"]:
        require(not list((live / sub).iterdir()), "Core catalog not empty: " + sub)


def snapshot(i, verify):
    point = stage / "mnt"
    point.mkdir(exist_ok=True)
    args = shlex.split(ctr("snapshots", "mounts", str(point), i))
    opts = dict(x.split("=", 1) for x in args[-1].split(","))
    paths = [opts["upperdir"], *opts["lowerdir"].split(":")]
    require(
        all(
            re.fullmatch(
                r"/var/lib/containerd/io\.containerd\.snapshotter\.v1\.overlayfs/snapshots/[0-9]+/fs",
                p,
            )
            for p in paths
        ),
        "unexpected layers",
    )
    run(
        "mount",
        "-t",
        "overlay",
        "overlay",
        "-o",
        "ro,lowerdir=" + ":".join(paths),
        point,
    )
    try:
        copy(point, new / "containers" / i / "rootfs", verify)
    finally:
        run("umount", point)


def capture(verify=False):
    check()
    data = {i: c for i, c, l, s in records()}
    require(
        data
        and all(
            re.fullmatch("[0-9a-f]{64}", i) and c["SnapshotKey"] == i
            for i, c in data.items()
        ),
        "unexpected IDs",
    )
    catalog = stage / "legacy.json"
    if catalog.exists():
        require(json.loads(catalog.read_text()) == data, "legacy changed")
    else:
        catalog.write_text(json.dumps(data))
    if not verify:
        copy(live / "projects", new / "projects")
    else:
        for directory in (live / "projects").iterdir():
            dest = new / "projects" / directory.name
            copy(directory, dest, dest.exists())
    if not verify:
        copy(live / "images", new / "images")
    else:
        for directory in (live / "images").iterdir():
            copy(directory, new / "images" / directory.name, True)
    for v in sorted((old / "volumes/hatch").iterdir()):
        require(
            re.fullmatch("[A-Za-z0-9_.-]+", v.name) and (v / "_data").is_dir(),
            "unexpected volume",
        )
        copy(v / "_data", new / "volumes" / v.name / "data", verify)
    print("volumes verified", flush=True)
    for j, i in enumerate(data):
        snapshot(i, verify)
        print("verified", j + 1, "of", len(data), flush=True)
    check()
    (stage / "verified").touch()


def save(path, obj):
    path.write_text(json.dumps(obj))


def safe(name):
    require(
        re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,77}", name), "invalid resource name"
    )
    return name


def prepare(projects):
    require((stage / "verified").exists(), "capture first")
    check()
    cs = json.loads((stage / "legacy.json").read_text())
    groups = collections.defaultdict(dict)
    networks = {}
    hosts = collections.defaultdict(str)
    endpoints = {}
    counts = collections.Counter()
    for i, c in cs.items():
        l = c["Labels"]
        project = safe(l["com.docker.compose.project"])
        service = safe(l["com.docker.compose.service"])
        require(service not in groups[project], "replicas not supported")
        groups[project][service] = i
        nets = json.loads(l["nerdctl/networks"])
        if nets[0].startswith("container:"):
            continue
        require(1 <= len(nets) <= 2, "unsupported networks")
        for net in nets:
            folder = new / "networks" / safe(net)
            folder.mkdir(parents=True, exist_ok=True)
            networks.setdefault(net, secrets.token_hex(32))
            (folder / "id").write_text(networks[net])
            for tag in ["bridge", "egress"]:
                (folder / tag).write_text("1")
        counts[nets[0]] += 1
        require(counts[nets[0]] < 254, "network full")
        endpoints[i] = "10.89.0." + str(1 + counts[nets[0]])
    for project, ids in groups.items():
        folder = (projects / project).resolve(strict=True)
        require(folder.parent == projects, "project path escapes root")
        file = folder / "compose.yaml"
        require(file.is_file(), "missing Compose file")
        services = json.loads((folder / "resolved.json").read_text())["services"]
        require(
            all(s in ids or cfg.get("profiles") for s, cfg in services.items()),
            "missing required services",
        )
        deps = {
            s: {
                safe(k): v["condition"]
                for k, v in services[s].get("depends_on", {}).items()
            }
            for s in ids
        }
        layers = []
        done = set()
        while done != set(ids):
            layer = sorted(s for s in ids if s not in done and set(deps[s]) <= done)
            require(layer, "invalid dependency graph")
            layers.append(layer)
            done.update(layer)
        dest = new / "projects" / project
        require(not (live / "projects" / project).exists(), "project collision")
        dest.mkdir(exist_ok=True)
        save(
            dest / "project.json",
            {
                "file": str(file),
                "ids": ids,
                "order": [service for layer in layers for service in layer],
                "layers": layers,
                "dependencies": deps,
                "imported": True,
            },
        )
        hosts[project] = "127.0.0.1 localhost\n::1 localhost ip6-localhost\n"
        for s, i in ids.items():
            l = cs[i]["Labels"]
            nets = json.loads(l["nerdctl/networks"])
            owner = (
                nets[0].removeprefix("container:")
                if nets[0].startswith("container:")
                else i
            )
            require(owner in ids.values(), "unknown namespace owner")
            aliases = {safe(s), safe(l["nerdctl/name"])}
            for cfg in (services[s].get("networks") or {}).values():
                for alias in (cfg or {}).get("aliases", []) or []:
                    aliases.add(safe(alias))
            hosts[project] += endpoints[owner] + " " + " ".join(sorted(aliases)) + "\n"
        print("project verified:", project, len(ids), flush=True)
    for i, c in cs.items():
        l = c["Labels"]
        spec = c["Spec"]
        project = l["com.docker.compose.project"]
        service = l["com.docker.compose.service"]
        d = old / "containers/hatch" / i
        require(
            d == P(l["nerdctl/state-dir"]) and spec["root"]["path"] == "rootfs",
            "unexpected bundle",
        )
        target = new / "containers" / i
        final = live / "containers" / i
        nets = json.loads(l["nerdctl/networks"])
        net = nets[0]
        owner = net.removeprefix("container:") if net.startswith("container:") else i
        ports = (
            json.loads((d / "network-config.json").read_text()).get("portMappings", [])
            or []
        )
        require(
            all(
                p["Protocol"] == "tcp" and p["HostIP"] in ["0.0.0.0", "127.0.0.1"]
                for p in ports
            ),
            "unexpected port",
        )
        require(not json.loads(l["nerdctl/extraHosts"]), "unsupported extraHosts")
        meta = {
            "id": i,
            "name": safe(l["nerdctl/name"]),
            "image": c["Image"],
            "Labels": {
                k: v for k, v in l.items() if k.startswith("com.docker.compose.")
            },
            "Project": project,
            "Service": service,
            "Folder": str(projects / project),
            "NetworkMode": net,
            "IPAddress": endpoints[owner],
            "Publish": [[p["HostPort"], p["ContainerPort"]] for p in ports],
            "Mounts": [],
            "created": c["CreatedAt"],
            "RestartPolicy": l.get("containerd.io/restart.policy", "no"),
            "StopSignal": l.get("io.containerd.image.config.stop-signal", "SIGTERM"),
            "Imported": True,
        }
        if "nerdctl/healthcheck" in l:
            meta["Healthcheck"] = json.loads(l["nerdctl/healthcheck"])
        if owner == i:
            (target / "network").write_text(net)
            save(
                target / "bridge",
                {"switch": "hatch-" + networks[net], "address": endpoints[i]},
            )
            (target / "egress").write_text(
                "nameserver 127.0.0.11\noptions timeout:3 attempts:2\n"
            )
            if len(nets) == 2:
                require(
                    sum(
                        nets[1] in json.loads(a["Labels"]["nerdctl/networks"])
                        for a in cs.values()
                    )
                    == 1,
                    "shared secondary network",
                )
                meta["SecondaryNetwork"] = nets[1]
                meta["SecondaryAddress"] = "10.90.0.2"
        else:
            require(not ports, "shared ports")
            meta["NetworkOwner"] = owner
            spec["linux"].pop("sysctl", None)
        (target / "hosts").write_text(hosts[project])
        (target / "hosts").chmod(0o644)
        if owner == i:
            (target / "egress").chmod(0o644)
        shutil.copy2(old / "containers/hatch" / owner / "hostname", target / "hostname")
        spec.pop("hooks", None)
        spec.pop("annotations", None)
        spec["linux"]["cgroupsPath"] = "/hatch-core/" + i
        for ns in spec["linux"]["namespaces"]:
            if ns["type"] == "network":
                ns["path"] = "/run/netns/hatch-ep-" + owner
            else:
                require("path" not in ns, "unexpected shared namespace")
        for m in spec["mounts"]:
            src = P(m.get("source", ""))
            dst = m["destination"]
            if not src.is_absolute():
                continue
            rw = not {"ro", "rro"}.intersection(m.get("options", []))
            if m["type"] == "none":
                m["type"] = "bind"
            if src.is_relative_to(old / "volumes/hatch"):
                name = safe(src.parent.name)
                require(
                    src == old / "volumes/hatch" / name / "_data"
                    and (new / "volumes" / name / "data").is_dir(),
                    "missing data",
                )
                m["source"] = str(live / "volumes" / name / "data")
                m["type"] = "bind"
                meta["Mounts"].append(
                    {
                        "Type": "volume",
                        "Name": name,
                        "Driver": "hatch-core",
                        "Destination": dst,
                        "Source": m["source"],
                        "RW": rw,
                        "Mode": "rw" if rw else "ro",
                    }
                )
            elif src.is_relative_to(old) and dst in [
                "/etc/hostname",
                "/etc/hosts",
                "/etc/resolv.conf",
            ]:
                m["source"] = str(
                    live / "containers" / owner / "egress"
                    if dst == "/etc/resolv.conf"
                    else final / src.name
                )
            elif src == P("/opt/hatch/tools-2.4.4/bin/tini"):
                shutil.copy2(src, target / "tini")
                m["source"] = str(final / "tini")
            elif src.is_relative_to("/mnt/c/Users") and src.resolve(
                strict=True
            ).is_relative_to("/mnt/c/Users"):
                meta["Mounts"].append(
                    {
                        "Type": "bind",
                        "Destination": dst,
                        "Source": str(src),
                        "RW": rw,
                        "Mode": "rw" if rw else "ro",
                    }
                )
            else:
                raise RuntimeError("unsupported mount at " + dst)
        save(target / "config.json", spec)
        save(target / "meta", meta)
        save(
            target / "state",
            {"Status": "exited", "Pid": 0, "Running": False, "ExitCode": None},
        )
        with (target / "output").open("wb") as out:
            log = d / (i + "-json.log")
            if log.exists():
                with log.open("rb") as f:
                    for line in f:
                        try:
                            out.write(json.loads(line)["log"].encode())
                        except (ValueError, KeyError):
                            out.write(line)
    for i in cs:
        for m in json.loads((new / "containers" / i / "config.json").read_text())[
            "mounts"
        ]:
            src = P(m.get("source", ""))
            if src.is_relative_to(live):
                require(
                    (new / src.relative_to(live)).exists(), "missing converted mount"
                )
    print("bundles verified", len(cs), flush=True)


def commit(projects):
    guard = os.open(live, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require((stage / "images-ready").exists(), "import images first")
        require((new / "containers").is_dir(), "invalid staging area")
        capture(True)
        prepare(projects)
        check()
        require(
            {v.name for v in (old / "volumes/hatch").iterdir()}
            == {v.name for v in (new / "volumes").iterdir()},
            "volumes changed",
        )
        require(
            {v.name for v in (live / "images").iterdir()}
            <= {v.name for v in (new / "images").iterdir()},
            "images changed",
        )
        os.sync()
        check()
        libc = ctypes.CDLL(None, use_errno=True)
        require(
            libc.renameat2(-100, bytes(new), -100, bytes(live), 2) == 0,
            "atomic exchange failed",
        )
        (stage / "committed").touch()
        os.sync()
    finally:
        os.close(guard)


def images():
    import tempfile

    check()
    require((stage / "verified").exists(), "capture first")
    require(
        os.readlink("/proc/self/ns/mnt") != os.readlink("/proc/1/ns/mnt"), "use unshare"
    )
    rows = [
        line.split()[:3]
        for line in ctr("images", "ls").splitlines()[1:]
        if line.strip()
    ]
    run("mount", "--bind", new, live)
    existing = {
        json.loads(p.read_text())["ref"] for p in (live / "images").glob("*/image")
    }
    with tempfile.TemporaryDirectory(dir=stage) as work:
        wd = P(work)
        blobs = P("/var/lib/containerd/io.containerd.content.v1.content/blobs")
        (wd / "blobs").symlink_to(blobs)
        for j, (name, media, digest) in enumerate(rows):
            if name in existing or "sha256:" in name:
                continue
            require(re.fullmatch("sha256:[a-f0-9]{64}", digest), "invalid digest")
            size = (blobs / "sha256" / digest[7:]).stat().st_size
            save(
                wd / "index.json",
                {
                    "schemaVersion": 2,
                    "manifests": [
                        {
                            "mediaType": media,
                            "digest": digest,
                            "size": size,
                            "annotations": {
                                "org.opencontainers.image.ref.name": "legacy"
                            },
                        }
                    ],
                },
            )
            proc = subprocess.run(
                [sys.argv[2], "core", "import", name, work, "legacy"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                check=False,
            )
            if proc.returncode:
                (stage / ("image-error-" + str(j))).write_bytes(proc.stderr)
                print("failed image", j, flush=True)
            else:
                print("converted image", j, flush=True)
    require(
        {n for n, _, _ in rows if "sha256:" not in n}
        <= {
            json.loads(p.read_text())["ref"] for p in (live / "images").glob("*/image")
        },
        "missing images",
    )
    (stage / "images-ready").touch()


if sys.argv[1] == "capture":
    capture()
elif sys.argv[1] == "images":
    images()
else:
    projects = P(sys.argv[2]).resolve(strict=True)
    if sys.argv[1] == "prepare":
        prepare(projects)
    else:
        commit(projects)
