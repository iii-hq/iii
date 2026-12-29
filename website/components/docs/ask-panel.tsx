'use client'

import { Dialog } from '@base-ui/react/dialog'
import { ArrowUp, X } from 'lucide-react'
import { Marked } from 'marked'
import Link from 'next/link'
import { usePathname } from 'next/navigation'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { IconChatGpt, IconClaude } from '@/components/icons/assistants'
import {
  IconArrowRightCircle,
  IconChat,
  IconCode,
  IconCopy,
  IconDelete,
  IconDocument,
  IconGlobe,
  IconPackage,
  IconTimeCircle,
} from '@/components/icons/iconly'
import { Logo } from '@/components/site/logo'
import { DOCS_AI_URL, localDocsUrl, mdPath, SITE_ORIGIN } from '@/lib/docs/constants'
import { cn } from '@/lib/utils'
import {
  CARET_HTML,
  CARET_MARK,
  MIN_THINKING_MS,
  ResizeHandle,
  Thinking,
  useSmoothText,
  useStoredAskWidth,
} from './ask-motion'
import { WandGlyph } from './chevron'
import { LANGUAGES, useDocs } from './docs-provider'

type Source = { url: string; title: string; section: string | null }
type Message = {
  id: number
  role: 'user' | 'assistant'
  content: string
  sources?: Source[]
  status?: 'streaming' | 'done' | 'error' | 'offline'
  /** the question this message answers, for the offline hand-off to another assistant */
  question?: string
  /** the server's signature of this answer: sent back with it as history, so the server knows it wrote it */
  sig?: string
  /** answered, or refused as off topic / not in the docs (refusals show as a quiet note) */
  verdict?: 'answer' | 'off_topic' | 'not_covered'
  /** when the question was sent: the answer is held back until MIN_THINKING_MS after it */
  startedAt?: number
  /** The reader pressed stop: the answer keeps what was on screen */
  stopped?: boolean
}

/**
 * Links an answer may carry: the docs themselves, iii.dev and the iii GitHub org. Anything else (a link the model
 * was talked into writing) renders as plain text.
 */
