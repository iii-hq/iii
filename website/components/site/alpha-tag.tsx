import { cn } from '@/lib/utils'

/** Marks something that ships before it is finished: the desktop and mobile apps. Sits after the name it labels. */
export function AlphaTag({ className }: { className?: string }) {
  return (
    <span
      className={cn(
        'inline-flex h-[18px] shrink-0 items-center rounded-full border px-1.5 font-medium font-sans text-[11px] text-muted-foreground leading-none',
        className,
      )}
    >
      Alpha
    </span>
  )
}
