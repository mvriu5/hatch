# Run from PowerShell 7. Uses only a locally available nginx Alpine image.
param([switch]$CompareDesktop)
$ErrorActionPreference = 'Stop'
$engine = Join-Path $PSScriptRoot '..\target\release\hatch.exe'
$pipe = 'npipe:////./pipe/hatch-ubuntu'
$name = 'hatch-check-' + [guid]::NewGuid().ToString('N')
$image = 'nginx:1.31.10-alpine-otel'
$context = docker context show
$server = Start-Process -FilePath $engine -ArgumentList @('docker','serve') -PassThru -WindowStyle Hidden
$created = $false
try {
    for ($i=0; $i -lt 100; $i++) {
        if ($server.HasExited) { throw 'Server exited. Stop any existing hatch docker serve before testing.' }
        if ([System.IO.Directory]::GetFiles('\\.\pipe\') -contains '\\.\pipe\hatch-ubuntu') { break }
        Start-Sleep -Milliseconds 250
    }
    if ($server.HasExited) { throw 'Server exited' }
    $id = docker -H $pipe info --format '{{.ID}}'
    if ($LASTEXITCODE -or !$id) { throw 'Pipe not available' }
    $linux = wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock info --format '{{.ID}}'
    if ($LASTEXITCODE -or $id -ne $linux) { throw 'Wrong backend' }
    if ($CompareDesktop) {
        $desktop = docker --context desktop-linux info --format '{{.ID}}'
        if ($LASTEXITCODE -or $desktop -eq $id) { throw 'Desktop comparison failed' }
    }
    & $engine docker managed status
    if ($LASTEXITCODE) { throw 'Status failed' }
    $result = & $engine docker managed run $name $image sleep 120
    $code = $LASTEXITCODE
    $created = [bool]($result -match '^created [0-9a-f]{64}$')
    $result
    if ($code -or !$created) { throw 'Create or start failed' }
    $format = '{{json .}}' + "`t" + '{{json (.Label "com.docker.compose.project")}}' + "`t" + '{{json (.Label "com.docker.compose.project.working_dir")}}' + "`t" + '{{json (.Label "com.docker.compose.service")}}'
    $rows = wsl --distribution Ubuntu --exec /usr/bin/docker --host unix:///var/run/docker.sock ps -a --no-trunc --format $format
    $match = $rows | Where-Object { $_.Contains($name) }
    if ($LASTEXITCODE -or !$match -or ($match.Split("`t")[0] | ConvertFrom-Json).State -ne 'running') { throw 'Diffy query failed' }
    'Diffy inventory: running'
    if ($CompareDesktop) {
        $other = docker --context desktop-linux ps -aq --filter "name=$name"
        if ($LASTEXITCODE -or $other) { throw 'Not isolated from Desktop' }
        'Desktop: separate'
    }
    docker -H $pipe compose ls --format json | Out-Null
    if ($LASTEXITCODE) { throw 'Compose failed' }
    $exec = Start-Process -FilePath docker.exe -ArgumentList @('-H',$pipe,'exec',$name,'echo','pipe-ok') -PassThru -WindowStyle Hidden
    if (!$exec.WaitForExit(10000)) { $exec.Kill(); throw 'Exec timeout' }
    if ($exec.ExitCode) { throw 'Exec failed' }
    'Exec completed'
    & $engine docker managed stop $name
    if ($LASTEXITCODE) { throw 'Stop failed' }
    & $engine docker managed start $name
    if ($LASTEXITCODE) { throw 'Restart failed' }
    & $engine docker managed ps
    if ($LASTEXITCODE) { throw 'List failed' }
} finally {
    if ($created) {
        & $engine docker managed stop $name
        & $engine docker managed rm $name
        if ($LASTEXITCODE) { Write-Warning "Check $name manually" }
    }
    if (!$server.HasExited) { $server.Kill(); $server.WaitForExit() }
}
if ((docker context show) -ne $context) { throw 'Context changed' }
"OK | context $context"
