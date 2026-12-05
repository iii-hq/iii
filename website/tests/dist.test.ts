// Post-build contract for the whole iii.dev dist/ tree. Run via `pnpm test:dist`
// after `pnpm build`. One Next.js static export emits every surface: the
// marketing pages (top-level *.html, served extensionless via the KVS route
// map), the blog and the roadmap (directory sites, <route>/index.html after
// scripts/finalize-dist.ts), plus the generated SEO artifacts (blog .md twins,
// llms.txt, AGENTS.md, sitemap.xml). The URL shapes asserted here are the
// site's canonical URLs; see infra/terraform/website/cloudfront_functions/redirects.js.
import assert from "node:assert/strict"
import { existsSync, readdirSync } from "node:fs"
import { readFile } from "node:fs/promises"
import path from "node:path"
import { test } from "node:test"
import { fileURLToPath } from "node:url"
import { readBlogPosts } from "../scripts/blog-posts"
import { desiredRoutes } from "../scripts/routes-kvs"

const DIST = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "dist")
const SAMPLE_POST = "add-a-worker"

async function read(rel: string): Promise<string> {
  return readFile(path.join(DIST, rel), "utf8")
}

const has = (rel: string) => existsSync(path.join(DIST, rel))

test("dist exists (run `pnpm build` before `pnpm test:dist`)", () => {
  assert.ok(existsSync(DIST), "dist/ missing — run `pnpm build` first")
})

test("every surface emits its entry page, generated artifacts and static assets", () => {
  const required = [
    "index.html",
    "manifesto.html",
    "privacy-policy.html",
    "404.html",
    "blog/index.html",
    `blog/${SAMPLE_POST}/index.html`,
    `blog/${SAMPLE_POST}.md`,
    "blog/index.md",
    "blog/rss.xml",
    "roadmap/index.html",
    "roadmap/index.json",
    "sitemap.xml",
    "llms.txt",
    "AGENTS.md",
    "robots.txt",
    "supercharge.txt",
    "favicon.svg",
    "og-image.png",
    "posthog-consent.js",
    "console-demo/index.html",
    "streams-playground/index.html",
  ]
  for (const rel of required) {
    assert.ok(has(rel), `missing dist/${rel}`)
  }
})

test("finalize-dist gave the blog and roadmap their directory shape", () => {
  assert.ok(!has("blog.html"), "blog.html should have moved to blog/index.html")
  assert.ok(!has("roadmap.html"), "roadmap.html should have moved to roadmap/index.html")
  for (const site of ["blog", "roadmap"]) {
    const stray = readdirSync(path.join(DIST, site)).filter((f) => f.endsWith(".html") && f !== "index.html")
    assert.deepEqual(stray, [], `${site}/ still has page files outside a directory: ${stray.join(", ")}`)
  }
})

test("the KVS route map covers exactly the extensionless marketing pages and text files", () => {
  const topLevel = readdirSync(DIST, { withFileTypes: true })
    .filter((d) => d.isFile())
    .map((d) => d.name)
  assert.deepEqual(desiredRoutes(topLevel), [
    { Key: "/a", Value: "/a.html" },
    { Key: "/benchmarks", Value: "/benchmarks.html" },
    { Key: "/cloud-beta", Value: "/cloud-beta.html" },
    { Key: "/cloud-beta-confirm", Value: "/cloud-beta-confirm.html" },
    // The docs home; pages under /docs/ keep Mintlify's extensionless URLs (docs/next/install.html serves /docs/next/install; the edge function adds the .html)
    { Key: "/docs", Value: "/docs.html" },
    { Key: "/manifesto", Value: "/manifesto.html" },
    { Key: "/privacy-policy", Value: "/privacy-policy.html" },
    { Key: "/subscribe-confirm", Value: "/subscribe-confirm.html" },
    { Key: "/subscribe-expired", Value: "/subscribe-expired.html" },
    { Key: "/subscribed", Value: "/subscribed.html" },
    { Key: "/supercharge", Value: "/supercharge.txt" },
  ])
})

