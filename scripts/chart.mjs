import { readFileSync, writeFileSync } from "node:fs"
import assert from "node:assert/strict"

const data = new URL("../docs/benchmarks.json", import.meta.url)
const image = new URL("../docs/images/benchmarks.svg", import.meta.url)
const update = process.argv.includes("--update")
const report = JSON.parse(readFileSync(update ? 0 : data, "utf8").trim())
const { date, samples } = report
const names = {Native:"Hatch native",Daemon:"Hatch + Docker",Desktop:"Docker Desktop",Ubuntu:"Docker in WSL 2"}
const n = samples.length / 4
assert(/^\d{4}-\d{2}-\d{2}$/.test(date) && Number.isInteger(n) && n >= 3)
function median(rows,key) {
  const a = rows.map(r=>r[key]).sort((a,b)=>a-b)
  assert(a.every(v=>Number.isFinite(v) && v>0 && v<100000))
  return (a[Math.floor(n/2)] + a[Math.floor((n-1)/2)])/2
}
const series = Object.entries(names).map(([id,label])=>{
  const rows = samples.filter(s=>s.Backend===id)
  assert(rows.length === n && rows.every((r,i)=>r.Round===i+1))
  return [label, median(rows,"Start_ms"), median(rows,"RunningIDs_ms")]
})
const max = Math.max(...series.flatMap(row=>row.slice(1)))
const svg = [`<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="440" viewBox="0 0 1200 440" role="img" aria-labelledby="title">
<title id="title">Median start and running ID query times in milliseconds. ${series.map(([k,a,b])=>k+" "+a.toFixed(2)+" / "+b.toFixed(2)).join(", ")}</title>
<rect width="1200" height="440" fill="#090e10"/>
<g font-family="Consolas,monospace" fill="#a6b9b6" font-size="19">
<path d="M60 36h14L60 63H46ZM82 36h14L82 63H68Z" fill="#79ffb4"/>
<text x="112" y="57" letter-spacing="2" fill="#79ffb4">WINDOWS CLI</text>
<text x="1150" y="57" text-anchor="end">${date}  /  MEDIAN OF ${n}  /  LOWER IS BETTER</text>
<path stroke="#34403f" d="M48 88H1152M48 372H1152"/>
<text x="48" y="132">BACKEND</text><text x="304" y="132">START CONTAINER (ms)</text><text x="748" y="132">LIST RUNNING IDs (ms)</text>`]
series.forEach(([name,...values],i)=>{
  const y = 174 + i*52
  const color = ["#79ffb4","#40ca8c","#aebfce","#8399af"][i]
  svg.push(`<text x="48" y="${y+8}" fill="#f4f8f6" font-size="23">${name}</text>`)
  values.forEach((v,j)=>{
    const x=304+j*444
    svg.push(`<rect x="${x}" y="${y-10}" width="288" height="20" fill="#1b2829"/>
<rect x="${x}" y="${y-10}" width="${(288*v/max).toFixed(2)}" height="20" fill="${color}"/>
<text x="${x+402}" y="${y+8}" font-size="22" fill="${color}" text-anchor="end">${v.toFixed(2)}</text>`)
  })
})
svg.push('<text x="48" y="414">Warm engines   /   Pre-created containers   /   Same image digest   /   Shared scale</text></g></svg>')
const output = svg.join("\n")+"\n"
if(update) writeFileSync(data,JSON.stringify(report,null,2)+"\n")
if(process.argv.includes("--check")) assert.equal(readFileSync(image,"utf8"),output)
else writeFileSync(image,output)
console.table(series)
