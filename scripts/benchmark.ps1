param([switch]$CompareDesktop, [int]$Rounds=9)
$ErrorActionPreference='Stop'
$exe=Join-Path $PSScriptRoot '..\target\release\hatch.exe'
$image='nginx:1.31.10-alpine-otel'
$targets=@('Ubuntu','Rust','Daemon')
if ($CompareDesktop) { $targets=@('Desktop')+$targets }
function Invoke-Backend($target,$params) {
    switch ($target) {
        Desktop {docker.exe --context desktop-linux @params}
        Ubuntu {wsl.exe -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock @params}
        Rust {& $exe @params}
        Daemon {& $exe client @params}
    }
    if ($LASTEXITCODE) { throw "$target $params failed" }
}
$rows=@()
$allocated=@{}
$hash=$null
try {
    foreach($target in $targets) {
        $worker=if($target -eq 'Desktop'){'Desktop'}else{'Ubuntu'}
        $digest=Invoke-Backend $worker @('image','inspect',$image,'--format','{{.Id}}')
        if($hash -and $hash -ne $digest){throw 'Image mismatch'}
        $hash=$digest
        $name='hatch-bench-'+[guid]::NewGuid().ToString('N')
        $id=Invoke-Backend $worker @('create','--name',$name,'--network','none','--read-only','--cap-drop','ALL','--security-opt','no-new-privileges=true','--label','io.mvriu5.hatch.managed=1',$image,'sleep','180')
        if ($id -notmatch '^[0-9a-f]{64}$'){throw 'Invalid id'}
        $allocated[$target]=@{id=$id;worker=$worker}
    }
    for ($r=0;$r -le $Rounds;$r++) {
        for ($i=0;$i -lt $targets.Count;$i++) {
            $target=$targets[($r+$i)%$targets.Count]
            $entry=$allocated[$target]
            $id=$entry.id
            $list=if ($target -in 'Rust','Daemon'){'running'}else{@('ps','-q','--no-trunc')}
            $watch=[Diagnostics.Stopwatch]::StartNew()
            $null=Invoke-Backend $target @('start',$id)
            $start=$watch.Elapsed.TotalMilliseconds
            $watch.Restart()
            $ids=Invoke-Backend $target @($list)
            $query=$watch.Elapsed.TotalMilliseconds
            if ($ids -notcontains $id) {throw "Missing $id on $target ($ids)"}
            $null=Invoke-Backend $entry.worker @('kill',$id)
            if ($r -gt 0) {
                $rows+=[pscustomobject]@{Backend=$target;Round=$r;Start_ms=[math]::Round($start,2);RunningIDs_ms=[math]::Round($query,2)}
            }
        }
    }
} finally {
    foreach($entry in $allocated.Values) { $null=Invoke-Backend $entry.worker @('rm','-f',$entry.id) }
}
$rows | Format-Table
$rows | Export-Csv -LiteralPath (Join-Path $PSScriptRoot "timings-$([DateTime]::Now.ToString('yyyyMMdd-HHmmss')).csv")
