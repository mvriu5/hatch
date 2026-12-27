# Core worker comparison

Local WSL 2 Ubuntu x64, Linux 6.18.58.1-microsoft-standard-WSL2. Both releases were built with the locked musl profile, using baseline 2af980f and the Core-first working tree. See [the measurements](core-comparison.csv). Negative changes mean lower median latency.

| Request | Median before (ms) | Median after (ms) | Change |
| --- | ---: | ---: | ---: |
| ps | 1.01157 | 0.19386 | -80.8% |
| inspect | 1.29110 | 0.53018 | -58.9% |
| images | 0.99832 | 0.27174 | -72.8% |
| volume | 0.95336 | 0.25577 | -73.2% |
| network | 0.94551 | 0.25574 | -73.0% |
| core-running | 0.22350 | 0.20083 | -10.1% |
| ps-new-process | 0.68809 | 0.74121 | 7.7% |
| start | 9.41626 | 9.42865 | 0.1% |

The benchmark alternates two workers in one isolated mount namespace with a private catalog, one stopped BusyBox container, no user volumes or networks and a masked Docker socket. It checks matching query results. Each read has 5 warm-ups and 100 timed requests per build. The separate Linux process test uses 5 warm-ups and 50 runs. Start reuses the same pre-created container, checks it is running and kills it between trials, with 2 warm-ups and 40 samples per build. P95 uses nearest rank.

The worker measurements include local framed IPC. They exclude Windows CLI and WSL startup, pulls, cold VM boots and container creation. Repeated requests benefit from the inventory cache. Start time was effectively flat. Starting a separate Linux process for ps took slightly longer. The Windows executable shrank from 1,060,864 to 773,632 bytes. The Linux worker grew from 6,970,448 to 10,429,520 bytes. These file sizes do not measure resident memory.

To repeat, run as root from the checkout inside Ubuntu with busybox:1.37 already available in Core.

~~~sh
bash scripts/compare-core.sh /path/to/baseline/hatch-linux /path/to/current/hatch-linux
~~~
