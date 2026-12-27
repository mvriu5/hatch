# Hatch Core and Docker Desktop on Windows

Local run on 2026-12-27. Hatch Core 0.4.0 release worker in Ubuntu WSL 2 and Docker Desktop Linux Engine 29.6.1 were already running. All durations are milliseconds. The 95th percentile uses nearest rank.

| Operation | Pairs | Desktop median | Desktop p95 | Hatch median | Hatch p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| create | 30 | 64.9 | 74.5 | 5.2 | 7.9 |
| start | 30 | 131.8 | 147.4 | 11.8 | 14.8 |
| createStart | 30 | 197.7 | 221.9 | 17.0 | 22.6 |
| http_ms | 15 | 179.6 | 190.6 | 836.0 | 1016.6 |
| build_ms | 10 | 970.7 | 1107.3 | 1139.3 | 1256.4 |
| inspect | 30 | 3.0 | 3.5 | 1.7 | 2.4 |
| kill | 30 | 49.7 | 54.4 | 28.2 | 35.2 |
| remove | 30 | 32.0 | 36.6 | 1.4 | 2.5 |

Run `node scripts/desktop-benchmark.mjs 30 --build --web` from the checkout with both releases built, Docker Desktop running and the Hatch pipe free. Both stores need nginx:1.31.10-alpine-otel locally. The Desktop index and Hatch image IDs are pinned in the script. The exported linux/amd64 image config on both sides was sha256:a7984300fc799becb993f5883c2a1a4e3c105c705fb442cfda281be2b309514f.

- A Windows client alternated engines over persistent named pipes using API v1.47. Three warmup pairs preceded measurements of a read-only sleep container without networking. Each start was verified by inspect. createStart sums the two API durations for each individual trial. Kill measures acknowledgement. Polling for exit is outside that measurement.
- The separate HTTP test starts an already created Nginx container on a bridge with a fresh IPv4 loopback port. It measures from the start request through receipt of HTTP 200 with a unique response body on Windows. Probes begin after start returns and retry after 5 ms with a 150 ms timeout. This includes port forwarding and client retry delays. It does not isolate server initialization. One warmup pair.
- Builds used the Windows Docker CLI with Desktop BuildKit and the Hatch native HTTP builder. One warmup pair. The timed command includes CLI startup, context transfer, COPY, RUN cp and local image export with --network=none --no-cache. Image inspection and tag removal are outside the timer. The commands use distinct client transports. No conclusions about large builds, cold engines or cached builds follow from this fixture.
