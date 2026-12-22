# Measure resident service processes after removing the benchmark containers.
# Record Windows working sets separately from Linux RSS.
$ErrorActionPreference = 'Stop'
function Read-LinuxServices([string]$Distro) {
    $probe = 'for path in /proc/[0-9]*/status; do
    awk ''/^Name:/ {name=$2} /^VmRSS:/ && (name=="containerd" || name=="dockerd" || name=="hatch-linux") {print name,$2}'' "$path" 2>/dev/null || :
done'
    $lines = wsl.exe -d $Distro -u root --exec sh -c ($probe.Replace("`r",""))
    if ($LASTEXITCODE) {throw "Cannot sample $Distro"}
    $totals = @{}
    foreach ($line in $lines) {
        if ($line -match '^(containerd|dockerd|hatch-linux) ([0-9]+)$') {
            $totals[$Matches[1]] += [int]$Matches[2]
        }
    }
    if (!$totals.containerd -or !$totals.dockerd) {throw "Missing Docker services in $Distro"}
    return $totals
}
function Read-WorkingSet([string[]]$Names) {
    $processes = Get-Process -Name $Names -ErrorAction SilentlyContinue
    if (!$processes) { throw "Missing Windows processes for $Names" }
    return [long](($processes | Measure-Object WorkingSet64 -Sum).Sum / 1024)
}
$exe=Join-Path $PSScriptRoot '../target/release/hatch.exe'
foreach ($sample in 1..5) {
    $service=& $exe client metrics | ConvertFrom-Json
    if(!$service.windowsPid -or !$service.linuxPid){throw 'Update the running daemon before benchmarking'}
    $win=Get-Process -Id $service.windowsPid
    if($win.ProcessName -ne 'hatch'){throw 'Unexpected server PID'}
    $rss=wsl.exe -d Ubuntu -u root --exec ps -p $service.linuxPid -o comm=,rss=
    if($rss -notmatch '^hatch-linux\s+(\d+)\s*\z'){throw 'Worker changed during measurement'}
    $worker=[int]$Matches[1]
    $u=Read-LinuxServices Ubuntu
    $d=Read-LinuxServices docker-desktop
    if (!$u['hatch-linux']) {throw 'Hatch worker unavailable'}
    [pscustomobject]@{
        UbuntuContainerd=$u.containerd
        UbuntuDocker=$u.dockerd
        DesktopContainerd=$d.containerd
        DesktopDocker=$d.dockerd
        HatchWorker=$worker
        HatchWindows=[long]($win.WorkingSet64/1024)
        DesktopWindows=Read-WorkingSet @('Docker Desktop','com.docker.backend','com.docker.build')
    }
    Start-Sleep -Milliseconds 300
}
