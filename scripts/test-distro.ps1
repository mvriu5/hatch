#requires -Version 7.3
# Offline installer contract tests. Stub both native programs so nothing is imported or built.
$ErrorActionPreference = 'Stop'
$trace = [System.Collections.Generic.List[string]]::new()
$mock = @{marker=''; imports=0}
function cargo { $trace.Add("cargo $args"); $global:LASTEXITCODE=0 }
function wsl.exe {
    $trace.Add("wsl $args")
    $global:LASTEXITCODE=0
    if ($args[0] -eq '--import') { $mock.imports++ }
    elseif ($args -contains '-ec') { $mock.marker = $args[-1] }
    elseif ($args -contains '/usr/bin/cat') { $mock.marker }
    elseif ($args -contains '/usr/bin/wslpath') { '/mnt/c/Hatch Source' }
}
$archive = Join-Path $PSScriptRoot 'bootstrap-distro.sh'
$install = Join-Path $PSScriptRoot 'install-distro.ps1'
$hash = (Get-FileHash -LiteralPath $archive).Hash
$name = 'Hatch-Test-' + [guid]::NewGuid().ToString('N')
$oldAppData = $env:LOCALAPPDATA
$oldDistro = $env:HATCH_DISTRO
$oldExit = $LASTEXITCODE
$testRoot = Join-Path ([IO.Path]::GetTempPath()) $name
$env:LOCALAPPDATA = $testRoot
$env:HATCH_DISTRO = $name
try {
    & $install -Rootfs $archive -Sha256 $hash -Distro $name -WhatIf
    try {
        & $install -Rootfs $archive -Sha256 ('0'*64) -Distro $name
        throw 'Accepted an invalid digest'
    } catch { if ($_.Exception.Message -notmatch 'Rootfs SHA-256 mismatch') { throw } }
    if ($trace.Count -or (Test-Path -LiteralPath $testRoot)) { throw 'Unexpected side effects' }
    & $install -Rootfs $archive -Sha256 $hash -Distro $name
    if ($mock.imports -ne 1 -or $trace -match 'install-registry|install-core|docker-compat|legacy-migration|Ubuntu') {
        throw 'Unexpected default installer commands'
    }
    if (($trace -match 'scripts/install-tools\.sh --core-only$').Count -ne 1) {
        throw 'Expected exactly one runtime-only tools installation'
    }
    $tools = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'install-tools.sh') -Raw
    if ($tools -match 'buildctl|buildkit|moby/') { throw 'Unexpected external image builder in runtime installer' }
    $trace.Clear()
    & $install -Rootfs $archive -Sha256 $hash -Distro $name -WithRegistryTools
    if ($mock.imports -ne 1 -or !($trace -match 'install-core') -or !($trace -match 'install-registry')) {
        throw 'Repeat provisioning imported again or missed requested tools'
    }
    $mock.marker = 'unexpected'
    $trace.Clear()
    try {
        & $install -Rootfs $archive -Sha256 $hash -Distro $name
        throw 'Accepted a different WSL instance'
    } catch { if ($_.Exception.Message -notmatch 'identity mismatch') { throw } }
    if ($trace.Count -ne 1) { throw 'Unexpected commands on marker mismatch' }
    $trace.Clear()
    & (Join-Path $PSScriptRoot 'build.ps1') -InstallUbuntu -DockerCompat -LegacyMigration
    if (($trace -match '--features docker-compat').Count -ne 2 -or !($trace -match '--features legacy-migration') -or !($trace -match "wsl -d $name ")) {
        throw 'Incorrect feature flags or distribution selection'
    }
    'Hatch distribution installer contract checks passed.'
} finally {
    $env:LOCALAPPDATA = $oldAppData
    $env:HATCH_DISTRO = $oldDistro
    $global:LASTEXITCODE = $oldExit
    $receipt = Join-Path $testRoot "Hatch/Distributions/$name.json"
    if (Test-Path -LiteralPath $receipt -PathType Leaf) { Remove-Item -LiteralPath $receipt }
    foreach ($dir in @((Join-Path $testRoot 'Hatch/Distributions'), (Join-Path $testRoot 'Hatch'), $testRoot)) {
        if (Test-Path -LiteralPath $dir -PathType Container) { [IO.Directory]::Delete($dir, $false) }
    }
}
