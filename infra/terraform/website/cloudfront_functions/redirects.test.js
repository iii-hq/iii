// redirects.js is authored for the cloudfront-js-2.0 runtime and has no CJS/ESM
// wrapper, so we load it via `new Function(...)` rather than `require`. The
// runtime's `import cf from 'cloudfront'` is invalid inside a Function body, so
// we strip that line and inject a mock `cf` whose KeyValueStore is backed by an
// in-memory route map (production populates the real KVS from website/*.html).

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const rawSource = fs.readFileSync(path.join(__dirname, 'redirects.js'), 'utf8')
const source = rawSource.replace(/^\s*import\s+cf\s+from\s+'cloudfront';?[^\n]*$/m, '')

// Bind a handler to a specific KVS route map. cf.kvs().get(key) resolves to the
// mapped value or rejects when the key is absent — mirroring the real
// CloudFront KeyValueStore data-plane semantics (a miss throws).
function makeHandler(routeMap) {
  const cf = {
    kvs() {
      return {
        get(key) {
          if (Object.prototype.hasOwnProperty.call(routeMap, key)) {
            return Promise.resolve(routeMap[key])
          }
          return Promise.reject(new Error('KeyNotFound: ' + key))
        },
      }
    },
  }
  return new Function('cf', source + '\nreturn handler;')(cf)
}

// Default map mirrors the two pretty pages that ship in website/ today.
const handler = makeHandler({
  '/manifesto': '/manifesto.html',
  '/privacy-policy': '/privacy-policy.html',
})

function buildEvent(uri, host, querystring) {
  return {
    version: '1.0',
    context: {},
    viewer: {},
    request: {
      method: 'GET',
      uri: uri,
      querystring: querystring || {},
      headers: host ? { host: { value: host } } : {},
      cookies: {},
    },
  }
}

function isRedirect(result) {
  return (
    result &&
    typeof result === 'object' &&
    result.statusCode === 301 &&
    result.headers &&
    result.headers.location &&
    typeof result.headers.location.value === 'string'
  )
}

function locationOf(result) {
  return result.headers.location.value
}

function isNotFound(result) {
  return result && typeof result === 'object' && result.statusCode === 404
}

// CloudFront refuses a larger function, comments included. `terraform plan` does
// not check it, so without this the first to know is the apply after the merge.
test('the function fits in the 10 KB that CloudFront Functions allow', () => {
  const size = Buffer.byteLength(rawSource)
  assert.ok(size <= 10 * 1024, `redirects.js is ${size} bytes, over 10240: shorten a comment`)
})

// The component library: a static export beside the site, with no KVS keys.
test('/components and /components/<page> → their .html, at any depth', async () => {
  for (const uri of ['/components', '/components/chart', '/components/dashboards/deliveries', '/components/playground']) {
    assert.equal(rewrittenUri(await handler(buildEvent(uri, 'iii.dev'))), `${uri}.html`)
  }
})

test('/components files with an extension pass through', async () => {
  for (const uri of [
    '/components.txt',
    '/components/chart.md',
    '/components/lab/lab.js',
    '/components/_next/static/chunks/0a1b.js',
    '/components/dashboards/__next._tree.txt',
  ]) {
    assert.equal(rewrittenUri(await handler(buildEvent(uri, 'iii.dev'))), uri)
  }
})

test('/components/ and /components/<page>/ → 301 to the path without the slash, query kept', async () => {
  assert.equal(locationOf(await handler(buildEvent('/components/', 'iii.dev'))), 'https://iii.dev/components')
  assert.equal(
    locationOf(await handler(buildEvent('/components/workers/', 'iii.dev', { q: { value: '1' } }))),
    'https://iii.dev/components/workers?q=1',
  )
})

test('www.iii.dev/components → the apex, and a name that only starts alike is no component page', async () => {
  assert.equal(
    locationOf(await handler(buildEvent('/components/chart', 'www.iii.dev'))),
    'https://iii.dev/components/chart',
  )
  assert.ok(isNotFound(await handler(buildEvent('/components-old', 'iii.dev'))))
})

