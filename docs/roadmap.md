# Hatch development roadmap

The preview is split into a native containerd namespace and a compatibility path for Docker. Diffy uses only the native namespace.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, gRPC task queries, event invalidation, direct pause and resume, crun and Rust hooks for isolated starts, task release on stop, nerdctl lifecycle and limits | Extend startup improvements to networked services, extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | OCI images, named volumes, tar snapshots and offline clones | Consistent live database snapshots, incremental backup, disk usage and retention controls |
| Networking | CNI networks, loopback proxy, automatic port selection, local domains, optional HTTPS, per-project sleep policy | Managed DNS, authenticated sharing, waking through published ports |
| Builds | BuildKit, Compose, per-service rebuild and file watcher | Full compatibility matrix, Windows bind mount optimization, dependency-aware scheduling |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | Source builds, checked dependencies, separate Windows preview | Signed installer, updates, release channels, third-party audit, supported migration tooling |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.
