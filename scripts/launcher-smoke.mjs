// Run on Windows with an active Hatch daemon. Only the test's own ID is mutated.
import {query,startNative} from '../sdk/hatch.mjs'
import assert from 'node:assert/strict'
import {execFileSync} from 'node:child_process'
import {randomUUID} from 'node:crypto'
import {fileURLToPath} from 'node:url'
const exe=fileURLToPath(new URL('../target/release/hatch.exe',import.meta.url))
const native=(...args)=>execFileSync(exe,['native',...args],{encoding:'utf8',timeout:45000}).trim()
const name='hatch-launch-'+randomUUID()
const id=native('create','--name',name,'--network','none','--read-only','--cap-drop','ALL','--security-opt','no-new-privileges=true','nginx:1.31.10-alpine-otel','sleep','120')
assert.match(id,/^[0-9a-f]{64}$/)
const linux=(...args)=>execFileSync('wsl.exe',['-d','Ubuntu','-u','root','--exec',...args],{encoding:'utf8',timeout:10000})
const socket='/run/containerd/s/hatch-'+id
const times={id:[],name:[]}
const inventory=async state=>{
  const response=await query('native')
  assert.equal(response.version,1)
  assert.equal(response.source,'Hatch')
  const row=response.items.find(item=>item.ID===id)
  for(const field of ['Names','State','Image','Status','Ports','Project','Folder','Service'])assert.equal(typeof row[field],'string')
  assert.equal(row.State,state)
}
try {
  for(const bad of ['','abc','-bad','test\nshutdown','a'.repeat(79)])await assert.rejects(startNative(bad),TypeError)
  for(let round=0;round<=9;round++){
    for(const key of round%2?[id,name]:[name,id]){
      const start=performance.now()
      const reply=await startNative(key)
      const ms=performance.now()-start
      assert.equal(reply.direct,true)
      if(round)times[key===id?'id':'name'].push(Number(ms.toFixed(3)))
      assert((await query('tasks')).tasks.some(t=>t.id===id && t.status===2))
      if(round===0){
        await inventory('running')
        assert.equal(native('exec',id,'echo','ok'),'ok')
        const metadata=JSON.parse(linux('cat','/run/containerd/io.containerd.runtime.v2.task/hatch/'+id+'/bootstrap.json'))
        assert.equal(metadata.address,'unix://'+socket)
      }
      native('kill',id)
      if(!round)await inventory('exited')
      linux('test','!','-S',socket)
    }
  }
  if(process.argv.includes('--json'))console.log(JSON.stringify(times))
  else for(const [key,samples] of Object.entries(times)){
    console.log(key,JSON.stringify(samples),'median ms',samples.toSorted((a,b)=>a-b)[4])
  }
}finally{native('rm','-f',id)}
