# Moving to the Core runtime

Core owns one local catalog under `/var/lib/hatch/core`. Both `hatch native` and `hatch core` use it. The previous release [443ea3f](https://github.com/mvriu5/hatch/tree/443ea3f) could also run containerd records in the Hatch namespace. Those records have their own writable layers, OCI hooks, names and networks. They do not automatically become Core containers.

## Test alongside the old service

Keep the previous Windows executable, its WSL worker, and the tools referenced by old containers in place. In a fresh PowerShell window run the following from the new checkout.

~~~powershell
.\scripts\build.ps1 -InstallUbuntu -LegacyMigration -SideBySide
$env:HATCH_LINUX = '/opt/hatch/hatch-core-linux'
$env:HATCH_PIPE = 'hatch-core-preview'
$h = (Resolve-Path .\target\release\hatch.exe).Path
& $h native migrate plan
$p = Start-Process -FilePath $h -ArgumentList daemon -WindowStyle Hidden -PassThru
& $h client metrics
& $h client native
~~~

The environment applies to this shell and its children. The preview worker uses a different executable and pipe. **The Core catalog, gateway settings and host ports are shared.** Pick new project names and free ports. Leave the previous gateway in place unless you are ready to switch. The default Diffy connection continues to use the original service on `wsl-inventory-v1`.

The plan counts old on-disk container directories and lists local volume candidates. It works with the old runtime stopped. It cannot verify which services are still writing or identify every external mount. Keep the original project files and create verified application backups before any transition.

## Import a stopped overlayfs catalog

The one-time importer targets trusted, local Linux amd64 projects from the Hatch namespace of the previous release. It uses the legacy `ctr` CLI only for discovery and snapshot descriptors. It requires Ubuntu root, overlayfs, rsync, Python 3, an installed Core worker and enough free space for independent unpacked images and container roots. It expects the previous local storage layout, a separate directory per project with `compose.yaml` and the matching `resolved.json` from the export, and one container per active service.

Stop all project processes and writers, including host applications using bind mounts. Disable other management clients during the migration. Take independent backups. Use an empty Core catalog for containers, networks and volumes. Existing Core images and project records are copied. Keep the export directory private. It can contain passwords and environment variables.

Run from the checkout as root in Ubuntu. Replace the example export path. Each command uses a new private mount namespace.

~~~sh
projects=/absolute/path/to/export/projects
unshare -m --propagation private python3 scripts/migrate-offline.py capture
unshare -m --propagation private python3 scripts/migrate-offline.py images /opt/hatch/hatch-core-linux
unshare -m --propagation private python3 scripts/migrate-offline.py prepare "$projects"
# Review the private staging catalog before committing.
unshare -m --propagation private python3 scripts/migrate-offline.py commit "$projects"
~~~

The importer reads the merged writable roots through read-only overlay mounts. It copies volumes and roots with numeric ownership, hard links, ACLs and extended attributes. The commit phase repeats rsync checksum comparisons and checks the stopped task list before exchanging directories with `renameat2`. The private staging directory `/var/lib/hatch/.offline-core-v1` retains the preceding Core catalog and source metadata. Leave the original legacy store intact. This is a single cutover per staging directory. Never run the two copies of a project concurrently.

Review the following before starting an imported service.

- Imported bundles retain the original OCI process, capabilities, resource limits and filesystem settings. Hooks and old network paths are replaced. The original external Windows bind paths remain shared. Changes there affect both versions.
- TCP publication uses loopback, including previously wildcard bindings. Core assigns new private addresses. The importer supports one shared namespace owner and a dedicated secondary bridge. Egress covers public IPv4 TCP and DNS. Check applications requiring LAN access, arbitrary UDP or external DNS aliases.
- Keep the exported Compose file at its original location. Use `hatch native compose -p PROJECT ps`, `start`, `stop` or `restart`. Imported services use captured settings. For these projects only, `down` stops services and retains their writable roots. Rebuilds are refused. Editing the YAML does not recreate an imported service. Optional profiles without legacy containers stay inactive.
- An unknown historical exit code is reported as null. Restart policies apply after an explicit start. A machine reboot does not start captured services automatically. Verify data at the application level before switching live traffic.

## Copy data and recreate services

1. Check the [Compose subset](core.md#compose-in-rust) with `hatch core compose -f FILE config`. Review the image, ports, mounts, commands and environment. New services default to read-only roots and dropped capabilities. Review bind mounts and explicit volume requirements. Keep incompatible workloads on their original runtime.
2. Stop all writers to the source volume, including external programs. For a database, prefer the application's supported backup and restore process. The offline flag acknowledges a quiescent source. It does not stop applications or provide an atomic snapshot of live files.
3. Copy one local volume to a fresh name. For a Compose project named `demo` with volume `data`, the destination is `core-demo-data`.

~~~powershell
& $h native migrate volume original_data core-demo-data --offline
& $h native volume inspect core-demo-data
~~~

The copy stays on one filesystem, preserves file metadata and symbolic links, and refuses to replace an existing destination. Source files are left intact. It cannot copy nested mounts. Validate the copy before use. A container image can be pulled again or loaded from a trusted OCI layout. Recreate services from the reviewed file. Verify application data and connectivity before switching traffic.

## Switch or roll back

Stop the preview daemon with `& $h client shutdown` in the same shell. Closing a daemon leaves workloads running. Stop any test workloads before reusing their ports. To test the new service on the default pipe, stop the old Hatch daemon, keep `HATCH_LINUX` set to the new worker and clear only `HATCH_PIPE` in the launching shell. Start the new daemon and launch the matching desktop client from that environment. The desktop client must resolve the matching Windows executable for CLI operations.

To roll back, stop the new daemon, clear both overrides and restart the previous Windows executable and service. Switching back does not merge data written to a new volume. Do not uninstall shared host services required by Docker or by the old projects.
