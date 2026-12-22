param([switch]$CompareDesktop, [ValidateRange(3,999)][int]$Rounds=9, [switch]$PublishResults, [switch]$MeasureLauncher)
$ErrorActionPreference='Stop'
$exe=Join-Path $PSScriptRoot '..\target\release\hatch.exe'
$image='nginx:1.31.10-alpine-otel'
if ($PublishResults -and !$CompareDesktop) { throw 'Include -CompareDesktop to refresh the chart' }
$targets=@('Ubuntu','Native','Core','Daemon')
if ($CompareDesktop) { $targets=@('Desktop')+$targets }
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
        for ($i=0;$i -lt $targets.Count;$i++) {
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
                $rows+=[pscustomobject]@{Backend=$target;Round=$r;Start_ms=[math]::Round($start,2);RunningIDs_ms=[math]::Round($query,2);Kill_ms=[math]::Round($kill,2)}
            }
        }
    }
} finally {
    foreach($entry in $allocated.Values) { $null=Invoke-Backend $entry.worker @('rm','-f',$entry.id) }
}
$rows | Format-Table
$rows | Export-Csv -LiteralPath (Join-Path $PSScriptRoot "timings-$([DateTime]::Now.ToString('yyyyMMdd-HHmmss')).csv")


if ($PublishResults) {
    $memory = @(& (Join-Path $PSScriptRoot 'measure-memory.ps1'))
    $report = @{memoryKiB=$memory; date=Get-Date -Format yyyy-MM-dd; image=$image; digest=$hash; samples=$rows}
    if ($MeasureLauncher) { $report.launcherMs = $launcher }
    $report | ConvertTo-Json -Depth 4 | node (Join-Path $PSScriptRoot 'chart.mjs') --update
    if ($LASTEXITCODE) { throw 'Chart refresh failed' }
}
