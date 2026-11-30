/** Payload redaction + truncation for invocation event capture. */

export const REDACTED_PLACEHOLDER = '[REDACTED]'
const TRUNCATION_MARKER = '..."[TRUNCATED]"'

/**
 * Resolve the payload byte cap from the environment, returning undefined when
 * unset.
 */
export function resolveMaxBytesFromEnv(): number | null {
  const raw = process.env.III_TRACE_PAYLOAD_MAX_BYTES
  if (raw === undefined) return null
  const trimmed = raw.trim()
  if (trimmed === '' || trimmed.toLowerCase() === 'unlimited') return null
  // parseInt accepts partial parses like "8192mb" → 8192; Python int()
  // and Rust parse::<usize>() reject those. Match the strict semantics.
  if (!/^\d+$/.test(trimmed)) return null
  const parsed = Number(trimmed)
  if (parsed <= 0) return null
  return parsed
}

const SENSITIVE_FRAGMENTS = [
  'api_key',
  'apikey',
  'api-key',
  'password',
  'secret',
  'credential',
  'authorization',
  'auth_token',
  'access_token',
  'refresh_token',
  'bearer',
  'private_key',
  'client_secret',
]

function isSensitiveKey(key: string): boolean {
  const lower = key.toLowerCase()
  if (SENSITIVE_FRAGMENTS.some((fragment) => lower.includes(fragment))) return true
  // `token` alone is too common a substring; require whole-key or suffix match.
  return lower === 'token' || lower.endsWith('_token') || lower.endsWith('-token')
}

/**
 * The engine's key rule (engine/src/workers/observability/redaction.rs), which
 * every SDK applies to URL parameter names: a name stripped to ASCII letters
 * and digits and lowercased is sensitive when it ends in `token` or contains
 * one of these. Object keys keep the rule of `isSensitiveKey`.
 */
const URL_PARAM_FRAGMENTS = [
  'password',
  'passwd',
  'secret',
  'credential',
  'authorization',
  'apikey',
  'privatekey',
  'bearer',
  'cookie',
  'signature',
  'accesstoken',
  'refreshtoken',
  'authtoken',
  'accesskey',
]

/**
 * URL parameter names that carry a credential, lowercased and matched whole:
 * those of signed URLs (S3 and R2 SigV2/SigV4, GCS, Azure SAS, CloudFront, the
 * storage worker's local provider) and short password and auth names (`pwd`,
 * `pass`, Firebase's `auth`), which as fragments would also catch `passage` or
 * `author`. The engine and every SDK carry the same list.
 */
const SENSITIVE_URL_PARAMS = new Set([
  'token',
  'sig',
  'signature',
  'policy',
  'key-pair-id',
  'awsaccesskeyid',
  'x-amz-signature',
  'x-amz-credential',
  'x-amz-security-token',
  'x-goog-signature',
  'x-goog-credential',
  'pwd',
  'pass',
  'auth',
])

/** `text` with every `%XX` escape decoded to one char per byte; a `%` that starts none is kept. */
function percentDecoded(text: string): string {
  return text.replace(/%([0-9A-Fa-f]{2})/g, (_, hex: string) => String.fromCharCode(Number.parseInt(hex, 16)))
}

/**
 * Whether the value of the URL parameter `name` is a credential: its name,
 * percent-decoded (`to%6Ben` is `token`), is sensitive under the engine's key
 * rule or one of `SENSITIVE_URL_PARAMS`. Case is folded for ASCII letters only,
 * so the Kelvin sign (U+212A) never stands for a `k`.
 */
function isSensitiveUrlParam(rawName: string): boolean {
  const name = rawName.includes('%') ? percentDecoded(rawName) : rawName
  const normalized = name.replace(/[^A-Za-z0-9]/g, '').toLowerCase()
  return (
    normalized.endsWith('token') ||
    URL_PARAM_FRAGMENTS.some((fragment) => normalized.includes(fragment)) ||
    SENSITIVE_URL_PARAMS.has(name.replace(/[A-Z]/g, (letter) => letter.toLowerCase()))
  )
}

