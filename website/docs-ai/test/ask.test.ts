import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { describe, expect, it } from 'vitest'

import { type AskDeps, createAskHandler } from '../src/ask'
import { HistorySigner } from '../src/guard'
import { clientKey, type HttpRequest, type ResponseStream } from '../src/http'
import { IndexStore } from '../src/index-store'
import { AnswerError, type AnswerInput, type AnswerModel } from '../src/model'
import { SYSTEM_PROMPT } from '../src/prompt'
import { MAX_BODY_BYTES } from '../src/request'
import { type AskEvent, decodeEvents, encodeEvent } from '../src/sse'

const FIXTURES = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures')
const store = new IndexStore(FIXTURES, 0)

/** A model that answers with fixed deltas, and records what it was asked. */
function fakeModel(deltas: string[], fail?: Error): AnswerModel & { inputs: AnswerInput[] } {
  const inputs: AnswerInput[] = []
  return {
    inputs,
    async *answer(input) {
      inputs.push(input)
      for (const d of deltas) yield d
      if (fail) throw fail
    },
  }
}

/** A stand-in for the SDK's OutputStream: records messages and body bytes. */
function fakeResponse(failAfterWrites = Number.POSITIVE_INFINITY) {
  let writes = 0
  const messages: unknown[] = []
  let body = ''
  let closed = false
  const response: ResponseStream = {
    async write(chunk) {
      writes += 1
      if (writes > failAfterWrites)
        throw Object.assign(new Error('the reader closed the stream'), { code: 'STREAM_CLOSED' })
      body += typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString()
    },
    async send(message) {
      messages.push(message)
    },
    async close() {
      closed = true
    },
    async abort() {
      closed = true
    },
  }
  return { response, messages, body: () => body, closed: () => closed }
}

const config: AskDeps['config'] = {
  allowedOrigins: ['http://localhost:3100', 'https://iii.dev'],
  contextTokens: 6000,
  maxChunks: 8,
  stream: true,
  rateLimitPerMinute: 10,
  dailyLimitPerClient: 0,
  dailyLimitTotal: 0,
  trustedProxyHops: 1,
  minScore: 0,
}

const signer = new HistorySigner('test-secret')

function handler(model: AnswerModel, overrides: Partial<AskDeps['config']> = {}) {
  return createAskHandler({ config: { ...config, ...overrides }, retriever: (v) => store.get(v), model, signer })
}

function request(body: unknown, headers: Record<string, string> = {}, response?: ResponseStream): HttpRequest {
  return {
    method: 'POST',
    path: '/docs-ai/ask',
    headers: { 'content-type': 'text/plain', origin: 'https://iii.dev', ...headers },
    body: typeof body === 'string' ? body : JSON.stringify(body),
    response,
  }
}

const ask = { question: 'How do I register a function?', version: 'next', language: 'typescript' }

describe('encodeEvent', () => {
  it('writes one data line per event, ended by a blank line', () => {
    expect(encodeEvent({ type: 'delta', text: 'line one\nline two' })).toBe(
      'data: {"type":"delta","text":"line one\\nline two"}\n\n',
    )
    expect(encodeEvent({ type: 'done' })).toBe('data: {"type":"done"}\n\n')
  })

  it('round-trips through decodeEvents', () => {
    const events: AskEvent[] = [
      { type: 'sources', sources: [{ url: '/docs/next/a#b', title: 'A', section: null }] },
      { type: 'delta', text: 'data: not an event\n\n' },
      { type: 'error', message: 'nope' },
    ]
    expect(decodeEvents(events.map(encodeEvent).join(''))).toEqual(events)
  })
})