// Docs are served from S3 by the default behavior: /docs/<page> → /docs/<page>.html,
// and the docs.json redirects come from the KVS ('redirect:' values, '<prefix>/*'
// keys for ':slug*' sources), as scripts/routes-kvs.ts writes them.
const docsHandler = makeHandler({
  '/docs': '/docs.html',
  '/docs/using-iii/console': 'redirect:/docs/using-iii/ade',
  '/docs/next/api-reference/*': 'redirect:/docs/next/reference/*',
  '/docs/tutorials/reactive-crud/*': 'redirect:/docs/tutorials/linkly/overview',
  '/docs/next/reference': 'redirect:/docs/next/reference/engine-protocol',
})

function rewrittenUri(result) {
  assert.ok(!isRedirect(result) && !isNotFound(result))
  return result.uri
}

test('/docs → /docs.html', async () => {
  assert.equal(rewrittenUri(await docsHandler(buildEvent('/docs', 'iii.dev'))), '/docs.html')
})

test('/docs/<page> → /docs/<page>.html, at any depth and in any version', async () => {
  for (const uri of ['/docs/quickstart', '/docs/next/using-iii/workers', '/docs/0-26-0/reference/sdk/node']) {
    assert.equal(rewrittenUri(await docsHandler(buildEvent(uri, 'iii.dev'))), `${uri}.html`)
  }
})

test('docs files with an extension pass through (Markdown twins, search index, media)', async () => {
  for (const uri of ['/docs/next/install.md', '/docs/_search/latest.json', '/docs/llms.txt', '/docs/_media/a.png']) {
    assert.equal(rewrittenUri(await docsHandler(buildEvent(uri, 'iii.dev'))), uri)
  }
})

test('/docs/ and /docs/<page>/ → 301 to the path without the slash, query kept', async () => {
  const a = await docsHandler(buildEvent('/docs/', 'iii.dev'))
  assert.equal(locationOf(a), 'https://iii.dev/docs')
  const b = await docsHandler(buildEvent('/docs/next/install/', 'iii.dev', { q: { value: '1' } }))
  assert.equal(locationOf(b), 'https://iii.dev/docs/next/install?q=1')
})

test('a docs.json redirect → 301 to its destination', async () => {
  const result = await docsHandler(buildEvent('/docs/using-iii/console', 'iii.dev'))
  assert.equal(locationOf(result), 'https://iii.dev/docs/using-iii/ade')
})

test('a :slug* redirect keeps the rest of the path, including none', async () => {
  const deep = await docsHandler(buildEvent('/docs/next/api-reference/sdk/node', 'iii.dev'))
  assert.equal(locationOf(deep), 'https://iii.dev/docs/next/reference/sdk/node')
  const root = await docsHandler(buildEvent('/docs/next/api-reference', 'iii.dev'))
  assert.equal(locationOf(root), 'https://iii.dev/docs/next/reference')
  const fixed = await docsHandler(buildEvent('/docs/tutorials/reactive-crud/step-2', 'iii.dev'))
  assert.equal(locationOf(fixed), 'https://iii.dev/docs/tutorials/linkly/overview')
})

test('a :slug* suffix with replacement patterns stays literal', async () => {
  const result = await docsHandler(buildEvent('/docs/next/api-reference/$&', 'iii.dev'))
  assert.equal(locationOf(result), 'https://iii.dev/docs/next/reference/$&')
})

test('Mintlify URL forms: <dir>/index → <dir>, <dir>/index.md → <dir>.md', async () => {
  assert.equal(
    locationOf(await docsHandler(buildEvent('/docs/next/creating-workers/index', 'iii.dev'))),
    'https://iii.dev/docs/next/creating-workers',
  )
  assert.equal(locationOf(await docsHandler(buildEvent('/docs/index', 'iii.dev'))), 'https://iii.dev/docs')
  const md = await docsHandler(buildEvent('/docs/0-26-0/creating-workers/index.md', 'iii.dev'))
  assert.equal(rewrittenUri(md), '/docs/0-26-0/creating-workers.md')
  assert.equal(rewrittenUri(await docsHandler(buildEvent('/docs/index.md', 'iii.dev'))), '/docs/index.md')
})

