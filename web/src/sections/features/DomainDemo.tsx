import { AnimatePresence, motion } from 'motion/react'
import { useState } from 'react'

const services = ['web', 'api', 'admin']

export function DomainDemo() {
  const [service, setService] = useState(services[0])

  return (
    <figure className="feat-domain">
      <p className="feat-url">
        <span className="feat-scheme">https://</span>
        <span className="feat-host">
          <AnimatePresence mode="popLayout" initial={false}>
            <motion.b key={service} initial={{ y: '-70%', opacity: 0 }} animate={{ y: 0, opacity: 1 }} exit={{ y: '70%', opacity: 0 }} transition={{ duration: 0.4, ease: [0.16, 1, 0.3, 1] }}>
              {service}
            </motion.b>
          </AnimatePresence>
          <wbr />.shop<wbr />.localhost
        </span>
        <span className="feat-scheme">:7443</span>
      </p>
      <div className="feat-pick" role="group" aria-label="Service in the shop project">
        {services.map((s) => (
          <button key={s} type="button" aria-pressed={s === service} onClick={() => setService(s)}>
            {s}
          </button>
        ))}
      </div>
    </figure>
  )
}