describe('docs::ask, streaming', () => {
  it('sends status and headers, then sources, deltas and done as SSE', async () => {
    const model = fakeModel(['Use ', '`registerFunction` [1].'])
    const res = fakeResponse()
    const result = await handler(model)(request(ask, {}, res.response))

    expect(result).toBeUndefined()
    expect(res.messages[0]).toEqual({ type: 'set_status', status_code: 200 })
    expect(res.messages[1]).toMatchObject({
      type: 'set_headers',
      headers: { 'content-type': 'text/event-stream; charset=utf-8', 'access-control-allow-origin': 'https://iii.dev' },
    })

    const events = decodeEvents(res.body())
    expect(events[0]?.type).toBe('sources')
    const sources = events[0]?.type === 'sources' ? events[0].sources : []
    expect(sources[0]).toEqual({
      url: '/docs/next/using-iii/workers#register-a-function',
      title: 'Workers',
      section: 'Register a function',
    })
    // The guard reads the start of the reply before deciding, so the first deltas arrive joined
    const deltas = events.filter((e) => e.type === 'delta').map((e) => (e.type === 'delta' ? e.text : ''))
    expect(deltas.join('')).toBe('Use `registerFunction` [1].')
    expect(events.at(-1)).toEqual({ type: 'done', verdict: 'answer', sig: signer.sign('Use `registerFunction` [1].') })
  })

  it('numbers the excerpts in the order of the sources event, with the reader context', async () => {
    const model = fakeModel(['ok'])
    const res = fakeResponse()
    await handler(model)(
      request(
        { ...ask, page: '/docs/next/using-iii/workers', history: [{ role: 'user', content: 'hi' }] },
        {},
        res.response,
      ),
    )
    const sources = decodeEvents(res.body())[0]
    const messages = model.inputs[0]?.messages ?? []
    expect(messages[0]).toEqual({ role: 'user', content: 'hi' })
    const last = messages.at(-1)?.content as string
    if (sources?.type !== 'sources') throw new Error('no sources event')
    sources.sources.forEach((s, i) => {
      expect(last).toContain(`<excerpt n="${i + 1}" url="${s.url}"`)
    })
    expect(last).toContain('Preferred SDK language: TypeScript')
    expect(last).toContain('The reader is on the page /docs/next/using-iii/workers')
    expect(last.endsWith('<question>\nHow do I register a function?\n</question>')).toBe(true)
  })

  it('ends with an error event when the model fails mid-answer', async () => {
    const res = fakeResponse()
    await handler(fakeModel(['partial'], new AnswerError('The assistant is busy right now.')))(
      request(ask, {}, res.response),
    )
    // The model failed while the guard was still reading the start of the reply: only the error goes out
    expect(decodeEvents(res.body())).toEqual([{ type: 'error', message: 'The assistant is busy right now.' }])
  })

  it('hides internal errors behind a generic message', async () => {
    const res = fakeResponse()
    await handler(fakeModel([], new Error('ECONNRESET at 10.0.0.1')))(request(ask, {}, res.response))
    const last = decodeEvents(res.body()).at(-1)
    expect(last).toEqual({ type: 'error', message: 'Something went wrong while answering. Try again.' })
  })

  it('stops quietly, and stops the model, when the reader left (writes fail)', async () => {
    let stopped = false
    let yielded = 0
    const model: AnswerModel = {
      async *answer() {
        try {
          for (;;) {
            yielded += 1
            yield 'more'
          }
        } finally {
          stopped = true
        }
      },
    }
    // The sources event goes out, then the reader leaves before the first delta.
    const res = fakeResponse(1)
    await expect(handler(model)(request(ask, {}, res.response))).resolves.toBeUndefined()
    expect(stopped).toBe(true)
    // The guard reads up to 32 characters before deciding; the model is stopped right after
    expect(yielded).toBeLessThanOrEqual(10)
    expect(decodeEvents(res.body()).map((e) => e.type)).toEqual(['sources'])
  })
})

describe('docs::ask, buffered', () => {
  it('returns one JSON response when streaming is off', async () => {
    const res = fakeResponse()
    const result = await handler(fakeModel(['Use ', 'registerFunction [1].']), { stream: false })(
      request(ask, {}, res.response),
    )
    expect(result?.status_code).toBe(200)
    expect(result?.headers['content-type']).toBe('application/json')
    expect(result?.headers['access-control-allow-origin']).toBe('https://iii.dev')
    const body = result?.body as { answer: string; sources: unknown[] }
    expect(body.answer).toBe('Use registerFunction [1].')
    expect(body.sources.length).toBeGreaterThan(0)
    expect(res.messages).toEqual([])
  })

  it('returns JSON when the http worker gives no response stream', async () => {
    const result = await handler(fakeModel(['ok']))(request(ask))
    expect(result?.body).toMatchObject({ answer: 'ok' })
  })

  it('returns a 502 with the reader-safe message when the model fails', async () => {
    const result = await handler(fakeModel([], new AnswerError('declined')), { stream: false })(request(ask))
    expect(result).toMatchObject({ status_code: 502, body: { error: 'declined' } })
  })
})

