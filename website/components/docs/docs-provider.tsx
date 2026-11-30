'use client'

import { usePathname } from 'next/navigation'
import { createContext, type ReactNode, useCallback, useContext, useEffect, useMemo, useState } from 'react'

/**
 * Client state shared by every docs page, held in the docs layout so it survives navigation: the language the reader
 * last picked in a code tab (Ask AI writes its examples in it; tab groups themselves never follow it), and the search
 * and Ask iii panels, which also keep their state between pages.
 */

export const LANGUAGES = [
  { key: 'typescript', label: 'TypeScript', short: 'TS' },
  { key: 'python', label: 'Python', short: 'Py' },
  { key: 'rust', label: 'Rust', short: 'Rust' },
  { key: 'go', label: 'Go', short: 'Go' },
] as const

export type LanguageKey = (typeof LANGUAGES)[number]['key']

const ALIASES: Record<string, string> = {
  'node / typescript': 'typescript',
  'node/typescript': 'typescript',
  node: 'typescript',
  typescript: 'typescript',
  ts: 'typescript',
  javascript: 'typescript',
  'node.js': 'typescript',
  python: 'python',
  py: 'python',
  rust: 'rust',
  go: 'go',
  golang: 'go',
}

/** The key a tab title is recorded under: languages share one key whatever the label ("Node / TypeScript" = "TS"). */
export const tabKey = (title: string) => {
  const t = title.trim().toLowerCase()
  return ALIASES[t] ?? t
}

const STORAGE_KEY = 'iii-docs-tabs'

type AskRequest = { question?: string; pageScoped?: boolean; nonce: number }

type DocsState = {
  /** most recent first */
  preferred: string[]
  choose: (title: string) => void
  language: LanguageKey
  versionId: string
  searchOpen: boolean
  setSearchOpen: (open: boolean) => void
  askOpen: boolean
  setAskOpen: (open: boolean) => void
  ask: AskRequest | null
  openAsk: (question?: string, pageScoped?: boolean) => void
}

const Ctx = createContext<DocsState | null>(null)

export function versionIdFromPath(pathname: string) {
  const seg = pathname.split('/')[2] ?? ''
  if (seg === 'next') return 'next'
  if (/^\d+-\d+-\d+$/.test(seg)) return seg
  return 'latest'
}

export function DocsProvider({ children }: { children: ReactNode }) {
  const pathname = usePathname()
  const [preferred, setPreferred] = useState<string[]>([])
  const [searchOpen, setSearchOpen] = useState(false)
  const [askOpen, setAskOpen] = useState(false)
  const [ask, setAsk] = useState<AskRequest | null>(null)

  useEffect(() => {
    try {
      const saved = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? '[]')
      if (Array.isArray(saved)) setPreferred(saved.filter((s) => typeof s === 'string'))
    } catch {}
  }, [])

  const choose = useCallback((title: string) => {
    const key = tabKey(title)
    // Only languages are a preference; an ordinary tab ("CLI", "With LLM") must not push one out
    if (!LANGUAGES.some((l) => l.key === key)) return
    setPreferred((prev) => {
      const next = [key, ...prev.filter((k) => k !== key)].slice(0, 8)
      try {
        localStorage.setItem(STORAGE_KEY, JSON.stringify(next))
      } catch {}
      return next
    })
  }, [])

  const openAsk = useCallback((question?: string, pageScoped?: boolean) => {
    setSearchOpen(false)
    setAsk({ question, pageScoped, nonce: Date.now() })
    setAskOpen(true)
  }, [])

  // ⌘K / Ctrl+K search, ⌘I / Ctrl+I ask, "/" search when not typing
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const typing = (e.target as HTMLElement | null)?.closest('input, textarea, [contenteditable="true"]')
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        setSearchOpen((o) => !o)
      } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'i') {
        e.preventDefault()
        setAskOpen((o) => !o)
      } else if (e.key === '/' && !typing) {
        e.preventDefault()
        setSearchOpen(true)
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  // The docked panel takes a column on wide screens; the page reads this to make room instead of being covered
  useEffect(() => {
    document.documentElement.toggleAttribute('data-ask-open', askOpen)
    return () => document.documentElement.removeAttribute('data-ask-open')
  }, [askOpen])

  const language = (preferred.find((k) => LANGUAGES.some((l) => l.key === k)) ?? 'typescript') as LanguageKey

  const value = useMemo<DocsState>(
    () => ({
      preferred,
      choose,
      language,
      versionId: versionIdFromPath(pathname),
      searchOpen,
      setSearchOpen,
      askOpen,
      setAskOpen,
      ask,
      openAsk,
    }),
    [preferred, choose, language, pathname, searchOpen, askOpen, ask, openAsk],
  )

  return <Ctx.Provider value={value}>{children}</Ctx.Provider>
}

export function useDocs() {
  const ctx = useContext(Ctx)
  if (!ctx) throw new Error('useDocs must be used inside <DocsProvider>')
  return ctx
}
