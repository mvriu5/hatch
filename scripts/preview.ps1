#requires -Version 7.3
# Run the independent build without changing the current shell or the Diffy pipe.
$ErrorActionPreference='Stop'
$cli=Join-Path $PSScriptRoot '../target/release/hatch.exe'
if (!(Test-Path -LiteralPath $cli -PathType Leaf)) {
    throw 'Run scripts/build.ps1 -InstallUbuntu -SideBySide first.'
}
$worker=$env:HATCH_LINUX
$pipe=$env:HATCH_PIPE
try {
    $env:HATCH_LINUX='/opt/hatch/hatch-core-linux'
    $env:HATCH_PIPE='hatch-core-preview'
    & $cli @args
    if ($LASTEXITCODE) {throw "Hatch preview exited with code $LASTEXITCODE"}
} finally {
    $env:HATCH_PIPE=$pipe
    $env:HATCH_LINUX=$worker
}
