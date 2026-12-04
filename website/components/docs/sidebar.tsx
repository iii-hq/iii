'use client'

import { Menu } from '@base-ui/react/menu'
import { AnimatePresence, motion } from 'motion/react'
import Link from 'next/link'
import { usePathname } from 'next/navigation'
import { type ComponentType, useEffect, useRef, useState } from 'react'
import {
  IconCode,
  IconDocument,
  IconRocket,
  IconRocket2,
  IconShieldDone,
  IconTag,
  IconTimeCircle,
} from '@/components/icons/iconly'
import type { NavItem } from '@/lib/docs/nav'
import { duration, easeOut } from '@/lib/motion'
import { cn } from '@/lib/utils'
import { Arrow, Chevron } from './chevron'
import { GroupIcon, PageIcon } from './page-icons'

type Icon = ComponentType<{ className?: string }>

export type SectionOption = { title: string; url: string; active: boolean }
export type VersionOption = { id: string; label: string; tag?: 'Next' | 'Latest'; url: string; released?: string }
export type SidebarProps = {
  sections: SectionOption[]
  versions: VersionOption[]
  currentVersion: string
  items: NavItem[]
  className?: string
}

/** What each docs.json tab holds, in a line. Titles not listed here show without a subtitle. */
const SECTION_META: Record<string, { label: string; hint: string; icon: Icon }> = {
  Docs: { label: 'Docs', hint: 'Learn iii', icon: IconDocument },
  Tutorials: { label: 'Tutorials', hint: 'Build an app', icon: IconRocket },
  'SDK & Engine Reference': { label: 'Reference', hint: 'SDKs and CLI', icon: IconCode },
  Changelog: { label: 'Changelog', hint: 'Release notes', icon: IconTimeCircle },
}
const sectionMeta = (title: string) => SECTION_META[title] ?? { label: title, hint: '', icon: IconDocument }
const short = (label: string) => `v${label.replace(/\.x$/, '')}`

const focusRing =
  'outline-none focus-visible:outline-2 focus-visible:outline-foreground focus-visible:outline-offset-[-2px]'

