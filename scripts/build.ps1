[CmdletBinding()]
param([switch]$InstallUbuntu, [switch]$CoreOnly)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
Push-Location (Join-Path $PSScriptRoot '..')
try {
    cargo build --locked --release
    cargo build --locked --release --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl
    if ($InstallUbuntu) {
        $root=(wsl.exe -d Ubuntu --exec wslpath -a "$PWD").Trim()
        if (!$root.StartsWith('/')) { throw 'Invalid WSL path' }
        if ($CoreOnly) {
            wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-tools.sh --core-only
            wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-core.sh
            wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-registry.sh
        } else {
            wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-tools.sh
        }
        wsl.exe -d Ubuntu -u root --cd $root --exec /usr/bin/install -m 755 native/target/x86_64-unknown-linux-musl/release/hatch-linux /opt/hatch/hatch-linux.new
        wsl.exe -d Ubuntu -u root --exec /usr/bin/mv -T /opt/hatch/hatch-linux.new /opt/hatch/hatch-linux
        if ($CoreOnly) {
            .\target\release\hatch.exe core images
            return
        }
        wsl.exe -d Ubuntu -u root --exec /usr/bin/ln -sfnT hatch-linux /opt/hatch/containerd-shim-hatch-v2
        .\target\release\hatch.exe doctor
    }
} finally { Pop-Location }
