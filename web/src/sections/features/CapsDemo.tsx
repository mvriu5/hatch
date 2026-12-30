import { useState } from 'react'

/** Docker's default set, which is also everything --cap-add accepts. */
const capabilities = [
  'CHOWN', 'DAC_OVERRIDE', 'FSETID', 'FOWNER', 'MKNOD', 'NET_RAW', 'SETGID',
  'SETUID', 'SETFCAP', 'SETPCAP', 'NET_BIND_SERVICE', 'SYS_CHROOT', 'KILL', 'AUDIT_WRITE',
]

export function CapsDemo() {
  const [granted, setGranted] = useState<string[]>([])
  const [writable, setWritable] = useState(false)

  const toggle = (cap: string) =>
    setGranted((list) => (list.includes(cap) ? list.filter((c) => c !== cap) : [...list, cap]))

  const command = ['hatch run -d', writable && '--writable', ...granted.map((c) => `--cap-add ${c}`), 'demo:v1'].filter(Boolean).join(' ')

  return (
    <figure className="feat-caps">
      <div className="feat-caps-list" role="group" aria-label="Permissions for the container">
        <button type="button" aria-pressed={writable} onClick={() => setWritable((w) => !w)}>
          writable root
        </button>
        {capabilities.map((cap) => (
          <button key={cap} type="button" aria-pressed={granted.includes(cap)} onClick={() => toggle(cap)}>
            {cap}
          </button>
        ))}
      </div>
      <p className="feat-prompt" aria-live="polite"><code>{command}</code></p>
    </figure>
  )
}
