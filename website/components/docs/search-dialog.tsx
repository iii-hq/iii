'use client'

import { Dialog } from '@base-ui/react/dialog'
import { useRouter } from 'next/navigation'
import { useEffect, useMemo, useRef, useState } from 'react'
import { IconChat, IconDocument } from '@/components/icons/iconly'
import { cn } from '@/lib/utils'
import { SearchGlyph } from './chevron'
import { useDocs } from './docs-provider'
import { Kbd } from './kbd'

function SectionMark() {
  return (
    <span
      aria-hidden
      className="flex size-4 shrink-0 items-center justify-center font-mono text-[13px] text-muted-foreground"
    >
      #
    </span>
  )
}

type SearchRecord = {
  id: string
  url: string
  title: string
  section: string | null
  text: string
  crumbs: string
  type?: string
}
type Hit = SearchRecord & { score: number }
type Group = { url: string; title: string; crumbs: string; hits: Hit[] }

// biome-ignore lint/suspicious/noExplicitAny: Orama's generic types are heavy; the db stays inside this module
type Db = any
const dbs = new Map<string, Promise<{ db: Db; search: typeof import('@orama/orama').search }>>()

/** One Orama index per version, built in the browser from /docs/_search/<version>.json the first time it is needed. */
function loadIndex(version: string) {
  let pending = dbs.get(version)
  if (!pending) {
    pending = (async () => {
      const [{ create, insertMultiple, search }, records] = await Promise.all([
        import('@orama/orama'),
        fetch(`/docs/_search/${version}.json`).then((r) => r.json() as Promise<SearchRecord[]>),
      ])
      const db = create({
        schema: { title: 'string', section: 'string', text: 'string', crumbs: 'string', url: 'string' } as const,
      })
      await insertMultiple(
        db,
        records.map((r) => ({ ...r, section: r.section ?? '', type: undefined })),
      )
      return { db, search }
    })()
    dbs.set(version, pending)
    pending.catch(() => dbs.delete(version))
  }
  return pending
}

/** Guides answer most searches; API reference and the changelog still show, lower down. */
function weight(doc: SearchRecord) {
  const tab = doc.crumbs.split(' › ')[0]
  const byTab = tab === 'Docs' ? 1.25 : tab === 'Tutorials' ? 1 : tab === 'Changelog' ? 0.5 : 0.75
  return byTab * (doc.section ? 1 : 1.2)
}

const QUICK = [
  { title: 'Quickstart', path: 'quickstart', hint: 'Build a two-language system in minutes' },
  { title: 'Install', path: 'install', hint: 'The engine, the CLI and agent skills' },
  { title: 'Functions', path: 'using-iii/functions', hint: 'Register and call functions' },
  { title: 'Observers', path: 'using-iii/observers', hint: 'Run a function when another runs' },
  { title: 'Workers', path: 'using-iii/workers', hint: 'Add and operate project workers' },
]

function Highlight({ text, term }: { text: string; term: string }) {
  const words = term
    .trim()
    .split(/\s+/)
    .filter((w) => w.length > 1)
    .map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
  if (!words.length) return <>{text}</>
  const parts = text.split(new RegExp(`(${words.join('|')})`, 'ig'))
  return (
    <>
      {parts.map((p, i) =>
        i % 2 ? (
          // biome-ignore lint/suspicious/noArrayIndexKey: static split
          <mark key={i} className="rounded-sm bg-transparent font-semibold text-foreground">
            {p}
          </mark>
        ) : (
          p
        ),
      )}
    </>
  )
}

