# Compare two Hatch builds in one interleaved run, so both see the same load.
# Each build needs its Windows CLI and a Linux worker path inside Ubuntu. Both
# daemons use private pipes. Installed binaries and a running daemon stay as they are.
param(
    [Parameter(Mandatory)][string]$OldExe, [Parameter(Mandatory)][string]$OldWorker,
    [Parameter(Mandatory)][string]$NewExe, [Parameter(Mandatory)][string]$NewWorker,
    [ValidateRange(3,99)][int]$Rounds=15
)
$ErrorActionPreference='Stop'
$image='nginx:1.31.10-alpine-otel'
$tag=[guid]::NewGuid().ToString('N').Substring(0,8)
$builds=[ordered]@{
    Before=@{exe=$OldExe;worker=$OldWorker;pipe="hatch-compare-old-$tag"}
    After=@{exe=$NewExe;worker=$NewWorker;pipe="hatch-compare-new-$tag"}
}
function Invoke-Hatch($Build,[string[]]$Params) {
    $env:HATCH_LINUX=$Build.worker
    $env:HATCH_PIPE=$Build.pipe
    $out=& $Build.exe @Params
    if ($LASTEXITCODE) { throw "hatch $Params failed" }
    $out
}
$rows=@()
try {
    foreach ($b in $builds.Values) {
        $env:HATCH_LINUX=$b.worker
        $env:HATCH_PIPE=$b.pipe
        $b.daemon=Start-Process -FilePath $b.exe -ArgumentList daemon -WindowStyle Hidden -PassThru
        $b.id=Invoke-Hatch $b @('native','create','--name',"hatch-test-cmp-$tag-$($b.pipe.Split('-')[2])",'--network','none','--pull=never','--read-only','--cap-drop','ALL','--security-opt','no-new-privileges=true',$image,'sleep','180')
        if ($b.id -notmatch '^[0-9a-f]{64}$') { throw 'Invalid ID' }
    }
    Start-Sleep -Seconds 2
    for ($r=0;$r -le $Rounds;$r++) {
        $order=@($builds.Keys)
        if ($r % 2) { [array]::Reverse($order) }
        foreach ($name in $order) {
            $b=$builds[$name]
            $sample=[ordered]@{Build=$name;Round=$r}
            foreach ($step in @{n='Start';a=@('native','start',$b.id)},@{n='Tasks';a=@('client','tasks')},@{n='Kill';a=@('native','kill',$b.id)}) {
                $watch=[Diagnostics.Stopwatch]::StartNew()
                $out=Invoke-Hatch $b $step.a
                $sample[$step.n]=[math]::Round($watch.Elapsed.TotalMilliseconds,2)
                if ($step.n -eq 'Tasks' -and "$out" -notmatch $b.id) { throw 'Container is not running' }
            }
            if ($r) { $rows+=[pscustomobject]$sample }
        }
    }
} finally {
    foreach ($b in $builds.Values) {
        if ($b.id) { $null=Invoke-Hatch $b @('native','rm','-f',$b.id) }
        if ($b.daemon) { $null=Invoke-Hatch $b @('client','shutdown') }
    }
    Remove-Item Env:HATCH_LINUX,Env:HATCH_PIPE -ErrorAction SilentlyContinue
}
foreach ($name in $builds.Keys) {
    foreach ($step in 'Start','Tasks','Kill') {
        $values=@($rows | Where-Object Build -eq $name | ForEach-Object $step | Sort-Object)
        [pscustomobject]@{Build=$name;Step=$step;Median_ms=$values[[math]::Floor($values.Count/2)];Min_ms=$values[0];P95_ms=$values[[math]::Ceiling($values.Count*0.95)-1];Samples=$values.Count}
    }
}
