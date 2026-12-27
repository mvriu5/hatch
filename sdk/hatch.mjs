import {createConnection} from 'node:net'
export {coreApi, coreSocketPath} from './api.mjs'

/** Local read-only client. All responses are live from Hatch or its short-lived inventory cache. */
export function query(command, {timeout = 3000} = {}) {
  if (!['ping', 'native', 'tasks', 'metrics', 'running', 'inventory', 'gateway', 'doctor'].includes(command) &&
      !/^insights \d{2,7}( [A-Za-z0-9][\w.-]{0,79})?$/.test(command)) {
    throw new TypeError('Unknown read request')
  }
  const op = command === 'inventory' ? 'native' : command === 'running' ? 'core-running' : command
  return exchange(op, timeout)
}

/** Start once. A transport error can follow a successful start. Inspect before retrying. */
export async function startNative(key, {timeout = 40000} = {}) {
  if (typeof key !== 'string' || /[^a-zA-Z0-9_.-]/.test(key)) throw new TypeError('Invalid Hatch key')
  const byId = /^[a-fA-F0-9]{64}$/.test(key)
  if (!byId && (!/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,77}$/.test(key) || /^[a-fA-F0-9]+$/.test(key))) {
    throw new TypeError('Expected a full ID or unambiguous name')
  }
  const reply = await exchange((byId ? 'native-start ' : 'native-start-name ') + key, timeout)
  if (reply.unsupported) throw new Error('Name unavailable for direct start. Use the full container ID.')
  if (reply.started !== key) throw new Error('Mismatched start response')
  return reply
}

function exchange(command, timeout) {
  return new Promise((resolve, reject) => {
    const distro = process.env.HATCH_DISTRO ?? 'Ubuntu'
    if (!/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}$/.test(distro)) throw new TypeError('Invalid Hatch distribution')
    const override = process.env.HATCH_PIPE
    if (override && !/^[a-zA-Z0-9-]{1,64}$/.test(override)) throw new TypeError('Invalid Hatch pipe name')
    const pipe = override || ('wsl-inventory-v1' + (distro.toLowerCase() === 'ubuntu' ? '' : '-' + distro))
    const endpoint = process.platform === 'win32' ? '\\\\.\\pipe\\' + pipe : '/run/hatch/api.sock'
    const socket = createConnection(endpoint)
    let header = Buffer.alloc(4)
    let offset = 0
    let data
    const timer = setTimeout(() => socket.destroy(new Error('Hatch request timed out')), timeout)
    socket.on('error', reject)
    socket.on('close', () => {
      clearTimeout(timer)
      if (!data || offset !== data.length) reject(new Error('Incomplete Hatch response'))
    })
    socket.on('connect', () => socket.write(command + '\n'))
    socket.on('data', chunk => {
      if (!data) {
        const n = chunk.copy(header, offset)
        offset += n
        if (offset < 4) return
        const size = header.readUInt32LE()
        if (!size || size > 16 * 1024 * 1024) return socket.destroy(new Error('Invalid response length'))
        data = Buffer.alloc(size)
        offset = 0
        chunk = chunk.subarray(n)
      }
      offset += chunk.copy(data, offset)
      if (offset !== data.length) return
      try {
        const value = JSON.parse(data.toString())
        if (value.error) throw new Error(value.error)
        resolve(value)
      } catch (e) {
        reject(e)
      } finally {
        socket.destroy()
      }
    })
  })
}
