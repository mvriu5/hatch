[CmdletBinding()]
param([switch]$InstallUbuntu, [switch]$CoreOnly, [switch]$WithBuildKit, [switch]$SideBySide)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
Push-Location (Join-Path $PSScriptRoot '..')
try {
    cargo build --locked --release
    cargo build --locked --release --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl
    if ($InstallUbuntu) {
        $root=(wsl.exe -d Ubuntu --exec wslpath -a "$PWD").Trim()
        if (!$root.StartsWith('/')) { throw 'Invalid WSL path' }
        $dest = '/opt/hatch/hatch-core-linux'
        $mode = if ($WithBuildKit) { '--with-buildkit' } else { '--core-only' }
        wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-tools.sh $mode
        wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-core.sh
        wsl.exe -d Ubuntu -u root --cd $root --exec /bin/sh scripts/install-registry.sh
        wsl.exe -d Ubuntu -u root --cd $root --exec /usr/bin/install -m 755 native/target/x86_64-unknown-linux-musl/release/hatch-linux "$dest.new"
        wsl.exe -d Ubuntu -u root --exec /usr/bin/mv -T "$dest.new" $dest
        wsl.exe -d Ubuntu -u root --exec $dest version
        if ($SideBySide) {
            Write-Host "For this preview set HATCH_LINUX=$dest and HATCH_PIPE=hatch-core-preview in the daemon and its clients."
        }
    }
} finally { Pop-Location }
