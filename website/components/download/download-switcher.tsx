'use client'

import { type ReactNode, useEffect, useRef, useState } from 'react'

import { IconAndroid, IconApple, IconTerminal } from '@/components/icons/iconly'
import { track } from '@/lib/analytics'
import { allowedOn, type Detection, detectDevice, PICK_KEY, type Platform, platformNames } from '@/lib/download'
import { cn } from '@/lib/utils'
import styles from './download.module.css'

const options: { id: Platform; icon: typeof IconApple }[] = [
  { id: 'cli', icon: IconTerminal },
  { id: 'mac', icon: IconApple },
  { id: 'ios', icon: IconApple },
  { id: 'android', icon: IconAndroid },
]

/** Options a phone or tablet never sees. */
const desktopOnly = new Set<Platform>(['cli', 'mac'])

type State = Detection & { pick: Platform }

/** Reads the device and the stored pick, and writes them on the root (the inline script did too, unless this was a client-side navigation). */
function readRoot(root: HTMLElement): State {
  const n = navigator as Navigator & { userAgentData?: { mobile?: boolean } }
  const detected = detectDevice(n.userAgent, n.maxTouchPoints ?? 0, n.userAgentData?.mobile === true)
  let stored: string | null = null
  try {
    stored = localStorage.getItem(PICK_KEY)
  } catch {
    // Storage blocked (private mode, cookies off): the pick lasts for this visit only.
  }
  const pick: Platform = allowedOn(stored, detected.mobile) ? stored : detected.suggested
  root.dataset.dlOs = detected.os
  root.dataset.dlDevice = detected.mobile ? 'mobile' : 'desktop'
  root.dataset.dlPick = pick
  return { ...detected, pick }
}

/**
 * A segmented control, one segment per way to get iii (CLI, Mac, iPhone, Android), above the picked one's panel. It
 * opens on the CLI on a desktop and on the device's own app on a phone or tablet. What shows is decided by CSS from the
 * root's data attributes (set before first paint), so this component only moves the pick, remembers it and keeps ARIA
 * in step. `id` prefixes the tab and panel ids.
 */
export function DownloadSwitcher({ id, children }: { id: string; children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null)
  const [state, setState] = useState<State | null>(null)

  useEffect(() => {
    const root = ref.current?.closest<HTMLElement>('[data-dl-root]')
    if (root) setState(readRoot(root))
  }, [])

  const visible = options.filter((o) => !(state?.mobile && desktopOnly.has(o.id)))
  const current = state?.pick ?? 'cli'

  const choose = (pick: Platform, remember: boolean) => {
    const root = ref.current?.closest<HTMLElement>('[data-dl-root]')
    if (!root || !state) return
    root.dataset.dlPick = pick
    try {
      if (remember) localStorage.setItem(PICK_KEY, pick)
      else localStorage.removeItem(PICK_KEY)
    } catch {
      // Storage blocked: the pick still applies to this visit.
    }
    setState({ ...state, pick })
    track('download_platform_select', { platform: pick, detected_os: state.os, method: remember ? 'pick' : 'reset' })
  }

  const onKeyDown = (e: React.KeyboardEvent) => {
    const i = visible.findIndex((o) => o.id === current)
    const next =
      e.key === 'ArrowRight'
        ? (i + 1) % visible.length
        : e.key === 'ArrowLeft'
          ? (i - 1 + visible.length) % visible.length
          : e.key === 'Home'
            ? 0
            : e.key === 'End'
              ? visible.length - 1
              : -1
    if (next < 0) return
    e.preventDefault()
    const pick = visible[next].id
    choose(pick, true)
    document.getElementById(`${id}-tab-${pick}`)?.focus()
  }

  return (
    <div ref={ref} className="flex w-full flex-col items-center gap-5">
      <div
        role="tablist"
        aria-label="Ways to get iii"
        onKeyDown={onKeyDown}
        className="relative grid auto-cols-fr grid-flow-col rounded-full border bg-faint p-1"
      >
        <span
          aria-hidden
          className={cn(
            styles.thumb,
            'absolute inset-y-1 left-1 rounded-full bg-foreground/[0.1] shadow-[inset_0_1px_0_0_oklch(1_0_0/0.08)]',
          )}
        />
        {options.map((o) => (
          <button
            key={o.id}
            type="button"
            role="tab"
            id={`${id}-tab-${o.id}`}
            aria-selected={current === o.id}
            aria-controls={`${id}-panel-${o.id}`}
            tabIndex={current === o.id ? 0 : -1}
            data-platform={o.id}
            onClick={() => choose(o.id, true)}
            className={cn(
              styles.tab,
              desktopOnly.has(o.id) && styles.desktopOnly,
              'pressable relative z-10 flex h-8 items-center justify-center gap-2 rounded-full px-4 font-medium text-[13.5px] outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2 [-webkit-tap-highlight-color:transparent]',
            )}
          >
            <o.icon className="size-4 shrink-0" />
            {platformNames[o.id]}
          </button>
        ))}
      </div>
      <div className="w-full text-left">{children}</div>
    </div>
  )
}