export function SearchDialog() {
  const { searchOpen, setSearchOpen, versionId, openAsk } = useDocs()
  const router = useRouter()
  const [term, setTerm] = useState('')
  const [groups, setGroups] = useState<Group[]>([])
  const [loading, setLoading] = useState(false)
  const [active, setActive] = useState(0)
  const listRef = useRef<HTMLDivElement>(null)
  const base = versionId === 'latest' ? '/docs' : `/docs/${versionId}`

  // Warm the index as soon as the palette opens
  useEffect(() => {
    if (searchOpen) loadIndex(versionId).catch(() => {})
  }, [searchOpen, versionId])

  useEffect(() => {
    const q = term.trim()
    // A new query is a new row list: start again at its first row
    setActive(0)
    if (!q) {
      setGroups([])
      return
    }
    let cancelled = false
    setLoading(true)
    loadIndex(versionId)
      .then(async ({ db, search }) => {
        const params = {
          term: q,
          properties: ['title', 'section', 'text'],
          boost: { title: 3, section: 2 },
          tolerance: q.length > 4 ? 1 : 0,
          limit: 60,
        }
        // Every word first; if that finds nothing, any word
        let res = await search(db, { ...params, threshold: 0 })
        if (!res.hits.length) res = await search(db, params)
        if (cancelled) return
        const hits = (res.hits as { score: number; document: SearchRecord }[])
          .map((h) => ({ ...h, score: h.score * weight(h.document) }))
          .sort((a, b) => b.score - a.score)
        const byPage = new Map<string, Group>()
        for (const h of hits) {
          const doc = h.document
          const pageUrl = doc.url.split('#')[0]
          const g = byPage.get(pageUrl) ?? { url: pageUrl, title: doc.title, crumbs: doc.crumbs, hits: [] }
          if (g.hits.length < 4) g.hits.push({ ...doc, section: doc.section || null, score: h.score })
          byPage.set(pageUrl, g)
        }
        setGroups([...byPage.values()].slice(0, 8))
        setActive(0)
      })
      .catch(() => {
        // A search the reader has moved on from must not clear the newer one's results
        if (!cancelled) setGroups([])
      })
      .finally(() => !cancelled && setLoading(false))
    return () => {
      cancelled = true
    }
  }, [term, versionId])

  type Row = {
    key: string
    kind: 'page' | 'section' | 'ask' | 'quick'
    url?: string
    hit?: Hit
    group?: Group
    quick?: (typeof QUICK)[number]
  }
  const rows = useMemo<Row[]>(() => {
    if (!term.trim())
      return QUICK.map((q) => ({ key: q.path, kind: 'quick' as const, url: `${base}/${q.path}`, quick: q }))
    const out: Row[] = []
    for (const g of groups) {
      for (const hit of g.hits)
        out.push({ key: hit.id, kind: hit.section ? 'section' : 'page', url: hit.url, hit, group: g })
    }
    out.push({ key: 'ask', kind: 'ask' })
    return out
  }, [groups, term, base])

  const go = (row: Row | undefined) => {
    if (!row) return
    if (row.kind === 'ask') {
      openAsk(term.trim())
      return
    }
    setSearchOpen(false)
    if (row.url) router.push(row.url)
  }

  useEffect(() => {
    listRef.current?.querySelector(`[data-index="${active}"]`)?.scrollIntoView({ block: 'nearest' })
  }, [active])

  let index = -1
  return (
    <Dialog.Root
      open={searchOpen}
      onOpenChange={(o) => {
        setSearchOpen(o)
        if (!o) setTerm('')
      }}
    >
      <Dialog.Portal>
        <Dialog.Backdrop className="fixed inset-0 z-50 bg-black/30 backdrop-blur-[2px] transition-opacity duration-150 data-[ending-style]:opacity-0 data-[starting-style]:opacity-0" />
        <Dialog.Popup className="fixed top-[12vh] left-1/2 z-50 flex max-h-[72vh] w-[min(640px,calc(100vw-24px))] -translate-x-1/2 flex-col overflow-hidden rounded-2xl border bg-popover text-popover-foreground shadow-2xl outline-none transition-[opacity,scale] duration-150 data-[ending-style]:scale-[0.98] data-[ending-style]:opacity-0 data-[starting-style]:scale-[0.98] data-[starting-style]:opacity-0">
          <Dialog.Title className="sr-only">Search the docs</Dialog.Title>
          <div className="flex items-center gap-3 border-b px-4">
            <SearchGlyph className="size-4 text-muted-foreground" />
            <input
              // biome-ignore lint/a11y/noAutofocus: the palette exists to type into
              autoFocus
              value={term}
              onChange={(e) => setTerm(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'ArrowDown') {
                  e.preventDefault()
                  setActive((a) => Math.min(a + 1, rows.length - 1))
                } else if (e.key === 'ArrowUp') {
                  e.preventDefault()
                  setActive((a) => Math.max(a - 1, 0))
                } else if (e.key === 'Enter') {
                  e.preventDefault()
                  go(rows[active])
                }
              }}
              placeholder="Search the docs, or ask a question…"
              aria-label="Search the docs"
              role="combobox"
              aria-expanded
              aria-controls="docs-search-results"
              aria-activedescendant={rows[active] ? `docs-search-${active}` : undefined}
              className="h-14 flex-1 bg-transparent text-[15px] text-foreground outline-none placeholder:text-muted-foreground"
            />
            <span className="rounded-[5px] border border-foreground/[0.1] px-1.5 py-0.5 font-mono text-[10.5px] text-muted-foreground">
              {versionId === 'latest' ? 'latest' : versionId === 'next' ? 'next' : versionId.replace(/-/g, '.')}
            </span>
          </div>

          <div ref={listRef} id="docs-search-results" role="listbox" className="docs-scroll flex-1 overflow-y-auto p-2">
            {!term.trim() ? <p className="px-2.5 pt-1.5 pb-2 text-[12px] text-muted-foreground">Start here</p> : null}
            {term.trim() && !loading && groups.length === 0 ? (
              <p className="px-3 py-6 text-center text-[13px] text-muted-foreground">
                No pages match “{term.trim()}”. Ask AI below, it reads every page.
              </p>
            ) : null}
            {!term.trim()
              ? rows.map((row) => {
                  index++
                  const i = index
                  return (
                    <RowButton
                      key={row.key}
                      i={i}
                      active={active === i}
                      onHover={() => setActive(i)}
                      onClick={() => go(row)}
                    >
                      <IconDocument className="size-4 shrink-0 text-muted-foreground" />
                      <span className="flex min-w-0 flex-col">
                        <span className="font-medium text-[13.5px] text-foreground">{row.quick?.title}</span>
                        <span className="truncate text-[12px] text-muted-foreground">{row.quick?.hint}</span>
                      </span>
                    </RowButton>
                  )
                })
              : groups.map((g) => (
                  <div key={g.url} className="mb-1">
                    <p className="truncate px-2.5 pt-2 pb-1 text-[11.5px] text-muted-foreground">
                      {g.crumbs || g.title}
                    </p>
                    {g.hits.map((hit) => {
                      index++
                      const i = index
                      const row = rows[i]
                      return (
                        <RowButton
                          key={hit.id}
                          i={i}
                          active={active === i}
                          onHover={() => setActive(i)}
                          onClick={() => go(row)}
                        >
                          {hit.section ? (
                            <SectionMark />
                          ) : (
                            <IconDocument className="size-4 shrink-0 text-muted-foreground" />
                          )}
                          <span className="flex min-w-0 flex-col">
                            <span className="truncate font-medium text-[13.5px] text-foreground">
                              {hit.section ? (
                                <>
                                  <span className="text-muted-foreground">{hit.title} › </span>
                                  <Highlight text={hit.section} term={term} />
                                </>
                              ) : (
                                <Highlight text={hit.title} term={term} />
                              )}
                            </span>
                            {hit.text ? (
                              <span className="line-clamp-1 text-[12px] text-muted-foreground">
                                <Highlight text={hit.text} term={term} />
                              </span>
                            ) : null}
                          </span>
                        </RowButton>
                      )
                    })}
                  </div>
                ))}
            {term.trim()
              ? (() => {
                  index++
                  const i = index
                  return (
                    <RowButton
                      i={i}
                      active={active === i}
                      onHover={() => setActive(i)}
                      onClick={() => go(rows[i])}
                      className="mt-1 border-t pt-2"
                    >
                      <span className="flex size-6 shrink-0 items-center justify-center rounded-md bg-foreground text-background">
                        <IconChat className="size-3.5" />
                      </span>
                      <span className="flex min-w-0 flex-col">
                        <span className="truncate font-medium text-[13.5px] text-foreground">
                          Ask AI: “{term.trim()}”
                        </span>
                        <span className="text-[12px] text-muted-foreground">
                          An answer from the docs, with links to the sources
                        </span>
                      </span>
                    </RowButton>
                  )
                })()
              : null}
          </div>

          {/* Keyboard hints only where there's a keyboard (sm and up); on a phone the footer is just Ask AI */}
          <div className="flex items-center gap-4 whitespace-nowrap border-t border-foreground/[0.08] px-3 py-2.5 text-[12px] text-muted-foreground">
            <span className="hidden items-center gap-1.5 sm:flex">
              <Kbd>↵</Kbd> to open
            </span>
            <span className="hidden items-center gap-1.5 sm:flex">
              <Kbd>↑</Kbd>
              <Kbd>↓</Kbd> to move
            </span>
            <span className="hidden items-center gap-1.5 sm:flex">
              <Kbd>Esc</Kbd> to close
            </span>
            <button
              type="button"
              onClick={() => openAsk(term.trim() || undefined)}
              className="flex items-center gap-1.5 rounded-md px-1 py-0.5 hover:text-foreground sm:ml-auto"
            >
              <IconChat className="size-3.5" /> Ask AI
            </button>
          </div>
        </Dialog.Popup>
      </Dialog.Portal>
    </Dialog.Root>
  )
}

function RowButton({
  i,
  active,
  onHover,
  onClick,
  className,
  children,
}: {
  i: number
  active: boolean
  onHover: () => void
  onClick: () => void
  className?: string
  children: React.ReactNode
}) {
  return (
    <div className={className}>
      <button
        type="button"
        id={`docs-search-${i}`}
        data-index={i}
        role="option"
        aria-selected={active}
        onMouseMove={onHover}
        onClick={onClick}
        className={cn(
          'flex w-full items-center gap-3 rounded-lg px-2.5 py-2 text-left outline-none',
          active && 'bg-accent',
        )}
      >
        {children}
      </button>
    </div>
  )
}
