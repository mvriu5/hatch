#requires -Version 7.4
param([string]$ClientModules)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$true
$h=Resolve-Path "$PSScriptRoot/../target/release/hatch.exe"
$key="hatch"+[guid]::NewGuid().ToString('N')
$tmp=New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) $key)
$image='nginx:1.31.10-alpine-otel'
$server=Start-Process -FilePath $h -ArgumentList @('docker','serve') -WindowStyle Hidden -PassThru
$old=@{}
foreach($k in 'DOCKER_HOST','DOCKER_CONTEXT','DOCKER_CONFIG','NODE_PATH','TESTCONTAINERS_RYUK_DISABLED'){
 $old[$k]=[Environment]::GetEnvironmentVariable($k)
}
try{
 Start-Sleep -Seconds 1
 if($server.HasExited){throw 'Stop the existing Hatch bridge before testing'}
 $id=& $h docker info --format '{{.ID}}'
 $ubuntu=wsl -d Ubuntu --exec /usr/bin/docker -H unix:///var/run/docker.sock info --format '{{.ID}}'
 if(!$id -or $id -ne $ubuntu){throw 'Unexpected Docker daemon'}
 Set-Content "$tmp/Dockerfile" "FROM scratch`nCOPY probe /probe"
 Set-Content "$tmp/probe" $key
 & $h docker buildx build --load -t "${key}:test" "$tmp"
 $built=$true
 @"
services:
  app:
    image: $image
    network_mode: none
    entrypoint: ["/bin/sh","-c"]
    command: ["if [ ! -f /tmp/first ]; then touch /tmp/first; exit 1; fi; exec sleep 120"]
    restart: "on-failure:2"
    healthcheck:
      test: ["CMD", "true"]
      interval: 1s
      timeout: 2s
      retries: 5
"@ | Set-Content "$tmp/compose.yaml"
 $compose=@('compose','-p',$key,'-f',"$tmp/compose.yaml")
 & $h docker @compose up -d --pull never --wait --wait-timeout 30
 $cid=& $h docker @compose ps -q app
 $state=& $h docker inspect --format '{{.State.Health.Status}} {{.HostConfig.RestartPolicy.Name}} {{.HostConfig.RestartPolicy.MaximumRetryCount}}' $cid
 if($state -ne 'healthy on-failure 2'){throw $state}
 $restarts=& $h docker inspect --format '{{.RestartCount}}' $cid
 if([int]$restarts -ne 1){throw "Expected one automatic restart, got $restarts"}
 'BuildKit, Compose, health and automatic restart OK'
 if($ClientModules){
  $env:DOCKER_HOST='npipe:////./pipe/hatch-ubuntu'
  $env:DOCKER_CONTEXT=$null
  $env:DOCKER_CONFIG="$env:LOCALAPPDATA/Hatch/docker"
  $env:TESTCONTAINERS_RYUK_DISABLED='true'
  $env:NODE_PATH=(Resolve-Path $ClientModules).Path
  # Node normalizes the /./ segment away in the standard Docker URI.
  $env:DOCKER_HOST='npipe:////.\pipe\hatch-ubuntu'
  node "$PSScriptRoot/clients.cjs" "$key-tc"
  $env:DOCKER_HOST='npipe:////./pipe/hatch-ubuntu'
  $dev="$env:NODE_PATH/.bin/devcontainer.cmd"
  @{image=$image;workspaceMount="source=$key,target=/workspace,type=volume";workspaceFolder='/workspace';updateRemoteUserUID=$false} | ConvertTo-Json | Set-Content "$tmp/.devcontainer.json"
  & $dev up --workspace-folder "$tmp" --id-label "hatch.probe=$key" --mount-workspace-git-root false
  & $dev exec --workspace-folder "$tmp" --id-label "hatch.probe=$key" sh -c 'test -d /workspace'
  'Dev Containers OK'
 }
}finally{
 $PSNativeCommandUseErrorActionPreference=$false
 if($id -and $id -eq $ubuntu -and !$server.HasExited){
  if($compose){& $h docker @compose down -t 1}
  if($built){& $h docker image rm "${key}:test"}
  if($ClientModules){
   $ids=& $h docker ps -aq --filter "label=hatch.probe=$key"
   if($ids){& $h docker rm -f $ids}
   $tc=& $h docker ps -aq --filter "name=^/$key-tc$"
   if($tc){& $h docker rm -f $tc}
   if(& $h docker volume ls -q --filter "name=^$key$"){& $h docker volume rm $key}
  }
 }
 foreach($k in $old.Keys){[Environment]::SetEnvironmentVariable($k,$old[$k])}
 if(!$server.HasExited){$server.Kill()}
 if($tmp.Parent.FullName -eq [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetTempPath()) -and $tmp.Name -eq $key){Remove-Item -LiteralPath $tmp.FullName -Force -Recurse}
}
