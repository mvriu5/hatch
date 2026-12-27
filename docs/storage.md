# Core storage

Run `hatch system df` to print a JSON snapshot of the Core storage directories. The six entries in `Bytes` cover image metadata and flattened images, unpacked layers, containers, volumes, downloaded blobs and the native RUN mount cache. `TotalBytes` sums those entries. `SharedLayerBytes` is already included in the layer count and covers unpacked layers referenced by two or more images.

Sizes use allocated Linux filesystem blocks from `du`. Files can change during the scan. These numbers exclude external bind mounts, project backups and other WSL data. They do not measure Windows virtual disk size.

For [optional offline WSL compaction](distribution.md) use the managed distribution's maintenance script. Pruning the Core catalog and shrinking a VHDX are separate operations.

## Preview and collect

```powershell
hatch system prune --dry-run
hatch system prune --dry-run --keep-downloads 2GiB
```

A plain `hatch system prune` also previews. Review the paths, then include `--apply` to execute a fresh scan and remove its candidates.

```powershell
hatch system prune --apply --keep-downloads 2GiB
```

By default only orphaned unpacked layer directories qualify. Every catalog image protects its layers, including untagged images retained by stopped containers. The command leaves containers, images, volumes, build caches and temporary extraction directories untouched. If an import holds the layer lock, retry after it completes.

The optional download budget applies to this command only. Use integer bytes, KiB, MiB or GiB. Hatch considers the oldest downloaded blobs first, protecting descriptors reachable through cached manifests of catalog images. For an image whose manifest was already evicted, remaining downloaded blobs may be selected. This can require downloading them again. The unpacked runtime image survives. A zero budget selects all eligible downloads. Protected downloads can keep the cache above the requested limit.

`CandidateBytes` estimates allocated bytes for the listed paths. `RemainingDownloadBytes` estimates the remaining logical size of the SHA-256 cache if a budget was supplied. Filesystem sharing can affect the space actually reclaimed. An interrupted cleanup can be retried. Hatch does not resize the WSL disk.
