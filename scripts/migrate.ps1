#requires -Version 7.4
# Explicit, one-way copy. Run with -Apply only after reviewing the plan.
param(
 [string[]]$Image=@(), [string[]]$Volume=@(),
 [string]$SourceContext='desktop-linux', [switch]$FromBridge,
 [switch]$Apply,
 [string]$Hatch=(Join-Path $PSScriptRoot '../target/release/hatch.exe')
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$src=if($FromBridge){@('--host','npipe:////./pipe/hatch-ubuntu')}else{@('--context',$SourceContext)}
if(!$Image.Count -and !$Volume.Count){
 docker.exe @src image ls --format '{{.Repository}}:{{.Tag}}'
 docker.exe @src volume ls --format '{{.Name}}'
 return
}
$helper='nginx:1.31.10-alpine-otel'
$targets=@(& $Hatch native volume ls -q)
$plan=@()
foreach($tag in $Image){
 if($tag -cnotmatch '^[a-z0-9][a-z0-9._/:\-]*:[A-Za-z0-9_][A-Za-z0-9_.-]*$'){throw "Specify an explicit image tag ($tag)"}
 $sourceId=docker.exe @src image inspect --format '{{.Id}}' $tag
 $PSNativeCommandUseErrorActionPreference=$false
 $existing=& $Hatch native image inspect $tag 2>&1
 $code=$LASTEXITCODE
 $PSNativeCommandUseErrorActionPreference=$true
 if(!$code -or "$existing" -notmatch 'not found|no such image'){throw "Cannot confirm a free target tag for $tag"}
 $plan+= [pscustomobject]@{Type='image';Name=$tag;Source=$sourceId}
}
foreach($name in $Volume){
 if($name -cnotmatch '^[a-zA-Z0-9][a-zA-Z0-9_.-]+$' -or $targets -contains $name){throw "Invalid or occupied target volume $name"}
 $driver=docker.exe @src volume inspect --format '{{.Driver}} {{len .Options}}' $name
 if($driver -ne 'local 0'){throw "Only plain local volumes are supported ($name)"}
 if(docker.exe @src ps -q --filter "volume=$name"){throw "Stop writers to $name first"}
 $plan+=[pscustomobject]@{Type='volume';Name=$name;Source=$driver}
}
$plan | Format-Table | Out-Host
if(!$Apply){return}
foreach($item in $plan){
 $name=$item.Name
 $archive=Join-Path ([IO.Path]::GetTempPath()) ("hatch-"+[guid]::NewGuid().ToString('N')+".tar")
 try{
  if($item.Type -eq 'image'){
   docker.exe @src image save -o $archive $name
   $linux=wsl.exe -d Ubuntu --exec wslpath -u $archive
   & $Hatch native load -i $linux
   & $Hatch native image inspect $name | Out-Null
  }else{
   if(docker.exe @src ps -q --filter "volume=$name"){throw "Volume is in use ($name)"}
   docker.exe @src run --rm --pull never --network none --mount "type=volume,src=$name,dst=/data,readonly,volume-nocopy" --entrypoint tar $helper -C /data -cf - . > $archive
   if(@(& $Hatch native volume ls -q) -contains $name){throw "Target exists ($name)"}
   & $Hatch native volume create $name
   $linux=wsl.exe -d Ubuntu --exec wslpath -u $archive
   & $Hatch native run --rm --pull=never --network none -v "${name}:/data" -v "${linux}:/backup.tar:ro" --entrypoint tar $helper -C /data -xf /backup.tar
  }
 } finally {if(Test-Path -LiteralPath $archive){Remove-Item -LiteralPath $archive}}
}