/** A chain of schemes (`https`, `jdbc:postgresql`) and `://`. No `i` flag: case is ASCII only. */
const URL_SCHEME = /^[A-Za-z][A-Za-z0-9+.-]*(?::[A-Za-z][A-Za-z0-9+.-]*)*:\/\//

/** ASCII whitespace that may come before or after a URL in a string value. */
const URL_SPACE = ' \t\n\f\r'

/**
 * Where the URL in `text` starts and ends: past leading ASCII whitespace and
 * one `<`, and before trailing ASCII whitespace or, after a `<`, the last `>`.
 */
function urlBounds(text: string): [number, number] {
  let start = 0
  while (start < text.length && URL_SPACE.includes(text[start])) start++
  let end = text.length
  while (end > start && URL_SPACE.includes(text[end - 1])) end--
  if (text[start] === '<') {
    start++
    const close = text.lastIndexOf('>', end - 1)
    if (close >= start) end = close
  }
  return [start, end]
}

/**
 * Replaces the credentials in `text` with the placeholder when it is a URL.
 * Past leading ASCII whitespace and one `<` (kept, like trailing whitespace
 * and the closing `>`), a URL starts with a chain of schemes and `://` or with
 * `//` (both with an authority), or with a single `/` (a path, without one).
 * The password of its userinfo goes, or the whole userinfo when it has no `:`
 * (a token used as the user name); the authority runs to the first `/`, `?`
 * or `#`, the userinfo to the last `@` in it. So does the value of every
 * query or fragment parameter whose name is sensitive: the query runs from the
 * first `?` before the first `#` to that `#` in `&`-separated pairs, and the
 * fragment, after the first `#`, is read as `name=value` pairs separated by
 * `&`, `?` or `#` (`#access_token=…`, `#/reset?token=…`,
 * `#/callback#access_token=…`). Everything else is kept as it is; empty and
 * already redacted values are skipped.
 */
