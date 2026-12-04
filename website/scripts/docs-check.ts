/**
 * pnpm docs:check — catches what would break or confuse a reader before it ships, with file:line for each problem.
 *
 *   errors (exit 1)   MDX that doesn't parse · a component the site doesn't have · a docs.json entry with no file ·
 *                     an internal link to a page that doesn't exist · missing title/description · unknown `type`
 *   warnings          pages no navigation links to (still published, but hard to find)
 *
 * Next and Latest are checked strictly. Archived versions are frozen, so their problems are warnings, and only with
 * --all (they are skipped otherwise).
 */
import fs from "node:fs"
import path from "node:path"
import remarkGfm from "remark-gfm"
import remarkMdx from "remark-mdx"
import remarkParse from "remark-parse"
import { unified } from "unified"
import { visit } from "unist-util-visit"
import { DOCS_COMPONENTS, PAGE_TYPES } from "../lib/docs/constants"
import { getRedirects, getVersions, type NavItem } from "../lib/docs/nav"
import { normalizeSource, remarkResolveLinks } from "../lib/docs/remark"
import { DOCS_DIR, type DocPage, getPageByPath, getPages, readSource } from "../lib/docs/source"

const all = process.argv.includes("--all")
const only = process.argv.find((a) => a.startsWith("--only="))?.slice(7)

type Problem = { level: "error" | "warning"; file: string; line?: number; message: string }
const problems: Problem[] = []
const strict = (version: string) => version === "next" || version === "latest"
const report = (page: DocPage | string, line: number | undefined, message: string, level?: "error" | "warning") => {
  const version = typeof page === "string" ? "latest" : page.version
  const file = typeof page === "string" ? page : `docs/${page.path}.mdx`
  problems.push({ level: level ?? (strict(version) ? "error" : "warning"), file, line, message })
}

