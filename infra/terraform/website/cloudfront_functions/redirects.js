// Viewer-request handler for the default (S3) behavior. Tested in redirects.test.js.

import cf from 'cloudfront'

function redirect(location) {
  return {
    statusCode: 301,
    statusDescription: 'Moved Permanently',
    headers: {
      location: { value: location },
      'cache-control': { value: 'public, max-age=3600' },
    },
  }
}

// Return a real 404 for unknown extensionless paths instead of the previous
// SPA fallback to /index.html. The old behavior served homepage HTML with
// status 200 for any unknown path (e.g. /workers/iii-queue from broken docs
// links), which Google indexed as soft-duplicate-of-homepage. Returning 404
// here lets Search Console's "Not found (404)" bucket reflect reality and
// stops generating "Duplicate without user-selected canonical" entries.
function notFound() {
  return {
    statusCode: 404,
    statusDescription: 'Not Found',
    headers: {
      'content-type': { value: 'text/html; charset=utf-8' },
      'cache-control': { value: 'public, max-age=300' },
    },
    body: '<!doctype html><meta charset="utf-8"><title>404 — iii</title><meta name="robots" content="noindex"><style>body{font-family:system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem;color:#1a1a1a}a{color:#1a5fbf}</style><h1>404 — page not found</h1><p>That URL doesn\'t exist on iii.dev.</p><p><a href="/">home</a> · <a href="/docs">docs</a> · <a href="/blog/">blog</a> · <a href="/manifesto">manifesto</a></p>',
  }
}

// CloudFront Functions deliver request.querystring as
//   { key: { value: string, multiValue?: [{ value: string }, ...] } }
// where repeated params spill into multiValue. We re-encode and rejoin so the
// host-redirect path below preserves the original query (otherwise `?a=1&a=2`
// would silently drop on the 301).
function serializeQuerystring(qs) {
  if (!qs) return ''
  var parts = []
  for (var key in qs) {
    if (!Object.prototype.hasOwnProperty.call(qs, key)) continue
    var entry = qs[key]
    if (!entry) continue
    var encodedKey = encodeURIComponent(key)
    var primary = entry.value == null ? '' : entry.value
    parts.push(encodedKey + '=' + encodeURIComponent(primary))
    if (entry.multiValue && entry.multiValue.length) {
      for (var i = 0; i < entry.multiValue.length; i++) {
        var extra = entry.multiValue[i]
        var extraValue = extra && extra.value != null ? extra.value : ''
        parts.push(encodedKey + '=' + encodeURIComponent(extraValue))
      }
    }
  }
  return parts.length ? '?' + parts.join('&') : ''
}

// Pretty-URL route map (/<page> → /<page>.html) lives in a CloudFront
// KeyValueStore, populated by deploy-website.yml from the set of website/*.html
// files. Adding a page needs no code change and no `terraform apply` — see
// infra/terraform/website/README.md. The function is associated with exactly
// one store, so cf.kvs() needs no store id.
var routes = cf.kvs()

// Tech-spec dirs renamed to day-precision slugs (2026-07): the old month-only
// URLs were already published (sitemap, social links), so 301 them — path
// suffix and query preserved. Extend this map on any future spec rename.
var TECH_SPEC_RENAMES = {
  '2026-06-agentic': '2026-06-08-agentic',
  '2026-06-rbac-proxy-worker': '2026-06-22-rbac-proxy-worker',
  '2026-06-codegen': '2026-06-29-codegen',
}

