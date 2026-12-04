/**
 * Everything the docs need besides the pages themselves, written to public/docs/ (gitignored) so `next dev` and
 * the static export serve the same files:
 *
 *   /docs/<page>.md              Markdown twin of every page (agents, "Copy page", "Open in Claude")
 *   /docs/llms.txt               index of the Latest docs for AI readers
 *   /docs/llms-full.txt          every Latest page in one file
 *   /docs/sitemap.xml            every Latest and Next navigation page (robots.txt names it, as it did for Mintlify)
 *   /docs/_search/<version>.json search records (page + section) for the ⌘K palette
 *   /docs/_ai/<version>.json     section chunks the Ask iii worker retrieves from (website/docs-ai)
 *   /docs/<media>                images and videos referenced by the MDX, copied from docs/
 *
 * Run before `next dev` and `next build` (see package.json).
 */
import fs from "node:fs"
import path from "node:path"
import { mdPath, SITE_ORIGIN } from "../lib/docs/constants"
import { pageMarkdown } from "../lib/docs/markdown"
import { getVersions, type NavItem } from "../lib/docs/nav"
import { DOCS_DIR, type DocPage, getPages } from "../lib/docs/source"

const OUT = path.resolve(process.cwd(), "public/docs")
const MEDIA = /\.(png|jpe?g|gif|svg|webp|avif|ico|mp4|webm|mov)$/i
const started = Date.now()

fs.rmSync(OUT, { recursive: true, force: true })
fs.mkdirSync(OUT, { recursive: true })

const write = (rel: string, body: string) => {
  const file = path.join(OUT, rel)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, body)
}

// 1. Media, at the same path under /docs as under docs/
let media = 0
const copyMedia = (dir: string) => {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name.startsWith(".")) continue
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) copyMedia(full)
    else if (MEDIA.test(entry.name)) {
      const dest = path.join(OUT, path.relative(DOCS_DIR, full))
      fs.mkdirSync(path.dirname(dest), { recursive: true })
      fs.copyFileSync(full, dest)
      media++
    }
  }
}
copyMedia(DOCS_DIR)

// 2. Markdown twins, search records, AI chunks
type SearchRecord = {
  id: string
  url: string
  title: string
  section: string | null
  text: string
  /** breadcrumb: tab › group */
  crumbs: string
  type?: string
}
type Chunk = { id: string; url: string; title: string; section: string | null; text: string }

const versions = getVersions()
const crumbsByUrl = new Map<string, string>()
for (const version of versions) {
  for (const tab of version.tabs) {
    const walk = (items: NavItem[], trail: string[]) => {
      for (const item of items) {
        if (item.type === "page") crumbsByUrl.set(item.url, trail.join(" › "))
        else walk(item.items, [...trail, item.title])
      }
    }
    walk(tab.items, [tab.title])
  }
}

const search = new Map<string, SearchRecord[]>()
const chunks = new Map<string, Chunk[]>()
const markdownByUrl = new Map<string, string>()
const failures: string[] = []

for (const page of getPages()) {
  let md: ReturnType<typeof pageMarkdown>
  try {
    md = pageMarkdown(page)
  } catch (err) {
    failures.push(`${page.path}.mdx: ${(err as Error).message.split("\n")[0]}`)
    continue
  }
  write(mdPath(page.url).slice("/docs/".length), md.markdown)
  markdownByUrl.set(page.url, md.markdown)

  const recs = search.get(page.version) ?? []
  const crumbs = crumbsByUrl.get(page.url) ?? ""
  const title = page.frontmatter.title
  recs.push({
    id: page.url,
    url: page.url,
    title,
    section: null,
    text: String(page.frontmatter.description ?? md.sections[0]?.text ?? "").slice(0, 240),
    crumbs,
    type: page.frontmatter.type,
  })
  for (const s of md.sections) {
    if (!s.anchor || !s.heading) continue
    recs.push({
      id: `${page.url}#${s.anchor}`,
      url: `${page.url}#${s.anchor}`,
      title,
      section: s.heading,
      text: s.text.slice(0, 240),
      crumbs,
    })
  }
  search.set(page.version, recs)

  const list = chunks.get(page.version) ?? []
  for (const s of md.sections) {
    if (!s.markdown) continue
    list.push({
      id: `${page.url}#${s.anchor ?? ""}`,
      url: s.anchor ? `${page.url}#${s.anchor}` : page.url,
      title,
      section: s.heading,
      text: s.markdown.slice(0, 8000),
    })
  }
  chunks.set(page.version, list)
}

for (const version of versions) {
  write(`_search/${version.id}.json`, JSON.stringify(search.get(version.id) ?? []))
  write(
    `_ai/${version.id}.json`,
    JSON.stringify({ version: version.id, label: version.label, chunks: chunks.get(version.id) ?? [] }),
  )
}

// 3. llms.txt and llms-full.txt for the Latest docs
const latest = versions.find((v) => v.id === "latest")
const pagesByUrl = new Map(getPages().map((p) => [p.url, p] as const))
if (latest) {
  const lines = [
    "# iii documentation",
    "",
    `> Docs for iii ${latest.label}. Every page is also available as Markdown at its URL plus \`.md\`. Upcoming (unreleased) docs live under ${SITE_ORIGIN}/docs/next.`,
    "",
  ]
  const full: string[] = []
  const describe = (p?: DocPage) =>
    p?.frontmatter.description ? `: ${String(p.frontmatter.description).replace(/\s+/g, " ").trim()}` : ""
  for (const tab of latest.tabs) {
    lines.push(`## ${tab.title}`, "")
    const walk = (items: NavItem[]) => {
      for (const item of items) {
        if (item.type === "group") {
          walk(item.items)
          continue
        }
        lines.push(`- [${item.title}](${SITE_ORIGIN}${mdPath(item.url)})${describe(pagesByUrl.get(item.url))}`)
        const md = markdownByUrl.get(item.url)
        if (md) full.push(`<!-- ${SITE_ORIGIN}${item.url} -->\n\n${md.trim()}`)
      }
    }
    walk(tab.items)
    lines.push("")
  }
  write("llms.txt", lines.join("\n"))
  write("llms-full.txt", full.join("\n\n---\n\n"))
}

// 4. sitemap.xml at the URL Mintlify served it from. Archived versions are noindex (see the docs page's
// generateMetadata), so only Latest and Next pages are listed.
const sitemapUrls = new Set<string>()
for (const version of versions.filter((v) => v.id === "latest" || v.id === "next")) {
  const walk = (items: NavItem[]) => {
    for (const item of items) {
      if (item.type === "group") walk(item.items)
      else sitemapUrls.add(item.url)
    }
  }
  for (const tab of version.tabs) walk(tab.items)
}
const sitemapEntries = [...sitemapUrls].map((url) => `  <url>\n    <loc>${SITE_ORIGIN}${url}</loc>\n  </url>`)
write(
  "sitemap.xml",
  [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">',
    ...sitemapEntries,
    "</urlset>",
    "",
  ].join("\n"),
)

for (const f of failures) console.error(`docs data: ✗ ${f}`)
const records = [...search.values()].reduce((n, r) => n + r.length, 0)
console.log(
  `docs data: ${markdownByUrl.size} .md twins, ${records} search records, ${versions.length} versions, ${media} media files in ${((Date.now() - started) / 1000).toFixed(1)}s`,
)
if (failures.length) process.exit(1)
