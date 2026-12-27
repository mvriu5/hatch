#requires -Version 7.3
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][string]$Rootfs,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9a-fA-F]{64}\z')][string]$Sha256,
    [ValidatePattern('\AHatch(?:-[A-Za-z0-9_][A-Za-z0-9_-]{0,56})?\z')][string]$Distro = 'Hatch',
    [switch]$WithRegistryTools
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$archive = Get-Item -LiteralPath $Rootfs
if ($archive -isnot [System.IO.FileInfo]) { throw 'Rootfs must be a local file.' }
$parent = Join-Path $env:LOCALAPPDATA 'Hatch/Distributions'
$location = Join-Path $parent $Distro
$receipt = "$location.json"
$marker = '/etc/hatch-distribution-id'
$action = "Import a verified WSL 2 rootfs into $location"
$existing = Test-Path -LiteralPath $receipt -PathType Leaf
if ($existing) {
    $state = Get-Content -LiteralPath $receipt -Raw | ConvertFrom-Json
    if ($state.name -cne $Distro -or $state.sha256 -ne $Sha256 -or $state.id -cnotmatch '\A[0-9a-f]{32}\z') {
        throw 'Receipt mismatch. Use a different Hatch name for a new base image.'
    }
    $action = 'Update an existing Hatch instance'
} elseif (Test-Path -LiteralPath $location) {
    throw "Unmanaged directory $location. Choose a new Hatch name."
}

# Keep the archive read-locked from verification through import.
$stream = [System.IO.File]::OpenRead($archive.FullName)
try {
    if ((Get-FileHash -Algorithm SHA256 -InputStream $stream).Hash -ne $Sha256) {
        throw 'Rootfs SHA-256 mismatch. No WSL command was run.'
    }
    if (!$PSCmdlet.ShouldProcess($Distro, "$action, install Ubuntu packages, build and install Hatch")) { return }
    if (!$existing) {
        $state = [ordered]@{name=$Distro; sha256=$Sha256; id=[guid]::NewGuid().ToString('N')}
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
        # WSL rejects duplicate names. Never unregister or replace an instance.
        wsl.exe --import $Distro $location $archive.FullName --version 2
        if ($LASTEXITCODE) { throw 'WSL import failed.' }
        wsl.exe -d $Distro -u root --cd / --exec /bin/sh -ec 'test ! -e "$1"; set -C; printf "%s\n" "$2" > "$1"' sh $marker $state.id
        if ($LASTEXITCODE) { throw 'Could not initialize the Hatch instance marker.' }
        $state | ConvertTo-Json | Out-File -NoClobber -FilePath $receipt -Encoding utf8
    }
} finally { $stream.Dispose() }

$instance = (wsl.exe -d $Distro -u root --cd / --exec /usr/bin/cat $marker)
if ($LASTEXITCODE -or $instance -isnot [string] -or $instance -cne $state.id) {
    throw 'Instance identity mismatch. Stopping before package installation.'
}
$path = (wsl.exe -d $Distro -u root --cd / --exec /usr/bin/wslpath -a "$PSScriptRoot").Trim()
if (!$path.StartsWith('/')) { throw 'Invalid WSL path' }
wsl.exe -d $Distro -u root --cd $path --exec /bin/sh bootstrap-distro.sh
if ($LASTEXITCODE) { throw 'Package provisioning failed.' }
& (Join-Path $PSScriptRoot 'build.ps1') -Distro $Distro -InstallDistro -WithRegistryTools:$WithRegistryTools
Write-Host "Select the installed instance in this PowerShell window with `$env:HATCH_DISTRO = '$Distro'"
