// Run against the live service. Read-only checks, without Docker or external dependencies.
import {strict as assert} from 'node:assert'
import {get} from 'node:http'
import {coreApi, coreSocketPath} from './hatch.mjs'

function request(path) {
  return new Promise((resolve, reject) => {
    const req = get({socketPath: coreSocketPath(), path, agent: false}, res => {
      let size = 0
      const chunks = []
      res.on('data', chunk => {
        size += chunk.length
        if (size > 16 * 1024 * 1024) res.destroy(new Error('Response too large'))
        else chunks.push(chunk)
      })
      res.on('error', reject)
      res.on('end', () => {
        if (res.statusCode !== 200) reject(new Error(path + ' failed (' + res.statusCode + ')'))
        else resolve(Buffer.concat(chunks).toString())
      })
    })
    const timer = setTimeout(() => req.destroy(new Error('HTTP probe timeout')), 30000)
    req.on('close', () => clearTimeout(timer))
    req.on('error', reject)
  })
}

const api = coreApi({keepAlive: true})
try {
  const version = await api.version()
  assert.equal(version.Platform.Name, 'Hatch Core')
  const containers = await api.containers()
  assert.ok(Array.isArray(containers))
  assert.equal(await request('/_ping'), 'OK')
  const compatible = JSON.parse(await request('/v1.44/containers/json?all=1'))
  assert.ok(Array.isArray(compatible))
  assert.ok(compatible.every(row => typeof row.Id === 'string'))
  console.log('Hatch Core', version.Version, 'HTTP and Docker-format requests passed')
} finally {
  api.close()
}