// Rollouts are operator-owned. The deploy-owned ready key restricts rewrites
// to the exact path and variants exported for this experiment, including control.
async function experiment(request) {
  var headers = request.headers
  if (request.method !== 'GET' || headers.rsc || headers['next-router-prefetch'] ||
      /bot|crawler|spider|slurp|preview/i.test((headers['user-agent'] || {}).value)) return false
  try {
    var config = JSON.parse(await routes.get('experiment:' + request.uri))
    var id = config.id
    if (config.enabled !== true || typeof id !== 'string' || !/^[a-z][a-z0-9-]{0,39}$/.test(id)) return false
    var ready = JSON.parse(await routes.get('ready:' + id))
    if (ready.path !== request.uri || !Array.isArray(ready.variants) || ready.variants[0] !== 'control' ||
        ready.variants.length < 2 || ready.variants.length > 10) return false
    var saved = (request.cookies['__Host-iii-' + id] || {}).value
    var draw = Math.random() * 100
    var total = 0
    var selected = ''
    var sticky = false
    for (var i = 0; i < ready.variants.length; i++) {
      var name = ready.variants[i]
      var weight = config.weights[name]
      if (typeof name !== 'string' || !/^[a-z][a-z0-9-]{0,39}$/.test(name) ||
          ready.variants.indexOf(name) !== i || typeof weight !== 'number' || weight % 1 !== 0 || weight < 0 || weight > 100) return false
      total += weight
      if (!selected && draw < total) selected = name
      if (saved === name && weight > 0) sticky = true
    }
    if (total !== 100 || !selected || Object.keys(config.weights).length !== ready.variants.length) return false
    request.uri = '/variants/' + id + '/' + (sticky ? saved : selected) + '.html'
    return true
  } catch (err) {
    // Missing/disabled rollout or KVS failure: preserve normal routing.
    return false
  }
}

