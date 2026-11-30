'use client'

import { type ReactNode, useEffect, useRef, useState } from 'react'
import { cn } from '@/lib/utils'
import { Chevron } from '../chevron'

type Highlight = { id: string; text: string }

/** Folded releases show this much before the fade. */
const FOLD = 520

const releaseId = (label: string) =>
  label
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')

/**
 * One release on the changelog timeline (`<Update label="0.27.0" description="November 2026">`). The version and
 * date stick beside the notes; a dot on the timeline marks where the release starts. The release's own headings
 * come first as "What's new" links, and long notes fold behind a fade until the reader asks for them. The newest
 * release, and any release the URL points into, opens unfolded.
 */
export function Release({
  label,
  description,
  highlights,
  children,
}: {
  label?: string
  description?: string
  highlights?: string
  children?: ReactNode
}) {
  const id = label ? releaseId(label) : undefined
  const ref = useRef<HTMLElement>(null)
  const body = useRef<HTMLDivElement>(null)
  const [latest, setLatest] = useState(false)
  const [state, setState] = useState<'measuring' | 'short' | 'folded' | 'open'>('measuring')
  const items: Highlight[] = (() => {
    try {
      return highlights ? JSON.parse(highlights) : []
    } catch {
      return []
    }
  })()

  useEffect(() => {
    const el = ref.current
    const content = body.current
    if (!el || !content) return
    const first = document.querySelector('.docs-release') === el
    setLatest(first)
    // The URL fragment points at this release or a heading inside it
    const targeted = () => {
      let hash = ''
      try {
        hash = decodeURIComponent(window.location.hash.slice(1))
      } catch {
        return false // a malformed fragment (`#%`) matches nothing
      }
      return Boolean(hash) && (hash === id || Boolean(el.querySelector(`[id="${CSS.escape(hash)}"]`)))
    }
    if (content.scrollHeight <= FOLD + 160) setState('short')
    else setState(first || targeted() ? 'open' : 'folded')
    // Following a link to a heading in a folded release later on unfolds it
    const onHash = () => {
      if (targeted()) setState((s) => (s === 'folded' ? 'open' : s))
    }
    window.addEventListener('hashchange', onHash)
    return () => window.removeEventListener('hashchange', onHash)
  }, [id])

  const open = (anchor?: string) => {
    setState((s) => (s === 'folded' ? 'open' : s))
    if (anchor) requestAnimationFrame(() => document.getElementById(anchor)?.scrollIntoView({ behavior: 'smooth' }))
  }

  return (
    <section
      ref={ref}
      id={id}
      className="docs-release relative scroll-mt-24 pb-14 md:grid md:grid-cols-[132px_minmax(0,1fr)]"
    >
      <header className="mb-5 md:mb-0">
        <div className="flex items-baseline gap-2.5 md:sticky md:top-24 md:flex-col md:items-start md:gap-1">
          <a
            href={id ? `#${id}` : undefined}
            data-plain
            className="font-mono font-semibold text-[15px] text-foreground tracking-[-0.01em] no-underline! hover:underline"
          >
            v{label}
          </a>
          {description ? <span className="text-[13px] text-muted-foreground">{description}</span> : null}
          {latest ? (
            <span className="mt-1 inline-flex items-center gap-1.5 rounded-full border border-foreground/[0.1] px-2 py-0.5 font-medium text-[11px] text-foreground">
              <span className="size-1.5 rounded-full bg-(--ok)" aria-hidden />
              Latest
            </span>
          ) : null}
        </div>
      </header>

      <div className="docs-release-rail relative min-w-0 md:pl-9">
        {/* Timeline: the rule runs down every release; the dot sits level with the version */}
        <span aria-hidden className="absolute top-0 bottom-0 left-0 hidden w-px bg-foreground/[0.08] md:block" />
        <span
          aria-hidden
          className={cn(
            'absolute top-[7px] left-[-4px] hidden size-[9px] rounded-full border-2 border-background md:block',
            latest ? 'bg-foreground' : 'bg-foreground/30',
          )}
        />

        {items.length > 1 ? (
          <div className="mb-6 rounded-xl border border-foreground/[0.07] bg-foreground/[0.02] px-4 py-3">
            <p className="mb-2! font-medium text-[12px] text-muted-foreground tracking-normal">What's new</p>
            <ul className="m-0! flex list-none! flex-wrap gap-1.5 p-0!">
              {items.map((h) => (
                <li key={h.id} className="m-0! p-0!">
                  <a
                    href={`#${h.id}`}
                    data-plain
                    onClick={() => open(h.id)}
                    className="inline-flex items-center rounded-md bg-foreground/[0.05] px-2 py-1 text-[13px] text-foreground leading-tight no-underline! transition-colors hover:bg-foreground/[0.09]"
                  >
                    {h.text}
                  </a>
                </li>
              ))}
            </ul>
          </div>
        ) : null}

        <div
          ref={body}
          data-state={state}
          className="docs-release-body docs-nested relative [&>h2:first-child]:mt-0"
          style={state === 'folded' ? { maxHeight: FOLD, overflow: 'hidden' } : undefined}
        >
          {children}
        </div>
        {state === 'folded' ? (
          <div className="relative -mt-24 flex h-24 items-end justify-center bg-gradient-to-b from-transparent to-background">
            <button
              type="button"
              onClick={() => open()}
              className="pressable inline-flex h-8 items-center gap-1.5 rounded-full border border-foreground/[0.1] bg-background px-3.5 font-medium text-[13px] text-foreground shadow-[0_1px_2px_0_rgb(0_0_0/0.06)] transition-colors hover:bg-foreground/[0.04]"
            >
              Show all of v{label}
              <Chevron direction="down" className="size-3" />
            </button>
          </div>
        ) : null}
      </div>
    </section>
  )
}
