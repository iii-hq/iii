import type { ComponentType, ReactNode } from 'react'
import { IconCheckCircle, IconDanger, IconFlash, IconInfoCircle } from '@/components/icons/iconly'
import { cn } from '@/lib/utils'

type Kind = 'note' | 'info' | 'tip' | 'warning' | 'danger' | 'check'

/**
 * One quiet panel for every callout, told apart by icon and, for the three that change what the reader should do
 * (tip, warning, danger), a tint of the status colour. Neutral ones stay grey, like the body around them.
 */
const KINDS: Record<Kind, { icon: ComponentType<{ className?: string }>; tone: string; iconTone: string }> = {
  note: { icon: IconInfoCircle, tone: 'bg-foreground/[0.035]', iconTone: 'text-muted-foreground' },
  info: { icon: IconInfoCircle, tone: 'bg-foreground/[0.035]', iconTone: 'text-foreground/80' },
  tip: {
    icon: IconFlash,
    tone: 'bg-[color-mix(in_oklch,var(--ok)_7%,transparent)]',
    iconTone: 'text-(--ok)',
  },
  check: {
    icon: IconCheckCircle,
    tone: 'bg-[color-mix(in_oklch,var(--ok)_7%,transparent)]',
    iconTone: 'text-(--ok)',
  },
  warning: {
    icon: IconDanger,
    tone: 'bg-[color-mix(in_oklch,var(--warn)_9%,transparent)]',
    iconTone: 'text-(--warn)',
  },
  danger: {
    icon: IconDanger,
    tone: 'bg-[color-mix(in_oklch,var(--fail)_8%,transparent)]',
    iconTone: 'text-(--fail)',
  },
}

type CalloutProps = { title?: string; children?: ReactNode }

function Box({ kind, title, children }: CalloutProps & { kind: Kind }) {
  const { icon: Icon, tone, iconTone } = KINDS[kind]
  return (
    <aside className={cn('my-6 flex gap-3 rounded-xl px-4 py-3.5 text-[15px] leading-[1.7]', tone)}>
      <Icon className={cn('mt-[3px] size-[17px] shrink-0', iconTone)} />
      <div className="docs-nested min-w-0 flex-1 [&_p]:mb-2">
        {title ? <p className="mb-1! font-medium text-foreground tracking-[-0.011em]">{title}</p> : null}
        {children}
      </div>
    </aside>
  )
}

export const Note = (p: CalloutProps) => <Box kind="note" {...p} />
export const Info = (p: CalloutProps) => <Box kind="info" {...p} />
export const Tip = (p: CalloutProps) => <Box kind="tip" {...p} />
export const Warning = (p: CalloutProps) => <Box kind="warning" {...p} />
export const Danger = (p: CalloutProps) => <Box kind="danger" {...p} />
export const Check = (p: CalloutProps) => <Box kind="check" {...p} />

const TYPE_ALIASES: Record<string, Kind> = { error: 'danger', caution: 'warning', success: 'check' }

/** `<Callout type="warning">` */
export function Callout({ type = 'note', ...p }: CalloutProps & { type?: string }) {
  // Own keys only: type="constructor" must fall back to a note, not pick up Object.prototype
  const kind = (
    Object.hasOwn(KINDS, type) ? type : Object.hasOwn(TYPE_ALIASES, type) ? TYPE_ALIASES[type] : 'note'
  ) as Kind
  return <Box kind={kind} {...p} />
}
