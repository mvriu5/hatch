#!/usr/bin/env python3
"""From WSL as root, run bash scripts/compare-core.sh OLD NEW"""
from pathlib import Path
import csv, json, random, socket, statistics, subprocess as sp, sys, tempfile, time, shutil
from contextlib import ExitStack

def call(exe,*args):
    return sp.check_output([exe,"core",*args], text=True).strip()

def request(worker, args):
    if isinstance(args, str):
        data = (args+"\n").encode()
    else:
        body = json.dumps({"args":["core",*args],"cwd":"C:\\"}).encode()
        data = f"core-exec {len(body)}\n".encode()+body
    start = time.perf_counter_ns()
    worker.stdin.write(data)
    worker.stdin.flush()
    size = int.from_bytes(worker.stdout.read(4),"little")
    assert 0 < size < 10_000_000, size
    reply = worker.stdout.read(size)
    ms = (time.perf_counter_ns()-start)/1e6
    result = json.loads(reply)
    assert not result.get("error") and not result.get("declined") and not result.get("code"),result
    return ms,result.get("stdout",result)

def sample_starts(exes, workers, item, key, rounds, port=None):
    times=[[],[]]
    ready=[[],[]]
    for i in range(rounds+3):
        for j in (i%2,1-i%2):
            started=time.perf_counter_ns()
            ms,reply=request(workers[j],"core-start "+key)
            try:
                assert reply["id"]==item
                if port:
                    end=time.monotonic()+2
                    while True:
                        try:
                            with socket.create_connection(("127.0.0.1",port),timeout=0.25) as conn:
                                conn.sendall(b"GET /index.html HTTP/1.0\r\nHost: localhost\r\n\r\n")
                                data=conn.makefile("rb").read()
                                if data.endswith(b"hatch-ready\n"):
                                    break
                        except OSError:
                            pass
                        assert time.monotonic()<end, "HTTP readiness timeout"
                        time.sleep(0.00025)
                    if i>=3: ready[j].append((time.perf_counter_ns()-started)/1e6)
                assert item in call(exes[j],"running")
                if i>=3: times[j].append(ms)
            finally:
                request(workers[j],"core-kill "+item)
    report("start-http" if port else ("start" if key==item else "start-name"),times)
    if port: report("http-ready",ready)

def compare(exes):
    with ExitStack() as stack:
        workers = [stack.enter_context(sp.Popen([exe,"core-session"],stdin=sp.PIPE,stdout=sp.PIPE)) for exe in exes]
        item = call(exes[0],"create","--name","core-start-test","busybox:1.37","sleep","300")
        stack.callback(call,exes[0],"rm","-f",item)
        checks = [["ps","-a"],["inspect",item],["images"],["volume","ls"],["network","ls"],"core-running"]
        for args in checks:
            expected = [request(w,args)[1] for w in workers]
            if args[0]=="inspect":
                # The new worker adds per-network and dual-stack information.
                # Compare all pre-existing fields, still checking every response.
                left, right=map(json.loads,expected)
                net=right[0]["NetworkSettings"]
                assert net.pop("GlobalIPv6Address","")==""
                assert not net.pop("Networks",None)
                assert left==right
            else:
                assert expected[0]==expected[1],(args, str(expected)[:500])
            name = args if isinstance(args,str) else args[0]
            times = [[],[]]
            for i in range(105):
                for j in (i%2,1-i%2):
                    ms,out=request(workers[j],args)
                    assert out==expected[j]
                    if i>=5: times[j].append(ms)
            report(name,times)
        times=[[],[]]
        for i in range(55):
            results = [None, None]
            for j in (i%2,1-i%2):
                before = time.perf_counter_ns()
                results[j] = call(exes[j],"ps","-a")
                if i>=5: times[j].append((time.perf_counter_ns()-before)/1e6)
            assert results[0]==results[1]
        report("ps-new-process",times)
        def bpf_mounts():
            return [line for line in Path("/proc/self/mountinfo").read_text().splitlines() if " /sys/fs/bpf " in line]
        original_mounts=bpf_mounts()
        sample_starts(exes,workers,item,item,100)
        sample_starts(exes,workers,item,"core-start-test",40)
        with socket.socket() as s:
            s.bind(("127.0.0.1",0))
            port=s.getsockname()[1]
        net="core-bench-http"
        call(exes[0],"network","create","--driver","bridge",net)
        stack.callback(call,exes[0],"network","rm",net)
        web=call(exes[0],"create","--network",net,"-p",f"127.0.0.1:{port}:8080",
                 "busybox:1.37","sh","-c","echo hatch-ready >/dev/shm/index.html; exec httpd -f -h /dev/shm -p 8080")
        stack.callback(call,exes[0],"rm","-f",web)
        sample_starts(exes,workers,web,web,30,port)
        assert original_mounts==bpf_mounts()
        for w in workers:
            w.stdin.close()
            assert w.wait(timeout=4)==0

def interval(times):
    # Bootstrap pairs instead of treating nearby old/new runs as independent.
    rng=random.Random(42)
    ratios=[]
    for _ in range(1000):
        chosen=rng.choices(range(len(times[0])),k=len(times[0]))
        a,b=(statistics.median(values[i] for i in chosen) for values in times)
        ratios.append((b/a-1)*100)
    ratios.sort()
    return ratios[24],ratios[974]

def report(name,times):
    before,after=map(statistics.median,times)
    tail=[sorted(vals)[(len(vals)*95-1)//100] for vals in times]
    csv.writer(sys.stdout).writerow([name,len(times[0]),*(f"{v:.5f}" for v in (before,after,*tail)),f"{(after/before-1)*100:.1f}",*(f"{v:.1f}" for v in interval(times))])
    sys.stdout.flush()

if __name__=="__main__":
    assert any('/hatch-isolated.' in line.split()[3] and line.split()[4]=="/var/lib/hatch" for line in Path("/proc/self/mountinfo").read_text().splitlines()) and not Path("/run/docker.sock").is_socket(),"Use the isolated benchmark wrapper"
    print("command,n,baseline_ms,current_ms,baseline_p95_ms,current_p95_ms,delta_percent,ci_low,ci_high")
    with tempfile.TemporaryDirectory() as root:
        compare([shutil.copy(src,Path(root) / str(i)) for i,src in enumerate(sys.argv[1:])])
