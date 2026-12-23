'use client'

import { ArrowRightIcon } from 'lucide-react'
import { AnimatePresence, motion } from 'motion/react'
import { type CSSProperties, useEffect, useRef, useState } from 'react'

import { IconCopy, IconTerminal, IconTickSquare } from '@/components/icons/iconly'
import { detectInstallCommandType, trackDownloadClicked, trackInstallCommandCopy } from '@/lib/analytics'
import { type CliVariant, detectDevice } from '@/lib/download'
import type { CodeLine, CodeToken } from '@/lib/highlight'
import { links } from '@/lib/site'
import { cn } from '@/lib/utils'
import type { CliTab } from './cli-tabs'
import styles from './download.module.css'

/**
 * Groups a highlighted command into words (runs of tokens between spaces), so a wrapping command can only break at
 * a space: browsers also break after a hyphen, which split `--non-interactive` mid-flag.
 */
function toWords(tokens: CodeLine): CodeToken[][] {
  const words: CodeToken[][] = [[]]
  for (const token of tokens) {
    token.text.split(' ').forEach((part, index) => {
      if (index > 0) words.push([])
      if (part) words[words.length - 1].push({ text: part, style: token.style })
    })
  }
  return words.filter((word) => word.length > 0)
}

const rootOf = (el: HTMLElement | null) => el?.closest<HTMLElement>('[data-dl-root]') ?? null

/**
 * The CLI option: one terminal. Its header picks the system (Windows preselected on Windows, macOS & Linux elsewhere)
 * and copies; the command sits below, and one muted line under the terminal says what it does. Which command shows is CSS, from the root's data-dl-cli, so the first frame is
 * already right; this component owns that attribute after mount.
 */
