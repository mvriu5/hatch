import { motion, useMotionValue, useReducedMotion, useScroll, useTransform, type MotionStyle, type MotionValue } from 'motion/react'
import { useEffect, useRef, useState } from 'react'
import { benchmarks, links } from '../lib/content'
import './Race.css'

const { hatch, desktop } = benchmarks.find((entry) => entry.label === 'Create and start')!

// The pinned scene needs this much height, matching the text at its largest wrap.
const ROOM = '(min-height: 620px)'

function useRoomToPin() {
  const [room, setRoom] = useState(() => matchMedia(ROOM).matches)
  useEffect(() => {
    const query = matchMedia(ROOM)
    const update = () => setRoom(query.matches)
    query.addEventListener('change', update)
    return () => query.removeEventListener('change', update)
  }, [])
  return room
}

export function Race() {
  const reduced = useReducedMotion()
  const room = useRoomToPin()
  return reduced || !room ? <FinishedRace /> : <PinnedRace />
}

function PinnedRace() {
  const ref = useRef<HTMLElement>(null)
  const { scrollYProgress } = useScroll({ target: ref, offset: ['start start', 'end end'] })
  // The first 16.6 ms get a third of the scroll, so both lanes can be watched on one clock.
  const ms = useTransform(scrollYProgress, [0.03, 0.36, 0.48, 0.9], [0, hatch, 24, desktop])
  const sweep = useTransform(scrollYProgress, [0.355, 0.49], [0, 1])
  const finding = useTransform(scrollYProgress, [0.89, 0.94], [0, 1])

  return (
    <section id="race" ref={ref} className="race race-pinned" aria-labelledby="race-title">
      <div className="race-stage">
        <Scene ms={ms} finding={finding} />
        <motion.div className="race-sweep" style={{ '--sweep': sweep } as MotionStyle} aria-hidden="true" />
      </div>
    </section>
  )
}

function FinishedRace() {
  const ms = useMotionValue(desktop)
  const finding = useMotionValue(1)
  return (
    <section id="race" className="race section" aria-labelledby="race-title">
      <Scene ms={ms} finding={finding} />
    </section>
  )
}

function Scene({ ms, finding }: { ms: MotionValue<number>; finding: MotionValue<number> }) {
  const clock = useTransform(ms, (value) => value.toFixed(1))
  return (
    <div className="wrap race-scene">
      <h2 id="race-title">Create and start, in slow motion</h2>
      <p className="race-clock num" aria-hidden="true">
        <motion.span>{clock}</motion.span>
        <small>ms</small>
      </p>
      <ul className="race-lanes">
        <Lane name="Hatch Core" kind="hatch" total={hatch} ms={ms} />
        <Lane name="Docker Desktop" kind="desktop" total={desktop} ms={ms} />
      </ul>
      <motion.div className="race-finding" style={{ opacity: finding }}>
        <p>
          Docker Desktop is ready. Hatch has been for <strong>{(desktop - hatch).toFixed(1)} ms</strong>.
        </p>
        <p className="race-source">
          Median of 30 pairs, December 27, 2026. <a href={links.doc('desktop-round5.md')}>See the method</a>
        </p>
      </motion.div>
    </div>
  )
}

function Lane({ name, kind, total, ms }: { name: string; kind: string; total: number; ms: MotionValue<number> }) {
  const x = useTransform(ms, [0, total], ['-100%', '0%'])
  const done = useTransform(ms, (value) => (value >= total - 0.05 ? 1 : 0))
  return (
    <li className={`race-lane race-${kind}`}>
      <span className="race-name">
        {name}
        <span className="sr">: {total.toFixed(1)} milliseconds</span>
      </span>
      <div className="race-track" aria-hidden="true">
        <motion.div className="race-fill" style={{ x }} />
        <motion.span className="race-time num" style={{ opacity: done }}>
          {total.toFixed(1)} ms
        </motion.span>
      </div>
    </li>
  )
}
