/** Run from the Hatch checkout on Windows with Docker Desktop running,
 * or use --network-only for the isolated Hatch web benchmark without Docker.
 * PREREQUISITES: matching image versions already present, both Hatch releases built.
 * No pulls, changes to Docker contexts or pruning. Only deletes its own UUID jobs.
 */
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { promisify } from 'node:util'
import { spawn, execFile } from 'node:child_process'
import net from 'node:net'
import http from 'node:http'
import { randomUUID } from 'node:crypto'
import { once } from 'node:events'
import { setTimeout as delay } from 'node:timers/promises'
import { createInterface } from 'node:readline'
import assert from 'node:assert/strict'

const image = 'nginx:1.31.10-alpine-otel'
const count = Number(process.argv[2] || 30)
assert(Number.isInteger(count) && count >= 1 && count <= 100)
const owner = 'hatch-bench-' + randomUUID()
function launch(cmd, args, extra = {}) {
  return spawn(cmd,args,{windowsHide:true,stdio:['pipe','pipe','inherit'],...extra})
}
async function ready(proc) {
  const reader = createInterface({input:proc.stdout})
  const timeout = setTimeout(()=>reader.close(),45000)
  try {
    for await (const line of reader) return line
    throw Error('Worker did not start')
  } finally { clearTimeout(timeout); reader.close() }
}
function client(name,pipe) {
  const agent = new http.Agent({keepAlive:true,maxSockets:1})
  function call(method,path,body) {
    const data = body == null ? '' : JSON.stringify(body)
    const opts = {socketPath:'\\\\.\\pipe\\'+pipe, agent, method,path:'/v1.47'+path,
      headers:{'Content-Length':Buffer.byteLength(data),'Content-Type':'application/json'}}
    return new Promise((resolve,reject)=>{
      const t=performance.now()
      const req=http.request(opts,res=>{
        let raw=''
        res.setEncoding('utf8')
        res.on('error',reject).on('data',s=>raw+=s).on('end',()=>{
          const ms=performance.now()-t
          if(res.statusCode<200 || res.statusCode>=300) return reject(Error(name+' '+method+' '+path+' '+res.statusCode+' '+raw.slice(0,400)))
          try { resolve({ms,body:raw?JSON.parse(raw):null}) } catch(e) { reject(e) }
        })
      })
      req.setTimeout(30000,()=>req.destroy(Error('request timed out')))
      req.on('error',reject).end(data)
    })
  }
  return {name,agent,call,ids:new Set()}
}
const desktop=client('Desktop','dockerDesktopLinuxEngine')
const hatch=client('Hatch','hatch-core-api')
const networkOnly=process.argv.includes('--network-only')
const reference=process.argv.includes('--reference')
assert(!reference || networkOnly,'Use --reference with --network-only')
const clients=networkOnly?[hatch]:[desktop,hatch]
const samples=[]
const buildRows=[]
const firstBuild=[]
const migration=process.argv.includes('--migration')
const firstOnly=process.argv.includes('--first-only')
assert(!networkOnly || !(migration || firstOnly || process.argv.includes('--build')))
assert(!firstOnly || migration, 'Use --first-only with --migration')
const config={Image:image,Entrypoint:['/bin/sleep'],Cmd:['120'],Labels:{'hatch.benchmark':owner},
  HostConfig:{NetworkMode:'none',ReadonlyRootfs:true,CapDrop:['ALL'],SecurityOpt:['no-new-privileges=true']}}
