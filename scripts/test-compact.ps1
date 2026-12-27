#requires -Version 7.3
# No WSL, Hyper-V or Task Scheduler calls. The fixture is an ordinary text file.
$ErrorActionPreference='Stop'
$scriptPath=Join-Path $PSScriptRoot 'compact-distro.ps1'
$old=$env:LOCALAPPDATA
$oldCode=$LASTEXITCODE
$root=Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString('N'))
$name='Hatch-Test'
$folder=Join-Path $root "Hatch/Distributions/$name"
$disk=Join-Path $folder 'ext4.vhdx'
$fixture=@{running=$false; attached=$false; runs=0; startOnRecheck=$false; reads=0; tasks=0; removed=0; base="\\?\$folder"; diskId='fixture'; owner=$null}
function Get-ChildItem { param($LiteralPath)
    if ($LiteralPath -notlike 'HKCU:*Lxss') { throw 'Unexpected registry read' }
    [pscustomobject]@{PSPath='fake-registry'}
}
function Get-ItemProperty { param($LiteralPath)
    [pscustomobject]@{DistributionName=$name; Version=2; BasePath=$fixture.base; PSChildName='one'}
}
function wsl.exe {
    if ("$args" -ne '--list --running --quiet') { throw 'Unexpected WSL action' }
    $global:LASTEXITCODE=0
    $fixture.reads++
    if ($fixture.running -or ($fixture.startOnRecheck -and $fixture.reads -gt 1)) {
        [string]::Join("`0",$name.ToCharArray())
    }
}
function Get-VHD { param($Path)
    if ($Path -ne $disk) { throw 'Unexpected path' }
    [pscustomobject]@{Attached=$fixture.attached; Path=$disk; VhdType='Dynamic'; VhdFormat='VHDX'; DiskIdentifier=$fixture.diskId}
}
function Optimize-VHD { param($Path,$Mode)
    if ($Path -ne $disk -or $Mode -ne 'Prezeroed') { throw 'Unexpected optimization' }
    $fixture.runs++
}
function New-ScheduledTaskAction { param($Execute,$Argument)
    if ($Argument -notmatch '-Action Compact -ExpectedIdentity [A-F0-9]{64}$') { throw 'Task missing identity' }
    $Argument
}
function New-ScheduledTaskTrigger { 'trigger' }
function New-ScheduledTaskPrincipal { param($UserId,$LogonType,$RunLevel)
    if ($LogonType -ne 'Interactive' -or $RunLevel -ne 'Limited') { throw 'Unexpected principal' }
    $fixture.owner=$UserId
    'principal'
}
function New-ScheduledTaskSettingsSet { 'settings' }
function Register-ScheduledTask { param($TaskName,$Description)
    $fixture.tasks++
    $fixture.description=$Description
}
function Get-ScheduledTask { [pscustomobject]@{Description=$fixture.description; Principal=@{UserId=$fixture.owner}} }
function Unregister-ScheduledTask { $fixture.removed++ }
function Assert-Refused([scriptblock]$Operation,[string]$Pattern) {
    try { & $Operation } catch { if ($_.Exception.Message -match $Pattern) { return }; throw }
    throw "Expected refusal matching $Pattern"
}
try {
    $env:LOCALAPPDATA=$root
    [void][IO.Directory]::CreateDirectory($folder)
    [IO.File]::WriteAllText($disk,'fictional disk')
    [IO.File]::WriteAllText("$folder.json",(@{name=$name; sha256='a'*64; id='b'*32}|ConvertTo-Json))
    $identity=(& $scriptPath -Distro $name).Identity
    & $scriptPath -Distro $name -Action Compact -WhatIf
    & $scriptPath -Distro $name -Action Schedule -DryRun
    if ($fixture.tasks -or $fixture.runs) { throw 'Dry run caused changes' }
    $fixture.running=$true
    if ((& $scriptPath -Distro $name -Action Compact).Status -ne 'SkippedActive') { throw 'Active instance accepted' }
    $fixture.running=$false
    $fixture.attached=$true
    if ((& $scriptPath -Distro $name -Action Compact).Status -ne 'SkippedActive') { throw 'Attached disk accepted' }
    $fixture.attached=$false
    $fixture.base='C:\wrong'
    Assert-Refused { & $scriptPath -Distro $name -Action Compact } 'does not match'
    $fixture.base=$folder
    $fixture.diskId='changed'
    Assert-Refused { & $scriptPath -Distro $name -Action Compact -ExpectedIdentity $identity } 'identity changed'
    $fixture.diskId='fixture'
    $fixture.reads=0
    $fixture.startOnRecheck=$true
    Assert-Refused { & $scriptPath -Distro $name -Action Compact } 'became active'
    if ($fixture.runs) { throw 'Unsafe optimization' }
    $fixture.startOnRecheck=$false
    $result=& $scriptPath -Distro $name -Action Compact -ExpectedIdentity $identity
    if ($result.Status -ne 'Compacted' -or $fixture.runs -ne 1) { throw 'Incorrect run count' }
    & $scriptPath -Distro $name -Action Schedule
    & $scriptPath -Distro $name -Action Unschedule
    if ($fixture.tasks -ne 1 -or $fixture.removed -ne 1) { throw 'Task registration mismatch' }
    'Offline compaction contract checks passed.'
} finally {
    $env:LOCALAPPDATA=$old
    $global:LASTEXITCODE=$oldCode
    [IO.File]::Delete($disk)
    [IO.File]::Delete("$folder.json")
    foreach ($dir in @($folder,(Join-Path $root 'Hatch/Distributions'),(Join-Path $root 'Hatch'),$root)) {
        if ([IO.Directory]::Exists($dir)) { [IO.Directory]::Delete($dir,$false) }
    }
}