test("console demo entry uses absolute asset paths that exist", async () => {
  const html = await read("console-demo/index.html")
  const refs = [...html.matchAll(/(?:src|href)="([^"]+)"/g)].map((m) => m[1]).filter((u) => u.includes("assets/"))
  assert.ok(refs.length >= 2, "demo entry references no hashed assets")
  const assetsRoot = path.resolve(DIST, "console-demo/assets")
  for (const u of refs) {
    // Relative URLs break behind Vercel's cleanUrls: /console-demo/index.html
    // 308s to /console-demo (no trailing slash), so ./assets/* resolves to
    // the domain root and the bundle 404s on preview deploys.
    assert.ok(
      u.startsWith("/console-demo/assets/"),
      `demo asset URL must be absolute under /console-demo/assets/, got ${u}`,
    )
    // Resolve before touching the filesystem so an encoded or ../ path in a
    // tampered artifact can't satisfy the check with a file outside the
    // vendored directory.
    const assetPath = path.resolve(DIST, decodeURIComponent(new URL(u, "https://dist.invalid").pathname).slice(1))
    assert.ok(assetPath.startsWith(`${assetsRoot}${path.sep}`), `demo asset URL escapes the asset directory: ${u}`)
    assert.ok(existsSync(assetPath), `demo asset missing from dist: ${u}`)
  }
})

