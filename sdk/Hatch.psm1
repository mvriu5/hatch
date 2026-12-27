#requires -Version 7.3
# A private WSL worker is optional. Existing users keep the shared named pipe.
$script:CoreProcess=$null
function Close-HatchCore {
    $p=$script:CoreProcess
    $script:CoreProcess=$null
    if ($null -ne $p) {
        try {
            $p.StandardInput.Close()
            if (!$p.WaitForExit(2000)) { $p.Kill() }
        } finally { $p.Dispose() }
    }
}
$ExecutionContext.SessionState.Module.OnRemove={ Close-HatchCore }
function Get-HatchDistribution {
    $distro = $env:HATCH_DISTRO ?? 'Ubuntu'
    if ($distro -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9_.-]{0,63}\z') { throw 'Invalid Hatch distribution' }
    return $distro
}
function Open-HatchCore {
    if ($null -ne $script:CoreProcess) { throw 'Core session already open' }
    $config=[Diagnostics.ProcessStartInfo]::new()
    $config.FileName=Join-Path ([Environment]::SystemDirectory) wsl.exe
    $config.UseShellExecute=$false
    $config.RedirectStandardInput=$true
    $config.RedirectStandardOutput=$true
    $config.CreateNoWindow=$true
    $worker=if ($env:HATCH_LINUX) { $env:HATCH_LINUX } else { '/opt/hatch/hatch-core-linux' }
    if (!$worker.StartsWith('/')) {throw 'Expected an absolute Hatch worker path'}
    foreach ($arg in '-d',(Get-HatchDistribution),'-u','root','--cd','/','--exec',$worker,'core-session') { $config.ArgumentList.Add($arg) }
    $script:CoreProcess=[Diagnostics.Process]::Start($config)
    try {
        $reply=Invoke-CoreRequest metrics
        if (!$reply.coreOnly) {throw 'Expected a Core-only worker'}
    } catch { Close-HatchCore; throw }
}
function Invoke-CoreRequest([string]$Request) {
    $p=$script:CoreProcess
    if ($null -eq $p) {throw 'Open a Core session first'}
    try {
        $inputStream=$p.StandardInput.BaseStream
        $outputStream=$p.StandardOutput.BaseStream
        $bytes=[Text.Encoding]::ASCII.GetBytes($Request+[char]10)
        $inputStream.Write($bytes,0,$bytes.Length)
        $inputStream.Flush()
        $header=[byte[]]::new(4)
        # The WSL stdio streams can be synchronous. Bound the wait on the
        # asynchronous read itself, including when cancellation is unavailable.
        $outputStream.ReadExactlyAsync($header,0,4).AsTask().WaitAsync([TimeSpan]::FromSeconds(40)).GetAwaiter().GetResult() | Out-Null
        $size=[BitConverter]::ToUInt32($header,0)
        if (!$size -or $size -gt 16MB) {throw 'Invalid frame length'}
        $body=[byte[]]::new($size)
        $outputStream.ReadExactlyAsync($body,0,$size).AsTask().WaitAsync([TimeSpan]::FromSeconds(10)).GetAwaiter().GetResult() | Out-Null
        $result=[Text.Encoding]::UTF8.GetString($body) | ConvertFrom-Json
    } catch { Close-HatchCore; throw }
    if ($result.error) {throw $result.error}
    return $result
}
function Get-HatchCore {
    (Invoke-CoreRequest native).items
}
function Stop-HatchCoreContainer {
    param([switch]$Kill,[Parameter(Position=0,Mandatory)][ValidatePattern('\A(?:[0-9a-fA-F]{64}|core-[A-Za-z0-9._-]{1,73})\z')][string]$Container)
    $op=if($Kill){"core-kill"}else{"core-stop"}
    $result=Invoke-CoreRequest "$op $Container"
    if ($result.core -cne $Container) {throw 'Unexpected stop response'}
    $result.id
}
# Send a single request. Never replay a write after a disconnect.
function Start-HatchContainer {
    [CmdletBinding()]
    param([Parameter(Position=0,Mandatory)][ValidatePattern('\A(?:[0-9a-fA-F]{64}|core-[A-Za-z0-9._-]{1,73})\z')][string]$Container)
    if ($null -ne $script:CoreProcess) {
        $reply=Invoke-CoreRequest "core-start $Container"
        if ($reply.core -cne $Container) {throw 'Unexpected start response'}
        return $reply.id
    }
    $distro = Get-HatchDistribution
    if ($env:HATCH_PIPE -and $env:HATCH_PIPE -cnotmatch '\A[a-zA-Z0-9-]{1,64}\z') { throw 'Invalid Hatch pipe name' }
    $pipe=if ($env:HATCH_PIPE) { $env:HATCH_PIPE } elseif ($distro -eq 'Ubuntu') { 'wsl-inventory-v1' } else { "wsl-inventory-v1-$distro" }
    $stream=[IO.Pipes.NamedPipeClientStream]::new('.',$pipe,[IO.Pipes.PipeDirection]::InOut,[IO.Pipes.PipeOptions]::Asynchronous,[Security.Principal.TokenImpersonationLevel]::Anonymous)
    $deadline=[Threading.CancellationTokenSource]::new(40000)
    try {
        $stream.Connect(1500)
        $request=[Text.Encoding]::ASCII.GetBytes("core-start $Container`n")
        $stream.WriteAsync($request,0,$request.Length,$deadline.Token).GetAwaiter().GetResult() | Out-Null
        $header=[byte[]]::new(4)
        $stream.ReadExactlyAsync($header,0,4,$deadline.Token).AsTask().GetAwaiter().GetResult() | Out-Null
        $size=[BitConverter]::ToUInt32($header,0)
        if(!$size -or $size -gt 16MB){throw 'Invalid response length'}
        $bytes=[byte[]]::new($size)
        $stream.ReadExactlyAsync($bytes,0,$size,$deadline.Token).AsTask().GetAwaiter().GetResult() | Out-Null
        $result=[Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json
        if($result.error){throw $result.error}
        if($result.core -cne $Container){throw 'Unexpected start response'}
        $result.id
    }finally{
        $stream.Dispose()
        $deadline.Dispose()
    }
}
Export-ModuleMember -Function Start-HatchContainer,Open-HatchCore,Close-HatchCore,Get-HatchCore,Stop-HatchCoreContainer
