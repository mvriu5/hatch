# Native build path measurements

The [Round 5 CSV](desktop-round5.csv) has ten Hatch `build_ms` observations with a median of 428.60 ms. The five migration observations have a median of 888.73 ms and the five first builds have a median of 1,352.53 ms. The [paired benchmark](../scripts/desktop-benchmark.mjs) measures the Windows Docker CLI with `--network=none --no-cache`, including transport. It uses nginx, a 25 KiB input, COPY and RUN.

## Worker comparison

On 2026-12-28 the same Windows machine and Ubuntu WSL 2 installation ran two x86_64 Linux musl release binaries. The baseline was built from `9c6bd662683519c0df312f745a8cb0352ee125cc`. The candidate added the build path changes to that revision with the same locked dependencies, before integrating concurrent changes to main. Each invocation created an isolated catalog with the same flat nginx image. Five runs per binary alternated in pairs, reversing order every pair. The [raw observations](build-path.csv) include all ten successful runs with the final harness. Medians below pool individual measurements. Values in milliseconds are rounded from the recorded samples.

| Scenario | Samples per binary | Before | After |
| --- | ---: | ---: | ---: |
| migration | 5 | 919.85 | 647.20 |
| first | 5 | 1199.08 | 846.05 |
| no-cache | 50 | 140.87 | 80.28 |
| http-repeat | 25 | 136.25 | 2.57 |
| http-no-cache | 50 | 142.85 | 79.61 |
| suffix | 25 | 142.12 | 81.47 |
| warm | 25 | 4.14 | 2.68 |
| parallel-4 | 25 | 355.08 | 89.25 |
| 24MiB-no-cache | 25 | 75.28 | 71.70 |
| 24MiB-warm | 25 | 17.99 | 17.36 |

The 300 ms target was met on the measured CLI and Unix-socket HTTP paths after migration. The slowest uncached HTTP trial with the new worker took 89.211 ms. The first build including migration remained above target. Docker Desktop was stopped. This run excludes the Windows CLI, named pipe, WSL startup and Desktop comparison. It cannot establish the Windows end-to-end time.

The host was shared and had concurrent compilation activity. The first two baseline runs had particularly variable latency. Baseline migration times ranged from 901.604 to 2,637.696 ms. Avoid attributing the entire difference to code changes. The large-context timings overlap substantially. Neither a guaranteed improvement nor a regression on every workload can be inferred from these trials.

## Reproduction

Build each revision from the repository root with `cargo build --locked --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl --release`. Keep both binaries and run the same [harness](../scripts/measure-build-path.py) for each. Ubuntu needs the Core runtime, OverlayFS and the local flat image. Run as root inside WSL.

```sh
HATCH_BIN=native/target/x86_64-unknown-linux-musl/release/hatch-linux \
  bash scripts/core-isolated.sh nginx:1.31.10-alpine-otel -- python3 scripts/measure-build-path.py
```

- `first` includes the one-time conversion measured separately as `migration`. The worker runs from a private Linux filesystem. CLI timers include process startup.
- `no-cache` and `http-no-cache` use fresh tags and force execution. HTTP includes a fresh connection, the tar upload, extraction and the response. `http-repeat` uploads the same tar and reuses the same tag. The service is already listening.
- `suffix` changes the last COPY after a RUN. `warm` repeats that build unchanged. `parallel-4` measures wall time for four simultaneous builds of that context under different fresh tags with a populated step cache.
- The 24 MiB scenarios copy one zero-filled file into a scratch image. The repeated uncached builds use the same tag, so identical outputs can skip republication.
- Outside the timers the harness checks publication of all parallel tags and runs representative nginx images to compare input, output and the changed suffix. The isolated `scripts/core-steps.sh` test separately checks HTTP hits, snapshot corruption, invalidation, failed builds and concurrent removal.