// biome-ignore lint/correctness/noUnusedVariables: CloudFront Function entry point
// biome-ignore lint/complexity/useOptionalChain: cloudfront-js-2.0 does NOT support optional chaining
async function handler(event) {
  var request = event.request
  var uri = request.uri
  var host = request.headers && request.headers.host ? request.headers.host.value : undefined

  if (host === 'www.iii.dev') {
    return redirect(`https://iii.dev${uri}${serializeQuerystring(request.querystring)}`)
  }

  if (uri.indexOf('/.well-known/') === 0) return request

  // Directory-style sites: /blog/* (Astro, build.format 'directory') and
  // /roadmap/* (the presentations build — a gallery at the prefix root plus
  // one directory per spec). Canonical URLs carry a trailing slash.
  // CloudFront's default_root_object only applies to the apex, so we rewrite
  // directory URLs to .../index.html and 301 extensionless paths to the
  // canonical trailing-slash form (relative-base decks resolve ./assets/*
  // correctly only under the slash form). Must run before the KVS fallback so
  // /<prefix>/<slug> doesn't 404.
  var redirectHost = host || 'iii.dev'

  // The roadmap first shipped as /tech-specs and those URLs were already
  // published (sitemap, social links), so the whole legacy prefix 301s to
  // /roadmap — slug renames applied in the same hop so no redirect chain,
  // path suffix and query preserved.
  if (uri === '/tech-specs' || uri.indexOf('/tech-specs/') === 0) {
    var legacyRest = uri === '/tech-specs' ? '/' : uri.substring('/tech-specs'.length)
    var legacySlugEnd = legacyRest.indexOf('/', 1)
    var legacySlug =
      legacySlugEnd === -1 ? legacyRest.substring(1) : legacyRest.substring(1, legacySlugEnd)
    if (Object.prototype.hasOwnProperty.call(TECH_SPEC_RENAMES, legacySlug)) {
      legacyRest =
        '/' +
        TECH_SPEC_RENAMES[legacySlug] +
        (legacySlugEnd === -1 ? '/' : legacyRest.substring(legacySlugEnd))
    }
    return redirect(
      'https://' + redirectHost + '/roadmap' + legacyRest + serializeQuerystring(request.querystring),
    )
  }

  // Renamed tech-spec slugs 301 to their new home before the generic
  // directory handling (which would otherwise rewrite them to a now-missing
  // <old-slug>/index.html).
  if (uri.indexOf('/roadmap/') === 0) {
    var specRest = uri.substring('/roadmap/'.length)
    var specSlash = specRest.indexOf('/')
    var specSlug = specSlash === -1 ? specRest : specRest.substring(0, specSlash)
    if (Object.prototype.hasOwnProperty.call(TECH_SPEC_RENAMES, specSlug)) {
      var specSuffix = specSlash === -1 ? '/' : specRest.substring(specSlash)
      return redirect(
        'https://' +
          redirectHost +
          '/roadmap/' +
          TECH_SPEC_RENAMES[specSlug] +
          specSuffix +
          serializeQuerystring(request.querystring),
      )
    }
  }

  var DIR_SITES = ['/blog', '/roadmap']
  for (var d = 0; d < DIR_SITES.length; d++) {
    var prefix = DIR_SITES[d]
    if (uri === prefix) {
      return redirect('https://' + redirectHost + prefix + '/' + serializeQuerystring(request.querystring))
    }
    if (uri.indexOf(prefix + '/') === 0) {
      if (uri.charAt(uri.length - 1) === '/') {
        request.uri = uri + 'index.html'
        return request
      }
      var lastSlashD = uri.lastIndexOf('/')
      var lastSegmentD = uri.substring(lastSlashD + 1)
      if (lastSegmentD.indexOf('.') === -1) {
        return redirect('https://' + redirectHost + uri + '/' + serializeQuerystring(request.querystring))
      }
      return request
    }
  }

  // Docs: the static export, /docs/<page> → <page>.html, plus <page>.md.
  // docs.json and Mintlify folder redirects are KVS 'redirect:<to>' values; a
  // '<prefix>/*' key covers the prefix and below, the rest going to <to>'s '*'.
  // As on Mintlify: paths are lowercased, <dir>/index is <dir>, and a .md twin
  // follows its page's redirect.
  if (uri === '/docs' || uri.indexOf('/docs/') === 0) {
    var qs = serializeQuerystring(request.querystring)
    var origin = 'https://' + redirectHost
    if (uri.charAt(uri.length - 1) === '/') return redirect(origin + uri.replace(/\/+$/, '') + qs)
    if (uri.indexOf('/docs/_llms/') === 0) return redirect(origin + '/docs/llms.txt' + qs)
    var md = /\.md$/.test(uri)
    var page = md ? uri.slice(0, -3) : uri
    if (!md && page.substring(page.lastIndexOf('/') + 1).indexOf('.') !== -1) return request
    if (page !== page.toLowerCase()) return redirect(origin + page.toLowerCase() + (md ? '.md' : '') + qs)
    if (/\/index$/.test(page)) {
      page = page.slice(0, -6)
      if (!md) return redirect(origin + page + qs)
    }
    var target = null
    try {
      target = await routes.get(page)
    } catch (err) {}
    for (var at = page.length; target === null && at > 5; at = page.lastIndexOf('/', at - 1)) {
      try {
        var wild = await routes.get(page.substring(0, at) + '/*')
        var rest = page.substring(at).replace(/^\//, '')
        // A callback, so '$&' and the like in the path stay literal text
        target = wild.replace('*', () => rest)
      } catch (err) {}
    }
    var mdOf = (p) => (p === '/docs' ? '/docs/index' : p) + '.md'
    if (target !== null && target.indexOf('redirect:') === 0) {
      var to = target.substring(9).replace(/\/+$/, '')
      return redirect(origin + (md ? mdOf(to) : to) + qs)
    }
    request.uri = md ? mdOf(page) : target !== null ? target : page + '.html'
    return request
  }

  if (uri.indexOf('/variants/') === 0) return notFound()
  if (/^\/([a-z][a-z0-9-]*)?$/.test(uri) && await experiment(request)) return request

  // Extensionless top-level paths resolve to a pretty page via the KVS route
  // map (e.g. /privacy-policy → /privacy-policy.html), or return a real 404.
  // Previously the map was hardcoded here, so a new page needed a `terraform
  // apply` to republish the function; it now lives in a CloudFront
  // KeyValueStore that deploy-website.yml syncs from website/*.html, making a
  // new page a content-only change. See notFound() for why unknown paths 404
  // instead of falling back to /index.html.
  if (uri !== '/' && uri.charAt(uri.length - 1) !== '/') {
    const lastSlash = uri.lastIndexOf('/')
    const lastSegment = uri.substring(lastSlash + 1)
    if (lastSegment.indexOf('.') === -1) {
      try {
        request.uri = await routes.get(uri)
        return request
      } catch (err) {
        return notFound()
      }
    }
  }

  return request
}