function Tick() {
  return (
    <svg viewBox="0 0 16 16" aria-hidden className="size-3.5 shrink-0 text-foreground" fill="none">
      <path d="M3.5 8.5l3 3 6-7" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
}

const popupClass =
  'origin-(--transform-origin) overflow-hidden rounded-xl border bg-popover text-popover-foreground shadow-[0_16px_40px_-16px_rgb(0_0_0/0.3)] outline-none transition-[opacity,scale,translate] duration-200 ease-(--motion-ease-out) data-[ending-style]:-translate-y-1 data-[ending-style]:scale-[0.97] data-[ending-style]:opacity-0 data-[starting-style]:-translate-y-1 data-[starting-style]:scale-[0.97] data-[starting-style]:opacity-0 dark:shadow-[0_16px_40px_-16px_rgb(0_0_0/0.7)]'

/**
 * The four parts of the docs, always on screen: one row each with its icon tile, the current one highlighted with
 * its tile filled. No menu to open.
 */
function SectionNav({ sections }: { sections: SectionOption[] }) {
  return (
    <nav aria-label="Sections" className="flex flex-col gap-0.5">
      {sections.map((s) => {
        const m = sectionMeta(s.title)
        return (
          <Link
            key={s.title}
            href={s.url}
            aria-current={s.active ? 'true' : undefined}
            className={cn(
              'group flex items-center gap-2.5 rounded-lg px-2.5 py-[7px] text-[14px] tracking-[-0.006em] transition-colors',
              s.active
                ? 'bg-foreground/[0.05] font-medium text-foreground'
                : 'text-muted-foreground hover:bg-foreground/[0.03] hover:text-foreground',
              focusRing,
            )}
          >
            <m.icon
              className={cn(
                'size-4 shrink-0 transition-colors duration-150',
                s.active ? 'text-foreground' : 'text-foreground/55 group-hover:text-foreground/80',
              )}
            />
            <span className="flex-1">{m.label}</span>
            <span
              className={cn(
                'text-[12px] text-muted-foreground transition-opacity',
                s.active ? 'opacity-100' : 'opacity-0 group-hover:opacity-100',
              )}
            >
              {m.hint}
            </span>
          </Link>
        )
      })}
    </nav>
  )
}

/**
 * The version, on its own under the sections: a field showing the tag icon, the number and its status (dot: green
 * Latest, amber Next, grey archived). Its menu leads with Latest and Next, each with a line on what it is, then
 * every earlier release on a month-by-month timeline.
 */
function VersionSelect({ versions, current }: { versions: VersionOption[]; current: string }) {
  const active = versions.find((v) => v.id === current) ?? versions[0]
  if (!active) return null
  const featured = [versions.find((v) => v.tag === 'Latest'), versions.find((v) => v.tag === 'Next')].filter(
    (v): v is VersionOption => Boolean(v),
  )
  const older = versions.filter((v) => !v.tag)
  const status = active.tag === 'Next' ? 'Upcoming' : active.tag === 'Latest' ? 'Stable' : 'Archived'

  return (
    <Menu.Root>
      <Menu.Trigger
        aria-label={`Docs version ${short(active.label)}, ${status}. Change version`}
        className={cn(
          'group flex h-9 w-full items-center gap-2.5 rounded-lg border border-foreground/[0.09] bg-background pr-2 pl-2.5 text-left shadow-[0_1px_2px_0_rgb(0_0_0/0.04)] transition-colors hover:border-foreground/[0.16] data-[popup-open]:border-foreground/[0.2] dark:bg-foreground/[0.03] dark:shadow-none',
          focusRing,
        )}
      >
        <IconTag className="size-[15px] text-foreground/70" />
        <span className="font-medium font-mono text-[13px] text-foreground">{short(active.label)}</span>
        <span className="flex items-center gap-1.5 text-[12.5px] text-muted-foreground">
          <StatusDot tag={active.tag} />
          {status}
        </span>
        <Chevron
          direction="down"
          className="ml-auto size-3.5 text-muted-foreground transition-transform duration-200 group-data-[popup-open]:-rotate-90"
        />
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Positioner sideOffset={6} align="start" className="z-50">
          <Menu.Popup className={cn(popupClass, 'w-(--anchor-width)')}>
            <div className="p-1">
              {featured.map((v) => (
                <Menu.Item
                  key={v.id}
                  render={<Link href={v.url} />}
                  className="flex cursor-default items-center gap-3 rounded-lg px-2 py-2 outline-none data-[highlighted]:bg-foreground/[0.05]"
                >
                  <span
                    className={cn(
                      'flex size-8 shrink-0 items-center justify-center rounded-lg',
                      v.tag === 'Next'
                        ? 'bg-[color-mix(in_oklch,var(--warn)_14%,transparent)] text-(--warn)'
                        : 'bg-[color-mix(in_oklch,var(--ok)_14%,transparent)] text-(--ok)',
                    )}
                  >
                    {v.tag === 'Next' ? <IconRocket2 className="size-4" /> : <IconShieldDone className="size-4" />}
                  </span>
                  <span className="flex min-w-0 flex-1 flex-col gap-px">
                    <span className="flex items-center gap-2">
                      <span className="font-medium text-[13.5px] text-foreground">
                        {v.tag === 'Next' ? 'Upcoming' : 'Stable'}
                      </span>
                      <span className="rounded-[5px] bg-foreground/[0.06] px-1.5 py-px font-mono text-[11.5px] text-muted-foreground">
                        {short(v.label)}
                      </span>
                    </span>
                    <span className="text-[12px] text-muted-foreground">
                      {v.tag === 'Next' ? 'In progress' : v.released ? `Released ${v.released}` : 'Current release'}
                    </span>
                  </span>
                  {v.id === current ? <Tick /> : null}
                </Menu.Item>
              ))}
            </div>
            {older.length ? (
              <div className="border-foreground/[0.07] border-t">
                <p className="px-3.5 pt-2.5 text-[11.5px] text-muted-foreground">Earlier versions</p>
                <div className="docs-scroll relative max-h-[min(300px,calc(var(--available-height)-220px))] overflow-y-auto px-3.5 pt-1.5 pb-2.5">
                  {/* The rule the month dots sit on: the same timeline as the changelog */}
                  <span
                    aria-hidden
                    className="absolute top-[18px] bottom-[18px] left-[17px] w-px bg-foreground/[0.09]"
                  />
                  {byMonth(older).map((group, gi) => (
                    <div key={group.month} className="relative grid grid-cols-[76px_1fr] items-start gap-2 py-[5px]">
                      <span className="flex items-center gap-2.5 pt-[5px] text-[11.5px] text-muted-foreground leading-none">
                        <span
                          aria-hidden
                          className={cn(
                            'size-[7px] shrink-0 rounded-full border border-popover ring-1',
                            group.versions.some((v) => v.id === current)
                              ? 'bg-foreground ring-foreground'
                              : 'bg-popover ring-foreground/25',
                          )}
                        />
                        {group.month}
                      </span>
                      <div className="flex flex-wrap gap-1">
                        {group.versions.map((v, vi) => (
                          <Menu.Item
                            key={v.id}
                            render={<Link href={v.url} />}
                            style={{ '--i': gi * 2 + vi } as React.CSSProperties}
                            className={cn(
                              'docs-chip flex h-6 cursor-default items-center rounded-md px-1.5 font-mono text-[12px] outline-none transition-colors',
                              v.id === current
                                ? 'bg-foreground text-background'
                                : 'bg-foreground/[0.05] text-foreground data-[highlighted]:bg-foreground/[0.12]',
                            )}
                          >
                            {short(v.label)}
                          </Menu.Item>
                        ))}
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            ) : null}
            <Menu.Item
              render={<Link href="/docs/changelog" />}
              className="flex cursor-default items-center gap-2 border-foreground/[0.07] border-t px-3.5 py-2.5 text-[12.5px] text-muted-foreground outline-none data-[highlighted]:bg-foreground/[0.04] data-[highlighted]:text-foreground"
            >
              <IconTimeCircle className="size-3.5" />
              <span className="flex-1">What changed in each release</span>
              <Arrow className="size-3" />
            </Menu.Item>
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  )
}

/** Older versions grouped by the month they shipped ("Jun 2026"), newest first; undated ones last as "Earlier". */
function byMonth(versions: VersionOption[]) {
  const groups: { month: string; versions: VersionOption[] }[] = []
  for (const v of versions) {
    const month = v.released ? v.released.replace(/^(\w{3})\w*/, '$1') : 'Earlier'
    const last = groups.at(-1)
    if (last && last.month === month) last.versions.push(v)
    else groups.push({ month, versions: [v] })
  }
  return groups
}

function StatusDot({ tag }: { tag?: 'Next' | 'Latest' }) {
  return (
    <span
      aria-hidden
      className={cn(
        'inline-block size-1.5 shrink-0 rounded-full',
        tag === 'Latest' && 'bg-(--ok)',
        tag === 'Next' && 'bg-(--warn)',
        !tag && 'bg-muted-foreground/50',
      )}
    />
  )
}

const contains = (items: NavItem[], url: string): boolean =>
  items.some((i) => (i.type === 'page' ? i.url === url : contains(i.items, url)))

function Collapse({ open, children }: { open: boolean; children: React.ReactNode }) {
  return (
    <AnimatePresence initial={false}>
      {open ? (
        <motion.div
          initial={{ height: 0, opacity: 0 }}
          animate={{ height: 'auto', opacity: 1 }}
          exit={{ height: 0, opacity: 0 }}
          transition={{ duration: duration.base, ease: easeOut }}
          className="overflow-hidden"
        >
          {children}
        </motion.div>
      ) : null}
    </AnimatePresence>
  )
}

function Group({
  item,
  depth,
  pathname,
}: {
  item: Extract<NavItem, { type: 'group' }>
  depth: number
  pathname: string
}) {
  const inside = contains(item.items, pathname)
  const [open, setOpen] = useState(item.expanded || inside)
  useEffect(() => {
    if (inside) setOpen(true)
  }, [inside])

  return (
    <li className={depth === 0 ? 'mt-5 first:mt-0' : undefined}>
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        aria-expanded={open}
        className={cn(
          'flex w-full items-center gap-2 rounded-lg px-2.5 text-left transition-colors',
          depth === 0
            ? 'py-1.5 font-medium text-[12px] text-muted-foreground uppercase tracking-[0.06em]'
            : 'py-[7px] text-[14px] text-muted-foreground tracking-[-0.006em] hover:text-foreground',
          focusRing,
        )}
      >
        {depth > 0 ? <GroupIcon title={item.title} className="size-[15px] shrink-0 text-foreground/45" /> : null}
        <span className="flex-1">{item.title}</span>
        <Chevron
          className={cn(
            'size-3.5 text-muted-foreground/80 transition-transform duration-200 ease-out',
            open && 'rotate-90',
          )}
        />
      </button>
      <Collapse open={open}>
        <Items items={item.items} depth={depth + 1} pathname={pathname} />
      </Collapse>
    </li>
  )
}

function Items({ items, depth, pathname }: { items: NavItem[]; depth: number; pathname: string }) {
  return (
    <ul
      className={cn(
        'flex flex-col gap-px',
        depth === 1 && 'mt-1',
        depth > 1 && 'ml-2.5 border-l border-foreground/[0.08] pl-1.5',
      )}
    >
      {items.map((item) =>
        item.type === 'page' ? (
          <li key={item.url}>
            <Link
              href={item.url}
              aria-current={item.url === pathname ? 'page' : undefined}
              className={cn(
                'group/item flex items-start gap-2.5 rounded-lg px-2.5 py-[7px] text-[14px] leading-5 tracking-[-0.006em] transition-colors',
                item.url === pathname
                  ? 'bg-foreground/[0.06] font-medium text-foreground'
                  : 'text-muted-foreground hover:text-foreground',
                focusRing,
              )}
            >
              <PageIcon
                path={item.path}
                className={cn(
                  'mt-[2.5px] size-[15px] shrink-0 transition-colors',
                  item.url === pathname ? 'text-foreground' : 'text-foreground/45 group-hover/item:text-foreground/75',
                )}
              />
              <span className="min-w-0">{item.title}</span>
            </Link>
          </li>
        ) : (
          <Group key={`g-${item.title}`} item={item} depth={depth} pathname={pathname} />
        ),
      )}
    </ul>
  )
}

/**
 * The docs sidebar: the four sections, the version select, then the current section's navigation from docs.json (each page with its icon). Keeps the active page in view on load and
 * fades at the edges while it scrolls.
 */
export function DocsSidebar({ sections, versions, currentVersion, items, className }: SidebarProps) {
  const pathname = usePathname()
  const ref = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const box = ref.current
    const active = box?.querySelector<HTMLElement>('[aria-current="page"]')
    if (!box || !active) return
    const b = box.getBoundingClientRect()
    const r = active.getBoundingClientRect()
    if (r.top < b.top + 40 || r.bottom > b.bottom - 40) active.scrollIntoView({ block: 'center' })
  }, [])

  return (
    <div className={cn('flex min-h-0 flex-col', className)}>
      <SectionNav sections={sections} />
      <div className="mt-4">
        <VersionSelect versions={versions} current={currentVersion} />
      </div>
      <div className="mt-4 h-px shrink-0 bg-foreground/[0.07]" />
      <div
        ref={ref}
        className="docs-scroll -mx-1 min-h-0 flex-1 overflow-y-auto px-1 pt-4 pb-8 [mask-image:linear-gradient(to_bottom,transparent,black_12px,black_calc(100%-32px),transparent)]"
      >
        <nav aria-label="Docs">
          <ul className="flex flex-col">
            {items.map((item) =>
              item.type === 'group' ? (
                <Group key={`g-${item.title}`} item={item} depth={0} pathname={pathname} />
              ) : (
                <li key={item.url}>
                  <Items items={[item]} depth={0} pathname={pathname} />
                </li>
              ),
            )}
          </ul>
        </nav>
      </div>
    </div>
  )
}
