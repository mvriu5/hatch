import { readFileSync, writeFileSync } from "node:fs"
import assert from "node:assert/strict"

const data = new URL("../docs/benchmarks.json", import.meta.url)
const image = new URL("../docs/images/benchmarks.svg", import.meta.url)
const update = process.argv.includes("--update")
const report = JSON.parse(readFileSync(update ? 0 : data, "utf8").trim())
const { date, samples } = report
const names = {Core:"Hatch Core",Native:"Hatch native",Daemon:"Hatch + Docker",Desktop:"Docker Desktop",Ubuntu:"Docker in WSL 2"}
const independent = report.engine === "core"
if (independent) delete names.Native
const n = samples.length / Object.keys(names).length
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
if (report.cpuPercent) {
  const {rounds,average,background}=report.cpuPercent
  if (background) assert(background.length===samples.length && background.every(x=>Number.isFinite(x)&&x>=0&&x<=20))
  assert(rounds.length===n && [...rounds,average].every(x=>Number.isFinite(x)&&x>=0&&x<=100))
}
const max = Math.max(...series.flatMap(row=>row.slice(1)))
const height=report.launcherMs ? 1142 : 1010
const svg = [`<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="${height}" viewBox="0 0 1200 ${height}" role="img" aria-labelledby="title">
<title id="title">Median start and running ID query times in milliseconds. ${series.map(([k,a,b])=>k+" "+a.toFixed(2)+" / "+b.toFixed(2)).join(", ")}</title>
<rect width="1200" height="${height}" fill="#090e10"/>
<g font-family="Consolas,monospace" fill="#a6b9b6" font-size="19">
<path d="M60 36h14L60 63H46ZM82 36h14L82 63H68Z" fill="#79ffb4"/>
<text x="112" y="57" letter-spacing="2" fill="#79ffb4">WINDOWS CLI</text>
<text x="1150" y="57" text-anchor="end">${date}  /  MEDIAN OF ${n}  /  ${report.cpuPercent ? `${report.cpuPercent.background ? "GATED" : report.cpuPercent.average >= 90 ? "HIGH LOAD" : "UNGATED"} / CPU ${report.cpuPercent.background ? (report.cpuPercent.background.reduce((a,b)=>a+b,0)/samples.length).toFixed(1)+"% BEFORE / " : ""}${report.cpuPercent.average.toFixed(1)}% ACTIVE` : "LOWER IS BETTER"}</text>
<path stroke="#34403f" d="M48 88H1152M48 372H1152"/>
<text x="48" y="132">BACKEND</text><text x="304" y="132">CLI + START (ms)</text><text x="748" y="132">LIST RUNNING IDs (ms)</text>`]
series.forEach(([name,...values],i)=>{
  const y = 165 + i*(independent ? 56 : 43)
  const color = ["#79ffb4","#40ca8c","#55b9ae","#aebfce","#8399af"][i]
  svg.push(`<text x="48" y="${y+8}" fill="#f4f8f6" font-size="23">${name}</text>`)
  values.forEach((v,j)=>{
    const x=304+j*444
    svg.push(`<rect x="${x}" y="${y-10}" width="288" height="20" fill="#1b2829"/>
<rect x="${x}" y="${y-10}" width="${(288*v/max).toFixed(2)}" height="20" fill="${color}"/>
<text x="${x+402}" y="${y+8}" font-size="22" fill="${color}" text-anchor="end">${v.toFixed(2)}</text>`)
  })
})
svg.push('<text x="48" y="414">Warm engines   /   Pre-created containers   /   Same image digest   /   Shared scale</text>')
// The two platforms expose different metrics. Never add RSS and working sets.
const memory = report.memoryKiB
assert(memory.length === 5)
const keys = ["UbuntuContainerd","UbuntuDocker","DesktopContainerd","DesktopDocker","HatchWorker","HatchWindows","DesktopWindows"]
for (const row of memory) for(const key of keys) assert(Number.isSafeInteger(row[key]) && row[key] > 0)
const mib = (...fields)=>memory.map(r=>fields.reduce((sum,k)=>sum+r[k],0)/1024).sort((a,b)=>a-b)[2]
const ram = [
  ["Hatch Core",mib("HatchWorker"),mib("HatchWindows")],
  ["Hatch native",mib("UbuntuContainerd","HatchWorker"),mib("HatchWindows")],
  ["Hatch + Docker",mib("UbuntuContainerd","UbuntuDocker","HatchWorker"),mib("HatchWindows")],
  ["Docker Desktop",mib("DesktopContainerd","DesktopDocker"),mib("DesktopWindows")],
  ["Docker in WSL 2",mib("UbuntuContainerd","UbuntuDocker"),null],
]
if (independent) ram.splice(1,1)
svg.push(`<path stroke="#34403f" d="M48 444H1152M48 748H1152"/>
<text x="48" y="489" fill="#79ffb4" letter-spacing="2">SERVICE RAM</text>
<text x="304" y="489">LINUX RSS (MiB)</text>
<text x="748" y="489">WINDOWS WORKING SET (MiB)</text>`)
ram.forEach(([name,...values],i)=>{
  const y=525+i*(independent ? 59 : 45)
  const color=["#79ffb4","#40ca8c","#55b9ae","#aebfce","#8399af"][i]
  svg.push(`<text x="48" y="${y+8}" fill="#f4f8f6" font-size="23">${name}</text>`)
  values.forEach((v,j)=>{
    const x=304+j*444
    const peak=Math.max(...ram.map(row=>row[j+1]??0))
    if(v!==null)svg.push(`<rect x="${x}" y="${y-10}" width="288" height="20" fill="#1b2829"/>
<rect x="${x}" y="${y-10}" width="${(288*v/peak).toFixed(2)}" height="20" fill="${color}"/>`)
    svg.push(`<text x="${x+402}" y="${y+8}" font-size="22" fill="${color}" text-anchor="end">${v===null?"N/A":v.toFixed(1)}</text>`)
  })
})
svg.push(`<text x="48" y="771" font-size="18">Median of 5   /   Separate scales   /   Excludes VM and workload memory</text>\n<text x="48" y="802" font-size="18" fill="#79ffb4">${independent ? "CORE   /   Hatch worker only     •     Docker rows include Docker runtime services" : `CORE   /   Worker only     •     NATIVE   /   Worker + containerd ${mib("UbuntuContainerd").toFixed(1)} MiB`}</text>`)
svg.push('<path stroke="#34403f" d="M48 822H1152"/><text x="48" y="869" fill="#79ffb4" letter-spacing="2">KILL (ms)</text>')
Object.entries(names).forEach(([id,label],i)=>{
  const rows=samples.filter(r=>r.Backend===id)
  const x=304+(i%2)*444, y=870+Math.floor(i/2)*44
  svg.push(`<text x="${x}" y="${y}" fill="#f4f8f6" font-size="21">${label}</text><text x="${x+402}" y="${y}" fill="#a6b9b6" text-anchor="end" font-size="21">${median(rows,"Kill_ms").toFixed(2)}</text>`)
})
if(report.launcherMs){
  const med=key=>{
    const samples=report.launcherMs[key]
    assert(samples.length===9 && samples.every(v=>Number.isFinite(v) && v>0))
    return [...samples].sort((a,b)=>a-b)[4].toFixed(2)
  }
  svg.push(`<path stroke="#34403f" d="M48 1001H1152"/>
<text x="48" y="1044" fill="#79ffb4" letter-spacing="2">${independent?"CORE":"NATIVE"} SDK</text>
<text x="304" y="1044" fill="#f4f8f6">Start by ID</text><text x="706" y="1044" text-anchor="end" fill="#79ffb4" font-size="23">${med('id')} ms</text>
<text x="748" y="1044" fill="#f4f8f6">Start by name</text><text x="1150" y="1044" text-anchor="end" fill="#79ffb4" font-size="23">${med('name')} ms</text>
<text x="48" y="1096">Median of 9   /   Windows named pipe   /   Running client   /   No CLI launch</text>`)
}
svg.push("</g></svg>")
console.table(ram)
const output = svg.join("\n")+"\n"
if(update) writeFileSync(data,JSON.stringify(report,null,2)+"\n")
if(process.argv.includes("--check")) assert.equal(readFileSync(image,"utf8"),output)
else writeFileSync(image,output)
console.table(series)
