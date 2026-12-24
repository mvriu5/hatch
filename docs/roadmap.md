# Hatch development roadmap

[Hatch Core](core.md) manages isolated OCI workloads directly. Diffy reads the Core inventory. The Docker bridge remains separate.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, private crun device program cache, Core task and inventory queries, pause and resume, namespace-aware gateway, verified offline container and volume import, restart policies that resume after a WSL restart, shared image layers with writable overlays, log rotation, opt-in capabilities and users, init process, graceful parallel stops | Extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | Image layers shared on disk, Core TAR backups, restore, offline volume clones, read-only and writable named volumes, OCI images, named volumes, tar snapshots and offline clones | Consistent live database snapshots, incremental backup, retention controls for volumes and snapshots |
| Networking | Core outbound IPv4 TCP and DNS forwarding, internal bridges, several networks per service, loopback TCP publishing, shared loopback namespaces, TCP listener discovery in Rust, loopback proxy, automatic port selection, idle pause and wake, local domains, optional HTTPS, per-project sleep policy | IPv6, general UDP, managed DNS, authenticated sharing, waking through published ports |
| Builds | Core Compose with parallel starts gated by health and job completion, local Dockerfile builds with a temporary OCI worker, BuildKit, Compose, explicit parallel service starts, per-service rebuild and file watcher, persistent layer and build caches, variables, profiles, bind mounts, selective recreation, several files and file sync in Core Compose | Full compatibility matrix, secrets and configs, Windows bind mount optimization and editable imported project specifications |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | Core by default for fresh installs, registry pulls with login and a layer cache, source builds, checked dependencies, separate Windows preview, offline image and volume import preview | Encrypted registry logins, signed installer, updates, release channels, third-party audit, live migration and rollback |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.


## Legacy compatibility

The native runtime uses Core exclusively. [Migration](migration.md) supports copying offline volumes to fresh names. Remaining work includes validating and importing old Compose workloads with writable root filesystems, health checks and restart policies.
