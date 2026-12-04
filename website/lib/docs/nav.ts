import fs from 'node:fs'
import path from 'node:path'
import { DEV, DOCS_DIR, type DocPage, getPageByPath, pathToUrl, versionOfPath } from './source'

/**
 * Navigation, versions and redirects, read from `docs/docs.json` (the Mintlify config writers already edit and
 * `pin_docs.py` already rotates on release). The shapes below are the plain-data form the UI renders.
 */

export type NavPage = { type: 'page'; title: string; url: string; path: string; pageType?: string }
export type NavGroup = { type: 'group'; title: string; expanded: boolean; items: NavItem[] }
export type NavItem = NavPage | NavGroup

export type NavTab = { title: string; slug: string; url: string; items: NavItem[] }

export type Version = {
  /** `next`, `latest`, or an archive folder such as `0-19-0` */
  id: string
  /** `0.28.x` */
  label: string
  tag?: 'Next' | 'Latest'
  /** URL prefix under /docs: `/docs/next`, `/docs`, `/docs/0-19-0` */
  base: string
  tabs: NavTab[]
}

type RawGroup = { group: string; expanded?: boolean; pages: (string | RawGroup)[] }
type RawTab = { tab: string; groups?: RawGroup[]; pages?: (string | RawGroup)[] }
type RawVersion = { version: string; tag?: string; default?: boolean; tabs: RawTab[] }
type RawConfig = {
  redirects?: { source: string; destination: string }[]
  navigation: { versions: RawVersion[] }
}

const kebab = (s: string) =>
  s
    .toLowerCase()
    .replace(/&/g, 'and')
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')

function readConfig(): RawConfig {
  return JSON.parse(fs.readFileSync(path.join(DOCS_DIR, 'docs.json'), 'utf8'))
}

function toItem(entry: string | RawGroup): NavItem | undefined {
  if (typeof entry === 'string') {
    const page = getPageByPath(entry)
    if (!page) return undefined
    return {
      type: 'page',
      title: page.frontmatter.sidebarTitle ?? page.frontmatter.title,
      url: page.url,
      path: page.path,
      pageType: page.frontmatter.type,
    }
  }
  return {
    type: 'group',
    title: entry.group,
    // Mintlify opens groups unless `expanded: false`; nested groups start closed unless the reader is inside them.
    expanded: entry.expanded !== false,
    items: entry.pages.map(toItem).filter((i): i is NavItem => Boolean(i)),
  }
}

function firstUrl(items: NavItem[]): string | undefined {
  for (const item of items) {
    if (item.type === 'page') return item.url
    const nested = firstUrl(item.items)
    if (nested) return nested
  }
}

let cache: { versions: Version[]; redirects: { source: string; destination: string }[] } | undefined
let loadedAt = 0

function load() {
  if (cache && (!DEV || Date.now() - loadedAt < 1500)) return cache
  loadedAt = Date.now()
  const raw = readConfig()
  const versions = raw.navigation.versions.map((v): Version => {
    const firstPath = v.tabs.flatMap((t) => [...(t.groups ?? []), ...(t.pages ?? [])]).find(Boolean)
    const samplePath =
      typeof firstPath === 'string'
        ? firstPath
        : ((firstPath as RawGroup | undefined)?.pages.find((p) => typeof p === 'string') as string | undefined)
    const id = v.tag === 'Latest' || v.default ? 'latest' : samplePath ? versionOfPath(samplePath) : kebab(v.version)
    const tabs = v.tabs.map((t): NavTab => {
      const items = t.groups
        ? t.groups.map(toItem).filter((i): i is NavItem => Boolean(i))
        : (t.pages ?? []).map(toItem).filter((i): i is NavItem => Boolean(i))
      return { title: t.tab, slug: kebab(t.tab), url: firstUrl(items) ?? '/docs', items }
    })
    return {
      id,
      label: v.version,
      tag: v.tag === 'Next' || v.tag === 'Latest' ? v.tag : undefined,
      base: id === 'latest' ? '/docs' : `/docs/${id}`,
      tabs,
    }
  })
  cache = { versions, redirects: raw.redirects ?? [] }
  return cache
}

export function getVersions() {
  return load().versions
}

export function getVersion(id: string) {
  return load().versions.find((v) => v.id === id) ?? load().versions.find((v) => v.id === 'latest')!
}

export function getRedirects() {
  return load().redirects
}

function flatten(items: NavItem[], out: NavPage[] = []) {
  for (const item of items) {
    if (item.type === 'page') out.push(item)
    else flatten(item.items, out)
  }
  return out
}

/** The tab a page sits in, the group trail to it, and its neighbours in reading order. */
export function locate(page: DocPage) {
  const version = getVersion(page.version)
  for (const tab of version.tabs) {
    const trail = findTrail(tab.items, page.url)
    if (!trail) continue
    const flat = flatten(tab.items)
    const i = flat.findIndex((p) => p.url === page.url)
    return { version, tab, trail, prev: flat[i - 1], next: flat[i + 1] }
  }
  return { version, tab: undefined, trail: [] as string[], prev: undefined, next: undefined }
}

function findTrail(items: NavItem[], url: string, trail: string[] = []): string[] | undefined {
  for (const item of items) {
    if (item.type === 'page' && item.url === url) return trail
    if (item.type === 'group') {
      const found = findTrail(item.items, url, [...trail, item.title])
      if (found) return found
    }
  }
}

/**
 * The same page in another version, for the version switcher: `/docs/next/using-iii/workers` → `/docs/0-19-0/
 * using-iii/workers` if that file exists there, else the other version's first page.
 */
export function equivalentUrl(page: DocPage, target: Version) {
  const rest = page.version === 'latest' ? page.path : page.path.split('/').slice(1).join('/')
  const candidate = target.id === 'latest' ? rest : `${target.id}/${rest}`
  const found = getPageByPath(candidate)
  return found ? found.url : (target.tabs[0]?.url ?? pathToUrl(target.id === 'latest' ? 'index' : `${target.id}/index`))
}

let releaseDates: Map<string, string> | undefined

/**
 * When a docs version shipped, from its first entry in the changelog (`<Update label="0.26.0" description="November
 * 2026">`): `0.26.x` → `November 2026`. Undefined for versions the changelog never mentions.
 */
export function releasedOn(label: string) {
  if (!releaseDates) {
    releaseDates = new Map()
    const file = path.join(DOCS_DIR, 'changelog/index.mdx')
    const src = fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : ''
    // Newest first in the file, so the last entry seen for a minor is its first release (x.y.0, or the earliest
    // patch when the .0 was never logged)
    for (const m of src.matchAll(/<Update\s+label="(\d+\.\d+)\.\d+"\s+description="([^"]+)"/g)) {
      releaseDates.set(m[1], m[2])
    }
  }
  return releaseDates.get(label.replace(/\.x$/, ''))
}
