'use client'

import { Dialog } from '@base-ui/react/dialog'
import { usePathname } from 'next/navigation'
import { useTheme } from 'next-themes'
import { useEffect, useState } from 'react'
import { IconGitHub, IconMoon, IconSun } from '@/components/icons/iconly'
import { SeasonalLink } from '@/components/seasonal/seasonal-link'
import { communityLinks, DesktopNav, StatLink } from '@/components/site/header'
import { NavLogo } from '@/components/site/nav-graphics'
import { useLiveCommunityStats } from '@/hooks/use-live-community-stats'
import type { CommunityStats } from '@/lib/community'
import { links } from '@/lib/site'
import { cn } from '@/lib/utils'
import { Chevron, SearchGlyph, WandGlyph } from './chevron'
import { useDocs } from './docs-provider'
import { Kbd, useModKey } from './kbd'
import { DocsSidebar, type SidebarProps } from './sidebar'

const focusRing = 'outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-2'
const iconButton = cn(
  'pressable flex size-8 items-center justify-center rounded-lg text-foreground/75 transition-colors hover:bg-foreground/[0.05] hover:text-foreground',
  focusRing,
)

export function ThemeToggle() {
  const { resolvedTheme, setTheme } = useTheme()
  const [mounted, setMounted] = useState(false)
  useEffect(() => setMounted(true), [])
  const dark = mounted && resolvedTheme === 'dark'
  return (
    <button
      type="button"
      className={iconButton}
      aria-label={dark ? 'Switch to light theme' : 'Switch to dark theme'}
      onClick={() => {
        const next = dark ? 'light' : 'dark'
        const doc = document as Document & { startViewTransition?: (cb: () => void) => unknown }
        if (doc.startViewTransition && !window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
          doc.startViewTransition(() => setTheme(next))
        } else setTheme(next)
      }}
    >
      {dark ? <IconSun className="size-4" /> : <IconMoon className="size-4" />}
    </button>
  )
}

/**
 * The iii.dev header, as on every other page of the site: the same mark, the same links in the same order, with
 * Docs marked as the current section. The right side swaps the marketing CTA for the two things a docs reader
 * reaches for (search and Ask AI), then GitHub and the theme.
 */
export function DocsHeader({ stats: buildStats, sidebar }: { stats: CommunityStats; sidebar: SidebarProps }) {
  const { setSearchOpen, askOpen, setAskOpen } = useDocs()
  const stats = useLiveCommunityStats(buildStats)
  const mod = useModKey()
  const [menuOpen, setMenuOpen] = useState(false)
  const pathname = usePathname()
  // biome-ignore lint/correctness/useExhaustiveDependencies: close the drawer on navigation
  useEffect(() => setMenuOpen(false), [pathname])

  return (
    <header className="sticky top-0 z-40 border-b bg-background/80 backdrop-blur-xl backdrop-saturate-150">
      <div className="mx-auto flex h-14 max-w-[1440px] items-center gap-2 pr-3 pl-4 md:pr-4 md:pl-5">
        <SeasonalLink
          href="/"
          label="iii home"
          size={24}
          className={cn('mr-3 flex items-center rounded-md', focusRing)}
        >
          <NavLogo />
        </SeasonalLink>

        <DesktopNav
          community={communityLinks(stats)}
          current="Docs"
          hrefs={{ Docs: '/docs' }}
          caret={
            <Chevron
              direction="down"
              className="relative z-10 size-3 opacity-60 transition-transform duration-200 ease-out group-data-[popup-open]:-rotate-90"
            />
          }
        />

        <div className="ml-auto flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => setSearchOpen(true)}
            className={cn(
              'group hidden h-8 w-56 items-center gap-2 rounded-lg border border-foreground/[0.08] bg-foreground/[0.025] pr-1.5 pl-2.5 text-[13px] text-muted-foreground transition-colors hover:border-foreground/[0.14] hover:bg-foreground/[0.04] hover:text-foreground md:flex',
              focusRing,
            )}
          >
            <SearchGlyph className="opacity-70" />
            <span className="flex-1 text-left tracking-[-0.006em]">Search docs…</span>
            <Kbd>{mod}K</Kbd>
          </button>
          <button
            type="button"
            className={cn(iconButton, 'md:hidden')}
            aria-label="Search docs"
            onClick={() => setSearchOpen(true)}
          >
            <SearchGlyph className="size-4" />
          </button>
          <button
            type="button"
            onClick={() => setAskOpen(!askOpen)}
            aria-pressed={askOpen}
            className={cn(
              'group pressable flex h-8 items-center gap-1.5 rounded-lg border border-foreground/[0.08] pr-3 pl-2.5 font-medium text-[13px] text-foreground tracking-[-0.006em] transition-colors hover:border-foreground/[0.14] hover:bg-foreground/[0.04] aria-pressed:border-foreground/[0.18] aria-pressed:bg-foreground/[0.07]',
              focusRing,
            )}
          >
            <WandGlyph className="transition-transform duration-300 ease-(--motion-ease-out) group-hover:-rotate-12" />
            Ask AI
          </button>
          <StatLink
            href={links.github}
            label="GitHub stars"
            value={stats.stars}
            count={stats.starsCount}
            format="plain"
            icon={IconGitHub}
            star
          />
          {stats.stars ? null : (
            <a href={links.github} aria-label="iii on GitHub" className={cn(iconButton, 'hidden sm:flex')}>
              <IconGitHub className="size-4" />
            </a>
          )}
          <ThemeToggle />
          <Dialog.Root open={menuOpen} onOpenChange={setMenuOpen}>
            <Dialog.Trigger className={cn(iconButton, 'lg:hidden')} aria-label="Open docs navigation">
              <span aria-hidden className="flex w-4 flex-col gap-[5px]">
                <span className="h-[1.5px] rounded-full bg-current" />
                <span className="h-[1.5px] rounded-full bg-current" />
              </span>
            </Dialog.Trigger>
            <Dialog.Portal>
              <Dialog.Backdrop className="fixed inset-0 z-50 bg-background/60 backdrop-blur-sm transition-opacity duration-300 data-[ending-style]:opacity-0 data-[starting-style]:opacity-0" />
              <Dialog.Popup className="fixed inset-y-0 left-0 z-50 flex w-[min(320px,88vw)] flex-col border-r bg-background outline-none transition-transform duration-300 ease-(--motion-ease-out) data-[ending-style]:-translate-x-full data-[starting-style]:-translate-x-full">
                <Dialog.Title className="sr-only">Docs navigation</Dialog.Title>
                <DocsSidebar {...sidebar} className="flex-1 px-3 pt-4" />
              </Dialog.Popup>
            </Dialog.Portal>
          </Dialog.Root>
        </div>
      </div>
    </header>
  )
}
