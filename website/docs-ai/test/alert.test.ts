import { describe, expect, it } from 'vitest'

import { type AlertKind, errorDetail, providerAlert, SlackAlerter } from '../src/alert'
import { loadConfig } from '../src/config'
import { isOpenRouter, KeyMonitor } from '../src/key-check'
import { OpenAICompatibleAnswerModel } from '../src/model-openai'

const DAY = 24 * 60 * 60 * 1000
const NOW = Date.parse('2026-12-04T12:00:00Z')

/** A fetch that records each call and answers with `respond`. */
function recordingFetch(respond: (url: string) => Response) {
  const calls: { url: string; body?: string; auth?: string }[] = []
  const fetchImpl = (async (url: string, init?: RequestInit) => {
    calls.push({
      url,
      body: init?.body ? String(init.body) : undefined,
      auth: (init?.headers as Record<string, string> | undefined)?.authorization,
    })
    return respond(url)
  }) as unknown as typeof fetch
  return { calls, fetchImpl }
}

/** An alerter that only records what it was told. */
function recordingAlerter() {
  const sent: { kind: AlertKind; text: string }[] = []
  return { sent, alerter: { notify: async (kind: AlertKind, text: string) => void sent.push({ kind, text }) } }
}

describe('SlackAlerter', () => {
  it('posts to the webhook, then drops the same kind within the cooldown', async () => {
    let now = NOW
    const { calls, fetchImpl } = recordingFetch(() => new Response('ok'))
    const a = new SlackAlerter({
      webhookUrl: 'https://hooks.slack.test/x',
      cooldownMs: 60_000,
      where: 'w',
      fetchImpl,
      now: () => now,
    })
    await a.notify('key-rejected', 'first')
    await a.notify('key-rejected', 'again')
    await a.notify('out-of-credit', 'other kind')
    now += 60_000
    await a.notify('key-rejected', 'after the cooldown')
    expect(calls.map((c) => JSON.parse(c.body ?? '{}').text)).toEqual([
      ':warning: *Ask iii* (docs-ai, w): first',
      ':warning: *Ask iii* (docs-ai, w): other kind',
      ':warning: *Ask iii* (docs-ai, w): after the cooldown',
    ])
  })

  it('never throws, and retries the next occurrence when Slack failed', async () => {
    let fail = true
    const { calls, fetchImpl } = recordingFetch(() => new Response('no', { status: fail ? 500 : 200 }))
    const a = new SlackAlerter({
      webhookUrl: 'https://hooks.slack.test/x',
      cooldownMs: 60_000,
      where: 'w',
      fetchImpl,
      now: () => NOW,
    })
    await expect(a.notify('key-rejected', 'x')).resolves.toBeUndefined()
    fail = false
    await a.notify('key-rejected', 'x')
    expect(calls).toHaveLength(2)
  })

  it('only logs without a webhook', async () => {
    const { calls, fetchImpl } = recordingFetch(() => new Response('ok'))
    await new SlackAlerter({ cooldownMs: 0, where: 'w', fetchImpl }).notify('limit-low', 'x')
    expect(calls).toHaveLength(0)
  })
})

describe('providerAlert', () => {
  const body = (message: string) => JSON.stringify({ error: { message, code: 0 } })

  it('reports a rejected key (401) and exhausted credit (402)', () => {
    expect(providerAlert('openrouter.ai', 401, body('User not found.'))).toMatchObject({ kind: 'key-rejected' })
    expect(providerAlert('openrouter.ai', 401, body('User not found.'))?.text).toContain('"User not found."')
    expect(providerAlert('openrouter.ai', 402, body('Insufficient credits'))).toMatchObject({ kind: 'out-of-credit' })
  })

  it('reports a 403 only when it is about a limit, not a moderation flag on a question', () => {
    expect(providerAlert('openrouter.ai', 403, body('Key limit exceeded (monthly limit)'))).toMatchObject({
      kind: 'out-of-credit',
    })
    expect(providerAlert('openrouter.ai', 403, body('Input was flagged by moderation'))).toBeUndefined()
  })

  it('stays quiet for transient errors', () => {
    for (const status of [400, 429, 500, 502, 503]) expect(providerAlert('p', status, 'x')).toBeUndefined()
  })

  it('quotes a short, one-line provider message', () => {
    expect(errorDetail('plain\ntext')).toBe('plain text')
    expect(errorDetail(body('x'.repeat(1000))).length).toBeLessThanOrEqual(301)
  })
})

describe('OpenAICompatibleAnswerModel alerts', () => {
  const config = { model: 'm', maxTokens: 1, openai: { baseUrl: 'https://openrouter.ai/api/v1', apiKey: 'k' } }

  it('alerts on a rejected key and still gives the reader a safe message', async () => {
    const { sent, alerter } = recordingAlerter()
    const { fetchImpl } = recordingFetch(() => new Response('{"error":{"message":"User not found."}}', { status: 401 }))
    const m = new OpenAICompatibleAnswerModel(config, fetchImpl, alerter)
    await expect(m.answer({ messages: [] })[Symbol.asyncIterator]().next()).rejects.toThrow('not available')
    expect(sent).toEqual([expect.objectContaining({ kind: 'key-rejected' })])
    expect(sent[0]?.text).toContain('openrouter.ai')
  })

  it('alerts when out of credit', async () => {
    const { sent, alerter } = recordingAlerter()
    const { fetchImpl } = recordingFetch(
      () => new Response('{"error":{"message":"Insufficient credits"}}', { status: 402 }),
    )
    const m = new OpenAICompatibleAnswerModel(config, fetchImpl, alerter)
    await expect(m.answer({ messages: [] })[Symbol.asyncIterator]().next()).rejects.toThrow('not available')
    expect(sent.map((s) => s.kind)).toEqual(['out-of-credit'])
  })
})

