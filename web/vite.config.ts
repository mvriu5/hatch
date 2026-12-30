import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

// Relative base, so the build works at a domain root and under /hatch/ on GitHub Pages.
export default defineConfig({ base: './', plugins: [react()] })
