// Generates the pretty-URL → .html route map (plus the docs redirects, see
// docsRoutes) that deploy-website.yml syncs into
// the CloudFront KeyValueStore. The map is derived from the set of top-level
// *.html files in the built dist/, minus the ones that are not pages: index.html
// (the apex default root object, served without a rewrite), 404.html (the
// export's not-found document; the edge answers unknown paths itself) and
// Next's underscore-prefixed internals (_not-found.html). Adding a page is
// therefore a content-only change: add app/(site)/foo/page.tsx, link to
// /foo, and the next deploy makes the clean URL resolve — no `terraform apply`
// (MOT-3669). See infra/terraform/website/README.md.
//
// Usage (after `pnpm build`):
//   tsx scripts/routes-kvs.ts                    # print desired map: [{Key,Value}]
//   tsx scripts/routes-kvs.ts --current cur.json # print [{Puts,Deletes}, ...] vs current,
//                                                # one UpdateKeys request per element
import { existsSync, readdirSync, readFileSync } from "node:fs"
import { dirname, resolve } from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import { experimentKeys } from "./experiments"

export interface KvsEntry {
  Key: string
  Value: string
}

export interface KvsOps {
  Puts: KvsEntry[]
  Deletes: { Key: string }[]
}

const HTML_EXT = ".html"

// Files Next emits at the top level that must never become pretty routes.
const NOT_PAGES = new Set(["index.html", "404.html"])

export function isRoutablePage(file: string): boolean {
  return file.endsWith(HTML_EXT) && !NOT_PAGES.has(file) && !file.startsWith("_")
}

// Plain-text files in public/ that are also served at an extensionless URL, as
// text/plain (the object keeps its .txt content type): /supercharge is the
// agent instructions file. Listed by name so files such as robots.txt and
// llms.txt never gain a pretty route.
export const TEXT_ROUTES = new Set(["supercharge.txt"])

export function isRoutableText(file: string): boolean {
  return TEXT_ROUTES.has(file)
}

const stripExt = (f: string) => f.slice(0, f.lastIndexOf("."))

// Map each top-level page file (foo.html) to its pretty-URL key (/foo → /foo.html),
// plus each listed text file (/supercharge → /supercharge.txt).
export function desiredRoutes(files: string[]): KvsEntry[] {
  return files
    .filter((f) => isRoutablePage(f) || isRoutableText(f))
    .map((f) => ({ Key: `/${stripExt(f)}`, Value: `/${f}` }))
    .sort((a, b) => a.Key.localeCompare(b.Key))
}

// docs.json redirects (Mintlify's format, paths relative to /docs) as KVS
// entries the redirects function reads under /docs: an exact source maps to
// 'redirect:<destination>', and a source ending in '/:name*' becomes a
// '<prefix>/*' key whose destination keeps the rest of the path where its own
// ':name*' was. Anything else (other parameters, external destinations) is
// rejected so a redirect never silently stops working.
export function docsRedirectRoutes(redirects: { source: string; destination: string }[]): KvsEntry[] {
  const wildcard = /\/:[A-Za-z]+\*$/
  return redirects
    .map(({ source, destination }) => {
      const wild = wildcard.test(source)
      const from = wild ? source.replace(wildcard, "/*") : source
      const to = destination.replace(/:[A-Za-z]+\*/, "*")
      if (
        /:/.test(from) ||
        /^https?:/.test(destination) ||
        /:/.test(to) ||
        !from.startsWith("/") ||
        !to.startsWith("/")
      ) {
        throw new Error(`docs.json redirect not supported at the edge: ${source} -> ${destination}`)
      }
      return { Key: `/docs${from}`, Value: `redirect:/docs${to}` }
    })
    .sort((a, b) => a.Key.localeCompare(b.Key))
}

// Mintlify answers a folder URL that has no page of its own (/docs/next/reference)
// with a redirect to the first page under it in docs.json navigation order, and
// 404s a folder with no navigation page under it. Same here, as exact
// 'redirect:' keys. docs.json redirects win over these (see docsRoutes).
export function docsFolderRoutes(navigation: unknown, isPage: (path: string) => boolean): KvsEntry[] {
  const order: string[] = []
  // Page paths are the strings in `pages` arrays; everything else (labels, versions, tags) is skipped.
  const walk = (node: unknown, inPages = false): void => {
    if (typeof node === "string") {
      if (inPages) order.push(node.replace(/(^|\/)index$/, ""))
    } else if (Array.isArray(node)) {
      for (const n of node) walk(n, inPages)
    } else if (node && typeof node === "object") {
      for (const [key, value] of Object.entries(node)) walk(value, key === "pages")
    }
  }
  walk(navigation)
  const first = new Map<string, string>()
  for (const page of order.filter(Boolean)) {
    const parts = page.split("/")
    for (let i = 1; i < parts.length; i++) {
      const folder = parts.slice(0, i).join("/")
      if (!first.has(folder) && !isPage(folder)) first.set(folder, page)
    }
  }
  return [...first]
    .map(([folder, page]) => ({ Key: `/docs/${folder}`, Value: `redirect:/docs/${page}` }))
    .sort((a, b) => a.Key.localeCompare(b.Key))
}

