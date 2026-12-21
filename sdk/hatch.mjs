import {createConnection} from 'node:net'

/** Local read-only client. All responses are live from Hatch or its short-lived inventory cache. */
export function query(command, {timeout = 3000} = {}) {
  if (!['ping', 'native', 'tasks', 'metrics', 'running', 'inventory', 'gateway', 'doctor'].includes(command) &&
      !/^insights \d{2,7}( [A-Za-z0-9][\w.-]{0,79})?$/.test(command)) {
    throw new TypeError('Unknown read request')
  }
  return new Promise((resolve, reject) => {
    const endpoint = process.platform === 'win32' ? '\\\\.\\pipe\\wsl-inventory-v1' : '/run/hatch/api.sock'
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
