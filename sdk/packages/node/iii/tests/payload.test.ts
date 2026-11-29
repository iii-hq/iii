import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, it, expect } from 'vitest'
import {
  redact,
  redactAndTruncate,
  REDACTED_PLACEHOLDER,
  resolveMaxBytesFromEnv,
} from '@iii-dev/helpers/observability'

/** Shared vectors the engine and every SDK run (`sdk/fixtures/redaction`). */
const URL_VECTORS = resolve(__dirname, '../../../../fixtures/redaction/url-credentials.json')

describe('redact', () => {
  it('redacts top-level sensitive keys', () => {
    const out = redact({ api_key: 'sk-abc123', model: 'claude-3-5' }) as Record<string, unknown>
    expect(out.api_key).toBe(REDACTED_PLACEHOLDER)
    expect(out.model).toBe('claude-3-5')
  })

  it('redacts nested sensitive keys', () => {
    const out = redact({
      headers: { Authorization: 'Bearer xyz', 'Content-Type': 'application/json' },
      config: { secret: 'hush' },
    }) as Record<string, Record<string, string>>
    expect(out.headers.Authorization).toBe(REDACTED_PLACEHOLDER)
    expect(out.headers['Content-Type']).toBe('application/json')
    expect(out.config.secret).toBe(REDACTED_PLACEHOLDER)
  })

  it('walks into arrays', () => {
    const out = redact({
      accounts: [
        { access_token: 'a', user: 'alice' },
        { access_token: 'b', user: 'bob' },
      ],
    }) as { accounts: Array<{ access_token: string; user: string }> }
    expect(out.accounts[0].access_token).toBe(REDACTED_PLACEHOLDER)
    expect(out.accounts[0].user).toBe('alice')
    expect(out.accounts[1].access_token).toBe(REDACTED_PLACEHOLDER)
  })

  it('redacts sensitive parent key wholesale', () => {
    const out = redact({
      credentials: [{ user: 'alice', token: 'a' }],
    }) as Record<string, unknown>
    // `credentials` itself is a sensitive key → whole subtree redacted.
    expect(out.credentials).toBe(REDACTED_PLACEHOLDER)
  })

  it('matches keys case-insensitively', () => {
    const out = redact({ API_KEY: 'x', PassWord: 'y', client_SECRET: 'z' }) as Record<string, unknown>
    expect(out.API_KEY).toBe(REDACTED_PLACEHOLDER)
    expect(out.PassWord).toBe(REDACTED_PLACEHOLDER)
    expect(out.client_SECRET).toBe(REDACTED_PLACEHOLDER)
  })

  it('redacts bare and suffix token keys, not substrings', () => {
    const out = redact({
      token: 'tok-1',
      id_token: 'tok-2',
      notification: 'ping',
      function_id: 'do_thing',
    }) as Record<string, unknown>
    expect(out.token).toBe(REDACTED_PLACEHOLDER)
    expect(out.id_token).toBe(REDACTED_PLACEHOLDER)
    expect(out.notification).toBe('ping')
    expect(out.function_id).toBe('do_thing')
  })

  it('handles null and primitives without crashing', () => {
    expect(redact(null)).toBe(null)
    expect(redact(undefined)).toBe(undefined)
    expect(redact(42)).toBe(42)
    expect(redact('hello')).toBe('hello')
    expect(redact(true)).toBe(true)
  })
})

