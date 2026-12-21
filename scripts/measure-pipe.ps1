param([ValidateRange(5,1000)][int]$Rounds=51)
$ErrorActionPreference='Stop'
function Read-HatchResponse([string]$Command){
    $timer=[Diagnostics.Stopwatch]::StartNew()
    $pipe=[IO.Pipes.NamedPipeClientStream]::new('.','wsl-inventory-v1',[IO.Pipes.PipeDirection]::InOut,[IO.Pipes.PipeOptions]::None,[Security.Principal.TokenImpersonationLevel]::Anonymous)
    try {
        $pipe.Connect(1500)
        $pipe.Write([Text.Encoding]::ASCII.GetBytes($Command+[char]10))
        $reader=[IO.BinaryReader]::new($pipe)
        $n=$reader.ReadUInt32()
        if (!$n -or $n -gt 16MB) {throw 'Invalid response'}
        $data=$reader.ReadBytes($n)
        $elapsed=$timer.Elapsed.TotalMilliseconds
        $result=[Text.Encoding]::UTF8.GetString($data) | ConvertFrom-Json
        if ($result.error) {throw $result.error}
        $elapsed
    } finally { $pipe.Dispose() }
}
foreach ($command in 'running','inventory','tasks','native'){
    $null=Read-HatchResponse $command
    $times=1..$Rounds | ForEach-Object {Read-HatchResponse $command} | Sort-Object
    [pscustomobject]@{Request=$command;Median_ms=$times[[Math]::Floor($Rounds/2)];P95_ms=$times[[Math]::Ceiling($Rounds*0.95)-1];Samples=$Rounds}
}
