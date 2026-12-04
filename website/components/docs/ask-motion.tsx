'use client'

import { useEffect, useRef, useState } from 'react'
import { cn } from '@/lib/utils'

/** How long the generating state shows at least, so a fast answer still reads as worked out, not dumped. */
export const MIN_THINKING_MS = 1200

/**
 * Reveals `target` at a steady pace instead of in network-sized lumps. Each frame shows a few more characters,
 * more when the backlog is long (so it never lags far behind the stream), and nothing until `holdUntil` has passed.
 * With reduced motion it shows everything at once. Returns the visible prefix and whether it has caught up.
 */
export function useSmoothText(target: string, holdUntil: number, frozen = false) {
  // Frozen (a stopped or finished answer shown again): all of it at once, no replay
  const [shown, setShown] = useState(frozen ? target.length : 0)
  const shownRef = useRef(frozen ? target.length : 0)
  const targetRef = useRef(target)
  targetRef.current = target

  useEffect(() => {
    if (frozen) {
      shownRef.current = target.length
      setShown(target.length)
      return
    }
    if (typeof window !== 'undefined' && window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
      shownRef.current = target.length
      setShown(target.length)
      return
    }
    let frame = 0
    const tick = () => {
      const full = targetRef.current.length
      if (Date.now() >= holdUntil && shownRef.current < full) {
        const backlog = full - shownRef.current
        // 2 chars a frame (~120/s) at rest; when the stream is far ahead, 1/60 of the backlog a frame, so a reply that
        // lands in one lump still writes itself out over ~2-3 s instead of appearing at once
        shownRef.current = Math.min(full, shownRef.current + Math.max(2, Math.ceil(backlog / 60)))
        setShown(shownRef.current)
      }
      if (shownRef.current < targetRef.current.length || Date.now() < holdUntil) frame = requestAnimationFrame(tick)
    }
    frame = requestAnimationFrame(tick)
    return () => cancelAnimationFrame(frame)
  }, [target, holdUntil, frozen])

  return { text: target.slice(0, shown), caughtUp: frozen || shown >= target.length }
}

const STAGES = ['Searching the docs', 'Reading the matching sections', 'Writing the answer']

/**
 * The generating state: the iii mark with its dots hopping in turn, and a status line that moves through the steps
 * (search, read, write) with a light sweeping across the text.
 */
export function Thinking({ sources }: { sources?: number }) {
  const [stage, setStage] = useState(0)
  useEffect(() => {
    const a = setTimeout(() => setStage(1), 550)
    const b = setTimeout(() => setStage(2), 1300)
    return () => {
      clearTimeout(a)
      clearTimeout(b)
    }
  }, [])
  const label = stage === 1 && sources ? `Reading ${sources} section${sources === 1 ? '' : 's'}` : STAGES[stage]

  return (
    <div className="flex items-center gap-3 py-1" role="status" aria-live="polite">
      <HoppingMark />
      <span key={stage} className="docs-shimmer docs-stage-in text-[13.5px]">
        {label}…
      </span>
    </div>
  )
}

/** The iii mark, three stems with their dots hopping one after another. */
function HoppingMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 -200 1075.74 1275.74" aria-hidden className={cn('h-4 w-auto shrink-0 fill-foreground', className)}>
      {[0, 403.4, 806.81].map((x, i) => (
        <g key={x}>
          <rect
            x={x}
            y="0.05"
            width="268.94"
            height="268.94"
            className="docs-hop"
            style={{ animationDelay: `${i * 120}ms` }}
          />
          <rect x={x} y="403.45" width="268.94" height="672.24" />
        </g>
      ))}
    </svg>
  )
}

/** Marks where the caret goes: appended to the text before it is rendered, swapped for the caret after. */
export const CARET_MARK = '\uE000'
export const CARET_HTML = '<span class="docs-caret" aria-hidden="true"></span>'

// The panel's width is a share of the window: 15% to 30%, never under 280px (so the input stays usable on a small
// laptop). Kept as a fraction, so it scales with the window and can never grow past the limit.
const WIDTH_KEY = 'iii-docs-ask-width-share'
const MIN_SHARE = 0.15
const MAX_SHARE = 0.3
const FLOOR_PX = 280
const DEFAULT_PX = 420
const STEP = 0.01