describe('redact: credentials in URL values', () => {
  const { cases } = JSON.parse(readFileSync(URL_VECTORS, 'utf8')) as {
    cases: { note: string; value: string; expect: string }[]
  }
  const wrap = (value: string) => ({ headers: { location: value }, links: [value] })

  it('loads the shared vectors', () => {
    expect(cases.length).toBeGreaterThan(10)
  })

  it.each(cases.map((c) => [c.note, c] as const))('%s', (_note, { value, expect: expected }) => {
    expect(redact(wrap(value))).toEqual(wrap(expected))
    expect(redact(wrap(expected))).toEqual(wrap(expected))
  })

  it('redacts the location of an HTTP redirect to a presigned URL', () => {
    const response = {
      status_code: 302,
      headers: {
        location:
          'https://acct.r2.cloudflarestorage.com/bucket/key?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AK%2F20261126&X-Amz-Signature=abc',
      },
      body: { upload: { url: 'http://localhost:49200/v1/objects/upload?token=eyJ.a.b' } },
    }
    const { json } = redactAndTruncate(response)
    expect(json).toBe(
      '{"status_code":302,"headers":{"location":"https://acct.r2.cloudflarestorage.com/bucket/key?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=[REDACTED]&X-Amz-Signature=[REDACTED]"},"body":{"upload":{"url":"http://localhost:49200/v1/objects/upload?token=[REDACTED]"}}}',
    )
    expect(redact(JSON.parse(json))).toEqual(JSON.parse(json))
  })

  it('reads a payload that is a URL, and leaves other strings alone', () => {
    expect(redact('/v1/objects/download?token=abc')).toBe('/v1/objects/download?token=[REDACTED]')
    expect(redact('see https://h.example/?token=abc')).toBe('see https://h.example/?token=abc')
    expect(redact('ana@example.com')).toBe('ana@example.com')
    expect(redact({ 'https://h.example/?token=abc': 1 })).toEqual({ 'https://h.example/?token=abc': 1 })
  })

  it('replaces a URL under a sensitive key whole', () => {
    expect(redact({ token: 'https://h.example/?sig=a' })).toEqual({ token: REDACTED_PLACEHOLDER })
  })

  it('redacts what a toJSON method returns at serialization', () => {
    const url = 'https://h.example/x?token=SECRET&page=2'
    const redactedUrl = 'https://h.example/x?token=[REDACTED]&page=2'
    // The same as the plain string would give, nested or at the root.
    expect(redactAndTruncate({ link: { toJSON: () => url } }).json).toBe(redactAndTruncate({ link: url }).json)
    expect(redactAndTruncate({ link: { toJSON: () => url } }).json).toBe(`{"link":"${redactedUrl}"}`)
    expect(redactAndTruncate({ toJSON: () => url }).json).toBe(`"${redactedUrl}"`)
    expect(redactAndTruncate([{ toJSON: () => url }]).json).toBe(`["${redactedUrl}"]`)
    // A boxed string serializes as its text, whether toJSON returns it or it is in the payload.
    expect(redactAndTruncate({ link: { toJSON: () => new String(url) } }).json).toBe(`{"link":"${redactedUrl}"}`)
    expect(redactAndTruncate({ link: new String(url) }).json).toBe(`{"link":"${redactedUrl}"}`)
    expect(redactAndTruncate(new String(url)).json).toBe(`"${redactedUrl}"`)
    expect(redact(new String(url))).toBe(redactedUrl)
    // A boxed string's own valueOf or toString neither breaks nor changes it.
    const shadowed = new String(url)
    Object.defineProperty(shadowed, 'valueOf', { value: null })
    Object.defineProperty(shadowed, 'toString', { value: () => 'https://h.example/y?token=OTHER' })
    expect(redactAndTruncate({ link: shadowed }).json).toBe(`{"link":"${redactedUrl}"}`)
    expect(redactAndTruncate({ link: { toJSON: () => shadowed } }).json).toBe(`{"link":"${redactedUrl}"}`)
    expect(redact(shadowed)).toBe(redactedUrl)
    // A boxed string with its own toJSON is serialized through it, as JSON.stringify does.
    const withToJSON = new String('plain')
    Object.defineProperty(withToJSON, 'toJSON', { value: () => url })
    expect(redactAndTruncate({ link: withToJSON }).json).toBe(`{"link":"${redactedUrl}"}`)
    const returnsItself = new String(url)
    Object.defineProperty(returnsItself, 'toJSON', {
      value(this: string) {
        return this
      },
    })
    expect(redactAndTruncate({ link: returnsItself }).json).toBe(`{"link":"${redactedUrl}"}`)
    const throws = new String(url)
    Object.defineProperty(throws, 'toJSON', {
      value: () => {
        throw new Error('no')
      },
    })
    expect(redactAndTruncate({ link: throws }).json).toBe('null')
    // Something that only inherits from String.prototype is not a string.
    expect(() => redactAndTruncate({ x: Object.create(String.prototype) })).not.toThrow()
    // An object it returns goes through the key rule too.
    expect(
      redactAndTruncate({
        creds: { toJSON: () => ({ password: 'hunter2', remote: 'https://deploy:pw@git.example.com/r' }) },
      }).json,
    ).toBe('{"creds":{"password":"[REDACTED]","remote":"https://deploy:[REDACTED]@git.example.com/r"}}')
  })

  it('leaves serialized values that need no redaction as they are', () => {
    const value = {
      note: 'see https://h.example/?token=abc',
      next: 'https://h.example/x?token=[REDACTED]&page=2',
      n: 1,
      at: { toJSON: () => '2026-11-28T12:00:00.000Z' },
      list: ['a', null, true],
    }
    const { json } = redactAndTruncate(value)
    expect(json).toBe(
      '{"note":"see https://h.example/?token=abc","next":"https://h.example/x?token=[REDACTED]&page=2","n":1,"at":"2026-11-28T12:00:00.000Z","list":["a",null,true]}',
    )
    expect(redactAndTruncate(JSON.parse(json)).json).toBe(json)
  })
})

