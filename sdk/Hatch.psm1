#requires -Version 7.3
# Send a single request. Never replay a write after a disconnect.
function Start-HatchContainer {
    [CmdletBinding()]
    param([Parameter(Position=0,Mandatory)][ValidatePattern('\A(?:[0-9a-fA-F]{64}|core-[A-Za-z0-9._-]{1,73})\z')][string]$Container)
    $stream=[IO.Pipes.NamedPipeClientStream]::new('.','wsl-inventory-v1',[IO.Pipes.PipeDirection]::InOut,[IO.Pipes.PipeOptions]::Asynchronous,[Security.Principal.TokenImpersonationLevel]::Anonymous)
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
Export-ModuleMember -Function Start-HatchContainer
