import assert from "node:assert/strict"
import { test } from "node:test"
import {
  batches,
  desiredRoutes,
  diff,
  docsFolderRoutes,
  docsRedirectRoutes,
  docsRoutes,
  isRoutablePage,
  UPDATE_KEYS_LIMIT,
} from "./routes-kvs"

test("desiredRoutes maps page files to pretty keys and excludes index.html", () => {
  const result = desiredRoutes(["index.html", "manifesto.html", "privacy-policy.html"])
  assert.deepEqual(result, [
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/privacy-policy", Value: "/privacy-policy.html" },
  ])
})

test("desiredRoutes never maps the export's 404.html or Next internals as pretty routes", () => {
  const result = desiredRoutes(["404.html", "_not-found.html", "index.html", "manifesto.html", "robots.txt"])
  assert.deepEqual(result, [{ Key: "/manifesto", Value: "/manifesto.html" }])
  assert.equal(isRoutablePage("404.html"), false)
  assert.equal(isRoutablePage("_not-found.html"), false)
  assert.equal(isRoutablePage("privacy-policy.html"), true)
})

test("desiredRoutes ignores non-html files and sorts by key", () => {
  const result = desiredRoutes(["pricing.html", "favicon.svg", "about.html", "sitemap.xml"])
  assert.deepEqual(result, [
    { Key: "/about", Value: "/about.html" },
    { Key: "/pricing", Value: "/pricing.html" },
  ])
})

test("desiredRoutes maps listed text files to an extensionless key, and only those", () => {
  const result = desiredRoutes(["supercharge.txt", "robots.txt", "llms.txt", "manifesto.html"])
  assert.deepEqual(result, [
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/supercharge", Value: "/supercharge.txt" },
  ])
})

test("diff: a new page becomes a Put, nothing deleted", () => {
  const desired = [
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/pricing", Value: "/pricing.html" },
  ]
  const current = [{ Key: "/manifesto", Value: "/manifesto.html" }]
  assert.deepEqual(diff(desired, current), {
    Puts: [{ Key: "/pricing", Value: "/pricing.html" }],
    Deletes: [],
  })
})

test("diff: a removed page becomes a Delete", () => {
  const desired = [{ Key: "/manifesto", Value: "/manifesto.html" }]
  const current = [
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/old", Value: "/old.html" },
  ]
  assert.deepEqual(diff(desired, current), {
    Puts: [],
    Deletes: [{ Key: "/old" }],
  })
})

test("diff: a changed value becomes a Put", () => {
  const desired = [{ Key: "/legal", Value: "/privacy-policy.html" }]
  const current = [{ Key: "/legal", Value: "/legal.html" }]
  assert.deepEqual(diff(desired, current), {
    Puts: [{ Key: "/legal", Value: "/privacy-policy.html" }],
    Deletes: [],
  })
})

test("diff: identical desired and current is a no-op", () => {
  const entries = [
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/privacy-policy", Value: "/privacy-policy.html" },
  ]
  assert.deepEqual(diff(entries, [...entries]), { Puts: [], Deletes: [] })
})

test("docsRedirectRoutes maps docs.json redirects under /docs, with :slug* as a prefix key", () => {
  const result = docsRedirectRoutes([
    { source: "/using-iii/console", destination: "/using-iii/ade" },
    { source: "/next/api-reference/:slug*", destination: "/next/reference/:slug*" },
    { source: "/tutorials/reactive-crud/:slug*", destination: "/tutorials/linkly/overview" },
  ])
  assert.deepEqual(result, [
    { Key: "/docs/next/api-reference/*", Value: "redirect:/docs/next/reference/*" },
    { Key: "/docs/tutorials/reactive-crud/*", Value: "redirect:/docs/tutorials/linkly/overview" },
    { Key: "/docs/using-iii/console", Value: "redirect:/docs/using-iii/ade" },
  ])
})

test("docsRedirectRoutes rejects patterns the edge cannot apply", () => {
  assert.throws(() => docsRedirectRoutes([{ source: "/a/:id/b", destination: "/c" }]))
  assert.throws(() => docsRedirectRoutes([{ source: "/a", destination: "https://example.com" }]))
})

test("the real docs.json redirects all convert", async () => {
  const { readFileSync } = await import("node:fs")
  const docs = JSON.parse(readFileSync(new URL("../../docs/docs.json", import.meta.url), "utf8"))
  assert.equal(docsRedirectRoutes(docs.redirects ?? []).length, (docs.redirects ?? []).length)
})

test("docsFolderRoutes sends a folder without a page to its first navigation page, as Mintlify does", () => {
  const navigation = {
    versions: [
      {
        version: "0.28.x",
        tabs: [{ tab: "Docs", groups: [{ group: "A/B", pages: ["next/index", "next/reference/engine-protocol"] }] }],
      },
      { tabs: [{ groups: [{ pages: ["index", "creating-workers/index", "creating-workers/http"] }] }] },
    ],
  }
  const pages = new Set(["next", "creating-workers"])
  assert.deepEqual(
    docsFolderRoutes(navigation, (p) => pages.has(p)),
    [{ Key: "/docs/next/reference", Value: "redirect:/docs/next/reference/engine-protocol" }],
  )
})

test("docsRoutes: a docs.json redirect wins over a folder redirect for the same key", () => {
  const result = docsRoutes(
    {
      redirects: [{ source: "/next/reference", destination: "/next/reference/sdk-node" }],
      navigation: { pages: ["next/reference/engine-protocol"] },
    },
    () => false,
  )
  assert.deepEqual(
    result.filter((e) => e.Key === "/docs/next/reference"),
    [{ Key: "/docs/next/reference", Value: "redirect:/docs/next/reference/sdk-node" }],
  )
})

test("batches: no ops means no UpdateKeys requests", () => {
  assert.deepEqual(batches({ Puts: [], Deletes: [] }), [])
})

test("batches: keeps every request at or under the UpdateKeys limit, Puts and Deletes counted together", () => {
  const Puts = Array.from({ length: 103 }, (_, i) => ({ Key: `/docs/p${i}`, Value: `/docs/p${i}.html` }))
  const Deletes = Array.from({ length: 10 }, (_, i) => ({ Key: `/old${i}` }))
  const out = batches({ Puts, Deletes })
  assert.equal(UPDATE_KEYS_LIMIT, 50)
  assert.deepEqual(
    out.map((b) => [b.Puts.length, b.Deletes.length]),
    [
      [50, 0],
      [50, 0],
      [3, 10],
    ],
  )
  assert.deepEqual(
    out.flatMap((b) => b.Puts),
    Puts,
  )
  assert.deepEqual(
    out.flatMap((b) => b.Deletes),
    Deletes,
  )
})

test("batches: a small diff stays a single request", () => {
  const ops = { Puts: [{ Key: "/a", Value: "/a.html" }], Deletes: [{ Key: "/b" }] }
  assert.deepEqual(batches(ops), [ops])
})
