import assert from 'node:assert/strict'
import test from 'node:test'
import {measure} from './measure-wsl.mjs'

test('a running distro cannot be classified as cold or stopped by the benchmark',()=>{
  assert.throws(()=>measure(['--require-cold'],(...args)=>{
    assert.equal(args[0],'--list')
    return Buffer.from('Ubuntu\r\n','utf16le')
  },()=>{}), /Distribution is active/)
})

test('measure a stopped distro separately from an already running peer',()=>{
  const lines=[]
  let launches=0
  measure(['Ubuntu','1','--require-cold'],(...args)=>{
    if(args[0]==='--list') {
      return Buffer.from(args.includes('--running') && !launches?'Other\n':'Other\nUbuntu\n')
    }
    assert.deepEqual(args,['-d','Ubuntu','-u','root','--cd','/','--exec','/bin/echo','hatch-ready'])
    launches++
    return Buffer.from('hatch-ready\n')
  },line=>lines.push(line))
  assert.equal(launches,2)
  assert.match(lines[1],/^0,stopped,1,/)
  assert.match(lines[2],/^1,running,2,/)
})
