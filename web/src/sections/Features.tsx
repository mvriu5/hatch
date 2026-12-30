import type { ReactNode } from 'react'
import { Reveal } from '../components/Reveal'
import { links } from '../lib/content'
import { BuildDemo } from './features/BuildDemo'
import { CapsDemo } from './features/CapsDemo'
import { ComposeDemo } from './features/ComposeDemo'
import { DomainDemo } from './features/DomainDemo'
import { SleepDemo } from './features/SleepDemo'
import { WatchDemo } from './features/WatchDemo'
import './Features.css'

function Copy({ title, href, more, children }: { title: string; href: string; more: string; children: ReactNode }) {
  return (
    <Reveal className="feat-copy">
      <h3>{title}</h3>
      <p>{children}</p>
      <a href={links.doc(href)}>{more}</a>
    </Reveal>
  )
}

export function Features() {
  return (
    <section id="features" className="feat" aria-labelledby="feat-title">
      <div className="wrap feat-intro">
        <Reveal>
          <h2 id="feat-title">Point it at your Compose file</h2>
          <p className="lede">
            Services, builds, networks and local domains run through Hatch. Try the demos. They run in your browser and show how each part behaves.
          </p>
        </Reveal>
      </div>

      <article className="wrap feat-row feat-row-compose">
        <Copy title="Everything that can start, starts" href="compose-matrix.md" more="Compose support matrix">
          Independent services start in parallel. The rest wait only for their own dependencies, until those are healthy or their job has completed. After an edit, <code>up -d</code> recreates only what changed.
        </Copy>
        <ComposeDemo />
      </article>

      <div className="wrap feat-pair">
        <article>
          <Copy title="Save a file, it is in the container" href="core.md#sync-edits-into-containers" more="Set up compose watch">
            Watch rules copy edits into the running container’s own filesystem, restart a service or rebuild its image.
          </Copy>
          <WatchDemo />
        </article>
        <article>
          <Copy title="Dockerfiles without Docker" href="native-build.md" more="Supported instructions">
            The native builder handles multi-stage Dockerfiles, secrets and cache mounts. Or write a short Hatchfile.
          </Copy>
          <BuildDemo />
        </article>
      </div>

      <article className="feat-sleep">
        <div className="wrap feat-row">
          <Copy title="Idle services sleep. Requests wake them." href="gateway.md#sleep-and-wake" more="Sleep and wake policy">
            Turn it on per project. Hatch pauses or stops web services nobody is using, and the first request brings them back. Databases stay awake unless you say otherwise.
          </Copy>
          <SleepDemo />
        </div>
      </article>

      <article className="wrap feat-domains">
        <DomainDemo />
        <Copy title="A real address for every web service" href="gateway.md#domains" more="Domains and HTTPS">
          The gateway names each one after its service and project. It listens on loopback only. For HTTPS, <code>hatch https init</code> creates a local certificate authority, and you decide whether to trust it.
        </Copy>
      </article>

      <article className="wrap feat-row feat-row-caps">
        <Copy title="Locked until you open it" href="core.md#images-that-start-as-root" more="Images that start as root">
          New containers get a read-only root and no capabilities. Grant what an image needs and nothing else. Pick a few to see the command.
        </Copy>
        <CapsDemo />
      </article>
    </section>
  )
}
