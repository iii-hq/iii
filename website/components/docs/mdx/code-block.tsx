'use client'

import { AnimatePresence, motion } from 'motion/react'
import { type ComponentProps, useRef, useState } from 'react'
import { IconCopy, IconTerminal } from '@/components/icons/iconly'
import { detectInstallCommandType, trackInstallCommandCopy } from '@/lib/analytics'
import { cn } from '@/lib/utils'

function trackDocsInstallCopy(text: string) {
  const commandType = detectInstallCommandType(text)
  if (!commandType) return
  trackInstallCommandCopy({
    commandType,
    location: `docs:${window.location.pathname}`,
    method: 'button',
  })
}

const LANG_LABEL: Record<string, string> = {
  typescript: 'TypeScript',
  ts: 'TypeScript',
  tsx: 'TSX',
  javascript: 'JavaScript',
  js: 'JavaScript',
  python: 'Python',
  rust: 'Rust',
  go: 'Go',
  bash: 'Terminal',
  shell: 'Terminal',
  sh: 'Terminal',
  zsh: 'Terminal',
  console: 'Terminal',
  json: 'JSON',
  jsonc: 'JSON',
  yaml: 'YAML',
  toml: 'TOML',
  http: 'HTTP',
  nginx: 'nginx',
  text: 'Text',
}

export function langLabel(lang?: string) {
  if (!lang) return 'Text'
  return LANG_LABEL[lang] ?? lang
}

function Tick() {
  return (
    <svg viewBox="0 0 16 16" aria-hidden className="size-3.5" fill="none">
      <path d="M3.5 8.5l3 3 6-7" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
}

export function CopyButton({ getText, className }: { getText: () => string; className?: string }) {
  const [copied, setCopied] = useState(false)
  return (
    <button
      type="button"
      aria-label={copied ? 'Copied' : 'Copy code'}
      onClick={async () => {
        try {
          const text = getText()
          await navigator.clipboard.writeText(text)
          trackDocsInstallCopy(text)
          setCopied(true)
          setTimeout(() => setCopied(false), 1400)
        } catch {
          // Clipboard can be denied (insecure context); selecting the text still works
        }
      }}
      className={cn(
        'pressable flex size-7 items-center justify-center rounded-md text-muted-foreground outline-none transition-[color,background-color,opacity] hover:bg-foreground/[0.06] hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground',
        copied && 'text-foreground',
        className,
      )}
    >
      {copied ? <Tick /> : <IconCopy className="size-3.5" />}
    </button>
  )
}

/** A file glyph for titled blocks: the shape says "this is a file" (or a prompt) without a per-language logo. */
function FileGlyph({ terminal }: { terminal: boolean }) {
  return terminal ? (
    <svg viewBox="0 0 16 16" fill="none" aria-hidden className="size-3.5 shrink-0">
      <path
        d="M4 5.5l2.5 2.5L4 10.5M8.5 11h3.5"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  ) : (
    <svg viewBox="0 0 16 16" fill="none" aria-hidden className="size-3.5 shrink-0">
      <path
        d="M9 2.5H5a1.5 1.5 0 0 0-1.5 1.5v8A1.5 1.5 0 0 0 5 13.5h6a1.5 1.5 0 0 0 1.5-1.5V6M9 2.5L12.5 6M9 2.5V6h3.5"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
    </svg>
  )
}

type PreProps = ComponentProps<'pre'> & {
  'data-title'?: string
  'data-lang'?: string
  'data-prompt'?: string
  bare?: boolean
}

const TERMINAL = new Set(['bash', 'shell', 'sh', 'zsh', 'console'])

/**
 * Every fenced code block. A block with a filename gets a slim bar (file glyph, name, copy). A block without one is
 * just the code, with the copy button always in its top-right corner.
 * One-line shell commands carry a `$` prompt that isn't part of the copied text. `bare` drops the frame inside a
 * CodeGroup, which draws its own.
 */
export function CodeBlock({ children, className, style, bare, ...props }: PreProps) {
  const ref = useRef<HTMLPreElement>(null)
  const title = props['data-title']
  const lang = props['data-lang']
  const terminal = TERMINAL.has(lang ?? '')
  const getText = () => ref.current?.innerText.replace(/\n$/, '') ?? ''

  const pre = (
    <pre ref={ref} className={cn(className, 'docs-scroll')} style={{ ...style, backgroundColor: undefined }} {...props}>
      {children}
    </pre>
  )

  if (bare) {
    return (
      <div className="docs-code group/code relative">
        {pre}
        <CopyButton getText={getText} className="absolute top-2 right-2 bg-(--code-bg)" />
      </div>
    )
  }

  if (title) {
    return (
      <figure className="docs-code docs-code-frame">
        <figcaption className="flex h-10 items-center gap-2 border-foreground/[0.07] border-b pr-1.5 pl-3.5 text-muted-foreground">
          <FileGlyph terminal={terminal} />
          <span className="min-w-0 flex-1 truncate font-mono text-[12.5px] text-foreground/80">{title}</span>
          <CopyButton getText={getText} />
        </figcaption>
        {pre}
      </figure>
    )
  }

  if (terminal) {
    return (
      <figure className="docs-code docs-code-frame docs-terminal">
        <figcaption className="flex h-11 items-center gap-2.5 border-foreground/[0.07] border-b bg-foreground/[0.025] pr-1.5 pl-2.5">
          <span
            aria-hidden
            className="flex size-6 items-center justify-center rounded-md border border-foreground/[0.1] bg-background text-muted-foreground"
          >
            <IconTerminal className="size-3" />
          </span>
          <span className="flex-1 font-sans text-[13px] text-muted-foreground tracking-[-0.006em]">Terminal</span>
          <LabeledCopy getText={getText} />
        </figcaption>
        {pre}
      </figure>
    )
  }

  return (
    <figure className="docs-code docs-code-frame group/code relative">
      {pre}
      <CopyButton getText={getText} className="absolute top-2 right-2 bg-(--code-bg)" />
    </figure>
  )
}

/** The terminal card's copy control: icon and word, swapping in place like the iii.dev hero's. */
function LabeledCopy({ getText }: { getText: () => string }) {
  const [copied, setCopied] = useState(false)
  return (
    <button
      type="button"
      aria-label={copied ? 'Copied' : 'Copy command'}
      onClick={async () => {
        try {
          const text = getText()
          await navigator.clipboard.writeText(text)
          trackDocsInstallCopy(text)
          setCopied(true)
          setTimeout(() => setCopied(false), 1600)
        } catch {
          // Clipboard can be denied (insecure context); selecting the text still works
        }
      }}
      className={cn(
        'pressable flex h-7 items-center gap-1.5 rounded-md px-2 font-sans text-[12.5px] outline-none transition-colors focus-visible:outline-2 focus-visible:outline-foreground',
        copied ? 'text-(--ok)' : 'text-muted-foreground hover:bg-foreground/[0.06] hover:text-foreground',
      )}
    >
      <AnimatePresence mode="popLayout" initial={false}>
        <motion.span
          key={copied ? 'done' : 'copy'}
          initial={{ opacity: 0, scale: 0.25, filter: 'blur(4px)' }}
          animate={{ opacity: 1, scale: 1, filter: 'blur(0px)' }}
          exit={{ opacity: 0, scale: 0.25, filter: 'blur(4px)' }}
          transition={{ type: 'spring', duration: 0.3, bounce: 0 }}
          className="flex items-center gap-1.5"
        >
          {copied ? <Tick /> : <IconCopy className="size-3.5" />}
          {copied ? 'Copied' : 'Copy'}
        </motion.span>
      </AnimatePresence>
    </button>
  )
}
