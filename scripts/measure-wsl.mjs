// Observe one natural start, then fresh wsl.exe processes on the same distro.
// Never shut down WSL, terminate a distribution or change its configuration.
import assert from 'node:assert/strict'
import {execFileSync} from 'node:child_process'
import {join} from 'node:path'
import {pathToFileURL} from 'node:url'

export function measure(argv,run,print=console.log) {
  const args=argv.filter(x=>x!=='--require-cold')
  const distro=args[0] ?? 'Ubuntu'
  const count=Number(args[1] ?? 10)
  assert(/^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$/.test(distro) && !/^docker-desktop/i.test(distro))
  assert(Number.isInteger(count) && count>0 && count<=100)
  function list(...args) {
    const raw=run('--list','--quiet',...args)
    return raw.toString(raw.includes(0)?'utf16le':'utf8').trim().split(/\r?\n/).map(x=>x.trim()).filter(Boolean)
  }
  const installed=list()
  assert(installed.includes(distro),'Use the exact name of an installed distribution')
  print('trial,distro_state,running_distros,exec_ms')
  for(let i=0;i<=count;i++) {
    const running=list('--running')
    assert(running.every(name=>installed.includes(name)),'Unexpected WSL status output')
    const state=running.includes(distro)?'running':'stopped'
    if(i===0 && argv.includes('--require-cold')) {
      assert.equal(state,'stopped','Distribution is active. Wait for a natural stop.')
    }
    const start=performance.now()
    const out=run('-d',distro,'-u','root','--cd','/','--exec','/bin/echo','hatch-ready')
    const elapsed=performance.now()-start
    assert.equal(out.toString().trim(),'hatch-ready')
    print([i,state,running.length,elapsed].join(','))
  }
}

if(import.meta.url===pathToFileURL(process.argv[1]).href) {
  const exe=join(process.env.SystemRoot,'System32','wsl.exe')
  measure(process.argv.slice(2),(...args)=>execFileSync(exe,args,{windowsHide:true,timeout:90000}))
}
