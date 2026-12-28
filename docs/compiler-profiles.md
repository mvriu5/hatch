# Rust release profiles and local PGO

Hatch ships two separate Cargo packages. The Windows build uses the default MSVC host and the worker is cross-compiled for x86_64-unknown-linux-musl with rust-lld. Both keep one codegen unit, stripped symbols, portable target CPU settings, the existing panic strategy and default Core features. The two lockfiles remain independent.

`scripts/build.ps1 -CoreOnly` builds both with `--release --locked`. The setup compiler in `scripts/package.ps1` embeds `target/release/hatch.exe` and `native/target/x86_64-unknown-linux-musl/release/hatch-linux`. Neither command reads training data or needs Python or LLVM tools for compilation. Optional compatibility builds, distro installation and the installer resources are unchanged. The experiments below have separate target directories and never install a worker or feed the installer.

## Reproduce on a trusted Windows x64 checkout

Use the same Rust toolchain for every run, with MSVC build tools, Python 3.11+ and the musl standard library. The worker workload needs a trusted WSL 2 Ubuntu distro with Python 3, util-linux and private mount namespaces. It starts as WSL root, makes mount propagation private and mounts fresh tmpfs filesystems over /var/lib, /run and /tmp before executing the worker. Use only a trusted checkout and locally built artifacts. No registry, installed Hatch service or Docker daemon is needed.

```powershell
rustc -vV
rustup target add x86_64-unknown-linux-musl
rustup component add llvm-tools-preview
python -B scripts/test-compiler-profiles.py
python -B scripts/compiler-profiles.py build windows release thin fat pgo
python -B scripts/compiler-profiles.py build worker thin fat pgo --distro Ubuntu
python -B scripts/compiler-profiles.py measure windows release thin fat pgo --rounds 60
python -B scripts/compiler-profiles.py measure worker thin fat pgo --rounds 60 --distro Ubuntu
```

Choose individual variants to shorten a run. Only `pgo` needs llvm-profdata. The script looks under the active Rust sysroot or accepts an explicit trusted `LLVM_PROFDATA` executable matching rustc's LLVM version. Use a fresh checkout for clean build times. Run the builds and measurements sequentially on an idle host. Cargo can reuse prior outputs on subsequent builds. Each invocation prints elapsed wall time and file size. Artifacts live under `target/profiles/<platform>-<variant>/<triple>/release/`. The comparison script clears ambient release profile overrides and Rust flags in Cargo's child environment and passes an explicit target even for Windows, keeping instrumentation out of build scripts and proc macros.

- `release` reads each package's release settings.
- `thin` and `fat` set optimization level 3 and the named cross-crate LTO mode. The old worker release is `thin`, the new one is `fat`.
- `pgo` uses level 3 and Thin LTO in both passes. It builds with `-Cprofile-generate`, runs three checked workloads with LLVM_PROFILE_FILE directed to a fresh per-target directory, merges the raw counters with llvm-profdata and rebuilds with `-Cprofile-use` pointing to the unique absolute profile path. A final workload checks the optimized binary. Missing tools, failed workloads, empty input, corrupt profiles or zero counts fail the command. Do not reuse an old output after a failed build. Rerun training for each toolchain, source or target change.

## What is timed

One warm-up per variant precedes rotating the first variant each round. The JSON files in `target/profiles/*-samples.json` contain milliseconds by variant in trial order. The summaries use the median and nearest-rank p95.

- Windows runs four separate CLI processes for running, start, ps -a and kill. A random local named pipe returns checked synthetic responses, including a list of 32 records for training and 64 for measurement. This covers process launch, CLI routing, framing and JSON handling. There is no real container lifecycle or daemon latency in these samples.
- The worker builds a scratch image with COPY, ENV and CMD using --no-cache and --network=none. Training uses 32 files of 16 KiB, measurement uses 64. A separate batch creates, inspects, lists and removes a stopped container. Both timers include worker process launches. WSL startup, binary staging, fixture generation, image inspection and the final empty catalog check fall outside the timers. The test does not execute a container or contact a registry.

