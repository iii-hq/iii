'use client'

import { useTheme } from 'next-themes'
import { useEffect, useId, useRef, useState } from 'react'

/**
 * ```mermaid fences, drawn in the browser (mermaid is ~1 MB, so it loads only on pages that have a diagram) and
 * redrawn when the theme changes. Until it renders, and if it fails, the source shows as code.
 */
export function Mermaid({ chart }: { chart: string }) {
  const ref = useRef<HTMLDivElement>(null)
  const id = useId().replace(/[^a-zA-Z0-9]/g, '')
  const { resolvedTheme } = useTheme()
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading')

  useEffect(() => {
    let cancelled = false
    ;(async () => {
      try {
        const { default: mermaid } = await import('mermaid')
        const dark = resolvedTheme === 'dark'
        mermaid.initialize({
          startOnLoad: false,
          securityLevel: 'strict',
          theme: 'base',
          fontFamily: 'var(--font-sans), Inter, sans-serif',
          themeVariables: {
            darkMode: dark,
            background: 'transparent',
            primaryColor: dark ? '#1c1c1c' : '#ffffff',
            primaryTextColor: dark ? '#f2f2f2' : '#1a1a1a',
            primaryBorderColor: dark ? '#4a4a4a' : '#c8c8c8',
            lineColor: dark ? '#8a8a8a' : '#6b6b6b',
            secondaryColor: dark ? '#242424' : '#f4f4f4',
            tertiaryColor: dark ? '#161616' : '#fafafa',
            noteBkgColor: dark ? '#242424' : '#f6f6f6',
            noteTextColor: dark ? '#f2f2f2' : '#1a1a1a',
            fontSize: '14px',
          },
        })
        const { svg } = await mermaid.render(`m${id}${dark ? 'd' : 'l'}`, chart)
        if (cancelled || !ref.current) return
        ref.current.innerHTML = svg
        setState('ready')
      } catch {
        if (!cancelled) setState('error')
      }
    })()
    return () => {
      cancelled = true
    }
  }, [chart, id, resolvedTheme])

  return (
    <figure className="my-6 overflow-x-auto rounded-xl border bg-card p-5">
      <div ref={ref} className="docs-mermaid" hidden={state !== 'ready'} />
      {state !== 'ready' ? (
        <pre
          className="m-0 overflow-x-auto font-mono text-[12.5px] text-muted-foreground leading-relaxed"
          aria-busy={state === 'loading'}
        >
          {chart}
        </pre>
      ) : null}
    </figure>
  )
}