test('a .md twin follows its page redirect, as on Mintlify', async () => {
  const exact = await docsHandler(buildEvent('/docs/using-iii/console.md', 'iii.dev'))
  assert.equal(locationOf(exact), 'https://iii.dev/docs/using-iii/ade.md')
  const wild = await docsHandler(buildEvent('/docs/next/api-reference/sdk-node.md', 'iii.dev'))
  assert.equal(locationOf(wild), 'https://iii.dev/docs/next/reference/sdk-node.md')
  const folder = await docsHandler(buildEvent('/docs/next/reference.md', 'iii.dev'))
  assert.equal(locationOf(folder), 'https://iii.dev/docs/next/reference/engine-protocol.md')
})

test('a folder with no page of its own → 301 to its first page', async () => {
  const result = await docsHandler(buildEvent('/docs/next/reference', 'iii.dev'))
  assert.equal(locationOf(result), 'https://iii.dev/docs/next/reference/engine-protocol')
})

test('mixed-case docs paths → 301 to lowercase, .md kept; files with an extension untouched', async () => {
  assert.equal(
    locationOf(await docsHandler(buildEvent('/docs/next/Using-III/workers', 'iii.dev'))),
    'https://iii.dev/docs/next/using-iii/workers',
  )
  assert.equal(
    locationOf(await docsHandler(buildEvent('/docs/Install.md', 'iii.dev'))),
    'https://iii.dev/docs/install.md',
  )
  assert.equal(rewrittenUri(await docsHandler(buildEvent('/docs/img/Logo.PNG', 'iii.dev'))), '/docs/img/Logo.PNG')
})

test("Mintlify's per-version /docs/_llms/*.txt → 301 to /docs/llms.txt", async () => {
  const result = await docsHandler(buildEvent('/docs/_llms/0-28-x.txt', 'iii.dev'))
  assert.equal(locationOf(result), 'https://iii.dev/docs/llms.txt')
})

test('a page next to a wildcard redirect is not caught by it', async () => {
  const result = await docsHandler(buildEvent('/docs/next/api-references', 'iii.dev'))
  assert.equal(rewrittenUri(result), '/docs/next/api-references.html')
})