export function CliPanel({ tabs, location }: { tabs: CliTab[]; location: string }) {
  const ref = useRef<HTMLDivElement>(null)
  const [variant, setVariant] = useState<CliVariant>('curl')
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    const root = rootOf(ref.current)
    if (!root) return
    // Detect again rather than trust the attribute: after a client-side navigation the inline script never ran.
    const detected = detectDevice(navigator.userAgent, navigator.maxTouchPoints ?? 0, false).cli
    root.dataset.dlCli = detected
    setVariant(detected)
  }, [])

  const pick = (next: CliVariant) => {
    const root = rootOf(ref.current)
    if (root) root.dataset.dlCli = next
    setVariant(next)
    setCopied(false)
  }

  async function copy() {
    const tab = tabs.find((t) => t.variant === variant) ?? tabs[0]
    const text = tab.commands.map((line) => line.command).join('\n')
    const written = await navigator.clipboard.writeText(text).then(
      () => true,
      () => false,
    )
    if (!written) return
    trackInstallCommandCopy({ commandType: detectInstallCommandType(text) ?? 'unknown', location, method: 'button' })
    // Copying the command is how the CLI is downloaded, so it counts with the app downloads.
    trackDownloadClicked('cli', location)
    setCopied(true)
    window.setTimeout(() => setCopied(false), 2000)
  }

  return (
    <div ref={ref} data-copy-location={location} className="flex flex-col gap-3">
      <div className="overflow-hidden rounded-2xl border bg-card shadow-[0_1px_0_0_oklch(1_0_0/6%)_inset,0_24px_60px_-28px_oklch(0_0_0/70%)]">
        <div className="flex h-11 items-center gap-2 border-b bg-faint px-1.5 sm:h-12 sm:px-2">
          <span
            aria-hidden
            className="ml-0.5 flex size-7 shrink-0 items-center justify-center rounded-md border bg-background text-muted-foreground"
          >
            <IconTerminal className="size-3.5" />
          </span>
          <fieldset className="flex min-w-0 items-center gap-0.5 overflow-x-auto [scrollbar-width:none]">
            <legend className="sr-only">Your system</legend>
            {tabs.map((tab) => (
              <button
                key={tab.variant}
                type="button"
                data-cli={tab.variant}
                aria-pressed={variant === tab.variant}
                onClick={() => pick(tab.variant)}
                className={cn(
                  styles.shell,
                  'flex h-8 shrink-0 items-center whitespace-nowrap rounded-lg border px-3 font-sans text-[13px] outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2 [-webkit-tap-highlight-color:transparent]',
                )}
              >
                {tab.label}
              </button>
            ))}
          </fieldset>
          <button
            type="button"
            onClick={copy}
            aria-label={copied ? 'Copied' : 'Copy the install command'}
            className={cn(
              'pressable ml-auto flex h-8 shrink-0 items-center gap-1.5 rounded-lg px-2.5 font-sans text-[13px] outline-none',
              'focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2',
              copied ? 'text-ok' : 'text-muted-foreground hover:bg-accent hover:text-foreground',
            )}
          >
            {/* The two states swap in place (scale 0.25 → 1, blur 4px → 0, a spring with no bounce). */}
            <AnimatePresence mode="popLayout" initial={false}>
              <motion.span
                key={copied ? 'done' : 'copy'}
                initial={{ opacity: 0, scale: 0.25, filter: 'blur(4px)' }}
                animate={{ opacity: 1, scale: 1, filter: 'blur(0px)' }}
                exit={{ opacity: 0, scale: 0.25, filter: 'blur(4px)' }}
                transition={{ type: 'spring', duration: 0.3, bounce: 0 }}
                className="flex items-center gap-1.5"
              >
                {copied ? <IconTickSquare className="size-4" /> : <IconCopy className="size-4" />}
                <span className="hidden sm:inline">{copied ? 'Copied' : 'Copy'}</span>
              </motion.span>
            </AnimatePresence>
          </button>
        </div>

        {/* Narrow windows: one line that scrolls sideways under a fade on the right. From `sm` up the full command
            shows, wrapping at a space if it must. */}
        <div className="overflow-x-auto overscroll-x-contain px-4 py-4 [mask-image:linear-gradient(to_right,black_calc(100%-32px),transparent)] [scrollbar-width:none] sm:overflow-visible sm:px-5 sm:py-5 sm:[mask-image:none] [&::-webkit-scrollbar]:hidden">
          {tabs.map((tab) => (
            <ol key={tab.variant} data-cli={tab.variant} className={cn(styles.cliLine, 'flex-col gap-1.5')}>
              {tab.commands.map((line) => (
                <li key={line.command} className="flex min-w-max items-start gap-2.5 pr-8 sm:min-w-0 sm:gap-3 sm:pr-0">
                  <span
                    aria-hidden
                    className="select-none whitespace-nowrap font-mono text-[13px] text-hero-accent leading-[1.7] sm:text-[15px]"
                  >
                    {tab.prompt}
                  </span>
                  <code className="code-tokens whitespace-pre font-mono text-[13px] text-foreground leading-[1.7] sm:min-w-0 sm:whitespace-pre-wrap sm:text-[15px]">
                    {toWords(line.tokens).map((word, wordIndex) => (
                      // biome-ignore lint/suspicious/noArrayIndexKey: Words are static per command and never reorder.
                      <span key={wordIndex}>
                        {wordIndex > 0 ? ' ' : null}
                        <span className="whitespace-nowrap">
                          {word.map((token, position) => (
                            // biome-ignore lint/suspicious/noArrayIndexKey: Tokens are static per command and never reorder.
                            <span key={position} style={token.style as CSSProperties}>
                              {token.text}
                            </span>
                          ))}
                        </span>
                      </span>
                    ))}
                  </code>
                </li>
              ))}
            </ol>
          ))}
        </div>
      </div>

      <div className="flex flex-wrap items-baseline justify-between gap-x-6 gap-y-1 px-1 text-[13px] leading-5">
        <div className="min-w-0">
          {tabs.map((tab) => (
            <p key={tab.variant} data-cli={tab.variant} className={cn(styles.cliLine, 'text-muted-foreground')}>
              {tab.note}
            </p>
          ))}
        </div>
        <a
          href={links.install}
          className="group inline-flex shrink-0 items-center gap-1 rounded-sm text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
        >
          Install guide
          <ArrowRightIcon
            aria-hidden
            className="size-3.5 transition-transform duration-150 group-hover:translate-x-0.5 motion-reduce:transition-none"
          />
        </a>
      </div>
    </div>
  )
}
