import { useEffect, useState } from 'react'

export function WatchDemo() {
  const [source, setSource] = useState('Hello from Windows')
  const [synced, setSynced] = useState(source)

  // Watch scans about three times a second, so the copy lands on the next scan.
  useEffect(() => {
    if (source === synced) return
    const scan = setTimeout(() => setSynced(source), 330)
    return () => clearTimeout(scan)
  }, [source, synced])

  return (
    <figure className="feat-watch">
      <div className="feat-watch-file">
        <label htmlFor="feat-edit">src/title.txt on your disk. Edit it.</label>
        <input id="feat-edit" value={source} maxLength={32} autoComplete="off" spellCheck={false} onChange={(e) => setSource(e.target.value)} />
      </div>
      <div className="feat-watch-copy" data-pending={source !== synced}>
        <p>/app/src/title.txt in the container</p>
        <output htmlFor="feat-edit">{synced || '\u00a0'}</output>
      </div>
      <figcaption>A simulation in your browser of <code>hatch core compose watch</code>.</figcaption>
    </figure>
  )
}
