import { animate, motion, useInView, useMotionValue, useReducedMotion, useTransform } from 'motion/react'
import { useEffect, useRef } from 'react'

/** Positions are percentages of an illustrative timeline, not measurements. */
const services = [
  { name: 'db', rule: 'no dependencies', start: 0, ready: 24, label: 'healthy' },
  { name: 'cache', rule: 'no dependencies', start: 0, ready: 12, label: 'running' },
  { name: 'migrate', rule: 'after db is healthy', start: 24, ready: 44, label: 'completed' },
  { name: 'api', rule: 'after migrate has completed', start: 44, ready: 62, label: 'healthy' },
  { name: 'web', rule: 'after api is healthy', start: 62, ready: 72, label: 'running' },
]

export function ComposeDemo() {
  const ref = useRef<HTMLElement>(null)
  const inView = useInView(ref, { amount: 0.3 })
  const still = useReducedMotion()
  const time = useMotionValue(0)
  const clip = useTransform(time, (t) => `inset(0 ${100 - t}% 0 0)`)
  const left = useTransform(time, (t) => `${t}%`)

  useEffect(() => {
    if (still) {
      time.set(100)
      return
    }
    if (!inView) return
    // Resume from wherever the last run stopped, then loop from the start.
    let stopped = false
    let controls: ReturnType<typeof animate> | undefined
    let timer: ReturnType<typeof setTimeout> | undefined
    const run = () => {
      if (stopped) return
      if (time.get() >= 100) time.set(0)
      controls = animate(time, 100, {
        duration: (6 * (100 - time.get())) / 100,
        ease: 'linear',
        onComplete: () => { timer = setTimeout(run, 2600) },
      })
    }
    run()
    return () => {
      stopped = true
      clearTimeout(timer)
      controls?.stop()
    }
  }, [inView, still, time])

  return (
    <figure ref={ref} className="feat-compose">
      <ul>
        {services.map((s) => (
          <li key={s.name}>
            <p>
              <strong>{s.name}</strong> <span>{s.rule}</span>
            </p>
            <div className="feat-lane" aria-hidden="true">
              <motion.div className="feat-lane-run" style={{ clipPath: clip }}>
                <i className="feat-starting" style={{ left: `${s.start}%`, width: `${s.ready - s.start}%` }} />
                <i className="feat-ready" style={{ left: `${s.ready}%`, right: 0 }}>{s.label}</i>
              </motion.div>
              <motion.i className="feat-now" style={{ left }} />
            </div>
          </li>
        ))}
      </ul>
      <figcaption>Illustration of start order. Dark green is starting, mint is ready.</figcaption>
    </figure>
  )
}
