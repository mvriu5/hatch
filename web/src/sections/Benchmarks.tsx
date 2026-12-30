import { motion } from 'motion/react'
import { useState, type CSSProperties } from 'react'
import { Reveal } from '../components/Reveal'
import { benchmarks, links, type Benchmark } from '../lib/content'
import './Benchmarks.css'

/** Change in median time, as published. Recomputing it from the rounded medians would drift. */
const change: Record<string, number> = {
  'Create and start': -91.8,
  'Start to first HTTP response': -81.0,
  'Start existing container': -91.5,
  'Create container': -92.4,
  'Kill acknowledgement': -41.4,
  Remove: -96.1,
  Inspect: -46.5,
  'Repeat build without cache': -60.4,
  'First build including migration': 24.7,
}

const longest = Math.max(...benchmarks.flatMap((row) => [row.hatch, row.desktop]))
const format = (ms: number) => ms.toLocaleString('en-US', { minimumFractionDigits: 1 })

export function Benchmarks() {
  const [shared, setShared] = useState(false)

  return (
    <section id="benchmarks" className="section bench" aria-labelledby="bench-title">
      <div className="wrap">
        <Reveal>
          <h2 id="bench-title">Faster in eight of nine tests. Slower in one.</h2>
          <p className="lede">
            Hatch Core 0.4.0 and Docker Desktop with Engine 29.6.1, both already running on the same Windows host with the same local Nginx image.
            Shorter bars are better.
          </p>
        </Reveal>

        <div className="bench-tools">
          <ul className="bench-key" aria-hidden="true">
            <li className="bench-hatch">Hatch Core</li>
            <li className="bench-desktop">Docker Desktop</li>
          </ul>
          <fieldset className="bench-scale">
            <legend>Bar scale</legend>
            <label>
              <input type="radio" name="bench-scale" checked={!shared} onChange={() => setShared(false)} />
              <span>Per test</span>
            </label>
            <label>
              <input type="radio" name="bench-scale" checked={shared} onChange={() => setShared(true)} />
              <span>Shared</span>
            </label>
          </fieldset>
        </div>
        <p className="bench-note" aria-live="polite">
          {shared
            ? `All bars share one scale from 0 to ${format(longest)} ms.`
            : 'Each test has its own scale. Compare the two bars within a row, not rows with each other.'}
        </p>

        <ol className="bench-rows">
          {benchmarks.map((row) => (
            <Row key={row.label} row={row} max={shared ? longest : Math.max(row.hatch, row.desktop)} />
          ))}
        </ol>

        <div className="bench-foot">
          <p>
            Medians from December 27, 2026. Results apply to this workload. Container operations ran over Windows named pipes, builds through the Docker CLI.
          </p>
          <p className="bench-links">
            <a href={links.doc('desktop-round5.md')}>Method and p95</a>
            <a href={links.doc('desktop-round5.csv')}>455 raw measurements (CSV)</a>
          </p>
        </div>
      </div>
    </section>
  )
}

function Row({ row, max }: { row: Benchmark; max: number }) {
  const percent = change[row.label]
  const slower = percent > 0
  return (
    <li className={slower ? 'bench-row bench-slower' : 'bench-row'}>
      <div className="bench-label">
        <h3>{row.label}</h3>
        <p>{row.pairs} pairs</p>
      </div>
      <dl className="bench-bars">
        <Bar name="Hatch Core" kind="hatch" ms={row.hatch} max={max} />
        <Bar name="Docker Desktop" kind="desktop" ms={row.desktop} max={max} />
      </dl>
      <p className="bench-change">
        <span className="num">{Math.abs(percent).toFixed(1)}%</span> {slower ? 'more time' : 'less time'}
      </p>
      {slower && (
        <p className="bench-reason">
          Hatch loses this one. It converts the legacy image to an OCI layer during the first build, which took 888.7 ms at the median and is included here.
          Repeat builds skip it.
        </p>
      )}
    </li>
  )
}

function Bar({ name, kind, ms, max }: { name: string; kind: string; ms: number; max: number }) {
  return (
    <div className={`bench-bar bench-${kind}`}>
      <dt>
        <span className="sr">{name}</span>
        <div className="bench-track" aria-hidden="true">
          <motion.div
            className="bench-grow"
            initial={{ scaleX: 0 }}
            whileInView={{ scaleX: 1 }}
            viewport={{ once: true, amount: 'some', margin: '0px 0px -10% 0px' }}
            transition={{ duration: 1.1, ease: [0.16, 1, 0.3, 1] }}
          >
            <div className="bench-fill" style={{ '--size': `${(ms / max) * 100}%` } as CSSProperties} />
          </motion.div>
        </div>
      </dt>
      <dd>{format(ms)} ms</dd>
    </div>
  )
}