// Every docs KVS entry: docs.json redirects, then folder redirects their keys don't already cover.
export function docsRoutes(
  config: { redirects?: { source: string; destination: string }[]; navigation?: unknown },
  isPage: (path: string) => boolean,
): KvsEntry[] {
  const redirects = docsRedirectRoutes(config.redirects ?? [])
  const taken = new Set(redirects.map((e) => e.Key))
  const folders = docsFolderRoutes(config.navigation, isPage).filter((e) => !taken.has(e.Key))
  return [...redirects, ...folders].sort((a, b) => a.Key.localeCompare(b.Key))
}

// Diff desired against the store's current contents into a single batch update:
// Puts for new or changed values, Deletes for keys no longer backed by a file.
export function diff(desired: KvsEntry[], current: KvsEntry[]): KvsOps {
  const currentByKey = new Map(current.map((e) => [e.Key, e.Value]))
  const desiredKeys = new Set(desired.map((e) => e.Key))
  return {
    Puts: desired.filter((e) => currentByKey.get(e.Key) !== e.Value),
    // Operators own rollout weights and kill switches; deployment owns readiness.
    Deletes: current
      .filter((e) => !e.Key.startsWith("experiment:") && !desiredKeys.has(e.Key))
      .map((e) => ({ Key: e.Key })),
  }
}

// CloudFront KeyValueStore UpdateKeys takes at most 50 key-value pairs per
// request, Puts and Deletes counted together; a larger request fails with
// ServiceQuotaExceededException. Split ops into requests of at most `size`
// operations, Puts first (so a page's new key lands before stale keys go).
export const UPDATE_KEYS_LIMIT = 50

export function batches(ops: KvsOps, size = UPDATE_KEYS_LIMIT): KvsOps[] {
  const all = [...ops.Puts.map((e) => ({ put: e })), ...ops.Deletes.map((e) => ({ del: e }))] as (
    | { put: KvsEntry }
    | { del: { Key: string } }
  )[]
  const out: KvsOps[] = []
  for (let i = 0; i < all.length; i += size) {
    const chunk = all.slice(i, i + size)
    out.push({
      Puts: chunk.flatMap((o) => ("put" in o ? [o.put] : [])),
      Deletes: chunk.flatMap((o) => ("del" in o ? [o.del] : [])),
    })
  }
  return out
}

function listFiles(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true })
    .filter((d) => d.isFile())
    .map((d) => d.name)
}

function main(): void {
  const distDir = resolve(dirname(fileURLToPath(import.meta.url)), "../dist")
  const docsJson = resolve(dirname(fileURLToPath(import.meta.url)), "../../docs/docs.json")
  const docsDir = dirname(docsJson)
  const isPage = (p: string) => existsSync(`${docsDir}/${p}.mdx`) || existsSync(`${docsDir}/${p}/index.mdx`)
  const desired = [
    ...desiredRoutes(listFiles(distDir)),
    ...experimentKeys(distDir),
    ...docsRoutes(JSON.parse(readFileSync(docsJson, "utf8")), isPage),
  ]

  const currentFlagIdx = process.argv.indexOf("--current")
  if (currentFlagIdx === -1) {
    process.stdout.write(`${JSON.stringify(desired)}\n`)
    return
  }

  const currentPath = process.argv[currentFlagIdx + 1]
  if (!currentPath) {
    console.error("--current requires a file path")
    process.exitCode = 1
    return
  }
  // `aws cloudfront-keyvaluestore list-keys --query Items` yields [] for an empty
  // store and may yield null when the query misses — normalize both to [].
  const raw = readFileSync(currentPath, "utf8").trim()
  const current: KvsEntry[] = raw && raw !== "null" ? JSON.parse(raw) : []
  process.stdout.write(`${JSON.stringify(batches(diff(desired, current)))}\n`)
}

const invokedDirectly = process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href
if (invokedDirectly) {
  main()
}
