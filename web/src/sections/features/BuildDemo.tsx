import { useInView } from 'motion/react'
import { useRef, useState } from 'react'

/** Both recipes come from docs/native-build.md, shortened to the steps that run. */
const recipes = {
  Dockerfile: [
    'FROM busybox:1.37 AS prepare',
    'WORKDIR /build',
    'COPY hello.txt /build/input',
    'RUN tr a-z A-Z <input >message',
    '',
    'FROM busybox:1.37 AS release',
    'COPY --from=prepare /build/message /message',
    'CMD ["cat", "/message"]',
  ],
  Hatchfile: [
    '[image]',
    'from = "busybox:1.37"',
    'workdir = "/app"',
    '',
    '[[step]]',
    'copy = ["hello.txt"]',
    '[[step]]',
    'run = "tr a-z A-Z <hello.txt >message"',
  ],
}
type Recipe = keyof typeof recipes

export function BuildDemo() {
  const ref = useRef<HTMLElement>(null)
  const inView = useInView(ref, { amount: 0.3 })
  const [recipe, setRecipe] = useState<Recipe>('Dockerfile')

  return (
    <figure ref={ref} className="feat-build" data-running={inView}>
      <div className="feat-pick" role="group" aria-label="Recipe format">
        {(Object.keys(recipes) as Recipe[]).map((name) => (
          <button key={name} type="button" aria-pressed={name === recipe} onClick={() => setRecipe(name)}>
            {name}
          </button>
        ))}
      </div>
      <pre key={recipe} tabIndex={0} aria-label={`Example ${recipe}`}>
        <code>
          {recipes[recipe].map((line, i) => (
            <span key={i} style={{ animationDelay: `${i * 0.45}s` }}>{line || ' '}</span>
          ))}
        </code>
      </pre>
      <p className="feat-prompt"><code>hatch build -t demo:v1 .</code></p>
    </figure>
  )
}
