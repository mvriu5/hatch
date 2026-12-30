const repo = 'https://github.com/mvriu5/hatch'
const version = 'v0.4.0-preview.1'

export const links = {
  repo,
  readme: `${repo}#readme`,
  release: `${repo}/releases/tag/${version}`,
  installer: `${repo}/releases/download/${version}/HatchSetup.exe`,
  issues: `${repo}/issues`,
  doc: (path: string) => `${repo}/blob/main/docs/${path}`,
  file: (path: string) => `${repo}/blob/main/${path}`,
}

export interface Benchmark {
  label: string
  pairs: number
  hatch: number
  desktop: number
}

/** Medians in ms, from docs/desktop-round5.md (December 27, 2026). */
export const benchmarks: Benchmark[] = [
  { label: 'Create and start', pairs: 30, hatch: 16.6, desktop: 202.0 },
  { label: 'Start to first HTTP response', pairs: 15, hatch: 38.1, desktop: 200.5 },
  { label: 'Start existing container', pairs: 30, hatch: 11.7, desktop: 137.4 },
  { label: 'Create container', pairs: 30, hatch: 5.0, desktop: 65.5 },
  { label: 'Kill acknowledgement', pairs: 30, hatch: 28.8, desktop: 49.1 },
  { label: 'Remove', pairs: 30, hatch: 1.5, desktop: 38.0 },
  { label: 'Inspect', pairs: 30, hatch: 1.7, desktop: 3.2 },
  { label: 'Repeat build without cache', pairs: 10, hatch: 428.6, desktop: 1082.8 },
  { label: 'First build including migration', pairs: 5, hatch: 1352.5, desktop: 1084.7 },
]

/** Idle service memory in MiB, from docs/images/benchmarks.svg (December 22, 2026). */
export const memory = {
  linux: { hatch: 3.94, desktop: 229.6 },
  windows: { hatch: 7.32, desktop: 895.9 },
}