[Round 5](desktop-round5.md) is end-to-end context. The Hatch medians from [the CSV](desktop-round5.csv) are 4.97 ms create, 11.71 ms start, 16.58 ms combined, 1.72 ms inspect and 28.81 ms kill (30 each), 38.09 ms to first HTTP response (15), 428.60 ms uncached build (10), 888.73 ms migration and 1352.53 ms first build including migration (5 each). Those tests use named pipes, running services, a migrated nginx image and an HTTP builder with RUN. They cannot establish a compiler speedup or serve as the baseline for the offline timings.

## Local results, 2026-12-28

Base 9c6bd66, Ryzen 7 5700X, Windows x64, Ubuntu WSL 2 (kernel 6.18.58.1), rustc 1.100.1 (20ddd0171), LLVM 23.1.5. Two series of 60 trials per variant, reversing the initial variant order in the second series. [Raw times](compiler-profile-samples.json) are grouped by series, platform, variant and metric, in trial order. The worker baseline was the original release and is labelled thin. Reproduce series 2 by reversing the variant lists in both measure commands. Other builds shared this host. Compare variants within a series. Build times are single clean target-directory runs with cached dependencies and varying host load. PGO times show generation and use separately, excluding training and merging.

| Target | Optimization and LTO | Bytes | Cargo seconds |
| --- | --- | ---: | ---: |
| Windows baseline and selected | s fat | 932,352 | 27.355 |
| Windows | 3 thin | 1,214,976 | 28.806 |
| Windows | 3 fat | 1,179,136 | 65.734 |
| Windows | 3 thin PGO | 1,096,192 | 30.933 + 37.336 |
| Worker baseline | 3 thin | 12,038,928 | 295.625 |
| Worker selected | 3 fat | 11,385,520 | 261.862 |
| Worker | 3 thin PGO | 10,466,320 | 241.110 + 194.261 |

The Windows baseline time comes from a fresh repeat of the explicit-target build. The packaging build without an explicit Windows target produced 932,864 bytes in 29.70 seconds. The experiments all use explicit targets for comparison.

| Timed workload | Variant | Series 1 median / p95 (ms) | Series 2 median / p95 (ms) |
| --- | --- | ---: | ---: |
| Windows CLI batch | s fat | 64.274 / 169.303 | 44.733 / 49.891 |
| Windows CLI batch | 3 thin | 63.114 / 219.806 | 44.377 / 52.104 |
| Windows CLI batch | 3 fat | 60.863 / 246.542 | 44.731 / 49.918 |
| Windows CLI batch | 3 thin PGO | 59.304 / 189.233 | 44.302 / 51.288 |
| Worker build | 3 thin | 18.524 / 22.567 | 14.985 / 18.038 |
| Worker build | 3 fat | 17.958 / 22.191 | 14.585 / 16.764 |
| Worker build | 3 thin PGO | 17.714 / 23.472 | 14.705 / 17.262 |
| Worker catalog | 3 thin | 6.845 / 8.972 | 5.239 / 6.861 |
| Worker catalog | 3 fat | 6.590 / 8.557 | 5.072 / 5.962 |
| Worker catalog | 3 thin PGO | 6.188 / 8.677 | 4.872 / 6.020 |

Keep Windows at s with Fat LTO. All alternatives increased size and p95 in both series. In the second series even the fastest median improved by less than 1%.

Use level 3 and Fat LTO for the worker. This saves 653,408 bytes (5.4%) with lower build and catalog medians and p95 in both series. The median of paired percentage changes was only -1.32% and -1.02% for builds, -3.49% and -5.03% for catalog operations. The size reduction is the clearest benefit. A single compilation does not establish a build-time gain. No separate GNU/Linux release or peak linker memory measurements were made.

Keep PGO opt-in. The worker had the smallest footprint and best catalog medians, but needed two compilation passes and showed a higher first-series build p95 than either plain build. Training covers only part of Core. HTTP, migration, TLS, networking, long-running services and real starts and kills need their own end-to-end validation before using these profiles for distribution.
