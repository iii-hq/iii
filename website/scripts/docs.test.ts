import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import fs from "node:fs"
import path from "node:path"
import test from "node:test"
import { pathToFileURL } from "node:url"
import remarkMdx from "remark-mdx"
import remarkParse from "remark-parse"
import { unified } from "unified"
import { DOCS_COMPONENTS, mdPath } from "../lib/docs/constants"
import { pageMarkdown } from "../lib/docs/markdown"
import { equivalentUrl, getVersion, getVersions, locate } from "../lib/docs/nav"
import { normalizeSource, remarkCodeMeta, remarkResolveLinks } from "../lib/docs/remark"
import { DOCS_DIR, type DocPage, getPageByPath, getPageBySlug, pathToUrl, versionOfPath } from "../lib/docs/source"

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
  assert.equal(resolve("https://iii.dev/docs", "next/quickstart"), "/docs")
  assert.equal(resolve("https://iii.dev/docs/install.md#linux", "next/quickstart"), "/docs/install.md#linux")
  assert.equal(resolve("https://iii.dev/docs-ai", "next/quickstart"), "https://iii.dev/docs-ai")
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

test("normalizeSource follows CommonMark fences: tildes, longer runs, and only a matching fence closes", () => {
  const tilde = normalizeSource("~~~text\n<https://keep.me>\n~~~\n<https://link.me>\n")
  assert.match(tilde, /^~~~text\n<https:\/\/keep\.me>\n~~~\n\[https:\/\/link\.me\]/)
  const four = normalizeSource("````md\n```\n<https://keep.me>\n```\n````\n<https://link.me>\n")
  assert.match(four, /<https:\/\/keep\.me>/)
  assert.match(four, /\[https:\/\/link\.me\]/)
  const mixed = normalizeSource("```\n~~~\n<https://keep.me>\n```\n")
  assert.match(mixed, /<https:\/\/keep\.me>/)
})

/** A throwaway page under docs/next, removed after the test */
function withTempPage(body: string, fn: (page: DocPage) => Promise<void> | void) {
  const file = path.join(DOCS_DIR, "next", `__test-${process.pid}.mdx`)
  fs.writeFileSync(file, `---\ntitle: "T"\ndescription: "D"\n---\n\n${body}`)
  const page: DocPage = {
    path: `next/__test-${process.pid}`,
    file,
    url: `/docs/next/__test-${process.pid}`,
    slug: ["next", `__test-${process.pid}`],
    version: "next",
    frontmatter: { title: "T", description: "D" },
  }
  return Promise.resolve(fn(page)).finally(() => fs.rmSync(file, { force: true }))
}

test("Markdown twins make reference definitions and JSX hrefs absolute", () =>
  withTempPage(
    'See [Install][install].\n\n[install]: ./install\n\n<Card title="x" href="./quickstart" />\n',
    (page) => {
      const { markdown } = pageMarkdown(page)
      assert.match(markdown, /\[install\]: https:\/\/iii\.dev\/docs\/next\/install/)
      assert.match(markdown, /href="https:\/\/iii\.dev\/docs\/next\/quickstart"/)
    },
  ))

test("section anchors match the rendered ids, nested headings counted; agents-only headings stay out of the TOC", () =>
  withTempPage(
    '> ## Setup\n\n## Setup\n\nRoot setup.\n\n<Visibility for="agents">\n\n## Agent notes\n\n</Visibility>\n\n<Visibility for="humans">\n\n## People notes\n\n</Visibility>\n',
    async (page) => {
      // mdx.ts is server-only: compile in a child process with the react-server condition
      const mdx = pathToFileURL(path.join(import.meta.dirname, "../lib/docs/mdx.ts")).href
      const res = spawnSync(
        process.execPath,
        [
          "--conditions=react-server",
          "--import",
          "tsx",
          "--input-type=module",
          "-e",
          `const { compilePage } = await import(${JSON.stringify(mdx)}); const { toc } = await compilePage(${JSON.stringify(page)}); console.log(JSON.stringify(toc.map((t) => t.id)))`,
        ],
        { encoding: "utf8" },
      )
      assert.equal(res.status, 0, res.stderr)
      const ids: string[] = JSON.parse(res.stdout.trim().split("\n").pop() ?? "[]")
      assert.ok(ids.includes("setup-1"), `rendered ids: ${ids}`)
      assert.ok(!ids.includes("agent-notes"))
      assert.ok(ids.includes("people-notes"))
      const { sections } = pageMarkdown(page)
      assert.ok(sections.some((s) => s.heading === "Setup" && s.anchor === "setup-1"))
    },
  ))

test("docs:new refuses a path outside docs/next and writes nothing", () => {
  const before = fs.readFileSync(path.join(DOCS_DIR, "docs.json"), "utf8")
  const res = spawnSync(
    process.execPath,
    ["--import", "tsx", path.join(import.meta.dirname, "docs-new.ts"), "../__escape-probe"],
    {
      encoding: "utf8",
    },
  )
  assert.notEqual(res.status, 0)
  assert.match(res.stderr, /not a path inside docs\/next/)
  assert.equal(fs.existsSync(path.join(DOCS_DIR, "__escape-probe.mdx")), false)
  assert.equal(fs.readFileSync(path.join(DOCS_DIR, "docs.json"), "utf8"), before)
})
