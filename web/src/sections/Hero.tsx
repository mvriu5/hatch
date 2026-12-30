import { motion, useReducedMotion, useScroll, useSpring, useTransform, useVelocity } from 'motion/react'
import { useRef } from 'react'
import { links } from '../lib/content'
import './Hero.css'

const drop = (from: string, delay: number) => ({
    initial: { y: from, opacity: 0 },
    animate: { y: '0%', opacity: 1 },
    transition: { duration: 1.1, delay, ease: [0.16, 1, 0.3, 1] as const },
})

/** Containers shooting through the two slots of the logo. */
const freight = [
    { slot: 'a', width: 13, duration: 1.9, delay: -0.4 },
    { slot: 'a', width: 5, duration: 1.9, delay: -1.3 },
    { slot: 'b', width: 20, duration: 1.4, delay: -0.2 },
    { slot: 'b', width: 7, duration: 1.4, delay: -0.85 },
]

export function Hero() {
    const ref = useRef<HTMLElement>(null)
    const still = useReducedMotion()
    const { scrollY, scrollYProgress } = useScroll({ target: ref, offset: ['start start', 'end end'] })

    // The art lives in a skewed box, so moving along y slides every slab along the lean.
    const up = useTransform(scrollYProgress, [0, 1], ['0%', '-70%'])
    const down = useTransform(scrollYProgress, [0, 1], ['0%', '70%'])
    const artFade = useTransform(scrollYProgress, [0.35, 0.95], [1, 0])
    const bar = useTransform(scrollYProgress, [0, 0.35], [1, 0])
    const copyY = useTransform(scrollYProgress, [0.2, 1], [0, -80])
    const copyFade = useTransform(scrollYProgress, [0.45, 0.9], [1, 0])

    // Scrolling faster leans the logo further.
    const velocity = useSpring(useVelocity(scrollY), { stiffness: 220, damping: 40 })
    const lean = useTransform(velocity, [-3000, 0, 3000], [-25, -28, -32])

    return (
        <section className="hero" id="top" ref={ref}>
            <div className="hero-stage">
                <div className="hero-grid" aria-hidden="true" />
                <motion.div className="hero-emblem" aria-hidden="true" style={{ opacity: still ? 1 : artFade }}>
                    <motion.div className="hero-art" style={{ skewX: still ? -28 : lean }}>
                        <motion.div className="hero-lane speed-l" style={{ y: still ? 0 : down }}>
                            <motion.i {...drop('-40%', 0.05)}>
                                <b />
                            </motion.i>
                        </motion.div>
                        <motion.div className="hero-lane deep-l" style={{ y: still ? 0 : up }}>
                            <motion.i {...drop('40%', 0.1)} />
                        </motion.div>
                        <motion.div className="hero-lane up-l" style={{ y: still ? 0 : up }}>
                            <motion.i {...drop('-40%', 0.15)} />
                        </motion.div>
                        <motion.div className="hero-lane up-r" style={{ y: still ? 0 : down }}>
                            <motion.i {...drop('40%', 0.22)} />
                        </motion.div>
                        <motion.div className="hero-lane bar" style={{ scaleX: still ? 1 : bar }}>
                            <motion.i
                                initial={{ scaleX: 0 }}
                                animate={{ scaleX: 1 }}
                                transition={{ duration: 0.7, delay: 0.8, ease: [0.16, 1, 0.3, 1] }}
                            />
                        </motion.div>
                        <motion.div className="hero-lane speed-r" style={{ y: still ? 0 : up }}>
                            <motion.i {...drop('40%', 0.3)}>
                                <b />
                            </motion.i>
                        </motion.div>
                        <motion.div className="hero-lane deep-r" style={{ y: still ? 0 : down }}>
                            <motion.i {...drop('-40%', 0.36)} />
                        </motion.div>
                    </motion.div>
                    <div className="hero-slots">
                        {['a', 'b'].map((slot) => (
                            <div key={slot} className={`hero-slot ${slot}`}>
                                {freight
                                    .filter((f) => f.slot === slot)
                                    .map((f) => (
                                        <span
                                            key={f.delay}
                                            style={{
                                                width: `${f.width}%`,
                                                animationDuration: `${f.duration}s`,
                                                animationDelay: `${f.delay}s`,
                                            }}
                                        />
                                    ))}
                            </div>
                        ))}
                    </div>
                </motion.div>
                <motion.div className="hero-copy" style={still ? undefined : { y: copyY, opacity: copyFade }}>
                    <h1>Linux containers on Windows</h1>
                    <p>
                        No Docker Desktop, no Docker Engine. Hatch pairs a small Windows CLI with a persistent Rust worker in WSL
                        2. It creates and starts a container in <strong>16.6 ms</strong>.
                    </p>
                    <div className="hero-actions">
                        <a className="btn" href="#install">
                            Install Hatch
                        </a>
                        <a className="btn ghost" href={links.repo}>
                            View on GitHub
                        </a>
                    </div>
                    <p className="hero-note">
                        Preview release. Median of 30 runs, <a href="#benchmarks">see the benchmarks</a>.
                    </p>
                </motion.div>
            </div>
        </section>
    )
}
