import { cn } from '@/lib/utils'

/**
 * A 1.5px stroke chevron. The Iconly set's arrows are solid triangles, which turn into blobs at the 12-14px a
 * sidebar, breadcrumb or disclosure needs; this is drawn to sit beside 13-14px text.
 */
export function Chevron({ className, direction = 'right' }: { className?: string; direction?: 'right' | 'down' }) {
  return (
    <svg
      viewBox="0 0 16 16"
      fill="none"
      aria-hidden
      className={cn('size-3.5 shrink-0', direction === 'down' && 'rotate-90', className)}
    >
      <path
        d="M6 3.5L10.5 8L6 12.5"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  )
}

/** Stroke magnifier for the 14-16px search field; the filled Iconly one reads as a dot at that size. */
export function SearchGlyph({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 16 16" fill="none" aria-hidden className={cn('size-3.5 shrink-0', className)}>
      <circle cx="7.25" cy="7.25" r="4.75" stroke="currentColor" strokeWidth="1.5" />
      <path d="M10.75 10.75L13.5 13.5" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
    </svg>
  )
}

const ARROWS = {
  right: 'M3 8h10M9 4l4 4-4 4',
  up: 'M8 13V3M4 7l4-4 4 4',
  'up-right': 'M5 11l6-6M6 5h5v5',
} as const

/** Plain 1.5px stroke arrows: → for links, ↑ for back to top, ↗ for links that leave the docs. */
export function Arrow({ className, direction = 'right' }: { className?: string; direction?: keyof typeof ARROWS }) {
  return (
    <svg viewBox="0 0 16 16" fill="none" aria-hidden className={cn('size-3.5 shrink-0', className)}>
      <path
        d={ARROWS[direction]}
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  )
}

/** A magic wand with two sparkles, in the same 1.5px stroke, for Ask AI. */
export function WandGlyph({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 16 16" fill="none" aria-hidden className={cn('size-3.5 shrink-0', className)}>
      <path d="M2.75 13.25L9.5 6.5" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
      <path d="M9.5 6.5l1.25-1.25" stroke="currentColor" strokeWidth="2.25" strokeLinecap="round" />
      <path
        d="M12.5 1.75v2.5M11.25 3h2.5M13.25 8.25v1.75M12.375 9.125h1.75M6 2.25v1.5M5.25 3h1.5"
        stroke="currentColor"
        strokeWidth="1.25"
        strokeLinecap="round"
      />
    </svg>
  )
}