const SAFE_LINK = /^(\/(?!\/)|#|https:\/\/iii\.dev(\/|$)|https:\/\/github\.com\/iii-hq(\/|$))/

/**
 * A link the answer may keep: a site path, a fragment, iii.dev or the iii GitHub org. Checked on the resolved URL too,
 * so `/\\example.org` (which browsers read as `//example.org`) or a control character can't point somewhere else.
 */
function safeHref(href: string) {
  if (!SAFE_LINK.test(href)) return false
  for (const c of href) if (c === '\\' || c.charCodeAt(0) < 0x20 || c.charCodeAt(0) === 0x7f) return false
  try {
    const url = new URL(href, 'https://iii.dev')
    if (url.origin === 'https://iii.dev') return true
    return url.origin === 'https://github.com' && /^\/iii-hq(\/|$)/.test(url.pathname)
  } catch {
    return false
  }
}

const escapeHtml = (s: string) =>
  s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;')

/** Model output is untrusted: raw HTML is shown as text, links are limited to http(s) and site paths. */
const md = new Marked({
  gfm: true,
  breaks: false,
  renderer: {
    html({ text }) {
      return escapeHtml(text)
    },
    link({ href, tokens }) {
      const text = this.parser.parseInline(tokens)
      if (!safeHref(href)) return text
      const external = href.startsWith('https://github.com/')
      return `<a href="${escapeHtml(localDocsUrl(href))}"${external ? ' target="_blank" rel="noopener noreferrer"' : ''}>${text}</a>`
    },
    image({ text }) {
      return escapeHtml(text)
    },
  },
})

function renderAnswer(content: string, sources: Source[] = []) {
  const html = md.parse(content, { async: false }) as string
  // [1] → a numbered link to that source: in text only, never inside a tag's attributes, code, or another link
  let skip = 0
  return html
    .split(/(<[^>]*>)/)
    .map((part, i) => {
      if (i % 2) {
        if (/^<(pre|code|a)[\s>]/.test(part)) skip += 1
        else if (/^<\/(pre|code|a)>/.test(part)) skip = Math.max(0, skip - 1)
        return part
      }
      if (skip) return part
      return part.replace(/\[(\d{1,2})\]/g, (m, n) => {
        const s = sources[Number(n) - 1]
        return s
          ? `<a href="${escapeHtml(s.url)}" class="docs-cite" title="${escapeHtml(s.section ? `${s.title} › ${s.section}` : s.title)}">${n}</a>`
          : m
      })
    })
    .join('')
}

/** Longest answer sent back as history; the worker rejects longer turns. */
const MAX_HISTORY_CHARS = 20_000

/**
 * A partial answer (being written, or stopped): an inline code span that is still open is closed, so a half-written
 * `http::on-` shows as code, not as a stray backtick. With `caret`, the caret marker goes at the end, inside that span.
 */
function closeOpenCode(text: string, caret: boolean) {
  const prose = text.replace(/^```[\s\S]*?(^```|(?![\s\S]))/gm, '')
  const ticks = prose.match(/`/g)?.length ?? 0
  const mark = caret ? CARET_MARK : ''
  return ticks % 2 ? `${text}${mark}\`` : `${text}${mark}`
}

type Suggestion = { label: string; question: string; icon: React.ComponentType<{ className?: string }> }

/** Short chips; each sends the full question behind it. */
const SUGGESTED: Suggestion[] = [
  { label: 'Expose an HTTP route', question: 'How do I expose a function as an HTTP endpoint?', icon: IconGlobe },
  { label: 'call vs observe', question: 'What is the difference between call and observe?', icon: IconCode },
  { label: 'Run on a schedule', question: 'How do I run a function on a cron schedule?', icon: IconTimeCircle },
  { label: 'Add a worker', question: 'How do I add a worker from the registry?', icon: IconPackage },
]

export function AskPanel() {
  const { askOpen, setAskOpen, ask, versionId, language } = useDocs()
  useStoredAskWidth()
  const pathname = usePathname()
  const [messages, setMessages] = useState<Message[]>([])
  const [input, setInput] = useState('')
  const [scoped, setScoped] = useState(false)
  const [busy, setBusy] = useState(false)
  // The latest answer is still writing itself out on screen (it can trail the network by a second or two)
  const [revealing, setRevealing] = useState(false)
  const generating = busy || revealing
  const abort = useRef<AbortController | null>(null)
  const scroller = useRef<HTMLDivElement>(null)
  const inputRef = useRef<HTMLTextAreaElement>(null)
  const nextId = useRef(1)
  const pageTitle = useRef<string>('')

  useEffect(() => {
    pageTitle.current = document.title.replace(/\s*[|·].*$/, '')
  }, [pathname])

  // Requests from the search palette and the page actions
  // biome-ignore lint/correctness/useExhaustiveDependencies: run once per request
  useEffect(() => {
    if (!ask) return
    if (ask.pageScoped) setScoped(true)
    if (ask.question) send(ask.question, ask.pageScoped ?? scoped)
    else setTimeout(() => inputRef.current?.focus(), 50)
  }, [ask?.nonce])

  useEffect(() => {
    const el = scroller.current
    if (el) el.scrollTop = el.scrollHeight
  }, [messages])

  const update = (id: number, patch: Partial<Message> | ((m: Message) => Partial<Message>)) =>
    setMessages((all) =>
      all.map((m) => (m.id === id ? { ...m, ...(typeof patch === 'function' ? patch(m) : patch) } : m)),
    )

  async function send(question: string, pageScoped = scoped) {
    const q = question.trim()
    if (!q || generating) return
    setInput('')
    const history = messages
      .filter((m) => m.status !== 'error' && m.status !== 'offline')
      .slice(-8)
      // Refusals carry no context worth sending; an answer goes back with the signature the server gave it
      .filter((m) => m.role === 'user' || (m.verdict ?? 'answer') === 'answer')
      // An answer too long for the worker's history check is left out rather than failing the follow-up
      .filter((m) => m.role === 'user' || m.content.length <= MAX_HISTORY_CHARS)
      .map((m) => ({ role: m.role, content: m.content, ...(m.sig ? { sig: m.sig } : {}) }))
    const userMsg: Message = { id: nextId.current++, role: 'user', content: q }
    const reply: Message = {
      id: nextId.current++,
      role: 'assistant',
      content: '',
      status: 'streaming',
      startedAt: Date.now(),
    }
    setMessages((all) => [...all, userMsg, reply])

    if (!DOCS_AI_URL) {
      update(reply.id, { status: 'offline', question: q })
      return
    }

    setBusy(true)
    const controller = new AbortController()
    abort.current = controller
    try {
      const res = await fetch(DOCS_AI_URL, {
        method: 'POST',
        // text/plain keeps this a simple request (no CORS preflight); the worker parses JSON regardless
        headers: { 'Content-Type': 'text/plain' },
        body: JSON.stringify({
          question: q,
          version: versionId,
          page: pageScoped ? pathname : undefined,
          language,
          history,
        }),
        signal: controller.signal,
      })
      if (!res.ok)
        throw new Error((await res.json().catch(() => null))?.error ?? `The assistant returned ${res.status}`)
      if (res.headers.get('content-type')?.includes('text/event-stream') && res.body) {
        const reader = res.body.getReader()
        const decoder = new TextDecoder()
        let buffer = ''
        for (;;) {
          const { done, value } = await reader.read()
          if (done) break
          buffer += decoder.decode(value, { stream: true })
          const events = buffer.split('\n\n')
          buffer = events.pop() ?? ''
          for (const event of events) {
            const data = event
              .split('\n')
              .filter((l) => l.startsWith('data:'))
              .map((l) => l.slice(5).trimStart())
              .join('\n')
            if (!data) continue
            const msg = JSON.parse(data)
            if (msg.type === 'sources') update(reply.id, { sources: msg.sources })
            // Once stopped, the answer keeps what was on screen: no more text, and no signature (it signs the full text)
            else if (msg.type === 'delta') update(reply.id, (m) => (m.stopped ? {} : { content: m.content + msg.text }))
            else if (msg.type === 'done')
              update(reply.id, (m) => (m.stopped ? { verdict: msg.verdict } : { sig: msg.sig, verdict: msg.verdict }))
            else if (msg.type === 'error') throw new Error(msg.message)
          }
        }
      } else {
        const body = await res.json()
        update(reply.id, { content: body.answer ?? '', sources: body.sources, sig: body.sig, verdict: body.verdict })
      }
      update(reply.id, { status: 'done' })
    } catch (err) {
      if ((err as Error).name === 'AbortError') update(reply.id, { status: 'done' })
      else update(reply.id, (m) => ({ status: 'error', content: m.content || (err as Error).message }))
    } finally {
      setBusy(false)
      abort.current = null
    }
  }

  // What each answer has on screen, so a stopped answer keeps exactly that (also after the panel closes and reopens)
  const shown = useRef(new Map<number, string>())
  const onShown = useCallback((id: number, text: string) => shown.current.set(id, text), [])

  function stop() {
    abort.current?.abort()
    setRevealing(false)
    setMessages((all) =>
      all.map((m, i) =>
        i === all.length - 1 && m.role === 'assistant' && !m.stopped
          ? { ...m, stopped: true, sig: undefined, content: shown.current.get(m.id) ?? '' }
          : m,
      ),
    )
  }

  const languageLabel = LANGUAGES.find((l) => l.key === language)?.label ?? 'TypeScript'
  const suggestions: Suggestion[] = scoped
    ? [
        { label: 'Summarize this page', question: 'Summarize this page', icon: IconDocument },
        { label: `Show it in ${languageLabel}`, question: `Show me this in ${languageLabel}`, icon: IconCode },
        { label: 'What to read next', question: 'What should I read next?', icon: IconArrowRightCircle },
      ]
    : SUGGESTED

  return (
    <Dialog.Root
      open={askOpen}
      modal={false}
      // A docked panel the reader works beside: clicks on the page, focus leaving it and Escape all leave it open.
      // It closes from its own × (or the header's Ask AI button and ⌘I, which toggle it).
      disablePointerDismissal
      onOpenChange={(open, details) => {
        if (!open && details.reason !== 'close-press') return
        setAskOpen(open)
      }}
    >
      <Dialog.Portal>
        <Dialog.Popup
          initialFocus={inputRef}
          className="fixed inset-0 z-50 flex flex-col bg-background outline-none transition-transform duration-300 ease-(--motion-ease-out) data-[ending-style]:translate-x-full data-[starting-style]:translate-x-full lg:inset-auto lg:top-14 lg:right-0 lg:bottom-0 lg:z-30 lg:w-(--docs-ask-width) lg:border-foreground/[0.08] lg:border-l"
        >
          <ResizeHandle />
          <div className="flex h-14 shrink-0 items-center gap-2 px-4">
            <WandGlyph className="size-4 text-foreground" />
            <Dialog.Title className="font-medium text-[15px] tracking-[-0.011em]">Ask AI</Dialog.Title>
            <span className="rounded-[5px] border border-foreground/[0.1] px-1.5 py-px font-mono text-[10.5px] text-muted-foreground">
              {versionId === 'latest' ? 'stable' : versionId === 'next' ? 'upcoming' : versionId.replace(/-/g, '.')}
            </span>
            <div className="ml-auto flex items-center gap-0.5">
              {messages.length ? (
                <button
                  type="button"
                  aria-label="Clear the conversation"
                  title="Clear the conversation"
                  onClick={() => {
                    abort.current?.abort()
                    setRevealing(false)
                    setMessages([])
                  }}
                  className="flex size-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-foreground/[0.05] hover:text-foreground"
                >
                  <IconDelete className="size-4" />
                </button>
              ) : null}
              <Dialog.Close
                className="flex size-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-foreground/[0.05] hover:text-foreground"
                aria-label="Close Ask AI"
              >
                <X className="size-4" aria-hidden />
              </Dialog.Close>
            </div>
          </div>

          <div ref={scroller} className="docs-scroll flex-1 overflow-y-auto px-4 py-5">
            {messages.length === 0 ? (
              <div className="flex h-full flex-col items-center justify-center px-2 pb-10 text-center">
                <Logo className="h-6 text-foreground" />
                <p className="mt-5 font-semibold text-[18px] text-foreground tracking-[-0.018em]">Ask the iii docs</p>
                <p className="mt-1.5 max-w-[30ch] text-[14px] text-muted-foreground leading-relaxed">
                  {scoped
                    ? 'Ask about this page. Answers link to the sections they use.'
                    : 'Ask anything. Answers come from the docs and link to the pages they use.'}
                </p>
                <div className="mt-6 flex flex-wrap justify-center gap-2">
                  {suggestions.map((s) => (
                    <button
                      key={s.label}
                      type="button"
                      onClick={() => send(s.question)}
                      className="pressable flex h-9 items-center gap-2 rounded-full border border-foreground/[0.1] px-3.5 text-[13px] text-foreground transition-colors hover:border-foreground/[0.2] hover:bg-foreground/[0.04]"
                    >
                      <s.icon className="size-3.5 text-muted-foreground" />
                      {s.label}
                    </button>
                  ))}
                </div>
              </div>
            ) : (
              <div className="flex flex-col gap-6">
                {messages.map((m) =>
                  m.role === 'user' ? (
                    <UserBubble key={m.id} text={m.content} />
                  ) : (
                    <Answer
                      key={m.id}
                      m={m}
                      pathname={pathname}
                      pageTitle={pageTitle.current}
                      onWriting={setRevealing}
                      onShown={onShown}
                    />
                  ),
                )}
              </div>
            )}
          </div>

          <form
            className="shrink-0 px-3 pt-1 pb-3"
            onSubmit={(e) => {
              e.preventDefault()
              send(input)
            }}
          >
            <div className={cn('docs-ask-input relative rounded-xl', generating && 'docs-ask-glow')}>
              <div className="relative rounded-xl border bg-faint focus-within:border-line-strong">
                <span aria-hidden className="docs-ask-aura" />
                <textarea
                  ref={inputRef}
                  value={input}
                  onChange={(e) => setInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                      e.preventDefault()
                      send(input)
                    }
                  }}
                  rows={2}
                  maxLength={2000}
                  readOnly={generating}
                  placeholder={
                    generating
                      ? 'Answering from the documentation…'
                      : scoped
                        ? 'Ask about this page…'
                        : 'Ask a question about iii…'
                  }
                  aria-label="Your question"
                  className="relative block w-full resize-none bg-transparent px-3.5 pt-3 text-[14px] text-foreground outline-none placeholder:text-muted-foreground"
                />
                <div className="relative flex items-center gap-2 px-2 pb-2">
                  <button
                    type="button"
                    onClick={() => setScoped((s) => !s)}
                    aria-pressed={scoped}
                    className={cn(
                      'flex h-7 max-w-[70%] items-center gap-1.5 rounded-lg border px-2 text-[12px] transition-colors',
                      scoped
                        ? 'border-line-strong bg-background text-foreground'
                        : 'border-transparent text-muted-foreground hover:text-foreground',
                    )}
                  >
                    <IconDocument className="size-3.5 shrink-0" />
                    <span className="truncate">
                      {scoped ? `This page: ${pageTitle.current || 'current page'}` : 'All docs'}
                    </span>
                  </button>
                  {generating ? (
                    <button
                      type="button"
                      onClick={stop}
                      aria-label="Stop the answer"
                      className="pressable ml-auto flex size-8 items-center justify-center rounded-full bg-foreground text-background"
                    >
                      <span aria-hidden className="size-2.5 rounded-[2px] bg-current" />
                    </button>
                  ) : (
                    <button
                      type="submit"
                      disabled={!input.trim()}
                      aria-label="Send"
                      className="pressable ml-auto flex size-8 items-center justify-center rounded-lg bg-foreground text-background disabled:opacity-30"
                    >
                      <ArrowUp className="size-4" aria-hidden />
                    </button>
                  )}
                </div>
              </div>
            </div>
            <p className="mt-2 px-1 text-center text-[11.5px] text-muted-foreground">
              Generated from the docs. Verify details.
            </p>
          </form>
        </Dialog.Popup>
      </Dialog.Portal>
    </Dialog.Root>
  )
}