test("streams playground loads its files from absolute paths and stays out of search", async () => {
  const html = await read("streams-playground/index.html")
  assert.match(html, /<meta name="robots" content="noindex/, "the streams playground is an unlisted page")
  const local = [...html.matchAll(/(?:src|href)="([^"]+)"/g)]
    .map((m) => m[1])
    .filter((u) => !u.startsWith("#") && !/^(?:https?:|data:)/.test(u))
  assert.ok(local.length >= 4, "playground references none of its own files")
  for (const u of local) {
    // Same cleanUrls trap as the console demo: the page is served without a
    // trailing slash, so a relative URL resolves against the domain root.
    assert.ok(
      u.startsWith("/streams-playground/"),
      `playground URL must be absolute under /streams-playground/, got ${u}`,
    )
    assert.ok(has(u.slice(1)), `playground file missing from dist: ${u}`)
  }
})

// --- landing page ---------------------------------------------------------

test("landing page keeps its section anchors, llms hooks and structured data", async () => {
  const html = await read("index.html")
  const sections = [
    "hero",
    "app",
    "overview",
    "ownership",
    "demo",
    "coder",
    "proof",
    "use-cases",
    "numbers",
    "faq",
    "final-cta",
  ]
  for (const id of sections) {
    assert.match(html, new RegExp(`<section id="${id}"`), `#${id} section missing`)
  }
  assert.match(html, /<h1[^>]*id="hero-title"/, "hero h1 missing (scripts/generate-llms-agents.ts)")
  assert.match(html, /<script type="application\/ld\+json">/, "JSON-LD block missing")
  assert.match(html, /"@type":"Organization"/, "Organization JSON-LD missing")
  assert.match(html, /"@type":"WebSite"/, "WebSite JSON-LD missing")
  assert.match(html, /"@type":"SoftwareApplication"/, "SoftwareApplication JSON-LD missing")
  assert.match(
    html,
    /"@type":"FAQPage"/,
    "FAQPage JSON-LD missing (scripts/generate-llms-agents.ts reads the FAQ from it)",
  )
  assert.match(html, /<title>iii: More application\. Less infrastructure\.<\/title>/)
  assert.match(
    html,
    /<link rel="canonical" href="https:\/\/iii\.dev"\/>|<link rel="canonical" href="https:\/\/iii\.dev\/"\/>/,
  )
  assert.match(html, /property="og:type" content="website"/)
})

/** The markup from the first match of `open` (an opening tag) up to the next `</tag>`; fails when `open` is absent. */
function element(html: string, open: RegExp, tag: string): string {
  const start = html.search(open)
  assert.ok(start >= 0, `${open} missing from the page`)
  return html.slice(start, html.indexOf(`</${tag}>`, start))
}

test("the landing links the iii app launch from the hero, the header, its section and the footer", async () => {
  const html = await read("index.html")
  const app = 'href="https://iii\\.dev/registry/app"'
  const link = (attrs: string, text: string) => new RegExp(`<a[^>]*${attrs}[^>]*>(?:(?!</a>).)*${text}`)

  // The pill over the headline: the New badge and the platforms line, in one link to the launch page.
  const hero = element(html, /<section id="hero"/, "section")
  assert.match(hero, link(app, "New(?:(?!</a>).)*The iii app for Mac, iPhone, iPad &amp; Android"), "hero pill")

  // The header's desktop nav. The mobile menu is rendered only once it is opened, so it is not in the static HTML;
  // it lists the same entries (components/site/header.tsx, plainLinks).
  const header = element(html, /<header class="[^"]*\bfixed\b/, "header")
  assert.match(header, link(app, ">App<"), "header nav entry")

  // The section's two calls to action.
  const section = element(html, /<section id="app"/, "section")
  assert.match(
    section,
    link('href="https://iii\\.dev/registry/app/download/mac"', "Download for Mac"),
    "section: Download for Mac",
  )
  assert.match(section, link(app, "See the app"), "section: See the app")

  // The footer's Product column.
  const footer = element(html, /<footer/, "footer")
  assert.match(footer, link(app, "iii app"), "footer link")

  // Every device screenshot the section draws ships in dist (copied from public/iii-app/).
  const shots = new Set([...section.matchAll(/src="(\/iii-app\/[^"]+\.webp)"/g)].map((m) => m[1]))
  assert.ok(shots.size >= 3, "the app section should draw a Mac and two phones")
  for (const shot of shots) assert.ok(has(shot.slice(1)), `app screenshot missing from dist: ${shot}`)
})

test("/a, the retired test variant, refreshes to the homepage and stays out of the index", async () => {
  const html = await read("a.html")
  assert.match(html, /http-equiv="refresh" content="[^"]*url=\/"/, "/a should refresh to /")
  assert.match(html, /<meta name="robots" content="noindex/)
})

// --- canonical URL shapes --------------------------------------------------

test("marketing pages keep their extensionless canonicals", async () => {
  assert.match(await read("manifesto.html"), /<link rel="canonical" href="https:\/\/iii\.dev\/manifesto"\/>/)
  assert.match(await read("privacy-policy.html"), /<link rel="canonical" href="https:\/\/iii\.dev\/privacy-policy"\/>/)
})

test("blog and roadmap pages keep their trailing-slash canonicals", async () => {
  assert.match(await read("blog/index.html"), /<link rel="canonical" href="https:\/\/iii\.dev\/blog\/"\/>/)
  assert.match(
    await read(`blog/${SAMPLE_POST}/index.html`),
    new RegExp(`<link rel="canonical" href="https://iii\\.dev/blog/${SAMPLE_POST}/"/>`),
  )
  assert.match(await read("roadmap/index.html"), /<link rel="canonical" href="https:\/\/iii\.dev\/roadmap\/"\/>/)
})

test("404.html is a real not-found document", async () => {
  const html = await read("404.html")
  assert.match(html, /<html lang="en"/)
  assert.match(html, /Page not found/)
})

// --- blog -------------------------------------------------------------------

test("blog index emits at /blog/ and links to the sample post", async () => {
  const html = await read("blog/index.html")
  assert.match(html, new RegExp(`href="/blog/${SAMPLE_POST}/?"`), `index should link to /blog/${SAMPLE_POST}/`)
  assert.match(html, /Add a worker/i, "index should render the sample post title")
  assert.match(html, /application\/rss\+xml/, "index should advertise the RSS feed")
})

test("sample post emits at /blog/<slug>/index.html with article JSON-LD and its images", async () => {
  const html = await read(`blog/${SAMPLE_POST}/index.html`)
  assert.match(html, /Add a worker/i)
  assert.match(html, /<article/i, "post page should render an <article>")
  assert.match(html, /"@type":"BlogPosting"/, "post page should carry BlogPosting JSON-LD")
  assert.match(html, new RegExp(`"mainEntityOfPage":"https://iii\\.dev/blog/${SAMPLE_POST}/"`))
  assert.match(html, /property="og:type" content="article"/, "posts should use og:type article")
  assert.match(html, /property="article:published_time"/, "posts should carry article:published_time")
  // Every image the page references under /blog/<slug>/ is a real file in dist (copied from public/blog/).
  const refs = new Set(
    [...html.matchAll(/(?:src|href|content)="(\/blog\/[^"]+\.(?:png|jpe?g|webp|gif|svg))"/g)].map((m) => m[1]),
  )
  assert.ok(refs.size >= 1, "post should reference at least its banner image")
  for (const ref of refs) assert.ok(has(ref.slice(1)), `image referenced by the post is missing from dist: ${ref}`)
})

test("blog .md twins point images at https://iii.dev/blog/<slug>/ and list every published post", async () => {
  const post = await read(`blog/${SAMPLE_POST}.md`)
  assert.match(post, /^---\n/, "post .md keeps its frontmatter")
  assert.match(post, new RegExp(`\\]\\(https://iii\\.dev/blog/${SAMPLE_POST}/banner\\.png\\)`))
  assert.doesNotMatch(post, /\.\.\/\.\.\/assets\//, "source-relative image paths must be rewritten")

  const index = await read("blog/index.md")
  assert.ok(index.startsWith("# iii blog\n"))
  assert.match(index, /\(https:\/\/iii\.dev\/blog\/\)/, "index.md links the HTML blog home with a trailing slash")
  const posts = (await readBlogPosts()).filter((p) => !p.draft)
  assert.ok(posts.length > 0)
  for (const p of posts) {
    assert.ok(has(`blog/${p.slug}.md`), `missing dist/blog/${p.slug}.md`)
    assert.ok(has(`blog/${p.slug}/index.html`), `missing dist/blog/${p.slug}/index.html`)
    assert.ok(index.includes(`https://iii.dev/blog/${p.slug}.md`), `index.md should list ${p.slug}`)
  }
})

test("rss feed exists and references the blog home and the sample post", async () => {
  const xml = await read("blog/rss.xml")
  assert.match(xml, /<rss/i)
  assert.match(xml, /<link>https:\/\/iii\.dev\/blog\/<\/link>/, "channel link should be blog home")
  assert.match(xml, /atom:link[^>]*href="https:\/\/iii\.dev\/blog\/rss\.xml"/, "feed should advertise atom:self URL")
  assert.match(
    xml,
    new RegExp(`<link>https://iii\\.dev/blog/${SAMPLE_POST}/?</link>`),
    "rss should use absolute /blog/ URLs",
  )
})

// --- analytics, consent, theme, logo ---------------------------------------

// Analytics + consent — the same DOM and localStorage contract on every
// surface, so the visitor's decision travels across iii.dev, /blog, and the
// marketing pages. Production builds load the trackers by default
// (lib/analytics.ts), gated on the shared consent key.
async function assertAnalyticsAndConsent(html: string, where: string) {
  assert.match(html, /GTM-N8DCTFB8/, `${where}: GTM container ID missing`)
  assert.match(html, /googletagmanager\.com\/ns\.html\?id=GTM-N8DCTFB8/, `${where}: GTM <noscript> iframe missing`)
  assert.match(html, /iiiLoadCommonRoomSignals/, `${where}: Common Room loader missing`)
  assert.match(html, /iiiNotifyCommonRoomEmail/, `${where}: Common Room email hook missing`)
  assert.match(html, /"iii_cookie_consent"/, `${where}: shared consent storage key missing`)
  assert.match(
    html,
    /<script src="\/posthog-consent\.js" async(=""|)><\/script>/,
    `${where}: posthog-consent.js loader missing`,
  )
}

const SHARED_PAGES = [
  "index.html",
  "manifesto.html",
  "privacy-policy.html",
  "blog/index.html",
  `blog/${SAMPLE_POST}/index.html`,
]

for (const page of SHARED_PAGES) {
  test(`${page} includes GTM, Common Room loader, and the cookie consent key`, async () => {
    await assertAnalyticsAndConsent(await read(page), page)
  })
}

test("every page is dark-first", async () => {
  for (const page of SHARED_PAGES) {
    assert.match(await read(page), /<html lang="en" class="[^"]*\bdark\b/, `${page}: dark-first <html> class missing`)
  }
})

test("the shared header and footer are on every surface, roadmap included", async () => {
  for (const page of [...SHARED_PAGES, "roadmap/index.html"]) {
    const html = await read(page)
    assert.match(html, /<header class="[^"]*\bfixed\b/, `${page}: shared site header missing`)
    assert.match(html, /href="\/roadmap"/, `${page}: roadmap link missing from header`)
    assert.match(html, /<footer/, `${page}: shared site footer missing`)
    assert.match(html, /Pronounced <span[^>]*>&quot;three eye&quot;<\/span>/, `${page}: footer tagline missing`)
    // The iii mark as drawn since #2418: the header's (components/site/nav-graphics.tsx, room above for its dots'
    // drop) and the footer's (components/site/logo.tsx).
    assert.match(html, /viewBox="0 -160 1075\.74 1235\.74"/, `${page}: header iii logo SVG viewBox missing`)
    assert.match(html, /viewBox="0 0 1075\.74 1075\.74"/, `${page}: footer iii logo SVG viewBox missing`)
  }
})

// --- SEO artifacts -----------------------------------------------------------

test("sitemap covers the indexable surfaces with the load-bearing URL shapes", async () => {
  const xml = await read("sitemap.xml")
  assert.match(xml, /<loc>https:\/\/iii\.dev\/<\/loc>/)
  assert.match(
    xml,
    /<loc>https:\/\/iii\.dev\/manifesto<\/loc>/,
    "marketing pages stay extensionless, no trailing slash",
  )
  assert.match(xml, /<loc>https:\/\/iii\.dev\/privacy-policy<\/loc>/)
  assert.match(xml, /<loc>https:\/\/iii\.dev\/blog\/<\/loc>/, "blog home keeps its trailing slash")
  assert.match(
    xml,
    new RegExp(`<loc>https://iii\\.dev/blog/${SAMPLE_POST}/</loc>`),
    "blog posts keep trailing-slash URLs",
  )
  assert.match(
    xml,
    new RegExp(`<loc>https://iii\\.dev/blog/${SAMPLE_POST}\\.md</loc>`),
    "blog posts list their .md twin",
  )
  assert.match(xml, /<loc>https:\/\/iii\.dev\/blog\/index\.md<\/loc>/)
  assert.match(xml, /<loc>https:\/\/iii\.dev\/llms\.txt<\/loc>/)
  assert.match(xml, /<loc>https:\/\/iii\.dev\/AGENTS\.md<\/loc>/)
  assert.doesNotMatch(xml, /\/roadmap/, "roadmap stays out of the sitemap (robots.txt disallows it)")
  assert.doesNotMatch(xml, /\.html</, "no .html URLs leak into the sitemap")
  for (const loc of xml.matchAll(/<loc>([^<]+)<\/loc>/g)) {
    assert.ok(loc[1].startsWith("https://iii.dev/"), `sitemap URL must be absolute: ${loc[1]}`)
  }
})

// --- robots.txt -------------------------------------------------------------

test("robots.txt keeps every crawler group off the registry's counted installers", async () => {
  // A crawler reads only the group that names it, so a group without these
  // lines would let that crawler count registry downloads.
  const groups = (await read("robots.txt")).split(/^(?=User-agent:)/m).slice(1)
  // The wildcard group covers every crawler that no other group names.
  assert.ok(
    groups.some((group) => group.split("\n", 1)[0].trim() === "User-agent: *"),
    "robots.txt has no User-agent: * group",
  )
  for (const group of groups) {
    const agent = group.split("\n", 1)[0]
    assert.match(group, /^Disallow: \/registry\/install\/$/m, `${agent} may fetch /registry/install/`)
    assert.match(group, /^Disallow: \/registry\/api\/install\/$/m, `${agent} may fetch /registry/api/install/`)
  }
})

test("robots.txt keeps the roadmap and the cloud beta out of every crawler block and points at the sitemap", async () => {
  const robots = await read("robots.txt")
  const blocks = robots.split(/\n(?=User-agent:)/).filter((b) => b.startsWith("User-agent:"))
  assert.ok(blocks.length > 1, "robots.txt should keep its per-crawler blocks")
  for (const block of blocks) {
    if (/^Disallow: \/$/m.test(block)) continue // blanket opt-out (training-only crawlers)
    assert.match(block, /^Disallow: \/roadmap$/m, `crawler block missing roadmap disallow:\n${block}`)
    // Also covers /cloud-beta-confirm: robots.txt paths are prefixes.
    assert.match(block, /^Disallow: \/cloud-beta$/m, `crawler block missing cloud-beta disallow:\n${block}`)
  }
  assert.match(robots, /^Sitemap: https:\/\/iii\.dev\/sitemap\.xml$/m)
  // The workers registry (iii.dev/registry, served by its own app) publishes its own sitemap.
  assert.match(robots, /^Sitemap: https:\/\/iii\.dev\/registry\/sitemap\.xml$/m)
})

test("llms.txt and AGENTS.md are generated from the built homepage and read as prose", async () => {
  const llms = await read("llms.txt")
  assert.ok(llms.startsWith("# iii\n"), "llms.txt must open with the project H1")
  assert.match(llms, /## Homepage copy \(extracted from iii\.dev HTML\)/, "homepage extract missing from llms.txt")
  assert.match(
    llms,
    /### Hero\n\*\*More application\. Less infrastructure\.\*\*\n/,
    "hero headline should read as one sentence pair",
  )
  assert.match(
    llms,
    /### The iii app\n\*\*Leave the desk\. Keep the agents\.\*\*\n/,
    "the app section head should be extracted",
  )
  assert.match(llms, /### Questions\n\*\*What is iii\?\*\*\n/, "FAQ should read as question / answer pairs")
  assert.match(llms, /### Footer \/ links\n/)
  assert.match(llms, /https:\/\/iii\.dev\/blog\/index\.md/, "llms.txt should link the markdown blog index")
  assert.doesNotMatch(llms, /```/, "no code fences from the demos")
  assert.doesNotMatch(llms, /registerWorker|registerFunction/, "no SDK code from the demos")
  assert.doesNotMatch(llms, /\(opens in a new tab\)/, "no screen-reader-only labels")

  const agents = await read("AGENTS.md")
  assert.ok(agents.startsWith("# iii for AI Agents"), "AGENTS.md heading drifted")
  assert.match(agents, /## Homepage copy \(extracted from iii\.dev HTML\)/)
  assert.match(agents, /## Primitive and operators \(wire-level\)/)
  assert.match(agents, /Last updated: \d{4}-\d{2}-\d{2}\n$/)
})

// --- roadmap -----------------------------------------------------------------

test("roadmap gallery and spec pages emit under /roadmap/ from the index.json feed", async () => {
  const feed = JSON.parse(await read("roadmap/index.json")) as { specs: { slug: string; url: string }[] }
  assert.ok(feed.specs.length > 0, "roadmap feed should list published specs")
  for (const spec of feed.specs) {
    assert.equal(spec.url, `/roadmap/${spec.slug}/`, "feed URLs must stay /roadmap/<slug>/")
    const page = path.join("roadmap", spec.slug, "index.html")
    assert.ok(has(page), `missing roadmap page for ${spec.slug}`)
    const html = await read(page)
    assert.match(
      html,
      new RegExp(`<link rel="canonical" href="https://iii\\.dev/roadmap/${spec.slug}/"/>`),
      `${page}: canonical should be the trailing-slash directory URL`,
    )
    assert.match(html, /<header class="[^"]*\bfixed\b/, `${page}: shared site header missing`)
    assert.match(html, /<footer/, `${page}: shared site footer missing`)
  }
})
