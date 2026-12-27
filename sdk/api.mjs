import {Agent, request} from 'node:http'

/** Match the local server endpoint. This is distinct from HATCH_PIPE. */
export function coreSocketPath(platform = process.platform, distro = process.env.HATCH_DISTRO ?? 'Ubuntu') {
  if (platform !== 'win32') return '/run/hatch-core/api.sock'
  if (!/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}$/.test(distro)) throw new TypeError('Invalid Hatch distribution')
  return '\\\\.\\pipe\\hatch-core-api' + (distro.toLowerCase() === 'ubuntu' ? '' : '-' + distro)
}

/** Use a local Unix socket or Windows named pipe. Never retry writes automatically. */
export function coreApi({socketPath = coreSocketPath(), timeout = 60000, keepAlive = false} = {}) {
  // One WSL relay per pipe connection. Bounded reuse keeps a burst of HTTP
  // requests on the same connection without changing the one-shot default.
  const agent = keepAlive ? new Agent({keepAlive: true, maxSockets: 4, maxFreeSockets: 1}) : false
  function call(method, path, payload) {
    return new Promise((resolve, reject) => {
      const body = payload === undefined ? undefined : JSON.stringify(payload)
      const req = request({
        socketPath, method, path: '/v1/' + path, agent,
        headers: body === undefined ? {} : {
          'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body)
        }
      }, res => {
        const chunks = []
        let size = 0
        res.on('error', reject)
        res.on('data', data => {
          size += data.length
          if (size > 16 * 1024 * 1024) res.destroy(new Error('Oversized Hatch response'))
          else chunks.push(data)
        })
        res.on('end', () => {
          try {
            const value = size ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : undefined
            if (res.statusCode < 200 || res.statusCode >= 300) {
              throw Object.assign(new Error(value?.message || 'Hatch request failed'), {status: res.statusCode})
            }
            resolve(value)
          } catch (e) { reject(e) }
        })
      })
      const timer = setTimeout(() => req.destroy(new Error('Hatch request timed out')), timeout)
      req.on('close', () => clearTimeout(timer))
      req.on('error', reject)
      req.end(body)
    })
  }
  function container(id) {
    if (typeof id !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,77}$/.test(id)) {
      throw new TypeError('Invalid Hatch container')
    }
    return 'containers/' + id
  }
  return {
    close: () => { if (agent) agent.destroy() },
    version: () => call('GET', 'version'),
    containers: ({all = true} = {}) => call('GET', 'containers?all=' + Boolean(all)),
    images: () => call('GET', 'images'),
    volumes: () => call('GET', 'volumes'),
    networks: () => call('GET', 'networks'),
    stats: () => call('GET', 'stats'),
    events(after = 0) {
      if (!Number.isSafeInteger(after) || after < 0) throw new TypeError('Invalid event cursor')
      return call('GET', 'events?after=' + after)
    },
    inspect: id => call('GET', container(id)),
    create: options => call('POST', 'containers', options),
    pull: image => call('POST', 'images/pull', {Image: image}),
    start: id => call('POST', container(id) + '/start'),
    stop: id => call('POST', container(id) + '/stop'),
    restart: id => call('POST', container(id) + '/restart'),
    pause: id => call('POST', container(id) + '/pause'),
    unpause: id => call('POST', container(id) + '/unpause'),
    remove: (id, {force = false} = {}) => call('DELETE', container(id) + '?force=' + (force === true))
  }
}
