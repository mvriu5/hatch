import { useInView } from 'motion/react'
import { useEffect, useRef, useState } from 'react'

type State = 'awake' | 'asleep' | 'waking'

const copy: Record<State, { title: string; text: string }> = {
  awake: { title: 'Awake', text: 'The request was answered. With no more traffic, web falls asleep again.' },
  asleep: { title: 'Asleep', text: 'Processes are frozen. Send a request to wake them.' },
  waking: { title: 'Waking', text: 'The request waits while Hatch wakes the service and what it depends on.' },
}

export function SleepDemo() {
  const ref = useRef<HTMLElement>(null)
  const inView = useInView(ref, { amount: 0.3 })
  const [state, setState] = useState<State>('asleep')
  const [requests, setRequests] = useState(0)

  useEffect(() => {
    if (!inView || state === 'asleep') return
    const timer = setTimeout(() => setState(state === 'waking' ? 'awake' : 'asleep'), state === 'waking' ? 900 : 5000)
    return () => clearTimeout(timer)
  }, [inView, state, requests])

  const send = () => {
    setRequests((n) => n + 1)
    setState((s) => (s === 'asleep' ? 'waking' : s))
  }

  return (
    <figure ref={ref} className="feat-sleep-demo" data-state={state} data-running={inView}>
      <div className="feat-engine" aria-hidden="true">
        {[0, 1, 2, 3, 4].map((i) => <i key={i} />)}
      </div>
      <div className="feat-sleep-panel">
        <div role="status">
          <p className="feat-sleep-state">{copy[state].title}</p>
          <p>{copy[state].text}</p>
        </div>
        <button type="button" className="btn" onClick={send}>Send request</button>
      </div>
      <figcaption>Simulation with a five-second idle limit. You set the real one with <code>idle_seconds</code>.</figcaption>
    </figure>
  )
}
