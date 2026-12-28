#requires -Version 7.3
[CmdletBinding()]
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '..')
try {
    if (!$SkipBuild) { & ./scripts\build.ps1 -CoreOnly }
    $compiler = "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
    New-Item -ItemType Directory -Force target\setup | Out-Null
    & $compiler /nologo /target:exe /platform:x64 /optimize+ /r:System.Web.Extensions.dll /out:target\setup\HatchSetup.exe `
        /resource:target\release\hatch.exe,hatch.exe `
        /resource:native\target\x86_64-unknown-linux-musl\release\hatch-linux,hatch-linux `
        /resource:scripts\setup-linux.sh,setup-linux.sh `
        /resource:scripts\bootstrap-distro.sh,bootstrap-distro.sh `
        /resource:scripts\install-tools.sh,install-tools.sh scripts\HatchSetup.cs
    if ($LASTEXITCODE) { throw 'Packaging failed.' }
    Get-FileHash target\setup\HatchSetup.exe
} finally { Pop-Location }
