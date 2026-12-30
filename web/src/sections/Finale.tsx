import { motion, useReducedMotion, useScroll, useTransform } from 'motion/react'
import { useRef } from 'react'
import { Wordmark } from '../components/Wordmark'
import { links } from '../lib/content'
import './Finale.css'

const docs = [
  ['Commands', 'commands.md'],
  ['Hatch Core', 'core.md'],
  ['Compose matrix', 'compose-matrix.md'],
  ['Networking', 'networking.md'],
  ['Gateway', 'gateway.md'],
  ['Native builds', 'native-build.md'],
  ['Performance', 'performance.md'],
  ['Roadmap', 'roadmap.md'],
]

/** Far enough that slabs still bleed off tall phones, where the viewBox covers a fraction of the height. */
const FAR = 9000

/**
 * The slabs of docs/images/hatch.svg at 2.2x, cut down the middle of the H. Both doors live in the leaning
 * coordinate system, so moving one in y slides it along the 28 degree edge.
 */
function Doors({ open }: { open: ReturnType<typeof useScroll>['scrollYProgress'] }) {
  const leftX = useTransform(open, [0, 1], [0, -2800])
  const rightX = useTransform(open, [0, 1], [0, 2800])
  const leftY = useTransform(open, [0, 1], [0, 700])
  const rightY = useTransform(open, [0, 1], [0, -700])

  return (
    <svg className="fin-doors" viewBox="0 0 1200 800" aria-hidden="true">
      <defs>
        <pattern id="fin-speed" width="26" height="26" patternUnits="userSpaceOnUse">
          <path fill="#79ffb4" d="M0 0H9V26H0Z" />
        </pattern>
      </defs>
      <g transform="translate(600 400) skewX(-28) scale(0.6)">
        <motion.g style={{ x: leftX, y: leftY }}>
          <path fill="#090e10" d={`M${-FAR} ${-FAR}H0V${FAR}H${-FAR}Z`} />
          <path fill="url(#fin-speed)" d={`M-559 ${-FAR}H-416V${FAR}H-559Z`} />
          <path fill="#143829" d={`M-383 ${-FAR}H-306V${FAR}H-383Z`} />
          <path fill="#79ffb4" d={`M-271 ${-FAR}H-90V-85H-2V82H-271Z`} />
          <path fill="#39ce86" d={`M-271 117H-90V${FAR}H-271Z`} />
          <path fill="#090e10" d="M-768 -32H-20V-21H-768Z" />
        </motion.g>
        <motion.g style={{ x: rightX, y: rightY }}>
          <path fill="#090e10" d={`M0 ${-FAR}H${FAR}V${FAR}H0Z`} />
          <path fill="url(#fin-speed)" d={`M288 ${-FAR}H365V${FAR}H288Z`} />
          <path fill="#143829" d={`M398 ${-FAR}H816V${FAR}H398Z`} />
          <path fill="#79ffb4" d={`M90 ${-FAR}H271V82H2V-85H90Z`} />
          <path fill="#39ce86" d={`M90 117H271V${FAR}H90Z`} />
          <path fill="#090e10" d="M18 29H673V40H18Z" />
        </motion.g>
      </g>
    </svg>
  )
}

export function Finale() {
  const section = useRef<HTMLElement>(null)
  const still = useReducedMotion()
  const { scrollYProgress } = useScroll({ target: section, offset: ['start start', 'end end'] })
  const open = useTransform(scrollYProgress, [0.06, 0.78], [0, 1])
  const scale = useTransform(scrollYProgress, [0.06, 0.78], [0.86, 1])

  return (
    <>
      <section ref={section} className={still ? 'fin fin-still' : 'fin'} aria-labelledby="fin-title">
        <div className="fin-stage">
          <motion.div className="fin-copy" style={still ? undefined : { scale }}>
            <h2 id="fin-title">Open the hatch.</h2>
            <p>Run the installer, start a container and leave Docker Desktop closed.</p>
            {/* Keyboard focus can land here while the doors are shut, so open them. */}
            <div
              className="fin-actions"
              onFocus={(event) => {
                if (event.target.matches(':focus-visible')) section.current?.scrollIntoView({ block: 'end' })
              }}
            >
              <a className="btn" href={links.repo}>
                View on GitHub
              </a>
              <a className="btn ghost" href={`${links.repo}#windows-setup`}>
                Read the setup guide
              </a>
            </div>
          </motion.div>
          {!still && <Doors open={open} />}
        </div>
      </section>

      <footer className="fin-foot">
        <div className="wrap">
          <div className="fin-brand">
            <Wordmark className="fin-mark" />
            <p>Linux containers on Windows. Currently a preview.</p>
          </div>
          <nav aria-label="Documentation">
            <ul>
              {docs.map(([name, path]) => (
                <li key={path}>
                  <a href={links.doc(path)}>{name}</a>
                </li>
              ))}
            </ul>
          </nav>
          <nav aria-label="Project">
            <ul className="fin-project">
              <li>
                <a href={links.repo}>GitHub</a>
              </li>
              <li>
                <a href={links.issues}>Issues</a>
              </li>
            </ul>
          </nav>
          <p className="fin-legal">
            Docker and Docker Desktop are trademarks of Docker, Inc. Hatch is an independent project and is not
            affiliated with Docker, Inc.
          </p>
        </div>
      </footer>
    </>
  )
}