const clampShare = (share: number) => Math.min(MAX_SHARE, Math.max(MIN_SHARE, share))
const defaultShare = () => clampShare(DEFAULT_PX / window.innerWidth)

function applyShare(share: number) {
  document.documentElement.style.setProperty(
    '--docs-ask-width',
    `max(${FLOOR_PX}px, ${(clampShare(share) * 100).toFixed(2)}vw)`,
  )
}

function storedShare() {
  const saved = Number(localStorage.getItem(WIDTH_KEY))
  return saved > 0 ? clampShare(saved) : null
}

/** Restores the reader's panel width (wide screens only; phones get the full sheet). */
export function useStoredAskWidth() {
  useEffect(() => {
    const saved = storedShare()
    if (saved) applyShare(saved)
  }, [])
}

/**
 * The drag handle on the panel's left edge: drag to resize between 15% and 30% of the window (the page reflows
 * beside it), arrow keys to nudge, double-click to reset. The width is kept for the next visit.
 */
export function ResizeHandle() {
  const [dragging, setDragging] = useState(false)
  const [share, setShare] = useState<number | null>(null)
  useEffect(() => setShare(storedShare() ?? defaultShare()), [])
  // Ends a drag however it ends: release, a cancelled pointer (a touch taken over by the browser), or unmount
  const endDrag = useRef<(() => void) | null>(null)
  useEffect(() => () => endDrag.current?.(), [])

  const set = (next: number) => {
    const clamped = clampShare(next)
    applyShare(clamped)
    setShare(clamped)
    localStorage.setItem(WIDTH_KEY, clamped.toFixed(4))
  }
  const percent = Math.round((share ?? 0.28) * 100)

  return (
    // biome-ignore lint/a11y/useSemanticElements: a draggable splitter has no native element
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize the Ask AI panel"
      aria-valuemin={MIN_SHARE * 100}
      aria-valuemax={MAX_SHARE * 100}
      aria-valuenow={percent}
      aria-valuetext={`${percent}% of the window`}
      tabIndex={0}
      onPointerDown={(e) => {
        e.preventDefault()
        endDrag.current?.()
        const startX = e.clientX
        const startW = e.currentTarget.parentElement?.getBoundingClientRect().width ?? DEFAULT_PX
        setDragging(true)
        document.documentElement.setAttribute('data-ask-resizing', '')
        const move = (ev: PointerEvent) => set((startW + (startX - ev.clientX)) / window.innerWidth)
        const end = () => {
          endDrag.current = null
          setDragging(false)
          document.documentElement.removeAttribute('data-ask-resizing')
          window.removeEventListener('pointermove', move)
          window.removeEventListener('pointerup', end)
          window.removeEventListener('pointercancel', end)
        }
        endDrag.current = end
        window.addEventListener('pointermove', move)
        window.addEventListener('pointerup', end)
        window.addEventListener('pointercancel', end)
      }}
      onDoubleClick={() => set(defaultShare())}
      onKeyDown={(e) => {
        const now = share ?? defaultShare()
        if (e.key === 'ArrowLeft') set(now + STEP)
        else if (e.key === 'ArrowRight') set(now - STEP)
        else return
        e.preventDefault()
      }}
      className="group/resize absolute inset-y-0 -left-1.5 z-10 hidden w-3 cursor-col-resize outline-none lg:block"
    >
      <span
        aria-hidden
        className={cn(
          'absolute inset-y-0 left-1/2 w-px -translate-x-1/2 transition-colors duration-150',
          dragging
            ? 'bg-foreground/40'
            : 'bg-transparent group-hover/resize:bg-foreground/25 group-focus-visible/resize:bg-foreground/40',
        )}
      />
      <span
        aria-hidden
        className={cn(
          'absolute top-1/2 left-1/2 h-8 w-1 -translate-x-1/2 -translate-y-1/2 rounded-full bg-foreground/30 transition-opacity duration-150',
          dragging ? 'opacity-100' : 'opacity-0 group-hover/resize:opacity-100 group-focus-visible/resize:opacity-100',
        )}
      />
    </div>
  )
}
