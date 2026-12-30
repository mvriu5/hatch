import { motion, useMotionValueEvent, useReducedMotion, useScroll, useTransform, type MotionValue } from 'motion/react'
import { useRef, useState } from 'react'
import { links } from '../lib/content'
import './Path.css'

const LEAN = Math.tan((28 * Math.PI) / 180)

const stations = [
  { name: 'hatch.exe', text: 'You type a command in PowerShell. A small native Windows program picks it up.' },
  { name: 'Windows named pipe', text: 'With the Hatch service running, short commands cross into WSL over an open connection. No new wsl.exe each time.' },
  { name: 'Rust worker', text: 'A persistent process in Ubuntu on WSL 2 looks after images, networks, volumes and the container lifecycle.' },
  { name: 'crun', text: 'The worker hands the OCI bundle to crun, which sets up the isolated process.' },
  { name: 'Your container', text: 'It runs on the Linux kernel, with a read-only root and no capabilities unless you grant them.' },
]

/** Sweep position (in drawing units) at which each station lights up, wide and tall. */
const WIDE_STOPS = [0, 215, 410, 800, 970, 1420]
const TALL_STOPS = [0, 74, 148, 330, 400, 520]
/** Scroll progress at which the sweep reaches those stops. The last stretch holds the closing line. */
const SCROLL_STOPS = [0.04, 0.2, 0.36, 0.54, 0.68, 0.82]

function Slab({ x, y, w, h, className }: { x: number; y: number; w: number; h: number; className?: string }) {
  return <rect className={className} x={-w / 2} y={-h / 2} width={w} height={h} transform={`translate(${x} ${y}) skewX(-28)`} />
}

/** Text placed on the lean: x is given at the centre line and shifts with height. */
function Tag({ x, y, mid, size, children, className }: { x: number; y: number; mid: number; size: number; children: string; className?: string }) {
  return (
    <text className={className} x={x + (mid - y) * LEAN} y={y} fontSize={size} textAnchor="middle" dominantBaseline="central">
      {children}
    </text>
  )
}

function WideArt() {
  return (
    <>
      <Slab x={130} y={210} w={136} h={230} className="path-a" />
      <Slab x={400} y={210} w={290} h={56} className="path-b" />
      <Slab x={680} y={210} w={210} h={420} className="path-a" />
      <Slab x={890} y={210} w={92} h={270} className="path-b" />
      <Slab x={1062} y={210} w={140} h={230} className="path-a" />
      {/* Cuts, like the ones through the H in the logo */}
      {[88, 256, 304, 352].map((y) => (
        <Slab key={y} x={680 + (210 - y) * LEAN} y={y} w={212} h={4} className="path-cut" />
      ))}
      <Tag x={130} y={168} mid={210} size={24}>hatch.exe</Tag>
      <Tag x={400} y={210} mid={210} size={22}>named pipe</Tag>
      <Tag x={680} y={150} mid={210} size={29}>Rust worker</Tag>
      {['images', 'networks', 'volumes', 'lifecycle'].map((item, i) => (
        <Tag key={item} x={680} y={232 + i * 48} mid={210} size={21}>{item}</Tag>
      ))}
      <Tag x={890} y={168} mid={210} size={24}>crun</Tag>
      <Tag x={1062} y={168} mid={210} size={24}>container</Tag>
    </>
  )
}

function TallArt() {
  return (
    <>
      <Slab x={180} y={34} w={170} h={54} className="path-a" />
      <Slab x={180} y={106} w={140} h={54} className="path-b" />
      <Slab x={180} y={230} w={170} h={158} className="path-a" />
      <Slab x={180} y={352} w={90} h={50} className="path-b" />
      <Slab x={180} y={426} w={170} h={62} className="path-a" />
      <Tag x={180} y={34} mid={34} size={19}>hatch.exe</Tag>
      <Tag x={180} y={106} mid={106} size={18}>named pipe</Tag>
      <Tag x={180} y={172} mid={230} size={19}>Rust worker</Tag>
      {['images', 'networks', 'volumes', 'lifecycle'].map((item, i) => (
        <Tag key={item} x={180} y={202 + i * 27} mid={230} size={17}>{item}</Tag>
      ))}
      <Tag x={180} y={352} mid={352} size={18}>crun</Tag>
      <Tag x={180} y={426} mid={426} size={19}>container</Tag>
    </>
  )
}

