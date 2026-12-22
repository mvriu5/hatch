# Hatch development roadmap

[Hatch Core](core.md) manages isolated OCI workloads directly. Diffy reads the combined Hatch inventory. The containerd namespace and Docker bridge remain available for compatibility.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, private crun device program cache, direct gRPC inventory and task queries, event invalidation, streamed snapshots, direct pause and resume, crun and Rust hooks for isolated starts, task release on stop, nerdctl lifecycle and limits | Add efficient Core snapshots and log rotation, extend startup improvements to networked services, extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | Core TAR backups, restore, offline volume clones, read-only and writable named volumes, OCI images, named volumes, tar snapshots and offline clones | Consistent live database snapshots, incremental backup, disk usage and retention controls |
| Networking | Core outbound IPv4 TCP and DNS forwarding, internal bridges, loopback TCP publishing, shared loopback namespaces, TCP listener discovery in Rust, CNI networks, loopback proxy, automatic port selection, idle pause and wake, local domains, optional HTTPS, per-project sleep policy | IPv6, general UDP, managed DNS, authenticated sharing, waking through published ports |
| Builds | Core Compose with dependency-aware parallel starts, local Dockerfile builds with a temporary OCI worker, BuildKit, Compose, explicit parallel service starts, per-service rebuild and file watcher | Full compatibility matrix, Windows bind mount optimization, health-based dependencies, incremental Core rebuilds and removal of legacy nerdctl paths |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | Core by default for fresh installs, anonymous registry pulls, source builds, checked dependencies, separate Windows preview, offline image and volume import preview | Signed installer, updates, release channels, third-party audit, live migration and rollback |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.


## Legacy compatibility

Existing containerd records can reference the installed binary in OCI hooks, network setup and logging. Keep that installation available for the original projects. The Rust worker reads the combined container and task inventory directly. Remaining dependencies include legacy Compose and watch operations, advanced CLI flags, health checks, parts of the gateway, mixed inspection and resource commands. A migration needs to preserve networks, writable layers, volume contents and restart policies before legacy tools can be retired.
