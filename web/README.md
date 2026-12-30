# Hatch website

The landing page for Hatch, built with React, TypeScript, Vite and [Motion](https://motion.dev).

~~~powershell
cd web
npm install
npm run dev
~~~

`npm run build` type-checks and writes the static site to `dist/`. `npm run preview` serves that build locally.

## Where things live

- `src/sections` has one component and stylesheet per section, `src/App.tsx` sets their order.
- `src/styles/base.css` holds the colours, type and the 28 degree lean, all taken from `docs/images/hatch.svg`.
- `src/lib/content.ts` holds the links and benchmark numbers.

Timings come from [desktop-round5.md](../docs/desktop-round5.md), memory figures from [benchmarks.svg](../docs/images/benchmarks.svg). Update `content.ts` when a new benchmark round replaces them, and its `version` when a new installer is released.

## Hosting

The build uses a relative base path. `dist/` therefore works at a domain root and in a subfolder such as `/hatch/` on GitHub Pages.