function UserBubble({ text }: { text: string }) {
  return (
    <div className="ml-10 self-end rounded-2xl rounded-br-md bg-secondary px-3.5 py-2.5 text-[14px] text-foreground leading-relaxed">
      {text}
    </div>
  )
}

function Answer({
  m,
  pathname,
  pageTitle,
  onWriting,
  onShown,
}: {
  m: Message
  pathname: string
  pageTitle: string
  onWriting?: (writing: boolean) => void
  onShown?: (id: number, text: string) => void
}) {
  const [copied, setCopied] = useState(false)
  const holdUntil = (m.startedAt ?? 0) + MIN_THINKING_MS
  // An answer that had already finished when this mounted (the panel was closed and reopened) shows in full at once
  const [settledAtMount] = useState(() => m.status !== 'streaming')
  const { text, caughtUp } = useSmoothText(m.content, holdUntil, m.stopped || settledAtMount)

  useEffect(() => {
    onShown?.(m.id, text)
  }, [onShown, m.id, text])
  const writing = !m.stopped && (m.status === 'streaming' || !caughtUp)
  // Generating, with nothing on screen yet: the search/read/write status, held at least MIN_THINKING_MS
  const thinking = writing && text.length === 0 && m.status !== 'error'
  const refusal = m.verdict && m.verdict !== 'answer'
  const caret = writing && !refusal
  const html = useMemo(
    () =>
      renderAnswer(caret || m.stopped ? closeOpenCode(text, caret) : text, m.sources).replaceAll(
        CARET_MARK,
        CARET_HTML,
      ),
    [text, m.sources, caret, m.stopped],
  )

  useEffect(() => {
    if (!onWriting) return
    onWriting(writing)
    return () => onWriting(false)
  }, [writing, onWriting])

  if (m.status === 'offline') {
    const prompt = encodeURIComponent(
      `I'm reading the iii docs page "${pageTitle}" (${SITE_ORIGIN}${mdPath(pathname)}). Use that page, https://iii.dev/docs/llms.txt and, for a specific worker, https://iii.dev/registry/llms.txt to answer: ${m.question ?? ''}`,
    )
    return (
      <div className="docs-stage-in rounded-xl border bg-faint p-4 text-[13.5px] leading-relaxed">
        <p className="font-medium text-foreground">Ask iii isn't connected in this build.</p>
        <p className="mt-1 text-muted-foreground">
          Open your question in an assistant instead. It gets this page and the docs index as context.
        </p>
        <OfflineLinks prompt={prompt} />
      </div>
    )
  }

  if (thinking) return <Thinking sources={m.sources?.length} />

  return (
    <div className="flex flex-col gap-3">
      {m.sources?.length && !refusal ? (
        <div className="flex flex-wrap gap-1.5">
          {m.sources.map((s, i) => {
            // A registry page (https://iii.dev/registry/...) is another app on the same origin: a client-side
            // navigation would look for it in the docs, so it gets a plain link
            const SourceLink = s.url.startsWith('/') ? Link : 'a'
            return (
              <SourceLink
                key={`${s.url}#${i}`}
                href={s.url}
                style={{ animationDelay: `${i * 50}ms` }}
                className="docs-stage-in flex max-w-full items-center gap-1.5 rounded-lg border px-2 py-1 text-[12px] text-muted-foreground transition-colors hover:border-line-strong hover:text-foreground"
              >
                <span className="font-mono text-[10.5px] text-foreground">{i + 1}</span>
                <span className="truncate">{s.section ? `${s.title} › ${s.section}` : s.title}</span>
              </SourceLink>
            )
          })}
        </div>
      ) : null}
      <div
        className={cn(
          'docs-prose docs-answer [&_.docs-cite]:mx-0.5 [&_.docs-cite]:inline-flex [&_.docs-cite]:size-4 [&_.docs-cite]:items-center [&_.docs-cite]:justify-center [&_.docs-cite]:rounded [&_.docs-cite]:bg-secondary [&_.docs-cite]:align-super [&_.docs-cite]:font-mono [&_.docs-cite]:text-[10px] [&_.docs-cite]:no-underline',
          m.status === 'error' && 'text-(--fail)',
          refusal && 'docs-stage-in rounded-xl bg-foreground/[0.04] px-3.5 py-2.5 text-muted-foreground',
          writing && !refusal && 'docs-answer-writing',
        )}
      >
        {text ? (
          // biome-ignore lint/security/noDangerouslySetInnerHtml: rendered with raw HTML escaped (see `md`)
          <div dangerouslySetInnerHTML={{ __html: html }} />
        ) : null}
        {m.stopped && !text ? <p className="text-muted-foreground">Stopped.</p> : null}
      </div>
      {!writing && m.status === 'done' && text && !refusal ? (
        <button
          type="button"
          onClick={async () => {
            await navigator.clipboard.writeText(m.stopped ? text : m.content)
            setCopied(true)
            setTimeout(() => setCopied(false), 1400)
          }}
          className="docs-stage-in flex w-fit items-center gap-1.5 rounded-md px-1.5 py-1 text-[12px] text-muted-foreground hover:bg-foreground/[0.05] hover:text-foreground"
        >
          {copied ? <TickGlyph /> : <IconCopy className="size-3.5" />}
          {copied ? 'Copied' : 'Copy answer'}
        </button>
      ) : null}
    </div>
  )
}

function TickGlyph() {
  return (
    <svg viewBox="0 0 16 16" aria-hidden className="size-3.5" fill="none">
      <path d="M3.5 8.5l3 3 6-7" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
}

function OfflineLinks({ prompt }: { prompt: string }) {
  return (
    <div className="mt-3 flex gap-2">
      <a
        href={`https://claude.ai/new?q=${prompt}`}
        target="_blank"
        rel="noopener noreferrer"
        className="flex h-8 items-center gap-1.5 rounded-lg border bg-background px-2.5 text-[12.5px] font-medium text-foreground hover:border-line-strong"
      >
        <IconClaude className="size-3.5" /> Open in Claude
      </a>
      <a
        href={`https://chatgpt.com/?q=${prompt}`}
        target="_blank"
        rel="noopener noreferrer"
        className="flex h-8 items-center gap-1.5 rounded-lg border bg-background px-2.5 text-[12.5px] font-medium text-foreground hover:border-line-strong"
      >
        <IconChatGpt className="size-3.5" /> Open in ChatGPT
      </a>
    </div>
  )
}
