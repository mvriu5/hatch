#requires -Version 7.3
[CmdletBinding()]
param(
    [Alias('InstallUbuntu')][switch]$InstallDistro,
    [string]$Distro = ($env:HATCH_DISTRO ?? 'Ubuntu'),
    [switch]$CoreOnly,
    [switch]$WithRegistryTools,
    [switch]$DockerCompat,
    [switch]$LegacyMigration,
    [switch]$SideBySide
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($CoreOnly -and $DockerCompat) { throw 'Choose -CoreOnly or -DockerCompat.' }
if ($Distro -cnotmatch '\A[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}\z' -or $Distro -in 'docker-desktop','docker-desktop-data') {
    throw 'Invalid Hatch WSL distribution name.'
}
$cliFlags = @()
$workerFlags = @()
if ($DockerCompat) {
    $cliFlags += @('--features','docker-compat')
    $workerFlags += @('--features','docker-compat')
}
if ($LegacyMigration) { $workerFlags += @('--features','legacy-migration') }
Push-Location (Join-Path $PSScriptRoot '..')
try {
    cargo build --locked --release @cliFlags
    if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
    cargo build --locked --release --manifest-path native/Cargo.toml --target x86_64-unknown-linux-musl @workerFlags
    if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
    if ($InstallDistro) {
        $root = (wsl.exe -d $Distro -u root --exec /usr/bin/wslpath -a "$PWD").Trim()
        if (!$root.StartsWith('/')) { throw 'Invalid WSL path' }
        $dest = '/opt/hatch/hatch-core-linux'
        wsl.exe -d $Distro -u root --cd $root --exec /bin/sh scripts/install-tools.sh --core-only
        if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
        if ($WithRegistryTools) {
            wsl.exe -d $Distro -u root --cd $root --exec /bin/sh scripts/install-core.sh
            if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
            wsl.exe -d $Distro -u root --cd $root --exec /bin/sh scripts/install-registry.sh
            if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
        }
        wsl.exe -d $Distro -u root --cd $root --exec /usr/bin/install -m 755 native/target/x86_64-unknown-linux-musl/release/hatch-linux "$dest.new"
        if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
        wsl.exe -d $Distro -u root --exec "$dest.new" version
        if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
        wsl.exe -d $Distro -u root --exec /usr/bin/mv -T "$dest.new" $dest
        if ($LASTEXITCODE) { throw "Installer command failed with exit code $LASTEXITCODE." }
        Write-Host "Installed $dest in WSL distribution $Distro."
        if ($SideBySide) {
            Write-Host "For this preview set HATCH_LINUX=$dest and HATCH_PIPE=hatch-core-preview in the daemon and its clients."
        }
    }
} finally { Pop-Location }
