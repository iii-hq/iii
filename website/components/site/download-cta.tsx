import { buttonVariants } from '@/components/ui/button'
import { links } from '@/lib/site'
import { cn } from '@/lib/utils'
import styles from './download-cta.module.css'

/** The tray and arrow, drawn as two groups so the arrow can drop into the tray (see download-cta.module.css). */
export function DownloadGlyph({ className, animated = false }: { className?: string; animated?: boolean }) {
  return (
    // biome-ignore lint/a11y/noSvgWithoutTitle: decorative, next to the word Download.
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden
      className={className}
    >
      <g className={cn(animated && styles.tray)}>
        <path d="M4 15v3a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-3" />
      </g>
      <g className={cn(animated && styles.drop)}>
        <g className={cn(animated && styles.nudge)}>
          <path d="M12 3.5v11" />
          <path d="m7.5 10 4.5 4.5 4.5-4.5" />
        </g>
      </g>
    </svg>
  )
}

/** The header's call to action: to /download, with a one-shot animation on load. */
export function DownloadCta({ className }: { className?: string }) {
  return (
    <a
      href={links.download}
      className={cn(
        buttonVariants(),
        styles.cta,
        'pressable h-8 gap-1.5 rounded-xl pr-3 pl-2.5 text-[13px]',
        className,
      )}
    >
      <DownloadGlyph animated className="size-3.5" />
      Download
    </a>
  )
}