test('/docsfoo → 404 (not under /docs/, not a known pretty URL)', async () => {
  const result = await handler(buildEvent('/docsfoo', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('/llms.txt → pass through unchanged (static file)', async () => {
  const result = await handler(buildEvent('/llms.txt', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/llms.txt')
})

test('www.iii.dev/ → 301 https://iii.dev/', async () => {
  const result = await handler(buildEvent('/', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/')
})

test('www.iii.dev/some/page → 301 https://iii.dev/some/page', async () => {
  const result = await handler(buildEvent('/some/page', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/some/page')
})

test('www.iii.dev/docs/foo → 301 https://iii.dev/docs/foo', async () => {
  const result = await handler(buildEvent('/docs/foo', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/docs/foo')
})

test('www.iii.dev keeps every value of a repeated param once, and empty params', async () => {
  // The shape CloudFront documents: the first value is in both value and
  // multiValue; value-less keys arrive as empty strings.
  const result = await handler(
    buildEvent('/some/page', 'www.iii.dev', {
      a: { value: '1', multiValue: [{ value: '1' }, { value: '2' }] },
      empty: { value: '' },
    }),
  )
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/some/page?a=1&a=2&empty=')
})

test('www.iii.dev with no querystring → no trailing ?', async () => {
  const result = await handler(buildEvent('/some/page', 'www.iii.dev', {}))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/some/page')
})

test('a redirect leaves the encoding of the query as the viewer sent it', async () => {
  // CloudFront hands keys and values over still encoded. Encoding them again
  // made utm_campaign=spring%20sale arrive as spring%2520sale.
  const result = await handler(
    buildEvent('/docs/', 'iii.dev', {
      'x%5B%5D': { value: 'a%26b%3Dc%2Bd%23e' },
      utm_campaign: { value: 'spring%20sale' },
      utm_content: { value: 'a+b' },
      bare: { value: 'café' },
    }),
  )
  assert.ok(isRedirect(result))
  assert.equal(
    locationOf(result),
    'https://iii.dev/docs?x%5B%5D=a%26b%3Dc%2Bd%23e&utm_campaign=spring%20sale&utm_content=a+b&bare=caf%C3%A9',
  )
})

test('unknown extensionless path → 404 (was SPA fallback to /index.html)', async () => {
  const qs = { utm_source: { value: 'twitter' }, ref: { value: 'launch' } }
  const event = buildEvent('/some/route', 'iii.dev', qs)
  const result = await handler(event)
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('/ (root) → pass through unchanged', async () => {
  const result = await handler(buildEvent('/', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/')
})

test('/some/client/route → 404 (no client-side routing on the static site)', async () => {
  const result = await handler(buildEvent('/some/client/route', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('/manifesto → rewrite uri to /manifesto.html (flat HTML, Option A)', async () => {
  const result = await handler(buildEvent('/manifesto', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/manifesto.html')
})

test('/manifesto.html → pass through unchanged', async () => {
  const result = await handler(buildEvent('/manifesto.html', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/manifesto.html')
})

test('/manifesto/ trailing slash → pass through (pretty-URL rewrite only matches exact extensionless path)', async () => {
  const result = await handler(buildEvent('/manifesto/', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/manifesto/')
})

test('www.iii.dev/manifesto → 301 https://iii.dev/manifesto (host-redirect runs before pretty-URL rewrite)', async () => {
  const result = await handler(buildEvent('/manifesto', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/manifesto')
})

test('/privacy-policy → rewrite uri to /privacy-policy.html (flat HTML, Option A)', async () => {
  const result = await handler(buildEvent('/privacy-policy', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/privacy-policy.html')
})

test('/privacy-policy.html → pass through unchanged', async () => {
  const result = await handler(buildEvent('/privacy-policy.html', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/privacy-policy.html')
})

test('www.iii.dev/privacy-policy → 301 https://iii.dev/privacy-policy (host-redirect runs before pretty-URL rewrite)', async () => {
  const result = await handler(buildEvent('/privacy-policy', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/privacy-policy')
})

test('/AGENTS.md → pass through unchanged', async () => {
  const result = await handler(buildEvent('/AGENTS.md', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/AGENTS.md')
})

test('/foo/ trailing slash → pass through unchanged (no SPA rewrite)', async () => {
  const result = await handler(buildEvent('/foo/', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/foo/')
})

test('/missing.jpg → pass through unchanged (S3 returns 404)', async () => {
  const result = await handler(buildEvent('/missing.jpg', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/missing.jpg')
})

test('/ai → 404 (no /ai route on the static site; was soft-404 homepage clone)', async () => {
  const result = await handler(buildEvent('/ai', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('/assets/main.abc123.js → pass through unchanged', async () => {
  const result = await handler(buildEvent('/assets/main.abc123.js', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/assets/main.abc123.js')
})

test('/favicon.svg → pass through unchanged', async () => {
  const result = await handler(buildEvent('/favicon.svg', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/favicon.svg')
})

test('/.well-known/vercel/project.json → pass through (no SPA rewrite)', async () => {
  const result = await handler(buildEvent('/.well-known/vercel/project.json', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/.well-known/vercel/project.json')
})

test('/.well-known/foo (no extension) → pass through, NOT SPA rewritten', async () => {
  const result = await handler(buildEvent('/.well-known/foo', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/.well-known/foo', '.well-known is an explicit exemption from SPA fallback')
})

// ---------------------------------------------------------------------------
// Directory-style sites — /blog/* (Astro, build.format 'directory' with
// trailingSlash 'always') and /roadmap/* (the presentations build: gallery
// + one directory per spec). Each page is a key like <prefix>/<slug>/index.html
// in S3. CloudFront's default_root_object only applies to the apex, so
// /<prefix>/<slug>/ must be rewritten to .../index.html and extensionless
// paths must 301 to the canonical trailing-slash form. Same behavior for both
// prefixes, so the cases are parameterized.
// ---------------------------------------------------------------------------

for (const prefix of ['/blog', '/roadmap']) {
  test(`${prefix} → 301 https://iii.dev${prefix}/ (canonical trailing slash)`, async () => {
    const result = await handler(buildEvent(prefix, 'iii.dev'))
    assert.ok(isRedirect(result))
    assert.equal(locationOf(result), `https://iii.dev${prefix}/`)
  })

  test(`${prefix}/ → rewrite to ${prefix}/index.html`, async () => {
    const result = await handler(buildEvent(`${prefix}/`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.equal(result.uri, `${prefix}/index.html`)
  })

  test(`${prefix}/hello-world/ → rewrite to ${prefix}/hello-world/index.html`, async () => {
    const result = await handler(buildEvent(`${prefix}/hello-world/`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.equal(result.uri, `${prefix}/hello-world/index.html`)
  })

  test(`${prefix}/hello-world (no trailing slash) → 301 to ${prefix}/hello-world/`, async () => {
    const result = await handler(buildEvent(`${prefix}/hello-world`, 'iii.dev'))
    assert.ok(isRedirect(result))
    assert.equal(locationOf(result), `https://iii.dev${prefix}/hello-world/`)
  })

  test(`${prefix}/foo/bar/ → rewrite to ${prefix}/foo/bar/index.html (nested)`, async () => {
    const result = await handler(buildEvent(`${prefix}/foo/bar/`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.equal(result.uri, `${prefix}/foo/bar/index.html`)
  })

  test(`${prefix}/rss.xml → pass through unchanged (file with extension)`, async () => {
    const result = await handler(buildEvent(`${prefix}/rss.xml`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.equal(result.uri, `${prefix}/rss.xml`)
  })

  test(`${prefix}/_astro/style.abc123.css → pass through unchanged (hashed asset)`, async () => {
    const result = await handler(buildEvent(`${prefix}/_astro/style.abc123.css`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.equal(result.uri, `${prefix}/_astro/style.abc123.css`)
  })

  test(`${prefix}foo → NOT matched as ${prefix}/, falls through to 404`, async () => {
    // Boundary check: the prefix must require the trailing slash so unrelated
    // top-level paths like /blogfoo or /roadmapfoo are not hijacked.
    const result = await handler(buildEvent(`${prefix}foo`, 'iii.dev'))
    assert.ok(!isRedirect(result))
    assert.ok(isNotFound(result))
  })
}

test('/roadmap/index.json → pass through unchanged (the landing-page feed)', async () => {
  const result = await handler(buildEvent('/roadmap/index.json', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/roadmap/index.json')
})

test('/roadmap/2026-06-29-codegen/harness.md → pass through unchanged (raw spec md)', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-29-codegen/harness.md', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/roadmap/2026-06-29-codegen/harness.md')
})

// ---------------------------------------------------------------------------
// Renamed tech-spec slugs — the 2026-07 rename to day-precision dirs left the
// month-only URLs live in the wild (sitemap, social links). They must 301 to
// the new slug with path suffix and query preserved.
// ---------------------------------------------------------------------------

test('/roadmap/2026-06-codegen/ → 301 to /roadmap/2026-06-29-codegen/', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-codegen/', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-29-codegen/')
})

test('/roadmap/2026-06-agentic (no slash) → 301 straight to the new slash form', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-agentic', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-08-agentic/')
})

test('/roadmap/2026-06-rbac-proxy-worker/rbac-proxy.md → 301 preserves the file suffix', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-rbac-proxy-worker/rbac-proxy.md', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-22-rbac-proxy-worker/rbac-proxy.md')
})

test('renamed slug preserves querystring on the 301', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-codegen/', 'iii.dev', { utm_source: { value: 'x' } }))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-29-codegen/?utm_source=x')
})

test('a new-slug URL is NOT rename-redirected (map matches whole segment only)', async () => {
  const result = await handler(buildEvent('/roadmap/2026-06-29-codegen/', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/roadmap/2026-06-29-codegen/index.html')
})

// ---------------------------------------------------------------------------
// Legacy /tech-specs prefix — the roadmap first shipped under /tech-specs and
// those URLs were published (sitemap, social links). The whole prefix 301s to
// /roadmap in one hop, applying slug renames along the way.
// ---------------------------------------------------------------------------

test('/tech-specs → 301 to /roadmap/', async () => {
  const result = await handler(buildEvent('/tech-specs', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/')
})

test('/tech-specs/ → 301 to /roadmap/', async () => {
  const result = await handler(buildEvent('/tech-specs/', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/')
})

test('/tech-specs/2026-06-29-codegen/ → 301 to /roadmap/2026-06-29-codegen/', async () => {
  const result = await handler(buildEvent('/tech-specs/2026-06-29-codegen/', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-29-codegen/')
})

test('/tech-specs/2026-06-codegen/ → 301 to /roadmap/2026-06-29-codegen/ (prefix + slug rename in ONE hop)', async () => {
  const result = await handler(buildEvent('/tech-specs/2026-06-codegen/', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-29-codegen/')
})

test('/tech-specs/2026-06-agentic (no slash) → 301 to /roadmap/2026-06-08-agentic/ in one hop', async () => {
  const result = await handler(buildEvent('/tech-specs/2026-06-agentic', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-08-agentic/')
})

test('/tech-specs/2026-06-rbac-proxy-worker/rbac-proxy.md → 301 preserves the file suffix across the prefix move', async () => {
  const result = await handler(buildEvent('/tech-specs/2026-06-rbac-proxy-worker/rbac-proxy.md', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/2026-06-22-rbac-proxy-worker/rbac-proxy.md')
})

test('/tech-specs/index.json → 301 to /roadmap/index.json (feed moved too)', async () => {
  const result = await handler(buildEvent('/tech-specs/index.json', 'iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/index.json')
})

test('legacy prefix preserves querystring on the 301', async () => {
  const result = await handler(buildEvent('/tech-specs/', 'iii.dev', { utm_source: { value: 'x' } }))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/roadmap/?utm_source=x')
})

test('/tech-specsfoo → NOT matched as legacy prefix, falls through to 404', async () => {
  const result = await handler(buildEvent('/tech-specsfoo', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('/blog/hello-world/ preserves querystring on rewrite', async () => {
  const qs = { utm_source: { value: 'rss' } }
  const result = await handler(buildEvent('/blog/hello-world/', 'iii.dev', qs))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/blog/hello-world/index.html')
  assert.equal(result.querystring, qs)
})

test('/blog/hello-world (no slash) preserves querystring on 301', async () => {
  const result = await handler(buildEvent('/blog/hello-world', 'iii.dev', { utm_source: { value: 'rss' } }))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/blog/hello-world/?utm_source=rss')
})

test('www.iii.dev/blog/hello-world/ → 301 apex (host check runs first)', async () => {
  const result = await handler(buildEvent('/blog/hello-world/', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/blog/hello-world/')
})

test('preview-host /blog/foo → 301 to same preview host (preserves origin)', async () => {
  // Don't lock /blog/* redirects to apex — preview deploys must redirect to
  // the same hostname so reviewers stay on the preview environment.
  const result = await handler(buildEvent('/blog/foo', 'preview.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://preview.iii.dev/blog/foo/')
})

test('missing host header → still 404 for unknown extensionless paths', async () => {
  const event = buildEvent('/some/page', undefined)
  delete event.request.headers.host
  const result = await handler(event)
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

// ---------------------------------------------------------------------------
// KVS route map — pretty-URL resolution now reads a CloudFront KeyValueStore
// instead of a hardcoded object, so adding a page is a content-only change
// (deploy-website.yml syncs the store from website/*.html; no terraform apply).
// These cases exercise the lookup against bespoke maps via makeHandler().
// ---------------------------------------------------------------------------

test('KVS hit: a page present only in the store resolves with no code change', async () => {
  const h = makeHandler({ '/pricing': '/pricing.html' })
  const result = await h(buildEvent('/pricing', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/pricing.html')
})

test('KVS miss: extensionless path absent from the store → real 404', async () => {
  const h = makeHandler({ '/manifesto': '/manifesto.html' })
  const result = await h(buildEvent('/privacy-policy', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.ok(isNotFound(result))
})

test('KVS value is honored verbatim (key and value need not share a stem)', async () => {
  const h = makeHandler({ '/legal': '/privacy-policy.html' })
  const result = await h(buildEvent('/legal', 'iii.dev'))
  assert.ok(!isRedirect(result))
  assert.equal(result.uri, '/privacy-policy.html')
})

test('empty store: every extensionless path 404s, static files still pass through', async () => {
  const h = makeHandler({})
  const notFoundResult = await h(buildEvent('/manifesto', 'iii.dev'))
  assert.ok(isNotFound(notFoundResult))
  const assetResult = await h(buildEvent('/favicon.svg', 'iii.dev'))
  assert.ok(!isRedirect(assetResult))
  assert.equal(assetResult.uri, '/favicon.svg')
})

test('www host redirects before any KVS lookup (host check wins)', async () => {
  const h = makeHandler({ '/pricing': '/pricing.html' })
  const result = await h(buildEvent('/pricing', 'www.iii.dev'))
  assert.ok(isRedirect(result))
  assert.equal(locationOf(result), 'https://iii.dev/pricing')
})
