# Hatch development roadmap

[Hatch Core](core.md) manages isolated OCI workloads directly. Diffy reads the Core inventory. The Docker bridge remains separate.

| Area | Available in this preview | Remaining work |
| --- | --- | --- |
| Runtime | Rust worker, private crun device program cache, Core task and inventory queries, pause and resume, namespace-aware gateway, verified offline container and volume import, restart policies that resume after a WSL restart, shared image layers with writable overlays, log rotation, opt-in capabilities and users, init process, graceful parallel stops | Extend exit-state support to complex templates, rootless deployment, fault and load testing |
| Storage | [Usage reporting and prune preview](storage.md), image layers shared on disk, Core TAR backups, restore, offline volume clones, read-only and writable named volumes, OCI images, named volumes, tar snapshots and offline clones | Disk quotas, consistent live database snapshots, incremental backup, retention controls for volumes and snapshots |
| Networking | [Dual-stack bridges, TCP and UDP forwarding](networking.md), explicit outbound policy, local domains and HTTPS | Managed DNS, authenticated sharing, waking through published ports |
| Builds | [Native multi-stage Dockerfiles and Hatchfiles](native-build.md), per-step cache, secret and cache mounts, bounded parallel builds, Compose replicas and local includes, context fingerprints and [file secrets and configs](compose-matrix.md) | Remote includes |
| Registry | [Native HTTPS pulls, mirrors, WinCred pulls, digest verification and single-platform push](registry.md) | Multi-platform push, broader authentication support and durable download resume |
| Integration | [Native local socket, limited Docker routes and SDK](api.md) | More client workflows, full lifecycle events, API conformance |
| Developer tools | Structured diagnostics with reversible repairs, resource history, metrics, project naming, Diffy integration | Resource charts, Git worktree automation, project state rollback, SDK stabilization |
| Distribution | [Windows setup and in-place Core upgrades](../README.md#windows-setup), [WSL installer and optional VHDX compaction](distribution.md), source builds, checked dependencies, separate Windows preview, offline image and volume import preview | Encrypted registry logins, code signing, testing WSL installation on fresh Windows hosts, automatic updates, release channels, third-party audit, live migration and rollback |

A release should preserve existing Docker data, keep writes scoped to the selected runtime and report regressions using comparable workloads. Compare a full cold boot separately from restarting a process on a running Linux host.


## Legacy compatibility

The native runtime uses Core exclusively. [Migration](migration.md) supports copying offline volumes to fresh names. Remaining work includes validating and importing old Compose workloads with writable root filesystems, health checks and restart policies.
