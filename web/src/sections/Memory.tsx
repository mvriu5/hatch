import { motion, useReducedMotion, useScroll, useTransform, type MotionValue } from 'motion/react'
import { useRef, type CSSProperties } from 'react'
import { Reveal } from '../components/Reveal'
import { links, memory } from '../lib/content'
import './Memory.css'

export function Memory() {
  return (
    <section id="memory" className="mem" aria-labelledby="mem-title">
      <div className="wrap">
        <Reveal>
          <h2 id="mem-title">Idle, Hatch takes up almost no memory</h2>
          <p className="mem-intro">Every slab is drawn to the same scale. Its area is the memory the services hold after all test containers are gone.</p>
        </Reveal>

        <div className="mem-figures">
          <Comparison title="On Windows" measure="Working set" hatch={memory.windows.hatch} desktop={memory.windows.desktop} />
          <Comparison title="Inside Linux" measure="Resident memory (RSS)" hatch={memory.linux.hatch} desktop={memory.linux.desktop} />
        </div>

        <div className="mem-notes">
          <p>
            Docker Desktop’s Windows figure includes its UI, and its Linux figure includes containerd. The VM and your own workloads are not counted for either.
          </p>
          <p>
            Median of 5, December 22, 2026. <a href={links.doc('performance.md')}>Method</a> and <a href={links.doc('benchmarks.json')}>raw samples</a>
          </p>
        </div>
      </div>
    </section>
  )
}

function Comparison({ title, measure, hatch, desktop }: { title: string; measure: string; hatch: number; desktop: number }) {
  const ref = useRef<HTMLElement>(null)
  const reduced = useReducedMotion()
  const { scrollYProgress } = useScroll({ target: ref, offset: ['start 0.95', 'center 0.55'] })
  const fill = useTransform(scrollYProgress, (progress) => (reduced ? 1 : progress))

  return (
    <figure ref={ref} className="mem-figure">
      <div className="mem-slabs" aria-hidden="true">
        <Slab mib={desktop} fill={fill} />
        <Slab mib={hatch} fill={fill} />
      </div>
      <figcaption>
        <h3>{title}</h3>
        <p>{measure}</p>
        <dl>
          <div>
            <dt>Docker Desktop</dt>
            <dd className="num">{desktop} MiB</dd>
          </div>
          <div>
            <dt>Hatch Core</dt>
            <dd className="num">{hatch} MiB</dd>
          </div>
        </dl>
      </figcaption>
    </figure>
  )
}

/** A skewed square keeps its area, so a side of sqrt(MiB) makes the area proportional to memory. */
function Slab({ mib, fill }: { mib: number; fill: MotionValue<number> }) {
  return (
    <div className="mem-slab" style={{ '--side': Math.sqrt(mib).toFixed(3) } as CSSProperties}>
      <motion.div style={{ scaleY: fill }} />
    </div>
  )
}
