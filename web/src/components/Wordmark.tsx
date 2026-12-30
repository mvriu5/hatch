/** The lettering from docs/images/hatch.svg. */
export function Wordmark({ className }: { className?: string }) {
  const h = 'M0 0H25V37H66V0H91V100H66V61H25V100H0Z'
  return (
    <svg className={className} viewBox="-19 -1 516 102" role="img" aria-label="Hatch" fill="currentColor" fillRule="evenodd">
      <g transform="skewX(-10)">
        <path d={h} />
        <path d="M99 100L129 0H175L205 100H178L173 80H131L126 100ZM137 58H167L157 22H147Z" />
        <path d="M194 0H288V23H254V100H228V23H194Z" />
        <path d="M316 0H388V24H326L320 30V70L326 76H388V100H316L295 79V21Z" />
        <path d={h} transform="translate(402)" />
      </g>
    </svg>
  )
}