const pages = getPages().filter((p) => (all || strict(p.version)) && (!only || p.path.startsWith(only)))
const known = new Set<string>(DOCS_COMPONENTS)
const redirectSources = getRedirects().map(
  (r) => new RegExp(`^/docs${r.source.replace(/:\w+\*/g, ".*").replace(/:\w+/g, "[^/]+")}$`),
)
// A file, not a folder: a source directory has no page at its URL (pages are checked through pageUrls)
const mediaExists = (url: string) => {
  const file = path.join(DOCS_DIR, url.replace(/^\/docs\//, ""))
  return fs.existsSync(file) && fs.statSync(file).isFile()
}
const pageUrls = new Set(getPages().map((p) => p.url))

// biome-ignore lint/suspicious/noExplicitAny: mdast nodes
type Node = any

for (const page of pages) {
  const { data, content } = readSource(page)
  // parser lines count from the end of the frontmatter; report lines as the editor shows them
  const file = fs.readFileSync(page.file, "utf8")
  const bodyAt = file.indexOf(content)
  const fmLines = bodyAt > 0 ? file.slice(0, bodyAt).split("\n").length - 1 : 0

  if (!data.title) report(page, 1, "frontmatter: `title` is missing")
  if (!data.description)
    report(
      page,
      1,
      "frontmatter: `description` is missing (it is the page lead, the search snippet and the meta description)",
    )
  if (data.type && !(PAGE_TYPES as readonly string[]).includes(data.type)) {
    report(page, 1, `frontmatter: type "${data.type}" is not one of ${PAGE_TYPES.join(", ")}`)
  }

  let tree: Node
  try {
    const processor = unified()
      .use(remarkParse)
      .use(remarkMdx)
      .use(remarkGfm)
      .use(remarkResolveLinks, { pagePath: page.path })
    tree = processor.runSync(processor.parse(normalizeSource(content)))
  } catch (err) {
    const e = err as { message: string; line?: number }
    report(page, e.line ? e.line + fmLines : undefined, `MDX does not parse: ${e.message.split("\n")[0]}`)
    continue
  }

  visit(tree, (node: Node) => {
    const line = node.position?.start.line ? node.position.start.line + fmLines : undefined
    if (
      (node.type === "mdxJsxFlowElement" || node.type === "mdxJsxTextElement") &&
      node.name &&
      /^[A-Z]/.test(node.name) &&
      !known.has(node.name)
    ) {
      report(page, line, `<${node.name}> is not a docs component. Use one of: ${[...known].join(", ")}`)
    }
    const hrefs: string[] = []
    if ((node.type === "link" || node.type === "definition") && typeof node.url === "string") hrefs.push(node.url)
    if (node.type === "mdxJsxFlowElement" || node.type === "mdxJsxTextElement") {
      for (const a of node.attributes ?? []) if (a.name === "href" && typeof a.value === "string") hrefs.push(a.value)
    }
    for (const href of hrefs) {
      if (!href.startsWith("/docs")) continue
      const target = href.split("#")[0].split("?")[0]
      if (pageUrls.has(target) || mediaExists(target) || redirectSources.some((r) => r.test(target))) continue
      report(page, line, `link to ${href}: no page at ${target}`)
    }
  })
}

// docs.json: every entry has a file; every page is reachable from navigation
const inNav = new Set<string>()
for (const version of getVersions()) {
  if (!all && !strict(version.id)) continue
  const walk = (items: NavItem[]) => {
    for (const item of items) {
      if (item.type === "page") inNav.add(item.path)
      else walk(item.items)
    }
  }
  for (const tab of version.tabs) walk(tab.items)
}
const raw = JSON.parse(fs.readFileSync(path.join(DOCS_DIR, "docs.json"), "utf8"))
// Each listed path with whether its version is checked strictly (Next, Latest) or is a frozen archive
const rawPaths: { path: string; strict: boolean }[] = []
const collect = (x: unknown, isStrict: boolean) => {
  if (typeof x === "string") rawPaths.push({ path: x, strict: isStrict })
  else if (Array.isArray(x)) for (const y of x) collect(y, isStrict)
  else if (x && typeof x === "object") {
    const o = x as Record<string, unknown>
    if (o.pages) collect(o.pages, isStrict)
    if (o.groups) collect(o.groups, isStrict)
    if (o.tabs) collect(o.tabs, isStrict)
  }
}
for (const v of raw.navigation.versions) {
  const isStrict = v.tag === "Next" || v.tag === "Latest"
  if (!all && !isStrict) continue
  collect(v.tabs, isStrict)
}
for (const p of rawPaths) {
  if (!getPageByPath(p.path))
    report(
      "docs/docs.json",
      undefined,
      `navigation lists "${p.path}" but docs/${p.path}.mdx does not exist`,
      p.strict ? "error" : "warning",
    )
}
for (const page of pages) {
  if (!inNav.has(page.path) && !page.path.startsWith("changelog")) {
    report(page, undefined, "not in docs.json navigation: readers can only reach it by link or search", "warning")
  }
}

// Output, grouped by file
const byFile = new Map<string, Problem[]>()
for (const p of problems) byFile.set(p.file, [...(byFile.get(p.file) ?? []), p])
for (const [file, list] of [...byFile].sort()) {
  console.log(`\n${file}`)
  for (const p of list.sort((a, b) => (a.line ?? 0) - (b.line ?? 0))) {
    console.log(`  ${p.level === "error" ? "✗" : "!"} ${p.line ? `${file}:${p.line}` : file}  ${p.message}`)
  }
}
const errors = problems.filter((p) => p.level === "error").length
const warnings = problems.length - errors
console.log(
  `\ndocs:check  ${pages.length} pages  ${errors} error${errors === 1 ? "" : "s"}  ${warnings} warning${warnings === 1 ? "" : "s"}${all ? "" : "  (archives skipped; --all to include)"}`,
)
process.exit(errors ? 1 : 0)
