function reveal(id: string, behavior: ScrollBehavior) {
  const target = document.getElementById(id)
  if (!target) return false
  target.scrollIntoView({ behavior })
  // Keyboard and screen reader users continue from the section, as with a native anchor.
  target.tabIndex = -1
  target.focus({ preventScroll: true })
  return true
}

/** Scrolls to `#section` links without putting the hash in the address bar. Returns a cleanup function. */
export function handleSectionLinks() {
  const onHash = () => {
    if (!location.hash) return
    reveal(location.hash.slice(1), 'instant')
    history.replaceState(history.state, '', location.pathname + location.search)
  }
  onHash()

  const onClick = (event: MouseEvent) => {
    if (event.defaultPrevented || event.button || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return
    const href = (event.target as Element).closest?.('a')?.getAttribute('href')
    if (!href?.startsWith('#')) return
    const calm = matchMedia('(prefers-reduced-motion: reduce)').matches
    if (reveal(href.slice(1), calm ? 'instant' : 'smooth')) event.preventDefault()
  }
  document.addEventListener('click', onClick)
  addEventListener('hashchange', onHash)
  return () => {
    document.removeEventListener('click', onClick)
    removeEventListener('hashchange', onHash)
  }
}
