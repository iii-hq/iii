'use client'

import { useEffect, useState } from 'react'
import { cn } from '@/lib/utils'

/** ⌘ on Apple platforms, Ctrl elsewhere. Starts as ⌘ so the server render matches most readers. */
export function useModKey() {
  const [mod, setMod] = useState('⌘')
  useEffect(() => {
    if (!/Mac|iPhone|iPad/.test(navigator.platform)) setMod('Ctrl ')
  }, [])
  return mod
}

/**
 * One key cap for a whole shortcut ("⌘K", "Esc", "↵"), not one box per key: set in the sans face at the same size as
 * the label beside it, with a hairline border and a 1px bottom edge so it reads as a key without shouting.
 */
export function Kbd({ children, className }: { children: React.ReactNode; className?: string }) {
  return (
    <kbd
      className={cn(
        'inline-flex h-5 min-w-5 items-center justify-center gap-px rounded-[5px] border border-foreground/[0.1] bg-background px-1.5 font-medium font-sans text-[11px] text-muted-foreground leading-none tracking-normal shadow-[0_1px_0_0] shadow-foreground/[0.06]',
        className,
      )}
    >
      {children}
    </kbd>
  )
}
