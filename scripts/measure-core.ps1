#requires -Version 7.3
param([switch]$Direct,[ValidateRange(3,101)][int]$Rounds=9)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
Import-Module "$PSScriptRoot/../sdk/Hatch.psm1" -Force
$h=Join-Path $PSScriptRoot ../target/release/hatch.exe
$name="core-check-$([guid]::NewGuid().ToString('N'))"
$id=& $h core create --name $name nginx:1.31.10-alpine-otel sleep 180
if($id -notmatch '^[a-f0-9]{64}$'){throw 'Invalid ID'}
try{
    if($Direct){Open-HatchCore}
    for($i=0;$i -le $Rounds;$i++){
        foreach($mode in ('ID','Name')){
            $key=if($mode -eq 'ID'){$id}else{$name}
            $timer=[Diagnostics.Stopwatch]::StartNew()
            $started=Start-HatchContainer $key
            $time=$timer.Elapsed.TotalMilliseconds
            if($started -ne $id){throw 'Unexpected container'}
            if($Direct){
                if(!(Get-HatchCore | Where-Object {$_.ID -eq $id -and $_.State -eq 'running'})){throw 'Missing started container'}
                Stop-HatchCoreContainer -Kill $id | Out-Null
            }else{
                if((& $h core running) -notcontains $id){throw 'Missing started container'}
                & $h core kill $id | Out-Null
            }
            if($i){[pscustomobject]@{Mode=$mode;Start_ms=[math]::Round($time,3)}}
        }
    }
} finally {
    if($Direct){Close-HatchCore}
    & $h core rm -f $id | Out-Null
}
