#requires -Version 7.3
# Offline maintenance for a distribution created by install-distro.ps1.
[CmdletBinding(SupportsShouldProcess)]
param(
    [ValidateSet('Report','Compact','Schedule','Unschedule')][string]$Action='Report',
    [ValidatePattern('\AHatch(?:-[A-Za-z0-9_][A-Za-z0-9_-]{0,56})?\z')][string]$Distro=($env:HATCH_DISTRO ?? 'Hatch'),
    [ValidatePattern('\A(?:[01][0-9]|2[0-3]):[0-5][0-9]\z')][string]$At='03:30',
    [switch]$DryRun,
    [ValidatePattern('\A[0-9A-F]{64}\z')][string]$ExpectedIdentity
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
if ($DryRun) { $WhatIfPreference=$true }
if ($Distro -notmatch '\AHatch(?:-[A-Za-z0-9_][A-Za-z0-9_-]{0,56})?\z') {
    throw 'Choose a distribution created by install-distro.ps1.'
}
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$taskName="Hatch-Compact-$sid-$Distro"
$description="Hatch offline compaction v1 ($sid, $Distro)"
if ($Action -eq 'Unschedule') {
    $task=Get-ScheduledTask -TaskName $taskName -TaskPath '\'
    $owner=[string]$task.Principal.UserId
    if ($owner -and $owner -notlike 'S-1-*') {
        $owner=[Security.Principal.NTAccount]::new($owner).Translate([Security.Principal.SecurityIdentifier]).Value
    }
    if ($task.Description -cne $description -or $owner -ne $sid) {
        throw 'Task ownership mismatch.'
    }
    if ($PSCmdlet.ShouldProcess($taskName, 'Unregister the Hatch compaction task')) {
        Unregister-ScheduledTask -TaskName $taskName -TaskPath '\' -Confirm:$false
    }
    return
}

function Get-HatchDisk {
    $location=Join-Path $env:LOCALAPPDATA "Hatch/Distributions/$Distro"
    $disk=Join-Path $location 'ext4.vhdx'
    $receipt="$location.json"
    if ($disk -notmatch '\A[A-Za-z]:\\' -or [Management.Automation.WildcardPattern]::ContainsWildcardCharacters($disk)) {
        throw 'Expected a local Hatch disk path without glob characters.'
    }
    foreach ($path in @($receipt,$disk)) {
        $item=Get-Item -LiteralPath $path -Force
        if ($item -isnot [IO.FileInfo] -or $item.LinkType) { throw 'Expected an ordinary file.' }
        while ($item) {
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Linked paths are unsupported.' }
            if ($item -is [IO.FileInfo]) { $item=$item.Directory } else { $item=$item.Parent }
        }
    }
    $state=Get-Content -LiteralPath $receipt -Raw | ConvertFrom-Json
    if ($state.name -cne $Distro -or $state.id -cnotmatch '\A[0-9a-f]{32}\z' -or $state.sha256 -notmatch '\A[0-9a-f]{64}\z') {
        throw 'Invalid Hatch receipt.'
    }
    $entries=@(Get-ChildItem -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss' |
        ForEach-Object { Get-ItemProperty -LiteralPath $_.PSPath } |
        Where-Object { $_.DistributionName -eq $Distro })
    if ($entries.Count -ne 1 -or $entries[0].Version -ne 2) { throw 'Expected one WSL 2 registration.' }
    $entry=$entries[0]
    $base=([string]$entry.BasePath) -replace '^\\\\\?\\',''
    if ($base.TrimEnd('\') -ne $location -or ($entry.VhdFileName -and $entry.VhdFileName -ne 'ext4.vhdx')) {
        throw 'The registered WSL disk does not match this Hatch instance.'
    }
    $running=wsl.exe --list --running --quiet
    if ($LASTEXITCODE) { throw 'Failed to read WSL state.' }
    if (@($running | ForEach-Object { ([string]$_).Replace("`0",'').Trim().TrimStart([char]0xfeff) }) -contains $Distro) {
        return
    }
    $vhd=Get-VHD -Path $disk
    if ($vhd.Attached -eq $true) { return }
    if ($vhd.Attached -isnot [bool] -or $vhd.Path -ne $disk -or $vhd.VhdType -ne 'Dynamic' -or
        $vhd.VhdFormat -ne 'VHDX' -or $vhd.ParentPath -or !$vhd.DiskIdentifier) {
        throw 'Expected a detached standalone dynamic VHDX.'
    }
    $key="$($state.id)|$($entry.PSChildName)|$($vhd.DiskIdentifier)"
    $identity=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($key)))
    if ($ExpectedIdentity -and $ExpectedIdentity -ne $identity) { throw 'Scheduled disk identity changed.' }
    [pscustomobject]@{Distro=$Distro; Path=$disk; Identity=$identity; Bytes=(Get-Item -LiteralPath $disk).Length}
}

$target=Get-HatchDisk
if (!$target) {
    if ($Action -eq 'Schedule') { throw 'Schedule while the target is offline so its identity can be pinned.' }
    [pscustomobject]@{Distro=$Distro; Status='SkippedActive'}
    return
}
if ($Action -eq 'Report') { $target; return }
if ($Action -eq 'Schedule') {
    if (!$PSCmdlet.ShouldProcess($taskName,"Register daily offline compaction at $At local time")) { return }
    $arguments='-NoProfile -NonInteractive -File "{0}" -Distro {1} -Action Compact -ExpectedIdentity {2}' -f $PSCommandPath,$Distro,$target.Identity
    $run=New-ScheduledTaskAction -Execute (Join-Path $PSHOME 'pwsh.exe') -Argument $arguments
    $trigger=New-ScheduledTaskTrigger -Daily -At ([datetime]::ParseExact($At,'HH:mm',[cultureinfo]::InvariantCulture))
    $principal=New-ScheduledTaskPrincipal -UserId $sid -LogonType Interactive -RunLevel Limited
    $settings=New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit ([timespan]::Zero) -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskName $taskName -TaskPath '\' -Description $description -Action $run -Trigger $trigger -Principal $principal -Settings $settings
    return
}
if (!$PSCmdlet.ShouldProcess($target.Path,"Compact detached Hatch VHDX ($($target.Bytes) bytes)")) { return }
# Reject changes during confirmation and concurrent invocations. Hyper-V itself
# also checks the attachment state when opening the disk.
$lease=[Threading.Mutex]::new($false,"Global\HatchCompact-$($target.Identity)")
$held=$false
try {
    try { $held=$lease.WaitOne(0) } catch [Threading.AbandonedMutexException] { $held=$true }
    if (!$held) { throw 'Compaction already in progress.' }
    $verified=Get-HatchDisk
    if (!$verified -or $verified.Identity -ne $target.Identity) { throw 'Disk became active or changed.' }
    $probe=[IO.File]::Open($verified.Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::None)
    $probe.Dispose()
    Optimize-VHD -Path $verified.Path -Mode Prezeroed -Confirm:$false
    $after=(Get-Item -LiteralPath $verified.Path).Length
    [pscustomobject]@{Distro=$Distro; Status='Compacted'; BeforeBytes=$verified.Bytes; AfterBytes=$after; DifferenceBytes=$verified.Bytes-$after}
} finally {
    if ($held) { $lease.ReleaseMutex() }
    $lease.Dispose()
}