const webRows=[]
const webStart=[]
const networkRows=[]
async function probe(port,token) {
  const start=performance.now()
  let connect
  const ok=await new Promise(resolve=>{
    const req=http.get({host:'127.0.0.1',port,agent:false},res=>{
      let data=''
      res.on('data',s=>data+=s).on('end',()=>resolve(res.statusCode===200 && data===token)).on('error',()=>resolve(false))
    })
    req.on('socket',socket=>socket.once('connect',()=>{connect=performance.now()-start}))
    const timer=setTimeout(()=>req.destroy(),150)
    req.on('error',()=>resolve(false)).on('close',()=>clearTimeout(timer))
  })
  return {ok,connect,ms:performance.now()-start}
}
async function webTrial(c,i) {
  const server=net.createServer()
  server.listen(0,'127.0.0.1')
  await once(server,'listening')
  const port=server.address().port
  await new Promise(resolve=>server.close(resolve))
  const token=randomUUID()
  const cfg='pid /dev/shm/nginx.pid;error_log stderr;events {} http { access_log off; '+
    ['client_body','proxy','fastcgi','uwsgi','scgi'].map(x=>x+'_temp_path /dev/shm/'+x+';').join(' ')+
    ' server { listen 8080; location / { return 200 "'+token+'"; } } }'
  const body={...config,User:'101:101',Entrypoint:['/bin/sh'],
    Cmd:['-c',`echo '${cfg}' >/dev/shm/nginx.conf && exec nginx -c /dev/shm/nginx.conf -g "daemon off;"`],
    ExposedPorts:{'8080/tcp':{}},HostConfig:{...config.HostConfig,NetworkMode:'bridge',
      PortBindings:{'8080/tcp':[{HostIp:'127.0.0.1',HostPort:String(port)}]}}}
  const id=(await c.call('POST','/containers/create?name='+owner+'-web-'+i,body)).body.Id
  assert.match(id,/^[0-9a-f]{64}$/)
  c.ids.add(id)
  const path='/containers/'+id
  const t=performance.now()
  const started=await c.call('POST',path+'/start')
  if(i>=0 && !networkOnly)webStart.push([c.name,i,started.ms])
  for(let attempts=1;;attempts++) {
    const {ok,connect}=await probe(port,token)
    const ms=performance.now()-t
    if(ok) {
      if(i>=0 && !networkOnly)webRows.push([c.name,i,ms])
      if(networkOnly) {
        const warm=await probe(port,token)
        assert(warm.ok,'Forwarded request failed after readiness')
        if(i>=0)networkRows.push([i,started.ms,ms,attempts,connect,warm.ms])
      }
      break
    }
    if(ms>6000)throw Error(c.name+' HTTP timeout '+JSON.stringify((await c.call('GET',path+'/json')).body.State))
    await delay(5)
  }
  await c.call('DELETE',path+'?force=1')
  c.ids.delete(id)
}
async function trial(c,i){
  const create=await c.call('POST','/containers/create?name='+owner+'-'+i,config)
  const id=create.body.Id
  assert.match(id,/^[0-9a-f]{64}$/)
  c.ids.add(id)
  const path='/containers/'+id
  const start=await c.call('POST',path+'/start')
  const inspect=await c.call('GET',path+'/json')
  assert.equal(inspect.body.State.Running,true)
  assert.equal(inspect.body.Id,id)
  const kill=await c.call('POST',path+'/kill?signal=KILL')
  let stopped=false
  for(let k=0;k<100;k++) {
    if(!(await c.call('GET',path+'/json')).body.State.Running) { stopped=true;break }
    await delay(10)
  }
  assert(stopped)
  const remove=await c.call('DELETE',path)
  c.ids.delete(id)
  if(i>=0) samples.push({engine:c.name,trial:i,create:create.ms,start:start.ms,inspect:inspect.ms,kill:kill.ms,remove:remove.ms,
    createStart:create.ms+start.ms})
}
const exec=promisify(execFile)
async function buildTrial(c,i,dir) {
  const tag=owner+'-'+i+':check'
  const flags=c===desktop?['--context','desktop-linux']:['-H','npipe:////./pipe/hatch-core-api']
  const env={...process.env, DOCKER_BUILDKIT:c===desktop?'1':'0'}
  delete env.DOCKER_CONTEXT
  delete env.DOCKER_HOST
  const docker=(...args)=>exec('docker.exe',[...flags,...args],{env,timeout:90000,windowsHide:true})
  let created=false
  try {
    const t=performance.now()
    await docker('build','--network=none','--no-cache','-t',tag,dir)
    const ms=performance.now()-t
    created=true
    const check=await docker('image','inspect','--format','{{.Id}}',tag)
    assert.match(check.stdout.trim(),/^sha256:[a-f0-9]{64}$/)
    // Execute the new image outside the timer. A successful CLI exit alone
    // does not prove the exported filesystem contains the RUN output.
    const job=await c.call('POST','/containers/create?name='+owner+'-check-'+i,
      {...config,Image:tag,Entrypoint:['/bin/sh'],Cmd:['-c','test -s /input && cmp /input /output']})
    const id=job.body.Id
    assert.match(id,/^[0-9a-f]{64}$/)
    c.ids.add(id)
    const path='/containers/'+id
    try {
      await c.call('POST',path+'/start')
      assert.equal((await c.call('POST',path+'/wait')).body.StatusCode,0)
    } finally {
      await c.call('DELETE',path+'?force=1')
      c.ids.delete(id)
    }
    if(i>0)buildRows.push([c.name,i,ms])
    else if(migration)firstBuild.push([c.name,0,ms])
  } finally {
    if(created)await docker('image','rm',tag)
  }
}
async function builds(n) {
  const dir=mkdtempSync(join(tmpdir(),'hatch-pair-'))
  try {
    writeFileSync(join(dir,'Dockerfile'),['FROM '+image,'COPY input /input','RUN cp /input /output','CMD ["cat","/output"]',''].join('\n'))
    writeFileSync(join(dir,'input'),'Hatch comparison fixture\n'.repeat(1024))
    for(let i=0;i<=n;i++) {
      const reverse=(i + Number(process.argv.includes('--hatch-first'))) % 2
      for(const c of reverse?[hatch,desktop]:clients)await buildTrial(c,i,dir)
    }
  } finally {rmSync(dir,{recursive:true})}
}
let service,bridge
try {
  const version=networkOnly?null:await desktop.call('GET','/version')
  if(version)assert.equal(version.body.Os,'linux')
  const oci=process.argv.find(x=>x.startsWith('--oci='))?.slice(6)
  if(oci)assert.match(oci,/^[a-zA-Z0-9_./-]+$/)
  service=launch('wsl.exe',['-d','Ubuntu','-u','root','--exec','bash','scripts/core-isolated.sh',...(oci?[]:[image]),'--','bash','scripts/desktop-worker.sh',...(reference?['--reference']:process.argv.includes('--debug-worker')?['--debug-worker']:[]),...(oci?[oci]:[])],migration?{stdio:['pipe','pipe','pipe']}:{})
  let migrationCount=0
  if(migration) {
    const messages=createInterface({input:service.stderr})
    messages.on('line',line=>{
      console.error(line)
      if(line.startsWith('Migrated '+image+' to OCI layers in '))migrationCount++
    })
  }
  const worker=await ready(service)
  assert.match(worker,/^\/tmp\/hatch-compare\.[a-zA-Z0-9]+\/dial$/)
  const bridgeStart=performance.now()
  bridge=launch(reference?'target/before.exe':'target/release/hatch.exe',['api','pipe'],{env:{...process.env,HATCH_LINUX:worker,HATCH_DISTRO:'Ubuntu'}})
  assert.match(await ready(bridge),/hatch-core-api/)
  const listening=performance.now()
  const workerInfo=(await hatch.call('GET','/version')).body
  const firstVersion=performance.now()
  const endpoint='/images/'+encodeURIComponent(image)+'/json'
  const ids=[]
  for (const c of clients) {
    const spec=(await c.call('GET',endpoint)).body
    ids.push(spec.Id)
  }
  console.error('Versions',...(version?[version.body.Version]:[]),workerInfo.Version,'Image IDs',ids)
  // Desktop uses the multi-platform index ID. Its amd64 Config digest was
  // checked using docker image save --platform linux/amd64 before this run.
  if(!networkOnly)assert.equal(ids[0],'sha256:3698aa4676418f0f576371ede2c2b04b18290db1c1d2e80c1af0173bfd129805')
  assert.equal(ids.at(-1),'sha256:a7984300fc799becb993f5883c2a1a4e3c105c705fb442cfda281be2b309514f')
  if(migration){
    assert(!oci && process.argv.includes('--build'), 'Migration requires a legacy image and --build')
    await builds(firstOnly?0:Math.min(10,count))
    assert.equal(migrationCount,1,'A flat base must migrate exactly once')
    assert.equal((await hatch.call('GET',endpoint)).body.Id,ids[1])
  }
  if(networkOnly) {
    for(let i=-1;i<count;i++)await webTrial(hatch,i)
    console.log('trial,web_start_ms,http_ms,attempts,connect_ms,warm_http_ms')
    for(const row of networkRows)console.log(row.join(','))
    const fresh=client('Hatch','hatch-core-api')
    try {
      const {body,ms}=await fresh.call('GET','/version')
      assert.equal(body.Version,workerInfo.Version)
      console.error(JSON.stringify({pipe_listen_ms:listening-bridgeStart,
        first_version_ms:firstVersion-listening,new_connection_version_ms:ms}))
    } finally {fresh.agent.destroy()}
  }
  if(!networkOnly && !firstOnly && process.argv.includes('--web'))for(let i=-1;i<Math.min(count,15);i++)
    for(const c of i%2?[hatch,desktop]:clients)await webTrial(c,i)
  if(!networkOnly && !firstOnly)for(let i=-3;i<count;i++) for(const c of i%2?[hatch,desktop]:clients) await trial(c,i)
  if(firstBuild.length)console.log("engine,trial,first_build_ms")
  for(const row of firstBuild)console.log(row.join(","))
  if (!migration && process.argv.includes("--build"))await builds(Math.min(10,count))
  if(samples.length)console.log(Object.keys(samples[0]).join(","))
  for(const s of samples) console.log(Object.values(s).join(","))
  if(webStart.length)console.log("engine,trial,web_start_ms")
  for(const row of webStart)console.log(row.join(","))
  if(webRows.length)console.log("engine,trial,http_ms")
  for(const row of webRows)console.log(row.join(","))
  if(buildRows.length)console.log("engine,trial,build_ms")
  for(const row of buildRows)console.log(row.join(","))
} finally {
  for (const c of clients) {
    for(const id of c.ids) await c.call('DELETE','/containers/'+id+'?force=1').catch(e=>console.error(e.message))
    c.agent.destroy()
  }
  if(bridge?.exitCode===null) {
    // The last CLI connection can still be starting a spare WSL relay.
    // Keep the isolated wrapper alive until it has started and the pipe exits.
    await delay(1000)
    if(bridge.exitCode===null && bridge.signalCode===null) {
      const exited=once(bridge,'exit')
      bridge.kill()
      await exited
    }
  }
  if(service?.exitCode===null) {
    service.stdin.end('done\n')
    await once(service,'exit')
  }
}
