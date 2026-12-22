# Hatch development roadmap

[Hatch Core](core.md) manages isolated OCI workloads directly. Diffy reads the combined Hatch inventory. The containerd namespace and Docker bridge remain available for compatibility.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, gRPC task queries, event invalidation, streamed snapshots, direct pause and resume, crun and Rust hooks for isolated starts, task release on stop, nerdctl lifecycle and limits | Add efficient Core snapshots and log rotation, extend startup improvements to networked services, extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | Core read-only and writable named volumes, OCI images, named volumes, tar snapshots and offline clones | Consistent live database snapshots, incremental backup, disk usage and retention controls |
| Networking | Core outbound IPv4 TCP and DNS forwarding, internal bridges, loopback TCP publishing, shared loopback namespaces, TCP listener discovery in Rust, CNI networks, loopback proxy, automatic port selection, idle pause and wake, local domains, optional HTTPS, per-project sleep policy | IPv6, general UDP, managed DNS, authenticated sharing, waking through published ports |
| Builds | Core Compose with dependency-aware parallel starts, BuildKit, Compose, explicit parallel service starts, per-service rebuild and file watcher | Full compatibility matrix, Windows bind mount optimization, health-based dependencies, Core builds and removal of legacy nerdctl paths |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | Core-only installs and anonymous registry pulls, source builds, checked dependencies, separate Windows preview, offline image and volume import preview | Signed installer, updates, release channels, third-party audit, live migration and rollback |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.