function Scene({ tall, sweep }: { tall: boolean; sweep: MotionValue<number> }) {
  const id = tall ? 'path-tall' : 'path-wide'
  const lit = useTransform(sweep, (s) =>
    tall ? `M-200 -20H600V${s}H-200Z` : `M-400 0H${s + 210 * LEAN}L${s - 210 * LEAN} 420H-400Z`,
  )
  const edge = useTransform(sweep, (s) =>
    tall ? `M20 ${s}H340` : `M${s + 210 * LEAN} 0L${s - 210 * LEAN} 420`,
  )
  const art = tall ? <TallArt /> : <WideArt />

  return (
    <svg className={`path-art ${id}`} viewBox={tall ? '0 0 360 460' : '0 0 1200 420'} aria-hidden="true">
      <defs>
        <clipPath id={`${id}-lit`}>
          <motion.path d={lit} />
        </clipPath>
        <pattern id={`${id}-speed`} width="12" height="12" patternUnits="userSpaceOnUse">
          <path d="M2 0V12" stroke="#22302e" strokeWidth="4" />
        </pattern>
      </defs>
      {/* The border between Windows and Linux */}
      {tall ? (
        <rect x="-200" y="100" width="760" height="12" fill={`url(#${id}-speed)`} />
      ) : (
        <rect x="-22" y="-210" width="44" height="420" fill={`url(#${id}-speed)`} transform="translate(400 210) skewX(-28)" />
      )}
      <g className="path-dim">{art}</g>
      <g className="path-lit" clipPath={`url(#${id}-lit)`}>{art}</g>
      <motion.path className="path-edge" d={edge} />
    </svg>
  )
}

export function Path() {
  const ref = useRef<HTMLElement>(null)
  const still = useReducedMotion() ?? false
  const [active, setActive] = useState(0)
  const { scrollYProgress } = useScroll({ target: ref, offset: ['start start', 'end end'] })
  const wide = useTransform(scrollYProgress, SCROLL_STOPS, WIDE_STOPS)
  const tall = useTransform(scrollYProgress, SCROLL_STOPS, TALL_STOPS)
  const wideDone = useTransform(() => (still ? 1420 : wide.get()))
  const tallDone = useTransform(() => (still ? 520 : tall.get()))

  // Fires on scroll, but only re-renders when the station changes.
  useMotionValueEvent(scrollYProgress, 'change', (p) => {
    setActive(SCROLL_STOPS.filter((stop, i) => i > 0 && p >= stop).length)
  })

  const state = (i: number) => (still || i === active ? 'on' : 'off')

  return (
    <section id="how" ref={ref} className={still ? 'path path-still' : 'path'} aria-labelledby="path-title">
      <div className="path-pin">
        <div className="path-head wrap">
          <h2 id="path-title">One command, all the way into Linux</h2>
        </div>
        <div className="path-stage">
          <p className="path-side path-windows">Windows</p>
          <p className="path-side path-linux">Ubuntu on WSL 2</p>
          <Scene tall={false} sweep={wideDone} />
          <Scene tall sweep={tallDone} />
        </div>
        <ol className="path-steps wrap">
          {stations.map((station, i) => (
            <li key={station.name} data-state={state(i)}>
              <h3>{station.name}</h3>
              <p>{station.text}</p>
            </li>
          ))}
          <li className="path-end" data-state={state(stations.length)}>
            <h3>And that is the whole chain.</h3>
            <p>
              No containerd, nerdctl or CNI in the native runtime. <a href={links.doc('core.md')}>Read how Core works</a>
            </p>
          </li>
        </ol>
      </div>
    </section>
  )
}