describe('docs::ask, rejected requests', () => {
  it('returns 400 with {error} for an invalid body, with CORS headers', async () => {
    const res = fakeResponse()
    const result = await handler(fakeModel(['x']))(request({ version: 'next' }, {}, res.response))
    expect(result).toMatchObject({
      status_code: 400,
      headers: { 'access-control-allow-origin': 'https://iii.dev' },
      body: { error: 'question must be a string' },
    })
    expect(res.messages).toEqual([])
    expect((await handler(fakeModel([]))(request('{not json')))?.status_code).toBe(400)
  })

  it('returns 404 for a version with no index', async () => {
    const result = await handler(fakeModel([]))(request({ ...ask, version: '0-1-0' }))
    expect(result).toMatchObject({ status_code: 404, body: { error: 'no docs index for version "0-1-0"' } })
  })

  it('returns 403 for an Origin that is not allowed, and allows a request with no Origin', async () => {
    const result = await handler(fakeModel(['x']))(request(ask, { origin: 'https://evil.example' }))
    expect(result).toMatchObject({
      status_code: 403,
      headers: { 'access-control-allow-origin': 'http://localhost:3100' },
    })

    const noOrigin = request(ask)
    delete noOrigin.headers?.origin
    expect((await handler(fakeModel(['x']))(noOrigin))?.status_code).toBe(200)
  })

  it('echoes an allowed Origin', async () => {
    const result = await handler(fakeModel(['x']))(request(ask, { origin: 'http://localhost:3100' }))
    expect(result?.headers['access-control-allow-origin']).toBe('http://localhost:3100')
  })

  it('returns 429 past the per-client limit, whatever the caller puts in X-Forwarded-For', async () => {
    const h = handler(fakeModel(['x']), { rateLimitPerMinute: 2 })
    // The CDN appends the address it saw (203.0.113.7); the entries before it are the caller's own
    const from = (spoof: string) => ({ 'x-forwarded-for': `${spoof}, 203.0.113.7` })
    expect((await h(request(ask, from('1.1.1.1'))))?.status_code).toBe(200)
    expect((await h(request(ask, from('2.2.2.2'))))?.status_code).toBe(200)
    expect((await h(request(ask, from('3.3.3.3'))))?.status_code).toBe(429)
    expect((await h(request(ask, { 'x-forwarded-for': '198.51.100.1' })))?.status_code).toBe(200)
  })

  it('reads the client address the trusted proxies wrote', () => {
    const req = (xff: string): HttpRequest => ({ headers: { 'x-forwarded-for': xff } })
    expect(clientKey(req('6.6.6.6, 203.0.113.7'))).toBe('203.0.113.7')
    expect(clientKey(req('6.6.6.6, 203.0.113.7, 10.0.0.1'), 2)).toBe('203.0.113.7')
    expect(clientKey(req('203.0.113.7'), 2)).toBe('203.0.113.7')
    expect(clientKey(req('6.6.6.6, 203.0.113.7'), 0)).toBe('6.6.6.6')
    expect(clientKey({ headers: { 'x-real-ip': '192.0.2.1' } })).toBe('192.0.2.1')
  })

  it('rejects an oversized raw body without reading past the limit', async () => {
    let read = 0
    let cancelled = false
    const big = new Uint8Array(64 * 1024)
    const req: HttpRequest = {
      ...request(ask),
      body: undefined,
      request_body: {
        text: async () => {
          throw new Error('text() must not be used when the stream can be iterated')
        },
        async *[Symbol.asyncIterator]() {
          for (let i = 0; i < 1000; i++) {
            read += big.byteLength
            yield big
          }
        },
        cancel: async () => {
          cancelled = true
        },
      },
    }
    const result = await handler(fakeModel(['ok']))(req)
    expect(result?.status_code).toBe(400)
    expect(read).toBeLessThanOrEqual(MAX_BODY_BYTES + big.byteLength)
    expect(cancelled).toBe(true)
  })

  it('reads the raw request body chunk by chunk', async () => {
    const bytes = new TextEncoder().encode(JSON.stringify(ask))
    const req: HttpRequest = {
      ...request(ask),
      body: undefined,
      request_body: {
        text: async () => '',
        async *[Symbol.asyncIterator]() {
          yield bytes.slice(0, 10)
          yield bytes.slice(10)
        },
      },
    }
    expect((await handler(fakeModel(['ok']))(req))?.status_code).toBe(200)
  })

  it('reads the raw request body when the http worker left body empty', async () => {
    const req: HttpRequest = {
      ...request(ask),
      body: undefined,
      request_body: { text: async () => JSON.stringify(ask) },
    }
    expect((await handler(fakeModel(['ok']))(req))?.status_code).toBe(200)
  })
})

describe('system prompt', () => {
  it('carries the iii conventions and no per-request values (so it caches)', () => {
    for (const rule of ['::', '`call`', 'leading slash', '`expression`', '[1]']) expect(SYSTEM_PROMPT).toContain(rule)
    expect(SYSTEM_PROMPT).not.toMatch(/\$\{/)
  })
})
