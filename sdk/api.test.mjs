import {test} from 'node:test'
import assert from 'node:assert/strict'
import {createServer} from 'node:http'
import {tmpdir} from 'node:os'
import {join} from 'node:path'
import {once} from 'node:events'
import {coreApi, coreSocketPath} from './hatch.mjs'

test('local HTTP client preserves payloads, errors and 204 responses', async t => {
  const socketPath = process.platform === 'win32'
    ? '\\\\.\\pipe\\hatch-sdk-test-' + process.pid
    : join(tmpdir(), 'hatch-sdk-test-' + process.pid + '.sock')
  const requests = []
  const server = createServer(async (req, res) => {
    let data = ''
    for await (const chunk of req) data += chunk
    requests.push([req.method, req.url, data])
    if (req.url.endsWith('/start')) res.writeHead(204).end()
    else if (req.url.endsWith('/missing')) res.writeHead(404).end('{"message":"Unknown container"}')
    else res.writeHead(201).end('{"Id":"web"}')
  })
  server.listen(socketPath)
  t.after(() => server.close())
  await once(server, 'listening')
  let connections = 0
  server.on('connection', () => { connections++ })
  const client = coreApi({socketPath, keepAlive: true})
  t.after(() => client.close())
  const data = {Image:'test', Cmd:['echo','Grüße']}
  assert.deepEqual(await client.create(data), {Id:'web'})
  assert.equal(await client.start('web'), undefined)
  await assert.rejects(client.inspect('missing'), {status:404, message:'Unknown container'})
  assert.throws(() => client.remove('../foo'), TypeError)
  assert.throws(() => client.events(-1), TypeError)
  assert.equal(connections, 1)
  assert.deepEqual(requests, [
    ['POST','/v1/containers',JSON.stringify(data)],
    ['POST','/v1/containers/web/start',''],
    ['GET','/v1/containers/missing','']
  ])
})

test('HTTP endpoint tracks the CLI distribution and stays separate from the inventory client', () => {
  assert.equal(coreSocketPath('linux', 'Hatch'), '/run/hatch-core/api.sock')
  assert.equal(coreSocketPath('win32', 'Ubuntu'), '\\\\.\\pipe\\hatch-core-api')
  assert.equal(coreSocketPath('win32', 'ubuntu'), '\\\\.\\pipe\\hatch-core-api')
  assert.equal(coreSocketPath('win32', 'Hatch-2.0'), '\\\\.\\pipe\\hatch-core-api-Hatch-2.0')
  for (const name of ['../bad', 'bad\\pipe', '', 'a'.repeat(65)]) {
    assert.throws(() => coreSocketPath('win32', name), TypeError)
  }
})