describe('KeyMonitor', () => {
  const keyResponse = (data: Record<string, unknown>) => new Response(JSON.stringify({ data }), { status: 200 })

  function monitor(data: Record<string, unknown> | Response, now = () => NOW) {
    const { sent, alerter } = recordingAlerter()
    const { calls, fetchImpl } = recordingFetch(() => (data instanceof Response ? data : keyResponse(data)))
    const m = new KeyMonitor({ baseUrl: 'https://openrouter.ai/api/v1', apiKey: 'sk-or-k', alerter, fetchImpl, now })
    return { m, sent, calls }
  }

  it('reads GET /key with the key, and is quiet when all is well', async () => {
    const { m, sent, calls } = monitor({
      limit: 100,
      limit_remaining: 74.5,
      limit_reset: 'monthly',
      expires_at: new Date(NOW + 180 * DAY).toISOString(),
    })
    expect(await m.check()).toMatchObject({ limit: 100, limitRemaining: 74.5, limitReset: 'monthly' })
    expect(calls[0]).toMatchObject({ url: 'https://openrouter.ai/api/v1/key', auth: 'Bearer sk-or-k' })
    expect(sent).toEqual([])
  })

  it('warns when 20% or less of the limit is left, and when it is used up', async () => {
    const low = monitor({ limit: 100, limit_remaining: 15, limit_reset: 'monthly' })
    await low.m.check()
    expect(low.sent.map((s) => s.kind)).toEqual(['limit-low'])
    expect(low.sent[0]?.text).toContain("$15.00 of the OpenRouter key's $100.00 limit")
    const none = monitor({ limit: 100, limit_remaining: 0 })
    await none.m.check()
    expect(none.sent.map((s) => s.kind)).toEqual(['out-of-credit'])
  })

  it('warns about expiry once per threshold (30, 14, 7, 3, 1 days), then that it expired', async () => {
    const expiresAt = NOW + 180 * DAY
    let now = NOW + 150 * DAY // 30 days left
    const { sent, alerter } = recordingAlerter()
    const { fetchImpl } = recordingFetch(() => keyResponse({ expires_at: new Date(expiresAt).toISOString() }))
    const m = new KeyMonitor({
      baseUrl: 'https://openrouter.ai/api/v1',
      apiKey: 'k',
      alerter,
      fetchImpl,
      now: () => now,
    })
    for (const daysLeft of [30, 29, 20, 14, 13, 7, 3, 1, 0]) {
      now = expiresAt - daysLeft * DAY
      await m.check()
    }
    expect(sent.map((s) => `${s.kind}:${s.text.match(/in (\d+) day/)?.[1] ?? ''}`)).toEqual([
      'key-expiring:30',
      'key-expiring:14',
      'key-expiring:7',
      'key-expiring:3',
      'key-expiring:1',
      'key-rejected:',
    ])
  })

  it('alerts on a rejected key, and survives other failures', async () => {
    const rejected = monitor(new Response('{"error":{"message":"User not found."}}', { status: 401 }))
    expect(await rejected.m.check()).toBeUndefined()
    expect(rejected.sent.map((s) => s.kind)).toEqual(['key-rejected'])
    const down = monitor(new Response('bad gateway', { status: 502 }))
    expect(await down.m.check()).toBeUndefined()
    expect(down.sent).toEqual([])
  })

  it('runs only for OpenRouter', () => {
    expect(isOpenRouter('https://openrouter.ai/api/v1')).toBe(true)
    expect(isOpenRouter('https://api.openai.com/v1')).toBe(false)
    expect(isOpenRouter('not a url')).toBe(false)
  })
})

describe('alert settings', () => {
  it('reads the webhook, cooldown and check interval, with defaults', () => {
    expect(loadConfig({})).toMatchObject({
      alertSlackWebhookUrl: undefined,
      alertCooldownMs: 3_600_000,
      keyCheckIntervalMs: 86_400_000,
    })
    expect(
      loadConfig({ DOCS_AI_ALERT_SLACK_WEBHOOK_URL: 'https://hooks.slack.com/services/a/b/c' }).alertSlackWebhookUrl,
    ).toBe('https://hooks.slack.com/services/a/b/c')
  })

  it('refuses a webhook that is not an https URL, so alerts are never silently lost', () => {
    expect(() => loadConfig({ DOCS_AI_ALERT_SLACK_WEBHOOK_URL: 'hooks.slack.com/x' })).toThrow(
      'DOCS_AI_ALERT_SLACK_WEBHOOK_URL',
    )
  })
})
