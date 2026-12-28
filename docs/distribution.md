# A dedicated WSL 2 distribution for Hatch

For the packaged Windows installer, follow [Windows setup](../README.md#windows-setup). The manual steps below are for developers who want to supply their own verified rootfs and build Hatch from source.

Hatch can run in its own instance named `Hatch`. The instance has a separate
Linux filesystem, image store, volumes and worker. It shares the WSL kernel
and can access mounted Windows files. Use a trusted base image and trusted
workloads. The installer runs as root in the selected distribution.

## Create the instance

Use Windows x64, WSL 2, PowerShell 7.3 or newer, Rust stable with the MSVC
toolchain and a local checkout. Obtain a trusted Ubuntu 24.04 amd64 WSL
rootfs tar archive with working apt sources and the publisher's independently
verified SHA-256 digest. The script checks the archive against that digest
before invoking WSL. A hash calculated from an unknown archive alone cannot
establish its origin.

~~~powershell
rustup target add x86_64-unknown-linux-musl
$archive = Read-Host 'Local Ubuntu 24.04 amd64 rootfs tar path'
$digest = Read-Host 'Verified SHA-256'
.\scripts\install-distro.ps1 -Rootfs $archive -Sha256 $digest -WhatIf
.\scripts\install-distro.ps1 -Rootfs $archive -Sha256 $digest
$env:HATCH_DISTRO = 'Hatch'
.\target\release\hatch.exe doctor
.\target\release\hatch.exe core ps -a
~~~

The dry run verifies the archive and reports the planned action. Provisioning
imports the local rootfs, installs the base packages using apt, downloads the
pinned crun release and builds the CLI and worker locally. It needs network
access to the package repositories, GitHub and any uncached Cargo dependencies.
The worker is staged in `/opt/hatch` and checked with `version` before replacing
the installed executable. The script never runs `wsl --unregister`.

Use `-Distro Hatch-Dev` for an additional instance. Set `HATCH_DISTRO` in each
client and daemon shell. The default remains `Ubuntu`. If you override
`HATCH_PIPE`, give each distribution a distinct pipe name as well.

## Update or recover

Repeat the same provisioning command with the original archive and digest to
refresh packages and rebuild. A local receipt under
`%LOCALAPPDATA%\Hatch\Distributions` must match the instance marker in
`/etc/hatch-distribution-id`. If initial import stops before both are created,
inspect the partial installation and choose a fresh name. An existing instance
with unrelated data should never be repurposed. Choose a new name when upgrading
to a different rootfs. No existing volume or container is migrated automatically.

For code changes alone, update the installed worker in a trusted, already
configured instance. Restart any running Hatch daemon after the update.

~~~powershell
$env:HATCH_DISTRO = 'Hatch'
.\scripts\build.ps1 -InstallDistro
~~~

An explicit `-Distro` takes precedence over the environment variable.
`-InstallUbuntu` remains an alias of `-InstallDistro` and respects that same
selection. To target Ubuntu explicitly pass `-Distro Ubuntu`.

| Build option | Effect |
| --- | --- |
| `-WithRegistryTools` | Install private copies of Skopeo and umoci for compatibility paths. Requires Ubuntu package indexes. |
| `-DockerCompat` | Include the Docker compatibility feature in both binaries. No Docker Engine is installed. |
| `-LegacyMigration` | Enable the Linux worker's legacy migration code. |

Only `-WithRegistryTools` is also available at initial provisioning. Rebuilding
without it leaves previously installed helpers in place. Core includes its
[own image builder](native-build.md). Provisioning installs no separate
build daemon. The optional Docker compatibility feature requires a separately
managed Docker installation for explicit Docker commands.
The dedicated instance is based on Ubuntu and uses current package indexes.
Its base archive is pinned, while installed package versions may vary.

## Test the installer without importing a distribution

Run `./scripts/test-distro.ps1` in PowerShell. It substitutes WSL and Cargo
commands, exercises dry-run and checksum handling, repeats an installation,
rejects a changed instance marker and checks the build flags. This test does
not validate actual package availability or the host's WSL configuration.

## Optional offline disk compaction

After pruning unused images, use `scripts/compact-distro.ps1` to check a **stopped**
instance provisioned with this installer. Keep a tested backup before modifying a
virtual disk. This is host-side maintenance and requires PowerShell 7.3+, the
Hyper-V PowerShell module and permission to use its VHD commands.

~~~powershell
.\scripts\compact-distro.ps1 -Distro Hatch
.\scripts\compact-distro.ps1 -Distro Hatch -Action Compact -WhatIf
.\scripts\compact-distro.ps1 -Distro Hatch -Action Compact
~~~

The default action only reports metadata. Both `-WhatIf` and `-DryRun` suppress
changes. The script requires a matching receipt and [WSL 2 registration](https://learn.microsoft.com/en-us/windows/wsl/vhd-size)
at the expected local path. It skips running instances and attached disks,
rejects linked paths and differencing disks, and rechecks the disk immediately
before submitting it to Hyper-V. It never stops WSL, mounts an image, runs trim
inside the guest or removes files. A concurrent start can cause the operation
to fail. Avoid using the target until compaction finishes.

The command reports the change in VHDX file length in bytes. It uses
[Optimize-VHD in Prezeroed mode](https://learn.microsoft.com/en-us/powershell/module/hyper-v/optimize-vhd?view=windowsserver2025-ps).
Deleted guest files can leave nonzero blocks behind, so a successful run can
reclaim zero bytes. File length is distinct from physical allocation on a
sparse filesystem.

### Opt in to a daily check

~~~powershell
.\scripts\compact-distro.ps1 -Distro Hatch -Action Schedule -At 03:30 -DryRun
.\scripts\compact-distro.ps1 -Distro Hatch -Action Schedule -At 03:30
.\scripts\compact-distro.ps1 -Distro Hatch -Action Unschedule
~~~

Register while the target is offline so the task can pin the receipt ID, WSL
registration and disk identifier. The daily task runs at local time under the
[current interactive account with limited privileges](https://learn.microsoft.com/en-us/powershell/module/scheduledtasks/new-scheduledtaskprincipal?view=windowsserver2025-ps).
It stores no password and grants no additional rights. First verify the manual
command works in a normal, non-elevated shell. A machine that requires elevation
for Hyper-V cannot use this unattended mode. The user must be logged in at the
scheduled time. An active target is skipped until the next scheduled check.

Keep this checkout and the PowerShell installation at their original paths.
The task runs the script from this checkout, so only use a trusted local copy.
Review its last result in Task Scheduler under `Hatch-Compact-<SID>-<Distro>`.
Remove the task before changing its time, moving the checkout or replacing the
instance. The unschedule command checks task ownership and remains usable after
the distribution is removed.

Run `./scripts/test-compact.ps1` for the offline contract tests. They use a
temporary text file and simulate WSL, Hyper-V, registry and scheduling calls.
