import fs from 'node:fs'
import type { Metadata } from 'next'
import Link from 'next/link'
import { notFound } from 'next/navigation'
import { Chevron } from '@/components/docs/chevron'
import { DocsHeader } from '@/components/docs/header'
import { mdxComponents } from '@/components/docs/mdx'
import { PageActions } from '@/components/docs/page-actions'
import { DocsSidebar, type SidebarProps } from '@/components/docs/sidebar'
import { MobileToc, Toc } from '@/components/docs/toc'
import { getCommunityStats } from '@/lib/community'
import { compilePage } from '@/lib/docs/mdx'
import { equivalentUrl, getVersions, locate, releasedOn } from '@/lib/docs/nav'
import { DEV, getPageBySlug, getPages, REPO_EDIT_BASE, readSource } from '@/lib/docs/source'
import { cn } from '@/lib/utils'

type Props = { params: Promise<{ slug?: string[] }> }

export const dynamicParams = false

export function generateStaticParams() {
  return getPages().map((p) => ({ slug: p.slug }))
}

export async function generateMetadata({ params }: Props): Promise<Metadata> {
  const { slug } = await params
  const page = getPageBySlug(slug)
  if (!page) return {}
  const archived = page.version !== 'latest' && page.version !== 'next'
  return {
    title: page.url === '/docs' ? { absolute: 'iii docs' } : page.frontmatter.title,
    description: page.frontmatter.description,
    alternates: { canonical: page.url },
    openGraph: { title: page.frontmatter.title, description: page.frontmatter.description, url: page.url },
    robots: archived ? { index: false, follow: true } : undefined,
  }
}

