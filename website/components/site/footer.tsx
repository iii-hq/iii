import { ArrowUpRightIcon } from 'lucide-react'
import type { ComponentType } from 'react'

import { assistantIcons } from '@/components/icons/assistants'
import {
  IconAndroid,
  IconApple,
  IconDiscord,
  IconGitHub,
  IconLinkedIn,
  IconTerminal,
  IconX,
} from '@/components/icons/iconly'
import { DOWNLOAD_CLICKED } from '@/lib/analytics'
import { downloads, type Platform } from '@/lib/download'
import { askAbout, links } from '@/lib/site'
import { cn } from '@/lib/utils'
import { AlphaTag } from './alpha-tag'
import { Logo } from './logo'
import { TrackedLink } from './tracked-link'

type Icon = ComponentType<{ className?: string }>
type Item = {
  label: string
  href: string
  icon?: Icon
  external?: boolean
  /** A way to get iii: tracked as download_clicked from the footer. */
  platform?: Platform
  /** Tagged Alpha after the label. */
  alpha?: boolean
}

const rowClass =
  'group/link flex min-h-9 items-center gap-2.5 rounded-md text-[14px] text-foreground/75 outline-none transition-colors hover:text-foreground focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-4'

/**
 * Footer: brand and the big pixel mark on the left, four link columns on the right (product, app downloads,
 * community, assistants that can read llms.txt), and a legal row. Same destinations as iii.dev's footer plus the nav's.
 */
/** `container` replaces the default 1240px column so a wider page (the landing) lines its footer up. */
export function Footer({ container }: { container?: string } = {}) {
  const columns: { title: string; items: Item[] }[] = [
    {
      title: 'Product',
      items: [
        { label: 'Docs', href: links.docs },
        { label: 'Quickstart', href: links.quickstart },
        { label: 'Worker registry', href: links.registry },
        { label: 'Roadmap', href: links.roadmap },
        { label: 'Benchmarks', href: links.benchmarks },
        { label: 'Manifesto', href: links.manifesto },
        { label: 'Blog', href: links.blog },
      ],
    },
    {
      title: 'Download',
      items: [
        { label: 'CLI', href: links.install, icon: IconTerminal, platform: 'cli' },
        { label: 'macOS', href: downloads.mac.href, icon: IconApple, platform: 'mac', alpha: true },
        { label: 'iOS', href: downloads.ios.href, icon: IconApple, external: true, platform: 'ios', alpha: true },
        {
          label: 'Android',
          href: downloads.android.href,
          icon: IconAndroid,
          external: true,
          platform: 'android',
          alpha: true,
        },
      ],
    },
    {
      title: 'Community',
      items: [
        { label: 'GitHub', href: links.github, icon: IconGitHub, external: true },
        { label: 'Discord', href: links.discord, icon: IconDiscord, external: true },
        { label: 'Twitter / X', href: links.x, icon: IconX, external: true },
        { label: 'LinkedIn', href: links.linkedin, icon: IconLinkedIn, external: true },
      ],
    },
    {
      title: 'Ask about iii',
      items: askAbout.map((a) => ({ label: a.label, href: a.href, icon: assistantIcons[a.id], external: true })),
    },
  ]

  return (
    <footer className="border-t">
      <div className={cn(container ?? 'mx-auto max-w-[1240px] px-5 sm:px-6 md:px-5', 'pt-14 md:pt-16')}>
        <div className="grid gap-12 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.8fr)] lg:gap-12 xl:grid-cols-[minmax(0,1fr)_minmax(0,1.4fr)] xl:gap-20">
          <div className="flex flex-col">
            <a
              href="#hero"
              aria-label="iii, back to top"
              className="inline-flex w-fit items-center rounded-sm outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-4"
            >
              <Logo className="h-7 text-foreground" />
            </a>
            <p className="mt-4 max-w-[320px] text-pretty text-[15px] text-muted-foreground leading-relaxed">
              A next-generation software system. One primitive: Functions you call and observe.
            </p>
            <p className="mt-2 font-sans text-[12px] text-muted-foreground">
              Pronounced <span className="text-foreground/80">&quot;three eye&quot;</span>
            </p>
          </div>

          {/* Columns take their content's width, so a label with an Alpha tag is not cut off in a narrow one. */}
          <nav
            aria-label="Footer"
            className="grid grid-cols-[auto_auto] gap-x-4 gap-y-10 sm:grid-cols-[repeat(4,auto)] sm:gap-x-6 xl:gap-x-8"
          >
            {columns.map((column) => (
              <div key={column.title} className="min-w-0">
                <h3 className="mb-3 font-medium font-sans text-[12px] text-muted-foreground uppercase tracking-[0.08em]">
                  {column.title}
                </h3>
                <ul className="flex flex-col">
                  {column.items.map((item) => (
                    // The CLI and the Mac app are never offered on a phone or tablet: a coarse pointer that can't hover.
                    <li
                      key={item.label}
                      className={cn(
                        (item.platform === 'mac' || item.platform === 'cli') &&
                          '[@media(hover:none)_and_(pointer:coarse)]:hidden',
                      )}
                    >
                      <FooterLink item={item} />
                    </li>
                  ))}
                </ul>
              </div>
            ))}
          </nav>
        </div>

        <div className="mt-12 flex items-center border-t py-5 font-sans text-[12px] text-muted-foreground">
          <p className="flex items-center gap-1.5">
            © {new Date().getFullYear()} Motia LLC
            <span aria-hidden>·</span>
            <a
              href={links.privacy}
              className="rounded-sm underline-offset-4 transition-colors hover:text-foreground hover:underline focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-4"
            >
              Privacy
            </a>
          </p>
        </div>
      </div>
    </footer>
  )
}

function FooterLink({ item }: { item: Item }) {
  const props = {
    href: item.href,
    className: rowClass,
    ...(item.external ? { target: '_blank', rel: 'noopener noreferrer' } : {}),
  }
  const body = (
    <>
      {item.icon ? (
        <item.icon className="size-4 shrink-0 text-muted-foreground transition-colors group-hover/link:text-foreground" />
      ) : null}
      <span className="truncate">{item.label}</span>
      {item.alpha ? <AlphaTag className="-ml-1" /> : null}
      {item.external ? (
        <ArrowUpRightIcon
          aria-hidden
          className="ml-auto size-3 shrink-0 -translate-x-1 text-muted-foreground opacity-0 transition-[opacity,translate] duration-150 group-hover/link:translate-x-0 group-hover/link:opacity-100 motion-reduce:transition-none"
        />
      ) : null}
    </>
  )
  return item.platform ? (
    <TrackedLink {...props} event={DOWNLOAD_CLICKED} params={{ platform: item.platform, location: 'footer' }}>
      {body}
    </TrackedLink>
  ) : (
    <a {...props}>{body}</a>
  )
}
