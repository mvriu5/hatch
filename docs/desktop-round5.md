# Automatic OCI migration on Windows

Local test on 2026-12-27 with Hatch Core 0.4.0 release in Ubuntu WSL 2 and Docker Desktop Linux Engine 29.6.1. Both engines were already running. Durations in milliseconds. The last column compares median time with Desktop. Negative values mean less time. P95 uses nearest rank, so the first-build p95 is the maximum of five trials.

| Operation | Pairs | Desktop median | Desktop p95 | Hatch median | Hatch p95 | Change % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| first_build_ms | 5 | 1084.7 | 1158.3 | 1352.5 | 1567.0 | 24.7 |
| create | 30 | 65.5 | 76.1 | 5.0 | 7.1 | -92.4 |
| start | 30 | 137.4 | 156.2 | 11.7 | 13.7 | -91.5 |
| createStart | 30 | 202.0 | 222.8 | 16.6 | 19.2 | -91.8 |
| web_start_ms | 15 | 198.4 | 413.5 | 19.2 | 29.6 | -90.3 |
| http_ms | 15 | 200.5 | 415.8 | 38.1 | 47.3 | -81.0 |
| build_ms | 10 | 1082.8 | 1267.5 | 428.6 | 495.2 | -60.4 |
| inspect | 30 | 3.2 | 3.7 | 1.7 | 2.3 | -46.5 |
| kill | 30 | 49.1 | 55.9 | 28.8 | 34.9 | -41.4 |
| remove | 30 | 38.0 | 46.8 | 1.5 | 2.0 | -96.1 |

The worker measured 888.7 ms median for migration alone (range 766.7 to 1052.8 ms). This includes retiring the old root. The first-build measurements already include this time. Do not add the two numbers together.

Each first build began with a fresh isolated copy of the local flat nginx:1.31.10-alpine-otel filesystem. Desktop used its matching local image. Both have Linux amd64 configuration sha256:a7984300fc799becb993f5883c2a1a4e3c105c705fb442cfda281be2b309514f. The one-time copying for test isolation is outside the timer. The worker reported exactly one migration for each private catalog. The benchmark checked the original local ID after building. Start and HTTP tests used the migrated base.

The five first-build pairs alternated which engine went first. The last catalog also supplied ten subsequent pairs. Both engines ran Docker CLI builds with --no-cache --network=none, COPY and RUN cp. Each result was run and checked with cmp outside the timer. No images were pulled. Desktop used BuildKit and Hatch used its HTTP builder. These results are specific to a small local build and the tested image.

The API client alternated engines on named pipes. The sleep container used no network. Three warmups preceded thirty pairs, with a running-state check. createStart sums create and start per trial. A separate Nginx test with one warmup and fifteen pairs measured from the start request until a Windows client received HTTP 200 and the unique response body on a fresh loopback port. web_start_ms is start acknowledgement for that same test.

Run these commands with a legacy Hatch base image and the matching local Desktop image, both releases built and the Hatch pipe free. Repeat the first two commands twice as a pair before the final run.

```
node scripts/desktop-benchmark.mjs 1 --migration --build --first-only
node scripts/desktop-benchmark.mjs 1 --migration --build --first-only --hatch-first
node scripts/desktop-benchmark.mjs 30 --migration --web --build
```
