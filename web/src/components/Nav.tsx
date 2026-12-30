import { links } from '../lib/content'
import './Nav.css'
import { Wordmark } from './Wordmark'

const items = [
  ['#how', 'How it works'],
  ['#features', 'Features'],
  ['#benchmarks', 'Benchmarks'],
]

export function Nav() {
  return (
    <header className="nav">
      <a className="nav-skip" href="#race">Skip to content</a>
      <a className="nav-home" href="#top"><Wordmark /></a>
      <nav aria-label="Main">
        {items.map(([href, text]) => <a key={href} className="nav-more" href={href}>{text}</a>)}
        <a href={links.repo}>GitHub</a>
        <a className="btn nav-install" href="#install">Install</a>
      </nav>
    </header>
  )
}
