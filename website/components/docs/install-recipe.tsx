'use client'

import { AnimatePresence, motion } from 'motion/react'
import { usePathname } from 'next/navigation'
import { Fragment, useEffect, useState } from 'react'
import { createPortal } from 'react-dom'
import { IconCopy, IconTerminal, IconTickSquare } from '@/components/icons/iconly'
import { detectInstallCommandType, trackInstallCommandCopy } from '@/lib/analytics'
import { cn } from '@/lib/utils'

type Target = { root: HTMLElement; tile: HTMLElement; copy: HTMLElement }

/**
 * The install recipe (`.iii-qs` in install.mdx) is raw HTML shared with the Mintlify site, so its markup can't
 * change. This fills in the two things CSS can't draw, the way the iii.dev hero's install card has them: the
 * terminal tile at the start of the header and a Copy control at the end. Copy takes the commands of the tab
 * that's showing, without prompts or comments.
 */
export function InstallRecipeEnhancer() {
  const pathname = usePathname()
  const [targets, setTargets] = useState<Target[]>([])

  // biome-ignore lint/correctness/useExhaustiveDependencies: re-scan the page after every navigation
  useEffect(() => {
    const made: HTMLElement[] = []
    const found = [...document.querySelectorAll<HTMLElement>('.iii-qs')].flatMap((root): Target[] => {
      const head = root.querySelector<HTMLElement>('.iii-qs-head')
      if (!head) return []
      const tile = document.createElement('span')
      tile.className = 'flex shrink-0'
      head.prepend(tile)
      const copy = document.createElement('span')
      copy.className = 'ml-auto flex shrink-0 self-center'
      head.append(copy)
      made.push(tile, copy)
      return [{ root, tile, copy }]
    })
    setTargets(found)
    return () => {
      for (const el of made) el.remove()
      setTargets([])
    }
  }, [pathname])

  return (
    <>
      {targets.map((t, i) => (
        // biome-ignore lint/suspicious/noArrayIndexKey: one entry per recipe, in page order
        <Fragment key={i}>
          {createPortal(
            <span
              aria-hidden
              className="flex size-7 items-center justify-center rounded-md border border-foreground/[0.1] bg-background text-muted-foreground"
            >
              <IconTerminal className="size-3.5" />
            </span>,
            t.tile,
          )}
          {createPortal(<RecipeCopy root={t.root} />, t.copy)}
        </Fragment>
      ))}
    </>
  )
}

function RecipeCopy({ root }: { root: HTMLElement }) {
  const [copied, setCopied] = useState(false)

  const copy = async () => {
    const text = [...root.querySelectorAll<HTMLElement>('.iii-qs-cmd')]
      .filter((el) => el.offsetParent !== null)
      .map((el) => el.innerText.replace(/^\s*\$\s*/, '').trim())
      .filter(Boolean)
      .join('\n')
    try {
      await navigator.clipboard.writeText(text)
      const commandType = detectInstallCommandType(text)
      if (commandType) {
        trackInstallCommandCopy({
          commandType,
          location: `docs:${window.location.pathname}`,
          method: 'button',
        })
      }
      setCopied(true)
      window.setTimeout(() => setCopied(false), 2000)
    } catch {
      // Clipboard can be denied; the lines can still be selected by hand
    }
  }

  return (
    <button
      type="button"
      onClick={copy}
      aria-label={copied ? 'Copied' : 'Copy the commands'}
      className={cn(
        'pressable flex h-8 items-center gap-1.5 rounded-md px-2 font-sans text-[13px] outline-none transition-colors focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2',
        copied ? 'text-(--ok)' : 'text-muted-foreground hover:bg-foreground/[0.05] hover:text-foreground',
      )}
    >
      {/* The two states swap in place, the same spring as the hero's copy button */}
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
  )
}
