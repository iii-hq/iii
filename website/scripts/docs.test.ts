import assert from "node:assert/strict"
import fs from "node:fs"
import path from "node:path"
import test from "node:test"
import remarkMdx from "remark-mdx"
import remarkParse from "remark-parse"
import { unified } from "unified"
import { DOCS_COMPONENTS, mdPath } from "../lib/docs/constants"
import { pageMarkdown } from "../lib/docs/markdown"
import { equivalentUrl, getVersion, getVersions, locate } from "../lib/docs/nav"
import { normalizeSource, remarkCodeMeta, remarkResolveLinks } from "../lib/docs/remark"
import { getPageByPath, getPageBySlug, pathToUrl, versionOfPath } from "../lib/docs/source"

// biome-ignore lint/suspicious/noExplicitAny: mdast
const run = (md: string, plugin: any, options?: unknown): any => {
  const p = unified().use(remarkParse).use(remarkMdx).use(plugin, options)
  return p.runSync(p.parse(md))
}

test("every component docs:check allows is implemented by the MDX component map", () => {
  const map = fs.readFileSync(path.join(import.meta.dirname, "../components/docs/mdx/index.tsx"), "utf8")
  const body = map.slice(map.indexOf("export const mdxComponents"))
  for (const name of DOCS_COMPONENTS)
    assert.match(body, new RegExp(`\\b${name}[,:]`), `<${name}> is allowed but not mapped`)
})

test("URLs keep the shape Mintlify served", () => {
  assert.equal(pathToUrl("index"), "/docs")
  assert.equal(pathToUrl("next/index"), "/docs/next")
  assert.equal(pathToUrl("next/understanding-iii/index"), "/docs/next/understanding-iii")
  assert.equal(pathToUrl("0-19-0/using-iii/functions"), "/docs/0-19-0/using-iii/functions")
  assert.equal(mdPath("/docs"), "/docs/index.md")
  assert.equal(mdPath("/docs/next/install"), "/docs/next/install.md")
  assert.equal(versionOfPath("changelog/index"), "latest")
  assert.equal(versionOfPath("0-19-0/install"), "0-19-0")
})

test("normalizeSource turns autolinks MDX rejects into links, but not inside code", () => {
  const out = normalizeSource("see <https://workers.iii.dev/>.\n\n```text\n<https://keep.me>\n```\n")
  assert.match(out, /\[https:\/\/workers\.iii\.dev\/\]\(https:\/\/workers\.iii\.dev\/\)/)
  assert.match(out, /<https:\/\/keep\.me>/)
})

test('code fence meta: filename titles, title="", line ranges, rust,no_run, mermaid', () => {
  const tree = run(
    '```typescript src/index.ts {4-11}\nx\n```\n\n```yaml title="config.yaml"\ny\n```\n\n```rust,no_run\nz\n```\n\n```mermaid\nflowchart LR\n```\n',
    remarkCodeMeta,
  )
  const [a, b, c, d] = tree.children
  assert.equal(a.lang, "typescript")
  assert.equal(a.meta, 'title="src/index.ts" {4-11}')
  assert.equal(b.meta, 'title="config.yaml"')
  assert.equal(c.lang, "rust")
  assert.equal(d.type, "mdxJsxFlowElement")
  assert.equal(d.name, "Mermaid")
})

test("links resolve against the source file, as writers see them", () => {
  const resolve = (href: string, pagePath: string) => {
    const tree = run(`[x](${href})`, remarkResolveLinks, { pagePath })
    return tree.children[0].children[0].url
  }
  assert.equal(resolve("./install", "next/quickstart"), "/docs/next/install")
  assert.equal(
    resolve("../using-iii/workers#add-a-worker", "next/how-to/schedule-cron-task"),
    "/docs/next/using-iii/workers#add-a-worker",
  )
  assert.equal(resolve("./engine", "next/understanding-iii/index"), "/docs/next/understanding-iii/engine")
  assert.equal(resolve("/next/reference/filters", "next/quickstart"), "/docs/next/reference/filters")
  assert.equal(resolve("./", "next/understanding-iii/index"), "/docs/next/understanding-iii")
  assert.equal(resolve("https://iii.dev/blog", "next/quickstart"), "https://iii.dev/blog")
  assert.equal(resolve("#local", "next/quickstart"), "#local")
})

test("Card hrefs (JSX attributes) resolve the same way", () => {
  const tree = run('<Card title="x" href="./install" />', remarkResolveLinks, { pagePath: "next/index" })
  assert.equal(tree.children[0].attributes.find((a: { name: string }) => a.name === "href").value, "/docs/next/install")
})

test("docs.json versions: Next and Latest first, archives after, each with tabs", () => {
  const versions = getVersions()
  assert.equal(versions[0].tag, "Next")
  assert.equal(versions[0].base, "/docs/next")
  assert.equal(versions[1].tag, "Latest")
  assert.equal(versions[1].base, "/docs")
  assert.ok(versions.length > 2)
  for (const v of versions) assert.ok(v.tabs.length > 0, `${v.label} has no tabs`)
})

test("a page knows its tab, group trail, neighbours, and its twin in other versions", () => {
  const page = getPageByPath("next/using-iii/functions")
  assert.ok(page)
  const { tab, trail, prev, next } = locate(page)
  assert.equal(tab?.title, "Docs")
  assert.deepEqual(trail, ["Using iii"])
  assert.ok(prev && next)
  assert.equal(equivalentUrl(page, getVersion("latest")), "/docs/using-iii/functions")
  assert.equal(getPageBySlug(["next", "using-iii", "functions"])?.path, "next/using-iii/functions")
  assert.equal(getPageBySlug([])?.path, "index")
})

test("Markdown twins: title, description, absolute links, and section anchors that match the page", () => {
  const page = getPageByPath("next/using-iii/functions")
  assert.ok(page)
  const { markdown, sections } = pageMarkdown(page)
  assert.match(markdown, /^# Functions\n\n> /)
  assert.doesNotMatch(markdown, /\]\(\.\.?\//, "relative links left in the twin")
  assert.doesNotMatch(markdown, /\{\/\*/, "writer comments leaked into the twin")
  assert.ok(sections.some((s) => s.anchor === "register-a-function"))
  for (const s of sections) assert.doesNotMatch(s.text, /NameType/, "table cells run together")
})