export default async function DocsPage({ params }: Props) {
  const { slug } = await params
  const page = getPageBySlug(slug)
  if (!page) notFound()

  const { content: source } = readSource(page)
  let compiled: Awaited<ReturnType<typeof compilePage>>
  try {
    compiled = await compilePage(page)
  } catch (err) {
    // In dev, a writer mid-edit gets the file and line instead of a stack trace; a build still fails loudly
    if (!DEV) throw err
    const e = err as { message?: string; line?: number; column?: number }
    const raw = fs.readFileSync(page.file, 'utf8')
    const line = e.line ? e.line + raw.slice(0, Math.max(0, raw.indexOf(source))).split('\n').length - 1 : undefined
    compiled = {
      toc: [],
      Content: () => (
        <div
          role="alert"
          className="rounded-xl border border-(--fail) bg-[color-mix(in_oklch,var(--fail)_6%,transparent)] p-5 font-mono text-[13px]"
        >
          <p className="mb-2! font-semibold text-(--fail)">This page doesn't compile</p>
          <p className="mb-2! text-foreground">
            docs/{page.path}.mdx{line ? `:${line}${e.column ? `:${e.column}` : ''}` : ''}
          </p>
          <p className="mb-0! whitespace-pre-wrap text-muted-foreground">{e.message?.split('\n')[0]}</p>
        </div>
      ),
    }
  }
  const { Content, toc } = compiled
  const { version, tab, trail, prev, next } = locate(page)
  const versions = getVersions()
  const latest = versions.find((v) => v.id === 'latest')
  const stats = await getCommunityStats()
  const editUrl = `${REPO_EDIT_BASE}/${page.path}.mdx`
  const archived = version.id !== 'latest' && version.id !== 'next'
  const isChangelog = tab?.title === 'Changelog'
  const sidebar: SidebarProps = {
    sections: version.tabs.map((t) => ({ title: t.title, url: t.url, active: t === tab })),
    versions: versions.map((v) => ({
      id: v.id,
      label: v.label,
      tag: v.tag,
      url: equivalentUrl(page, v),
      released: releasedOn(v.label),
    })),
    currentVersion: version.id,
    items: tab?.items ?? version.tabs[0]?.items ?? [],
  }
  const crumbs = [tab?.title === 'SDK & Engine Reference' ? 'Reference' : tab?.title, ...trail].filter(
    Boolean,
  ) as string[]
  const short = (label: string) => `v${label.replace(/\.x$/, '')}`

  return (
    // A real element, not a fragment: Next measures the page's top-level nodes to decide whether to scroll to the top
    // on navigation, and the sticky header alone always reads as "already in view", so pages kept the old scroll
    <div>
      <DocsHeader stats={stats} sidebar={sidebar} />

      <div className="docs-shell mx-auto grid max-w-[1440px] grid-cols-1 lg:grid-cols-[284px_minmax(0,1fr)] xl:grid-cols-[284px_minmax(0,1fr)_260px]">
        <aside className="sticky top-14 hidden h-[calc(100dvh-3.5rem)] lg:block">
          <DocsSidebar {...sidebar} className="h-full pt-7 pr-4 pl-5" />
        </aside>

        <main className="min-w-0 px-5 pt-7 pb-24 sm:px-8 lg:px-10 lg:pt-9">
          <div className={cn('mx-auto', isChangelog ? 'max-w-[820px]' : 'max-w-[740px]')}>
            {archived || version.id === 'next' ? (
              <p className="mb-7 flex flex-wrap items-center gap-x-2 gap-y-1 rounded-lg border border-foreground/[0.08] bg-foreground/[0.025] px-3 py-2 text-[13px] text-muted-foreground tracking-[-0.003em]">
                <span className="rounded-[5px] bg-foreground px-1.5 py-px font-medium text-[11px] text-background">
                  {version.id === 'next' ? 'Upcoming' : 'Archived'}
                </span>
                <span>
                  {version.id === 'next'
                    ? `Docs for ${short(version.label)}, the upcoming release.`
                    : `Docs for ${short(version.label)}, an older release.`}
                </span>
                {latest ? (
                  <Link
                    href={equivalentUrl(page, latest)}
                    className="ml-auto font-medium text-foreground underline-offset-4 hover:underline"
                  >
                    Stable is {short(latest.label)} →
                  </Link>
                ) : null}
              </p>
            ) : null}

            {crumbs.length ? (
              <nav
                aria-label="Breadcrumb"
                className="mb-3 flex flex-wrap items-center gap-1 text-[13.5px] tracking-[-0.006em]"
              >
                {crumbs.map((c, i) => (
                  <span key={`${c}-${i}`} className="flex items-center gap-1">
                    <span className={i === crumbs.length - 1 ? 'text-foreground' : 'text-muted-foreground'}>{c}</span>
                    {i < crumbs.length - 1 ? <Chevron className="size-3 text-muted-foreground/70" /> : null}
                  </span>
                ))}
              </nav>
            ) : null}

            <header className="mb-10">
              <div className="flex items-start gap-6">
                <h1 className="docs-title flex-1">{page.frontmatter.title}</h1>
                <div className="mt-1.5 hidden sm:block">
                  <PageActions url={page.url} title={page.frontmatter.title} editUrl={editUrl} />
                </div>
              </div>
              {page.frontmatter.description ? <p className="docs-lead mt-4">{page.frontmatter.description}</p> : null}
              {/* Below xl the right rail is gone: its contents and the page actions come up here, under the lead */}
              <div className="mt-6 flex flex-col gap-3 xl:hidden">
                <div className="self-start sm:hidden">
                  <PageActions url={page.url} title={page.frontmatter.title} editUrl={editUrl} />
                </div>
                {toc.length > 1 ? <MobileToc toc={toc} /> : null}
              </div>
            </header>

            <article className="docs-prose">
              <Content components={mdxComponents} />
            </article>

            {prev || next ? (
              <nav
                aria-label="Pages"
                className="mt-16 grid gap-3 border-t border-foreground/[0.08] pt-8 sm:grid-cols-2"
              >
                {prev ? (
                  <Link
                    href={prev.url}
                    className="group/pn flex flex-col gap-1 rounded-xl px-1 py-2 outline-none focus-visible:outline-2 focus-visible:outline-foreground"
                  >
                    <span className="flex items-center gap-1.5 text-[13px] text-muted-foreground">
                      <Chevron className="size-3 rotate-180 transition-transform group-hover/pn:-translate-x-0.5" />{' '}
                      Previous
                    </span>
                    <span className="font-medium text-[15.5px] text-foreground tracking-[-0.011em] underline-offset-4 group-hover/pn:underline">
                      {prev.title}
                    </span>
                  </Link>
                ) : (
                  <span />
                )}
                {next ? (
                  <Link
                    href={next.url}
                    className="group/pn flex flex-col items-end gap-1 rounded-xl px-1 py-2 text-right outline-none focus-visible:outline-2 focus-visible:outline-foreground"
                  >
                    <span className="flex items-center gap-1.5 text-[13px] text-muted-foreground">
                      Next <Chevron className="size-3 transition-transform group-hover/pn:translate-x-0.5" />
                    </span>
                    <span className="font-medium text-[15.5px] text-foreground tracking-[-0.011em] underline-offset-4 group-hover/pn:underline">
                      {next.title}
                    </span>
                  </Link>
                ) : null}
              </nav>
            ) : null}
          </div>
        </main>

        <aside className="docs-rail sticky top-14 hidden h-[calc(100dvh-3.5rem)] xl:block">
          <Toc toc={toc} url={page.url} title={page.frontmatter.title} editUrl={editUrl} />
        </aside>
      </div>
    </div>
  )
}
