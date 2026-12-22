# Hatch development roadmap

[Hatch Core](core.md) manages isolated OCI workloads directly. Diffy reads the combined Hatch inventory. The containerd namespace and Docker bridge remain available for compatibility.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, gRPC task queries, event invalidation, streamed snapshots, direct pause and resume, crun and Rust hooks for isolated starts, task release on stop, nerdctl lifecycle and limits | Add efficient Core snapshots and log rotation, extend startup improvements to networked services, extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | OCI images, named volumes, tar snapshots and offline clones | Consistent live database snapshots, incremental backup, disk usage and retention controls |
| Networking | TCP listener discovery in Rust, CNI networks, loopback proxy, automatic port selection, local domains, optional HTTPS, per-project sleep policy | Managed DNS, authenticated sharing, waking through published ports |
| Builds | BuildKit, Compose, explicit parallel service starts, per-service rebuild and file watcher | Full compatibility matrix, Windows bind mount optimization, dependency-aware scheduling |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | Source builds, checked dependencies, separate Windows preview, offline image and volume import preview | Signed installer, updates, release channels, third-party audit, live migration and rollback |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.
