import { useEffect } from 'react'
import { Nav } from './components/Nav'
import { handleSectionLinks } from './lib/sectionLinks'
import { Benchmarks } from './sections/Benchmarks'
import { Features } from './sections/Features'
import { Finale } from './sections/Finale'
import { Hero } from './sections/Hero'
import { Install } from './sections/Install'
import { Memory } from './sections/Memory'
import { Path } from './sections/Path'
import { Race } from './sections/Race'

export function App() {
  useEffect(handleSectionLinks, [])

  return (
    <>
      <Nav />
      <main>
        <Hero />
        <Race />
        <Path />
        <Features />
        <Benchmarks />
        <Memory />
        <Install />
      </main>
      <Finale />
    </>
  )
}
