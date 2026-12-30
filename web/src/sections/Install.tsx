import { motion, useMotionValueEvent, useScroll } from 'motion/react'
import { useRef, useState, type CSSProperties } from 'react'
import { CodeBlock } from '../components/CodeBlock'
import { Reveal } from '../components/Reveal'
import { links } from '../lib/content'
import './Install.css'

const requirements = [
  ['Windows 11', 'On x64, with hardware virtualization enabled'],
  ['Internet access', 'Setup downloads Ubuntu 24.04 and checks its SHA-256'],
  ['WSL 2', 'Setup installs it if it is missing, and may ask for a restart'],
  ['Nothing else', 'Docker, Git, Rust and your own Linux distribution are optional'],
]

const composeFile = `name: demo
x-hatch: core
services:
  web:
    image: busybox:1.37
    command: [sh, -c, 'echo hello >/data/index.html; exec httpd -f -p 8080 -h /data']
    volumes: [site:/data]
    ports: ["127.0.0.1:8181:8080"]
  client:
    image: busybox:1.37
    depends_on: [web]
    command: [sleep, "300"]
volumes:
  site: {}
networks:
  default: {internal: false}`

interface Step {
  tab: string
  title: string
  text: string
  /** Shows the installer download above the commands. */
  download?: boolean
  blocks: { label: string; code: string }[]
  /** Last line the final command prints. Only set where the command itself determines it. */
  output?: string
}

const steps: Step[] = [
  {
    tab: 'Setup',
    title: 'Run the installer',
    text: 'Setup creates its own WSL 2 instance named Hatch, installs crun, adds hatch to your PATH and starts a test container. It leaves Docker untouched. Open a new terminal afterwards.',
    download: true,
    blocks: [{ label: 'New PowerShell window', code: 'hatch doctor' }],
  },
  {
    tab: 'Run',
    title: 'Run your first container',
    text: 'This starts BusyBox, prints “ready” and removes the container again.',
    blocks: [{ label: 'PowerShell', code: 'hatch core run --rm busybox:1.37 echo ready' }],
    output: 'ready',
  },
  {
    tab: 'Compose',
    title: 'Start a Compose project',
    text: 'Save the file in a new directory and run the commands there. The client then fetches a page from the web service by name.',
    blocks: [
      { label: 'compose.yaml', code: composeFile },
      {
        label: 'PowerShell, next to compose.yaml',
        code: `hatch core compose up -d
hatch core compose ps
hatch core exec core-demo-client-1 wget -qO- http://web:8080/`,
      },
    ],
    output: 'hello',
  },
]

/** Decorative replay of the commands beside it, so it is hidden from assistive technology. */
function Terminal({ active }: { active: number }) {
  const step = steps[active]
  const commands = step.blocks[step.blocks.length - 1].code.split('\n')
  return (
    <div className="inst-term" aria-hidden="true">
      <div className="inst-tabs">
        {steps.map((s, i) => (
          <span key={s.tab} className={i === active ? 'on' : undefined}>
            <b>{s.tab}</b>
          </span>
        ))}
      </div>
      <div className="inst-screen" key={active}>
        {commands.map((command, i) => (
          <p key={command} style={{ '--i': i, '--n': command.length } as CSSProperties}>
            <span className="inst-prompt">PS&gt; </span>
            <span className="inst-typed">{command}</span>
          </p>
        ))}
        {step.output && (
          <p className="inst-output" style={{ '--i': commands.length } as CSSProperties}>
            {step.output}
          </p>
        )}
        <p className="inst-idle" style={{ '--i': commands.length + 0.5 } as CSSProperties}>
          <span className="inst-prompt">PS&gt; </span>
          <i />
        </p>
      </div>
      <p className="inst-note">Illustration. Progress output is left out.</p>
    </div>
  )
}

export function Install() {
  const list = useRef<HTMLDivElement>(null)
  const [active, setActive] = useState(0)
  const { scrollYProgress } = useScroll({ target: list, offset: ['start 50%', 'end 50%'] })

  // The active step is the last one whose top has passed the middle of the screen, like the rail.
  useMotionValueEvent(scrollYProgress, 'change', () => {
    const items = [...(list.current?.querySelectorAll('.inst-steps > li') ?? [])]
    const passed = items.filter((item) => item.getBoundingClientRect().top <= innerHeight / 2).length
    setActive(Math.max(0, passed - 1))
  })

  return (
    <section id="install" className="section inst" aria-labelledby="inst-title">
      <div className="wrap">
        <Reveal>
          <h2 id="inst-title">From download to container</h2>
          <p className="lede">
            One installer sets up everything, including its own Linux. Hatch is a preview, and the installer is not signed yet.
          </p>
        </Reveal>

        <Reveal delay={0.08}>
          <dl className="inst-needs">
            {requirements.map(([name, need]) => (
              <div key={name}>
                <dt>{name}</dt>
                <dd>{need}</dd>
              </div>
            ))}
          </dl>
        </Reveal>

        <div className="inst-cols">
          <div className="inst-track" ref={list}>
            <motion.div className="inst-rail" style={{ scaleY: scrollYProgress }} aria-hidden="true" />
            <ol className="inst-steps">
              {steps.map((step, i) => (
                <li key={step.tab} className={i <= active ? 'on' : undefined}>
                  <h3>{step.title}</h3>
                  <p>{step.text}</p>
                  {step.download && (
                    <div className="inst-download">
                      <a className="btn" href={links.installer}>
                        Download HatchSetup.exe
                      </a>
                      <a href={links.release}>Release notes and SHA-256</a>
                    </div>
                  )}
                  {step.blocks.map((block) => (
                    <CodeBlock key={block.label} code={block.code} label={block.label} />
                  ))}
                </li>
              ))}
            </ol>
          </div>
          <Terminal active={active} />
        </div>

        <div className="inst-notes">
          <Reveal>
            <h3>Know the trust boundary</h3>
            <p>
              Native operations run as root inside Ubuntu, and containers share the Linux kernel. Use trusted images,
              Compose files and build contexts. New containers get a read-only root and dropped capabilities by default.
            </p>
            <a href={links.doc('core.md') + '#images-that-start-as-root'}>Images that start as root</a>
          </Reveal>
          <Reveal delay={0.08}>
            <h3>Already using Hatch, or building it yourself?</h3>
            <p>
              With Hatch Core in Ubuntu, run <code>HatchSetup.exe --upgrade-ubuntu</code> to keep your catalog. The older
              containerd version needs a migration first.
            </p>
            <a href={`${links.repo}#upgrade-an-existing-hatch-installation`}>Migrate from containerd</a>
            <a href={`${links.repo}#build-from-source`}>Build from source</a>
          </Reveal>
        </div>
      </div>
    </section>
  )
}
