// HTTP plumbing for the route: the request and response shapes of the http
// worker, CORS, and a per-client rate limit.

/** The streaming side of the response (an `OutputStream` of iii-sdk), declared structurally. */
export type ResponseStream = {
  write(chunk: Uint8Array | string): Promise<void>
  send(message: unknown): Promise<void>
  close(): Promise<void>
  abort(reason?: string | Error): Promise<void>
}

/**
 * The raw request body (an `InputStream` of iii-sdk), declared structurally. It is read chunk by chunk when it can
 * be (so an oversized body is cut off, not buffered), and with `text()` otherwise.
 */
export type RequestBodyStream = {
  text(): Promise<string>
  [Symbol.asyncIterator]?(): AsyncIterator<Uint8Array>
  cancel?(): Promise<void>
}

/** What the http worker passes to an `http::on-request` route's target. */
export type HttpRequest = {
  method?: string
  path?: string
  path_params?: Record<string, string>
  query_params?: Record<string, string | string[]>
  headers?: Record<string, string | string[] | undefined>
  body?: unknown
  request_body?: RequestBodyStream
  /** Present when the http worker can stream the response: status and headers as messages, then the body. */
  response?: ResponseStream
}

/** A buffered response, returned from the route's handler. */
export type HttpResponse = { status_code: number; headers: Record<string, string>; body?: unknown }

/** The first value of a request header, matched case-insensitively. */
export function header(req: HttpRequest, name: string): string | undefined {
  const headers = req.headers ?? {}
  const key = Object.keys(headers).find((k) => k.toLowerCase() === name)
  const value = key === undefined ? undefined : headers[key]
  return Array.isArray(value) ? value[0] : value
}

export type Cors = {
  /** False when the request names an Origin that is not allowed. */
  allowed: boolean
  headers: Record<string, string>
}

/**
 * CORS headers for a request. An allowed Origin is echoed back; a request with
 * no Origin (curl, a server) is allowed and gets the first allowed origin; an
 * Origin that is not allowed gets the first allowed origin too, so a browser
 * blocks the read, and `allowed: false` so the route can refuse it.
 */
export function corsFor(origin: string | undefined, allowedOrigins: string[]): Cors {
  const any = allowedOrigins.includes('*')
  const normalized = origin?.replace(/\/$/, '')
  const allowed = normalized === undefined || any || allowedOrigins.includes(normalized)
  const allowOrigin = normalized !== undefined && allowed ? normalized : any ? '*' : (allowedOrigins[0] ?? 'null')
  return {
    allowed,
    headers: { 'access-control-allow-origin': allowOrigin, vary: 'Origin' },
  }
}

export function json(status_code: number, body: unknown, cors: Cors): HttpResponse {
  return {
    status_code,
    headers: { ...cors.headers, 'content-type': 'application/json', 'cache-control': 'no-store' },
    body,
  }
}

/**
 * The client address, for the per-client limits. A caller can put anything in `x-forwarded-for`, and each proxy
 * appends the address it saw, so only the entries the trusted proxies wrote count: the one `trustedHops` places
 * from the right is the client as the outermost trusted proxy (the CDN) saw it. With fewer entries than that, the
 * leftmost; with `trustedHops` 0, the leftmost (only behind a proxy that replaces the header). Then `x-real-ip`.
 */
export function clientKey(req: HttpRequest, trustedHops = 1): string {
  const hops = (header(req, 'x-forwarded-for') ?? '')
    .split(',')
    .map((h) => h.trim())
    .filter(Boolean)
  const forwarded = trustedHops <= 0 ? hops[0] : hops[Math.max(0, hops.length - trustedHops)]
  return forwarded || header(req, 'x-real-ip')?.trim() || 'unknown'
}

/** A fixed one-minute window per key: `take(key)` is false once `limit` calls landed in it. */
export function rateLimiter(limit: number, now: () => number = Date.now) {
  const windows = new Map<string, { start: number; count: number }>()
  return function take(key: string): boolean {
    if (limit <= 0) return true
    const t = now()
    // Drop finished windows now and then, so the map stays the size of the last minute's clients.
    if (windows.size > 10_000) for (const [k, w] of windows) if (t - w.start >= 60_000) windows.delete(k)
    const w = windows.get(key)
    if (!w || t - w.start >= 60_000) {
      windows.set(key, { start: t, count: 1 })
      return true
    }
    if (w.count >= limit) return false
    w.count += 1
    return true
  }
}

/**
 * Daily ceilings: per client and for everyone together, reset at UTC midnight. They bound what an abusive client,
 * or a flood of them, can spend. `take(key)` is false once either is reached.
 */
export function dailyLimiter(perClient: number, total: number, now: () => number = Date.now) {
  let day = -1
  let all = 0
  const counts = new Map<string, number>()
  return function take(key: string): boolean {
    const today = Math.floor(now() / 86_400_000)
    if (today !== day) {
      day = today
      all = 0
      counts.clear()
    }
    const mine = counts.get(key) ?? 0
    if ((perClient > 0 && mine >= perClient) || (total > 0 && all >= total)) return false
    counts.set(key, mine + 1)
    all += 1
    return true
  }
}
