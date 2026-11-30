'use client'

import { Menu } from '@base-ui/react/menu'
import { useState } from 'react'
import { IconChatGpt, IconClaude } from '@/components/icons/assistants'
import { IconChat, IconCopy, IconDocument, IconEdit } from '@/components/icons/iconly'
import { mdPath, SITE_ORIGIN } from '@/lib/docs/constants'
import { cn } from '@/lib/utils'
import { Arrow, Chevron } from './chevron'
import { useDocs } from './docs-provider'

type Props = { url: string; title: string; editUrl: string }

const focusRing = 'outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2'
const itemClass =
  'flex cursor-default items-center gap-2.5 rounded-lg px-2 py-2 text-[13px] tracking-[-0.006em] outline-none data-[highlighted]:bg-foreground/[0.05]'

/**
 * Beside the page title: copy the page as Markdown for any assistant, and a menu with the Markdown twin, Claude,
 * ChatGPT, Ask AI scoped to this page, and the source on GitHub.
 */
export function PageActions({ url, title, editUrl }: Props) {
  const { openAsk } = useDocs()
  const [copied, setCopied] = useState(false)
  const mdUrl = mdPath(url)
  const prompt = encodeURIComponent(
    `Read ${SITE_ORIGIN}${mdUrl} so I can ask questions about it. It's the "${title}" page of the iii docs.`,
  )

  const copy = async () => {
    try {
      const res = await fetch(mdUrl)
      // A 404 or 503 page is not the page's Markdown: copy nothing rather than an error body
      if (!res.ok) return
      await navigator.clipboard.writeText(await res.text())
      setCopied(true)
      setTimeout(() => setCopied(false), 1600)
    } catch {
      // Clipboard can be denied; "View as Markdown" in the menu still works
    }
  }

  return (
    <div className="flex items-stretch rounded-lg border border-foreground/[0.08] bg-background shadow-[0_1px_0_0] shadow-foreground/[0.03]">
      <button
        type="button"
        onClick={copy}
        className={cn(
          'pressable flex h-8 items-center gap-1.5 rounded-l-lg px-2.5 font-medium text-[12.5px] text-foreground tracking-[-0.006em] transition-colors hover:bg-foreground/[0.04]',
          focusRing,
        )}
      >
        <IconCopy className="size-3.5 text-foreground/75" />
        <span className="min-w-[4.6rem] text-left">{copied ? 'Copied' : 'Copy page'}</span>
      </button>
      <Menu.Root>
        <Menu.Trigger
          aria-label="More page actions"
          className={cn(
            'flex h-8 w-7 items-center justify-center rounded-r-lg border-foreground/[0.08] border-l text-muted-foreground transition-colors hover:bg-foreground/[0.04] hover:text-foreground data-[popup-open]:bg-foreground/[0.05]',
            focusRing,
          )}
        >
          <Chevron direction="down" className="size-3.5" />
        </Menu.Trigger>
        <Menu.Portal>
          <Menu.Positioner sideOffset={6} align="end" className="z-50">
            <Menu.Popup className="w-64 origin-(--transform-origin) rounded-xl border bg-popover p-1 text-popover-foreground shadow-[0_12px_32px_-12px_rgb(0_0_0/0.25)] outline-none transition-[opacity,scale] duration-150 ease-out data-[ending-style]:scale-[0.98] data-[ending-style]:opacity-0 data-[starting-style]:scale-[0.98] data-[starting-style]:opacity-0 dark:shadow-[0_12px_32px_-12px_rgb(0_0_0/0.6)]">
              <Action icon={IconChat} title="Ask AI about this page" onClick={() => openAsk(undefined, true)} />
              <Action icon={IconDocument} title="View as Markdown" href={mdUrl} />
              <Menu.Separator className="mx-1 my-1 h-px bg-foreground/[0.08]" />
              <Action icon={IconClaude} title="Open in Claude" href={`https://claude.ai/new?q=${prompt}`} external />
              <Action icon={IconChatGpt} title="Open in ChatGPT" href={`https://chatgpt.com/?q=${prompt}`} external />
              <Menu.Separator className="mx-1 my-1 h-px bg-foreground/[0.08]" />
              <Action icon={IconEdit} title="Edit on GitHub" href={editUrl} external />
            </Menu.Popup>
          </Menu.Positioner>
        </Menu.Portal>
      </Menu.Root>
    </div>
  )
}

function Action({
  icon: Icon,
  title,
  href,
  external,
  onClick,
}: {
  icon: React.ComponentType<{ className?: string }>
  title: string
  href?: string
  external?: boolean
  onClick?: () => void
}) {
  const body = (
    <>
      <Icon className="size-4 text-foreground/70" />
      <span className="flex-1 text-foreground">{title}</span>
      {external ? <Arrow direction="up-right" className="size-3 text-muted-foreground" /> : null}
    </>
  )
  if (href) {
    return (
      <Menu.Item
        className={itemClass}
        render={
          // biome-ignore lint/a11y/useAnchorContent: Base UI renders the item's children into this anchor
          <a href={href} target={external ? '_blank' : undefined} rel={external ? 'noopener noreferrer' : undefined} />
        }
      >
        {body}
      </Menu.Item>
    )
  }
  return (
    <Menu.Item className={itemClass} onClick={onClick}>
      {body}
    </Menu.Item>
  )
}
