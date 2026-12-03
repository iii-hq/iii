// What both signups share (subscribe.ts: the updates list; cloud-beta.ts: the
// iii Cloud beta waitlist): the HTTP request and reply shapes, input checks,
// the per-minute email cap, the sealed confirmation tokens and a Resend client.

import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto'

const RESEND_API = 'https://api.resend.com'
const EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/
const MAX_BODY_BYTES = 1024
const MAX_TOKEN_CHARS = 1024
const IV_BYTES = 12
const TAG_BYTES = 16
const WINDOW_MS = 60_000
export const DAY_MS = 86_400_000

export type Request = {
  method: string
  headers: Record<string, string | string[] | undefined>
  body: unknown
}

export type Response = {
  status_code: number
  headers: Record<string, string>
  body: Record<string, unknown>
}

export function reply(status_code: number, body: Record<string, unknown>): Response {
  return { status_code, headers: { 'content-type': 'application/json', 'cache-control': 'no-store' }, body }
}

/** The first value of a request header, matched case-insensitively. */
export function header(req: Request, name: string): string | undefined {
  const key = Object.keys(req.headers).find((k) => k.toLowerCase() === name)
  const value = key ? req.headers[key] : undefined
  return Array.isArray(value) ? value[0] : value
}

/**
 * The request body as JSON, or null when it is too large or not JSON. The http
 * worker hands over a parsed JSON body; a raw string is parsed here.
 */
export function parseBody(body: unknown): Record<string, unknown> | null {
  let parsed = body
  if (typeof body === 'string') {
    if (Buffer.byteLength(body) > MAX_BODY_BYTES) return null
    try {
      parsed = JSON.parse(body)
    } catch {
      return null
    }
  } else if (Buffer.byteLength(JSON.stringify(body ?? null)) > MAX_BODY_BYTES) {
    return null
  }
  return parsed !== null && typeof parsed === 'object' ? (parsed as Record<string, unknown>) : null
}

/** The normalized address, or null when it is not a valid one. */
export function normalizeEmail(raw: unknown): string | null {
  const email = typeof raw === 'string' ? raw.trim().toLowerCase() : ''
  return email.length <= 254 && EMAIL_RE.test(email) ? email : null
}

/**
 * Method and origin. A browser always sends `Origin` on a POST, so an `Origin` that is present
 * must be an allowed one (`null` included): that blocks other pages from posting through a
 * visitor's browser. `allowNoOrigin` lets a server-to-server caller in, such as ade's worker,
 * which sends none; leaving it out is no stronger a check than a forged `Origin`, so the per-minute
 * cap and the double opt-in stay the protection there.
 */
export function refused(
  req: Request,
  allowedOrigins: ReadonlySet<string>,
  { allowNoOrigin = false } = {},
): Response | null {
  if (req.method.toUpperCase() !== 'POST') return reply(405, { error: 'method_not_allowed' })
  const origin = header(req, 'origin')
  if (origin === undefined && allowNoOrigin) return null
  if (allowedOrigins.size > 0 && !allowedOrigins.has(origin ?? '')) {
    return reply(403, { error: 'forbidden' })
  }
  return null
}

/**
 * Fixed window counter: `take()` is false once `limit` calls landed in the
 * current minute. Origin is trivial to forge from a script, so this caps how
 * many new addresses the endpoint can mail, whoever is calling.
 */
export function windowLimit(limit: number, now: () => number) {
  let start = 0
  let count = 0
  return function take(): boolean {
    const t = now()
    if (t - start >= WINDOW_MS) {
      start = t
      count = 0
    }
    if (count >= limit) return false
    count += 1
    return true
  }
}

/** An Idempotency-Key for a once-per-address email, within Resend's 256 characters whatever the address. */
export function onceKey(kind: string, email: string): string {
  return `${kind}/${createHash('sha256').update(email).digest('hex')}`
}

/**
 * Confirmation tokens: base64url of `iv || ciphertext || tag`, AES-256-GCM over
 * the JSON of `fields` plus `x`, the expiry in ms. GCM both hides the payload
 * and refuses any token not made with the key. The key is HMAC-SHA256 of
 * `label` under the Resend API key: one-way, so a token reveals nothing about
 * the API key, a new API key retires every link sent before it, and a token
 * sealed under one label never opens under another.
 */
export function tokens(apiKey: string, label: string, now: () => number) {
  const key = createHmac('sha256', apiKey).update(label).digest()

  return {
    seal(fields: Record<string, unknown>, ttlMs: number): string {
      const iv = randomBytes(IV_BYTES)
      const cipher = createCipheriv('aes-256-gcm', key, iv)
      const plain = JSON.stringify({ ...fields, x: now() + ttlMs })
      const sealed = Buffer.concat([cipher.update(plain, 'utf8'), cipher.final()])
      return Buffer.concat([iv, sealed, cipher.getAuthTag()]).toString('base64url')
    },
    /** The sealed fields, or null when the token is malformed, forged, altered or expired. */
    open(token: unknown): Record<string, unknown> | null {
      if (typeof token !== 'string' || token.length > MAX_TOKEN_CHARS || !/^[A-Za-z0-9_-]+$/.test(token)) return null
      const raw = Buffer.from(token, 'base64url')
      if (raw.length <= IV_BYTES + TAG_BYTES) return null
      try {
        const decipher = createDecipheriv('aes-256-gcm', key, raw.subarray(0, IV_BYTES))
        decipher.setAuthTag(raw.subarray(raw.length - TAG_BYTES))
        const plain = Buffer.concat([decipher.update(raw.subarray(IV_BYTES, raw.length - TAG_BYTES)), decipher.final()])
        const fields = JSON.parse(plain.toString('utf8'))
        if (fields === null || typeof fields !== 'object') return null
        if (typeof fields.x !== 'number' || fields.x < now()) return null
        return fields
      } catch {
        return null
      }
    },
  }
}

export type Contact = { unsubscribed?: boolean; first_name?: string | null; last_name?: string | null }

/** A Resend API client bound to a key and a `fetch`. */
export function resendClient(apiKey: string, fetch: typeof globalThis.fetch) {
  function call(method: string, path: string, body?: unknown, headers: Record<string, string> = {}) {
    return fetch(`${RESEND_API}${path}`, {
      method,
      headers: { authorization: `Bearer ${apiKey}`, 'content-type': 'application/json', ...headers },
      body: body ? JSON.stringify(body) : undefined,
    })
  }

  async function ensure(res: globalThis.Response, what: string) {
    if (res.ok) return
    const detail = await res.text().catch(() => '')
    throw new Error(`${what} failed: ${res.status} ${detail}`)
  }

  /** The contact, or null when Resend has none for the address. */
  async function findContact(email: string): Promise<Contact | null> {
    const res = await call('GET', `/contacts/${encodeURIComponent(email)}`)
    if (res.status === 404) return null
    await ensure(res, 'get contact')
    return (await res.json()) as Contact
  }

  return { call, ensure, findContact }
}
