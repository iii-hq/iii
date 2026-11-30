import fs from 'node:fs'
import path from 'node:path'
import matter from 'gray-matter'

/**
 * The docs content layer. Everything is read from the repository's `docs/` folder, the same files Mintlify
 * served: MDX pages for every version, and `docs/docs.json` for navigation, versions and redirects. Nothing is
 * copied into the website, so writers keep editing `docs/next/*.mdx` and `docs.json` exactly as before, and the
 * release rotation (`.github/scripts/pin_docs.py`) keeps working.
 */

export const DOCS_DIR = path.resolve(process.cwd(), '../docs')
export const DOCS_BASE = '/docs'
export const REPO_EDIT_BASE = 'https://github.com/iii-hq/iii/edit/main/docs'

export type PageType = 'tutorial' | 'how-to' | 'reference' | 'explanation'

export type Frontmatter = {
  title: string
  description?: string
  sidebarTitle?: string
  type?: PageType
  owner?: string
}

export type DocPage = {
  /** path under docs/ without extension, as docs.json writes it: `next/using-iii/workers`, `index` */
  path: string
  /** absolute file path */
  file: string
  /** public URL: `/docs/next/using-iii/workers`, `/docs` */
  url: string
  /** route segments under /docs */
  slug: string[]
  /** the version this page belongs to (see nav.ts); `changelog/*` belongs to Latest */
  version: string
  frontmatter: Frontmatter
}

const SKIP_DIRS = new Set(['node_modules', 'scripts', 'assets', '.mintlify'])
const ARCHIVE_DIR = /^\d+-\d+-\d+$/

/** `next/foo/index` → `/docs/next/foo`, `index` → `/docs` */
export function pathToUrl(p: string) {
  const trimmed = p.replace(/(^|\/)index$/, '')
  return trimmed ? `${DOCS_BASE}/${trimmed}` : DOCS_BASE
}

/** Which version folder a docs path lives in: `next`, an archive like `0-19-0`, or `latest` (the root). */
export function versionOfPath(p: string) {
  const first = p.split('/')[0]
  if (first === 'next') return 'next'
  if (ARCHIVE_DIR.test(first)) return first
  return 'latest'
}

function walk(dir: string, out: string[]) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name.startsWith('.')) continue
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      if (!SKIP_DIRS.has(entry.name)) walk(full, out)
    } else if (entry.name.endsWith('.mdx')) {
      out.push(full)
    }
  }
}

let cache: { pages: DocPage[]; byUrl: Map<string, DocPage>; byPath: Map<string, DocPage> } | undefined
let loadedAt = 0

/** Production builds read the folder once. In dev, writers add and rename pages while the server runs. */
export const DEV = process.env.NODE_ENV === 'development'

function load() {
  if (cache && (!DEV || Date.now() - loadedAt < 1500)) return cache
  loadedAt = Date.now()
  const files: string[] = []
  walk(DOCS_DIR, files)
  const pages = files.map((file): DocPage => {
    const rel = path
      .relative(DOCS_DIR, file)
      .replace(/\\/g, '/')
      .replace(/\.mdx$/, '')
    const { data } = matter(fs.readFileSync(file, 'utf8'))
    const url = pathToUrl(rel)
    return {
      path: rel,
      file,
      url,
      slug: url === DOCS_BASE ? [] : url.slice(DOCS_BASE.length + 1).split('/'),
      version: versionOfPath(rel),
      frontmatter: { ...data, title: String(data.title ?? rel) } as Frontmatter,
    }
  })
  pages.sort((a, b) => a.path.localeCompare(b.path))
  cache = {
    pages,
    byUrl: new Map(pages.map((p) => [p.url, p])),
    byPath: new Map(pages.map((p) => [p.path, p])),
  }
  return cache
}

export function getPages() {
  return load().pages
}

export function getPageBySlug(slug: string[] | undefined) {
  const url = slug?.length ? `${DOCS_BASE}/${slug.map(decodeURIComponent).join('/')}` : DOCS_BASE
  return load().byUrl.get(url)
}

export function getPageByPath(p: string) {
  return load().byPath.get(p) ?? load().byPath.get(`${p}/index`)
}

export function readSource(page: DocPage) {
  return matter(fs.readFileSync(page.file, 'utf8'))
}
