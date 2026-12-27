# Core on Windows after the port and build changes

Paired local runs on 2026-12-27, with Docker Desktop Linux Engine 29.6.1 and the Hatch Core 0.4.0 release worker already running in Ubuntu WSL 2. Values in milliseconds. The last column is the relative change in median time compared with Desktop. Negative values mean less time. P95 uses nearest rank.

| Hatch base | Operation | Pairs | Desktop median | Desktop p95 | Hatch median | Hatch p95 | Change % |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Legacy | create | 30 | 83.2 | 102.7 | 6.6 | 7.9 | -92.0 |
| Legacy | start | 30 | 175.5 | 204.1 | 15.0 | 21.5 | -91.5 |
| Legacy | createStart | 30 | 260.7 | 295.4 | 21.4 | 28.8 | -91.8 |
| Legacy | web_start_ms | 15 | 215.7 | 266.0 | 20.6 | 25.7 | -90.4 |
| Legacy | http_ms | 15 | 217.6 | 268.9 | 34.5 | 44.2 | -84.1 |
| Legacy | build_ms | 10 | 1302.2 | 1479.0 | 1323.5 | 1526.1 | 1.6 |
| Legacy | inspect | 30 | 4.0 | 4.8 | 2.3 | 3.4 | -42.1 |
| Legacy | kill | 30 | 59.0 | 72.9 | 28.0 | 34.7 | -52.7 |
| Legacy | remove | 30 | 43.9 | 64.5 | 1.9 | 2.3 | -95.6 |
| OCI | create | 30 | 69.6 | 84.9 | 6.0 | 8.0 | -91.3 |
| OCI | start | 30 | 161.6 | 183.7 | 12.9 | 17.3 | -92.0 |
| OCI | createStart | 30 | 227.9 | 267.1 | 18.8 | 23.8 | -91.7 |
| OCI | web_start_ms | 15 | 215.3 | 282.3 | 22.7 | 89.1 | -89.5 |
| OCI | http_ms | 15 | 217.3 | 285.1 | 35.0 | 137.1 | -83.9 |
| OCI | build_ms | 10 | 1122.7 | 1303.6 | 350.6 | 427.4 | -68.8 |
| OCI | inspect | 30 | 3.6 | 4.4 | 1.9 | 2.6 | -47.2 |
| OCI | kill | 30 | 55.1 | 66.7 | 29.9 | 37.5 | -45.7 |
| OCI | remove | 30 | 38.1 | 50.3 | 1.6 | 2.1 | -95.7 |

Legacy used the existing Hatch root filesystem copied into a private catalog, as in [the earlier run](desktop.md). OCI used a native import into a separate empty catalog from a local Docker Desktop image export. Both Hatch runs and the Desktop baseline used nginx:1.31.10-alpine-otel with linux/amd64 config sha256:a7984300fc799becb993f5883c2a1a4e3c105c705fb442cfda281be2b309514f. The one-time export and import are outside the timer. The existing catalog remains unchanged.

- On Windows the same client alternated engines over named pipes with API v1.47. Three warmups preceded measurements of a read-only sleep container without networking. createStart sums each create/start pair. Inspect verifies running state. Kill measures acknowledgement.
- web_start_ms is start acknowledgement on a separate Nginx container with a fresh loopback TCP port. http_ms measures from the same start request through receipt of HTTP 200 and the correct unique response on Windows. Probes start after acknowledgement and retry after 5 ms with a 150 ms timeout. One warmup pair. This includes port forwarding.
- build_ms includes the Docker CLI, context transfer, COPY of a 25 KiB file, RUN cp and local image export. Both use --network=none --no-cache. Docker Desktop uses BuildKit and Hatch uses its native HTTP builder. Each output runs cmp in a fresh container outside the timer. One warmup pair. These small local builds do not measure dependency downloads or large projects.

Run from the checkout on Windows with both releases built, the Hatch API pipe free and the image present locally. For the second command, supply a WSL path to the unpacked linux/amd64 OCI export.

```
node scripts/desktop-benchmark.mjs 30 --web --build
node scripts/desktop-benchmark.mjs 30 --web --build --oci=/path/to/layout
```
