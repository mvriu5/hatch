param([switch]$LowLoad, [switch]$CompareDesktop, [ValidateRange(3,999)][int]$Rounds=9, [switch]$PublishResults, [switch]$MeasureLauncher, [switch]$CoreOnly)
$ErrorActionPreference='Stop'
$exe=Join-Path $PSScriptRoot '..\target\release\hatch.exe'
$image='nginx:1.31.10-alpine-otel'
if ($PublishResults -and !$CompareDesktop) { throw 'Include -CompareDesktop to refresh the chart' }
$targets=@('Ubuntu','Native','Core','Daemon')
if ($CompareDesktop) { $targets=@('Desktop')+$targets }
if ($CoreOnly) {
    if ($CompareDesktop -or $PublishResults -or $MeasureLauncher) {
        throw 'CoreOnly runs without Docker or containerd and cannot publish the comparison chart.'
    }
    $targets=@('Core')
}
function Invoke-Backend($target,$params) {
    switch ($target) {
        Desktop {docker.exe --context desktop-linux @params}
        Ubuntu {wsl.exe -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock @params}
        Core {& $exe core @params}
        Native {
            if (@($params)[0] -eq 'running') {
                $reply = & $exe client tasks | ConvertFrom-Json
                $reply.tasks | Where-Object status -eq 2 | ForEach-Object id
            } else { & $exe native @params }
        }
        Daemon {& $exe client @params}
    }
    if ($LASTEXITCODE) { throw "$target $params failed" }
}
if (-not ('HatchCpu' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class HatchCpu {
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool GetSystemTimes(out long idle,out long kernel,out long user);
    public static long[] Read(){
        long idle,kernel,user;
        if(!GetSystemTimes(out idle,out kernel,out user)) throw new System.ComponentModel.Win32Exception();
        return new long[]{idle,kernel+user};
    }
    public static double Busy(long[] start){
        var end=Read();
        return Math.Round(100.0*(1.0-(double)(end[0]-start[0])/(end[1]-start[1])),2);
    }
}
"@
}

$cpu=@()
$background=@()
$totalTicks=0L
$idleTicks=0L
if ($LowLoad) {
    $idle=$false
    foreach ($attempt in 1..240) {
        $before=[HatchCpu]::Read()
        Start-Sleep -Seconds 5
        $baseline=[HatchCpu]::Busy($before)
        Write-Host "Preflight CPU: $baseline%"
        if ($baseline -le 20) {$idle=$true; break}
    }
    if (!$idle) { throw 'Waiting for low CPU timed out' }
}
if ($MeasureLauncher) {
    $launcher = node (Join-Path $PSScriptRoot 'launcher-smoke.mjs') --json | ConvertFrom-Json
    if ($LASTEXITCODE -or !$launcher) {throw 'Launcher validation failed'}
    $launcher | Format-List
}
$rows=@()
$allocated=@{}
$hash=$null
try {
    foreach($target in $targets) {
        $worker=if($target -ne 'Daemon'){$target}else{'Ubuntu'}
        $info=Invoke-Backend $worker @('image','inspect',$image) | ConvertFrom-Json
        $digest=$info[0].RepoDigests[0].Split('@')[-1]
        if($digest -notmatch '^sha256:[a-f0-9]{64}$' -or $info[0].Architecture -ne 'amd64'){throw 'Unexpected image'}
        if($hash -and $hash -ne $digest){throw 'Image mismatch'}
        $hash=$digest
        $name='hatch-bench-'+[guid]::NewGuid().ToString('N')
        if ($target -eq 'Core') {
            $id=Invoke-Backend Core @('create','--name',"core-$name",'--network','none','--read-only','--cap-drop','ALL','--security-opt','no-new-privileges=true',$image,'sleep','180')
        } else {
        $id=Invoke-Backend $worker @('create','--name',$name,'--network','none','--read-only','--cap-drop','ALL','--security-opt','no-new-privileges=true','--label','io.mvriu5.hatch.managed=1',$image,'sleep','180')
        }
        if ($id -notmatch '^[0-9a-f]{64}$'){throw 'Invalid id'}
        $allocated[$target]=@{id=$id;worker=$worker}
    }
    for ($r=0;$r -le $Rounds;$r++) {
        $roundIdle=0L
        $roundTicks=0L
        for ($i=0;$i -lt $targets.Count;$i++) {
            if ($LowLoad -and $r) {
                for ($attempt=0; $attempt -lt 1200; $attempt++) {
                    $probe=[HatchCpu]::Read()
                    Start-Sleep -Seconds 1
                    $load=[HatchCpu]::Busy($probe)
                    if ($load -le 20) {break}
                }
                if ($load -gt 20) {throw 'No quiet interval for the next backend'}
                $background+=$load
                Write-Host "Ready $r/$i CPU $load%"
            }
            $begin=[HatchCpu]::Read()
            $target=$targets[($r+$i)%$targets.Count]
            $entry=$allocated[$target]
            $id=$entry.id
            $list=if ($target -in 'Native','Daemon','Core'){'running'}else{@('ps','-q','--no-trunc')}
            $watch=[Diagnostics.Stopwatch]::StartNew()
            $null=Invoke-Backend $target @('start',$id)
            $start=$watch.Elapsed.TotalMilliseconds
            $watch.Restart()
            $ids=Invoke-Backend $target @($list)
            $query=$watch.Elapsed.TotalMilliseconds
            if ($ids -notcontains $id) {throw "Missing $id on $target ($ids)"}
            $watch.Restart()
            $null=Invoke-Backend $entry.worker @('kill',$id)
            $kill=$watch.Elapsed.TotalMilliseconds
            if ($r -gt 0) {
                $end=[HatchCpu]::Read()
                $roundIdle+=$end[0]-$begin[0]
                $roundTicks+=$end[1]-$begin[1]
                $rows+=[pscustomobject]@{Backend=$target;Round=$r;Start_ms=[math]::Round($start,2);RunningIDs_ms=[math]::Round($query,2);Kill_ms=[math]::Round($kill,2)}
            }
        }
        if ($r) {
            $idleTicks+=$roundIdle
            $totalTicks+=$roundTicks
            $cpu+=[math]::Round(100*(1-$roundIdle/$roundTicks),2)
            Write-Host "Round $r CPU $($cpu[-1])%"
        }
    }
    $avg=[math]::Round(100*(1-$idleTicks/$totalTicks),2)
    Write-Host "Overall CPU $avg%"
} finally {
    foreach($entry in $allocated.Values) { $null=Invoke-Backend $entry.worker @('rm','-f',$entry.id) }
}
if ($LowLoad -and $background.Count -ne $rows.Count) { throw 'Missing CPU samples' }
$rows | Format-Table
$starts=@($rows | Where-Object Backend -eq Core | Select-Object -ExpandProperty Start_ms | Sort-Object)
if ($starts.Count -ne $Rounds) { throw 'Incomplete Core measurements' }
$median=($starts[[int][math]::Floor(($Rounds-1)/2)] + $starts[[int][math]::Floor($Rounds/2)])/2
$p95=$starts[[int][math]::Ceiling(0.95*$Rounds)-1]
Write-Host "Hatch Core CLI median $median ms / p95 $p95 ms / under 35 ms at median $($median -lt 35)"
$rows | Export-Csv -LiteralPath (Join-Path $PSScriptRoot "timings-$([DateTime]::Now.ToString('yyyyMMdd-HHmmss')).csv")


if ($PublishResults) {
    $memory = @(& (Join-Path $PSScriptRoot 'measure-memory.ps1'))
    $report = @{cpuPercent=@{average=$avg;rounds=$cpu};memoryKiB=$memory; date=Get-Date -Format yyyy-MM-dd; image=$image; digest=$hash; samples=$rows}
    if ($LowLoad) { $report.cpuPercent.preflight=$baseline; $report.cpuPercent.background=$background }
    if ($MeasureLauncher) { $report.launcherMs = $launcher }
    $report | ConvertTo-Json -Depth 4 | node (Join-Path $PSScriptRoot 'chart.mjs') --update
    if ($LASTEXITCODE) { throw 'Chart refresh failed' }
}
