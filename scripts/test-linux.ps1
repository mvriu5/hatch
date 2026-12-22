# Cross-compile the worker's unit tests on Windows and run them in Ubuntu.
# Needs no Rust toolchain inside WSL and does not start any containers.
param([string]$Filter='')
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
Push-Location (Join-Path $PSScriptRoot '../native')
try {
    $lines=cargo test --locked --no-run --target x86_64-unknown-linux-musl --message-format=json
    $test=$lines | ForEach-Object {$_ | ConvertFrom-Json} | Where-Object {$_.executable -and $_.profile.test} | Select-Object -Last 1
    if (!$test) { throw 'Test binary missing' }
    $path=(wsl.exe -d Ubuntu --exec wslpath -a ($test.executable -replace '\\','/')).Trim()
    if ($Filter) { wsl.exe -d Ubuntu --cd / --exec $path $Filter } else { wsl.exe -d Ubuntu --cd / --exec $path }
} finally { Pop-Location }
