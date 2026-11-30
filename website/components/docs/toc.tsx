'use client'

import { useEffect, useState } from 'react'
import { TocRail } from '@/components/article/toc-rail'
import { IconChat, IconCopy, IconEdit } from '@/components/icons/iconly'
import { mdPath } from '@/lib/docs/constants'
import type { TocEntry } from '@/lib/docs/mdx'
import { cn } from '@/lib/utils'
import { Arrow, Chevron } from './chevron'
import { useDocs } from './docs-provider'

/**
 * "On this page": the same contents rail as the blog (components/article/toc-rail.tsx), so the site has one
 * thread. A dotted track follows the outline; a bright stroke draws from the top to the heading you're reading
 * (the last one that has passed the header) and a diamond rides its tip, gliding on a spring as you scroll.
 * Page actions sit under it.
 */
export function Toc({ toc, url, title, editUrl }: { toc: TocEntry[]; url: string; title: string; editUrl: string }) {
  const [scrolled, setScrolled] = useState(false)
  useEffect(() => {
    const onScroll = () => setScrolled(window.scrollY > 480)
    onScroll()
    window.addEventListener('scroll', onScroll, { passive: true })
    return () => window.removeEventListener('scroll', onScroll)
  }, [])

  return (
    <div className="docs-scroll flex h-full flex-col overflow-y-auto pt-10 pr-5 pb-10">
      {toc.length ? (
        <TocRail
          className="docs-toc-static"
          groups={[{ items: toc.map((t) => ({ id: t.id, text: t.text, depth: t.depth })) }]}
        />
      ) : null}
      <PageLinks url={url} title={title} editUrl={editUrl} scrolled={scrolled} withRule={toc.length > 0} />
    </div>
  )
}

const linkClass =
  'group flex items-center gap-2.5 py-[5px] text-left text-[13px] text-muted-foreground tracking-[-0.003em] outline-none transition-colors hover:text-foreground focus-visible:text-foreground'

function PageLinks({
  url,
  title,
  editUrl,
  scrolled,
  withRule,
}: {
  url: string
  title: string
  editUrl: string
  scrolled: boolean
  withRule: boolean
}) {
  const { openAsk } = useDocs()
  const [copied, setCopied] = useState(false)
  return (
    <div className={cn('flex flex-col', withRule && 'mt-6 border-t border-foreground/[0.08] pt-5')}>
      <button type="button" className={linkClass} onClick={() => openAsk(undefined, true)}>
        <IconChat className="size-3.5 opacity-80" />
        Ask AI about this page
      </button>
      <button
        type="button"
        className={linkClass}
        onClick={async () => {
          try {
            const res = await fetch(mdPath(url))
            if (!res.ok) return
            await navigator.clipboard.writeText(await res.text())
            setCopied(true)
            setTimeout(() => setCopied(false), 1600)
          } catch {
            // Clipboard can be denied (insecure context, permissions); the menu's "View as Markdown" still works
          }
        }}
      >
        <IconCopy className="size-3.5 opacity-80" />
        {copied ? 'Copied as Markdown' : 'Copy page as Markdown'}
      </button>
      <a
        href={editUrl}
        target="_blank"
        rel="noopener noreferrer"
        className={linkClass}
        aria-label={`Edit "${title}" on GitHub`}
      >
        <IconEdit className="size-3.5 opacity-80" />
        Edit this page on GitHub
      </a>
      <button
        type="button"
        tabIndex={scrolled ? 0 : -1}
        aria-hidden={!scrolled}
        onClick={() => window.scrollTo({ top: 0, behavior: 'smooth' })}
        className={cn(
          linkClass,
          'transition-[opacity,translate,color] duration-300',
          scrolled ? 'opacity-100' : 'pointer-events-none translate-y-1 opacity-0',
        )}
      >
        <Arrow direction="up" className="opacity-80" />
        Back to top
      </button>
    </div>
  )
}

/**
 * "On this page" for narrow screens, where the right rail doesn't fit: a collapsed row under the page lead that opens
 * to the same list. Picking an entry closes it.
 */
export function MobileToc({ toc }: { toc: TocEntry[] }) {
  return (
    <details className="group/mtoc rounded-xl border border-foreground/[0.08] bg-foreground/[0.02]">
      <summary className="flex cursor-pointer list-none items-center gap-2.5 px-3.5 py-2.5 text-[14px] text-foreground outline-none focus-visible:outline-2 focus-visible:outline-foreground [&::-webkit-details-marker]:hidden">
        <svg viewBox="0 0 16 16" fill="none" aria-hidden className="size-3.5 text-muted-foreground">
          <path d="M2.5 4h11M2.5 8h7M2.5 12h9" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
        <span className="flex-1 font-medium">On this page</span>
        <span className="text-[12.5px] text-muted-foreground">{toc.length} sections</span>
        <Chevron
          direction="down"
          className="size-3.5 text-muted-foreground transition-transform duration-200 group-open/mtoc:-rotate-90"
        />
      </summary>
      <ul className="m-0! list-none! border-foreground/[0.07] border-t px-2 py-2 pl-2!">
        {toc.map((t) => (
          <li key={t.id} className="m-0! p-0!">
            <a
              href={`#${t.id}`}
              data-plain
              onClick={(e) => e.currentTarget.closest('details')?.removeAttribute('open')}
              className={cn(
                'block rounded-md py-1.5 pr-2 text-[14px] text-muted-foreground no-underline! active:bg-foreground/[0.05]',
                t.depth === 3 ? 'pl-6' : 'pl-2',
              )}
            >
              {t.text}
            </a>
          </li>
        ))}
      </ul>
    </details>
  )
}
