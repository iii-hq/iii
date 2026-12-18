'use client'

import { useEffect, useRef, useState } from 'react'

import { IconAndroid, IconApple } from '@/components/icons/iconly'
import { track } from '@/lib/analytics'
import {
  allowedOn,
  type DetectedOs,
  type Detection,
  detectDevice,
  downloads,
  matchesOs,
  osNames,
  PICK_KEY,
  type Platform,
} from '@/lib/download'
import { cn } from '@/lib/utils'
import styles from './download.module.css'

const options: { id: Platform; icon: typeof IconApple }[] = [
  { id: 'mac', icon: IconApple },
  { id: 'ios', icon: IconApple },
  { id: 'android', icon: IconAndroid },
]

type State = Detection & { pick: Platform }

/** Reads what the inline script wrote on the root, or detects again if it never ran (a client-side navigation). */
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
  const chosen = pick === stored
  root.dataset.dlOs = detected.os
  root.dataset.dlDevice = detected.mobile ? 'mobile' : 'desktop'
  root.dataset.dlPick = pick
  root.dataset.dlMatch = matchesOs(pick, detected.os) ? 'yes' : 'no'
  root.dataset.dlChoice = chosen ? 'user' : 'auto'
  return { ...detected, pick }
}

/**
 * The platform switch on /download. What it shows is decided by CSS from the root's data attributes (set before first
 * paint), so this component only moves the pick, remembers it, keeps ARIA in step and says what was detected.
 */
export function PlatformPicker() {
  const ref = useRef<HTMLDivElement>(null)
  const [state, setState] = useState<State | null>(null)
  // The status line becomes a live region only after the visitor picks, so the first detection is not announced.
  const [touched, setTouched] = useState(false)

  useEffect(() => {
    const root = ref.current?.closest<HTMLElement>('[data-dl-root]')
    if (root) setState(readRoot(root))
  }, [])

  const visible = options.filter((o) => !(state?.mobile && o.id === 'mac'))
  const current = state?.pick ?? 'mac'

  const choose = (pick: Platform, remember: boolean) => {
    const root = ref.current?.closest<HTMLElement>('[data-dl-root]')
    if (!root || !state) return
    root.dataset.dlPick = pick
    root.dataset.dlMatch = matchesOs(pick, state.os) ? 'yes' : 'no'
    root.dataset.dlChoice = remember ? 'user' : 'auto'
    try {
      if (remember) localStorage.setItem(PICK_KEY, pick)
      else localStorage.removeItem(PICK_KEY)
    } catch {
      // Storage blocked: the pick still applies to this visit.
    }
    setState({ ...state, pick })
    setTouched(true)
    track('download_platform_select', { platform: pick, detected_os: state.os, method: remember ? 'pick' : 'reset' })
  }

  const onKeyDown = (e: React.KeyboardEvent) => {
    const i = visible.findIndex((o) => o.id === current)
    const next =
      e.key === 'ArrowRight' || e.key === 'ArrowDown'
        ? (i + 1) % visible.length
        : e.key === 'ArrowLeft' || e.key === 'ArrowUp'
          ? (i - 1 + visible.length) % visible.length
          : e.key === 'Home'
            ? 0
            : e.key === 'End'
              ? visible.length - 1
              : -1
    if (next < 0) return
    e.preventDefault()
    const id = visible[next].id
    choose(id, true)
    ref.current?.querySelector<HTMLButtonElement>(`[data-platform="${id}"]`)?.focus()
  }

  return (
    <div ref={ref} className="w-full">
      <div
        role="radiogroup"
        aria-label="Platform"
        onKeyDown={onKeyDown}
        className="relative mx-auto grid w-full max-w-[420px] auto-cols-fr grid-flow-col rounded-xl border bg-faint p-1"
      >
        <span
          aria-hidden
          className={cn(
            styles.thumb,
            'absolute inset-y-1 left-1 rounded-lg bg-foreground/[0.09] shadow-[inset_0_1px_0_0_oklch(1_0_0/0.06),0_1px_2px_0_oklch(0_0_0/0.3)]',
          )}
        />
        {options.map((o) => (
          // biome-ignore lint/a11y/useSemanticElements: a segmented control; buttons with radio roles keep its styling and roving focus.
          <button
            key={o.id}
            type="button"
            role="radio"
            aria-checked={current === o.id}
            tabIndex={current === o.id ? 0 : -1}
            data-platform={o.id}
            onClick={() => choose(o.id, true)}
            className={cn(
              styles.option,
              o.id === 'mac' && styles.desktopOnly,
              'relative z-10 flex h-9 items-center justify-center gap-2 rounded-lg px-3 font-medium text-[14px] outline-none transition-colors focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2 [-webkit-tap-highlight-color:transparent]',
            )}
          >
            <o.icon className="size-4" />
            {downloads[o.id].name}
          </button>
        ))}
      </div>
      <Status state={state} live={touched} onReset={() => state && choose(state.suggested, false)} />
    </div>
  )
}

const knownOs: DetectedOs[] = ['mac', 'ios', 'ipados', 'android']

/** One line that says why this platform is showing, and how to go back to the detected one. */
function Status({ state, live, onReset }: { state: State | null; live: boolean; onReset: () => void }) {
  let body: React.ReactNode = null
  if (state) {
    const os = osNames[state.os]
    if (state.pick !== state.suggested) {
      body = (
        <>
          {downloads[state.pick].name} picked.{' '}
          <button
            type="button"
            onClick={onReset}
            className="rounded-sm text-foreground underline decoration-line-strong underline-offset-4 transition-colors hover:decoration-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2"
          >
            {knownOs.includes(state.os) ? `Back to ${os}` : 'Back to the default'}
          </button>
        </>
      )
    } else if (state.os === 'unknown') {
      body = <>We couldn’t tell which system this is, so pick your platform above.</>
    } else if (!state.mobile && state.os !== 'mac') {
      body = <>Detected {os}. The desktop app runs on macOS only; the phone apps work alongside any computer.</>
    } else {
      body = <>Detected {os}. Pick another platform any time.</>
    }
  }
  return (
    <p
      aria-live={live ? 'polite' : undefined}
      className="mx-auto mt-3 min-h-[2lh] max-w-[60ch] text-balance text-[13px] text-muted-foreground leading-5 sm:min-h-[1lh]"
    >
      {body}
    </p>
  )
}