function redactUrl(text: string): string {
  const [urlStart, urlEnd] = urlBounds(text)
  const url = text.slice(urlStart, urlEnd)
  let authorityStart = -1
  if (url.startsWith('//')) {
    authorityStart = 2
  } else if (!url.startsWith('/')) {
    const scheme = URL_SCHEME.exec(url)
    if (scheme === null) return text
    authorityStart = scheme[0].length
  }
  const secrets: Array<[number, number]> = []
  const secret = (start: number, end: number) => {
    const value = url.slice(start, end)
    if (value !== '' && value !== REDACTED_PLACEHOLDER) {
      secrets.push([urlStart + start, urlStart + end])
    }
  }
  const params = (start: number, end: number, separators: RegExp) => {
    let paramStart = start
    for (const param of url.slice(start, end).split(separators)) {
      const equals = param.indexOf('=')
      if (equals !== -1 && isSensitiveUrlParam(param.slice(0, equals))) {
        secret(paramStart + equals + 1, paramStart + param.length)
      }
      paramStart += param.length + 1
    }
  }
  if (authorityStart !== -1) {
    let authorityEnd = url.length
    for (let i = authorityStart; i < url.length; i++) {
      const char = url[i]
      if (char === '/' || char === '?' || char === '#') {
        authorityEnd = i
        break
      }
    }
    const at = url.lastIndexOf('@', authorityEnd - 1)
    if (at >= authorityStart) {
      const colon = url.indexOf(':', authorityStart)
      if (colon !== -1 && colon < at) secret(colon + 1, at)
      else secret(authorityStart, at)
    }
  }
  const hash = url.indexOf('#')
  const queryEnd = hash === -1 ? url.length : hash
  const question = url.indexOf('?')
  if (question !== -1 && question < queryEnd) params(question + 1, queryEnd, /&/)
  if (hash !== -1) params(hash + 1, url.length, /[&?#]/)
  if (secrets.length === 0) return text
  let out = ''
  let copied = 0
  for (const [start, end] of secrets) {
    out += text.slice(copied, start) + REDACTED_PLACEHOLDER
    copied = end
  }
  return out + text.slice(copied)
}

/**
 * The text of a boxed string (`new String(…)`), read from its internal value,
 * so an own `valueOf` or `toString` can neither change nor break it. Null for
 * anything else, including an object that only inherits from
 * `String.prototype`. Never throws.
 */
function boxedStringText(value: unknown): string | null {
  if (!(value instanceof String)) return null
  try {
    return String.prototype.toString.call(value)
  } catch {
    return null
  }
}

/** True when `value` has a `toJSON` method, which `JSON.stringify` calls first. Never throws. */
function hasToJSON(value: object): boolean {
  try {
    return typeof (value as { toJSON?: unknown }).toJSON === 'function'
  } catch {
    return false
  }
}

/**
 * Recursively redact values of sensitive keys, and the credentials in string
 * values that are URLs: the password of the userinfo (the whole userinfo when
 * it has no password) and the values of query and fragment parameters with a
 * sensitive name, such as the signature of a presigned URL.
 * Returns a new value.
 *
 * @param value - The value to recursively redact.
 */
export function redact(value: unknown): unknown {
  if (value === null || value === undefined) return value
  if (typeof value === 'string') return redactUrl(value)
  if (value instanceof String) {
    // A boxed string (`new String(…)`) serializes as its text, not as an
    // object. One with a toJSON method is kept as it is: serialization calls
    // it, and the replacer redacts what it returns.
    if (hasToJSON(value)) return value
    const text = boxedStringText(value)
    if (text !== null) return redactUrl(text)
  }
  if (Array.isArray(value)) return value.map(redact)
  if (typeof value === 'object') {
    const out: Record<string, unknown> = {}
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      out[k] = isSensitiveKey(k) ? REDACTED_PLACEHOLDER : redact(v)
    }
    return out
  }
  return value
}

/**
 * `JSON.stringify` replacer that applies the rule again to what serialization
 * makes of the value `redact` returned. A `toJSON` method (an object may carry
 * its own, which `redact` copies without calling) returns a value `redact`
 * never saw, such as a URL string or an object with a `password` key. What
 * `redact` already handled comes back unchanged. A boxed string returned by
 * `toJSON` reaches the replacer before `JSON.stringify` unboxes it, so it is
 * read as its text here.
 */
function redactSerialized(key: string, value: unknown): unknown {
  if (key !== '' && isSensitiveKey(key)) return REDACTED_PLACEHOLDER
  if (typeof value === 'string') return redactUrl(value)
  // The replacer runs after toJSON, so a boxed string here is unboxed next:
  // return its redacted text, which is then written as it is.
  const text = boxedStringText(value)
  return text === null ? value : redactUrl(text)
}

/**
 * Redact then serialize to JSON, optionally capped at `maxBytes`. The
 * serialized result is redacted too, so a value that becomes a URL string or
 * an object only when it is serialized (`toJSON`) is covered.
 *
 * @param value - The value to redact and serialize.
 * @param maxBytes - Maximum serialized size in bytes; null leaves it uncapped.
 */
export function redactAndTruncate(
  value: unknown,
  maxBytes: number | null = null,
): { json: string; truncated: boolean } {
  const redacted = redact(value)
  let serialized: string
  try {
    serialized = JSON.stringify(redacted, redactSerialized) ?? 'null'
  } catch {
    serialized = 'null'
  }

  if (maxBytes === null || maxBytes === undefined || maxBytes <= 0) {
    return { json: serialized, truncated: false }
  }

  const byteLen = Buffer.byteLength(serialized, 'utf8')
  if (byteLen <= maxBytes) {
    return { json: serialized, truncated: false }
  }

  const markerLen = Buffer.byteLength(TRUNCATION_MARKER, 'utf8')
  // When maxBytes is smaller than the marker itself, emit only a
  // truncated marker so the result never exceeds the cap.
  if (maxBytes <= markerLen) {
    return { json: TRUNCATION_MARKER.slice(0, maxBytes), truncated: true }
  }

  const cap = maxBytes - markerLen
  const buf = Buffer.from(serialized, 'utf8')
  let cut = Math.min(cap, buf.length)
  // Walk back to a UTF-8 boundary so we don't emit half-codepoints.
  while (cut > 0 && (buf[cut] & 0xc0) === 0x80) {
    cut -= 1
  }
  const truncated = buf.subarray(0, cut).toString('utf8') + TRUNCATION_MARKER
  return { json: truncated, truncated: true }
}