describe('redactAndTruncate', () => {
  it('returns untruncated when under limit', () => {
    const { json, truncated } = redactAndTruncate({ model: 'claude-3-5' }, 4096)
    expect(truncated).toBe(false)
    expect(json).not.toContain('[TRUNCATED]')
  })

  it('truncates when over limit', () => {
    const big = 'x'.repeat(8192)
    const { json, truncated } = redactAndTruncate({ blob: big }, 4096)
    expect(truncated).toBe(true)
    expect(json).toContain('[TRUNCATED]')
    expect(Buffer.byteLength(json, 'utf8')).toBeLessThanOrEqual(4096)
  })

  it('respects maxBytes when smaller than the truncation marker', () => {
    // The marker itself is ~16 bytes; output must never exceed maxBytes
    // even when the cap is below marker length.
    const big = 'x'.repeat(100)
    for (const max of [1, 4, 8, 12]) {
      const { json, truncated } = redactAndTruncate({ blob: big }, max)
      expect(truncated).toBe(true)
      expect(Buffer.byteLength(json, 'utf8')).toBeLessThanOrEqual(max)
    }
  })

  it('never truncates when maxBytes is null (default)', () => {
    const big = 'x'.repeat(1_000_000)
    const { json, truncated } = redactAndTruncate({ blob: big })
    expect(truncated).toBe(false)
    expect(json).not.toContain('[TRUNCATED]')
    expect(Buffer.byteLength(json, 'utf8')).toBeGreaterThan(1_000_000)
  })

  it('never truncates when maxBytes is 0', () => {
    const big = 'x'.repeat(8192)
    const { json, truncated } = redactAndTruncate({ blob: big }, 0)
    expect(truncated).toBe(false)
    expect(json).not.toContain('[TRUNCATED]')
  })

  it('redaction runs before truncation', () => {
    const { json } = redactAndTruncate(
      { api_key: 'sk-must-not-leak', blob: 'x'.repeat(8192) },
      4096,
    )
    expect(json).not.toContain('sk-must-not-leak')
    expect(json).toContain('[REDACTED]')
  })

  it('preserves valid UTF-8 on truncation', () => {
    const s = 'aéaéaéaé'.repeat(2000)
    const { json, truncated } = redactAndTruncate({ v: s }, 100)
    expect(truncated).toBe(true)
    expect(json.endsWith('..."[TRUNCATED]"')).toBe(true)
  })
})

describe('resolveMaxBytesFromEnv', () => {
  const KEY = 'III_TRACE_PAYLOAD_MAX_BYTES'
  const restore = () => {
    delete process.env[KEY]
  }

  it('returns null when env var is unset', () => {
    restore()
    expect(resolveMaxBytesFromEnv()).toBeNull()
  })

  it('returns null for "0"', () => {
    process.env[KEY] = '0'
    expect(resolveMaxBytesFromEnv()).toBeNull()
    restore()
  })

  it('returns null for "unlimited"', () => {
    process.env[KEY] = 'unlimited'
    expect(resolveMaxBytesFromEnv()).toBeNull()
    restore()
  })

  it('returns the parsed integer for positive values', () => {
    process.env[KEY] = '8192'
    expect(resolveMaxBytesFromEnv()).toBe(8192)
    restore()
  })

  it('returns null for unparseable input', () => {
    process.env[KEY] = 'foo'
    expect(resolveMaxBytesFromEnv()).toBeNull()
    restore()
  })
})
