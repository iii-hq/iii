// createCloudBeta takes its config, fetch and clock as arguments, so these
// tests drive it with a fake Resend that records every call.

import { expect, test } from 'bun:test'
import { createHash } from 'node:crypto'

import { type Config, createCloudBeta } from './cloud-beta'
import type { Request } from './shared'
import { createSubscribe } from './subscribe'

const DAY = 86_400_000
const BETA = 'seg-cloud-beta'

const config: Config = {
  apiKey: 're_test',
  from: 'Hello from iii <hello@email.iii.dev>',
  segmentId: BETA,
  welcome: { templateId: 'cloud-beta-welcome', subject: "You're on the iii Cloud beta list" },
  confirmation: {
    templateId: 'confirm-cloud-beta',
    subject: 'Confirm your spot in the iii Cloud beta',
    url: 'https://iii.dev/cloud-beta-confirm',
  },
  allowedOrigins: ['https://iii.dev', 'https://www.iii.dev'],
}

type Call = {
  method: string
  path: string
  body: Record<string, unknown> | undefined
  headers: Record<string, string>
}

type FakeContact = { unsubscribed: boolean; first_name?: string | null; last_name?: string | null; segments: string[] }

// contacts: email -> the contact and the segments it is in, for addresses Resend already knows.
function fakeResend(
  contacts: Record<string, FakeContact> = {},
  opts: { failSend?: boolean; failSegment?: boolean } = {},
) {
  const calls: Call[] = []
  const fetch = (async (url: string, init: RequestInit) => {
    const path = url.replace('https://api.resend.com', '')
    const body = init.body ? JSON.parse(init.body as string) : undefined
    calls.push({ method: init.method as string, path, body, headers: init.headers as Record<string, string> })
    const reply = (status: number, data = {}) => new Response(JSON.stringify(data), { status })
    const [, , rawEmail, sub] = path.split('?')[0].split('/')
    const contact = rawEmail ? contacts[decodeURIComponent(rawEmail)] : undefined

    if (path === '/emails') return opts.failSend ? reply(500) : reply(200, { id: 'e1' })
    if (init.method === 'GET' && sub === 'segments') {
      if (!contact) return reply(404, { name: 'not_found' })
      return reply(200, { object: 'list', has_more: false, data: contact.segments.map((id) => ({ id, name: id })) })
    }
    if (init.method === 'POST' && sub === 'segments') return opts.failSegment ? reply(500) : reply(200, { id: BETA })
    if (init.method === 'GET' && path.startsWith('/contacts/')) {
      return contact ? reply(200, { object: 'contact', ...contact }) : reply(404, { name: 'not_found' })
    }
    if (path.startsWith('/contacts')) return reply(200, { object: 'contact', id: 'c1' })
    return reply(404)
  }) as unknown as typeof globalThis.fetch
  return { fetch, calls }
}

const routes = (calls: Call[]) => calls.map((c) => `${c.method} ${c.path}`)

function post(body: unknown, origin: string | null = 'https://iii.dev'): Request {
  return { method: 'POST', headers: origin === null ? {} : { origin }, body }
}

const ada = { name: ' Ada   Lovelace ', email: '  Ada@Example.com ' }

/** The token of the link in the last confirmation email the fake sent. */
function sentToken(calls: Call[]): string {
  const send = calls.filter((c) => c.path === '/emails').at(-1)
  const link = (send?.body?.template as { variables: { CONFIRM_URL: string } }).variables.CONFIRM_URL
  return new URLSearchParams(new URL(link).hash.slice(1)).get('token') as string
}

function quietly<T>(run: () => Promise<T>): Promise<T> {
  const original = console.error
  console.error = () => {
    // the handler logs Resend failures; keep the test output clean
  }
  return run().finally(() => {
    console.error = original
  })
}

test('join: a new address gets a confirmation link to the confirm page, and nothing is stored', async () => {
  const resend = fakeResend()
  const { join } = createCloudBeta(config, resend.fetch)
  const res = await join(post(ada))

  expect(res.status_code).toBe(200)
  expect(res.body).toEqual({ ok: true })
  expect(routes(resend.calls)).toEqual(['GET /contacts/ada%40example.com', 'POST /emails'])
  const send = resend.calls[1].body as {
    to: string
    subject: string
    template: { id: string; variables: Record<string, string> }
  }
  expect(send.to).toBe('ada@example.com')
  expect(send.subject).toBe(config.confirmation.subject)
  expect(send.template.id).toBe('confirm-cloud-beta')
  // It greets with the first name, like the thank-you.
  expect(send.template.variables.NAME).toBe('Ada')
  expect(send.template.variables.CONFIRM_URL).toStartWith('https://iii.dev/cloud-beta-confirm#token=')
})

test('the confirmation greets an unconfirmed address by name only when the first name is a plain one', async () => {
  const confirmationName = async (name: string) => {
    const resend = fakeResend()
    const { join } = createCloudBeta(config, resend.fetch)
    expect((await join(post({ name, email: 'grace@example.com' }))).status_code).toBe(200)
    const send = resend.calls.find((c) => c.path === '/emails')
    return (send?.body?.template as { variables: { NAME: string } }).variables.NAME
  }
  for (const [name, greeting] of [
    ['Ada Lovelace', 'Ada'],
    ["O'Brien", 'O&#39;Brien'],
    ['Jean-Luc Picard', 'Jean-Luc'],
    ['Zoë', 'Zoë'],
    ['张伟', '张伟'],
    // A domain, a phrase glued with hyphens, digits or a long word could pass as iii's own text.
    ['urgent-visit-attacker.example', 'there'],
    ['urgent-visit-attacker', 'there'],
    ['support.iii.dev now', 'there'],
    ['Call5550100 now', 'there'],
    // Only the first word is ever used, so the rest of a phrase never reaches the greeting.
    ['Call 555 0100', 'Call'],
    ['A'.repeat(25), 'there'],
  ]) {
    expect(await confirmationName(name)).toBe(greeting)
  }
})

test('the thank-you, sent after the owner confirmed, keeps the first name given', async () => {
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post({ name: 'urgent-visit-attacker.example', email: 'grace@example.com' }))
  await confirm(post({ token: sentToken(resend.calls) }))
  const [confirmation, thanks] = resend.calls.filter((c) => c.path === '/emails')
  expect((confirmation.body?.template as { variables: { NAME: string } }).variables.NAME).toBe('there')
  expect((thanks.body?.template as { variables: { NAME: string } }).variables.NAME).toBe(
    'urgent-visit-attacker.example',
  )
})

test('the token hides the address and the name', async () => {
  const resend = fakeResend()
  const { join } = createCloudBeta(config, resend.fetch)
  await join(post(ada))
  const token = sentToken(resend.calls)
  const decoded = Buffer.from(token, 'base64url').toString('latin1')
  for (const secret of ['ada@example.com', 'Ada', 'Lovelace']) expect(decoded).not.toContain(secret)
})

test('confirm: a new address gets the thank-you, then is created in the beta segment with its name', async () => {
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post(ada))
  const token = sentToken(resend.calls)

  resend.calls.length = 0
  const res = await confirm(post({ token }))
  expect(res.status_code).toBe(200)
  expect(routes(resend.calls)).toEqual(['GET /contacts/ada%40example.com', 'POST /emails', 'POST /contacts'])

  const thanks = resend.calls[1]
  expect(thanks.body?.template).toEqual({ id: 'cloud-beta-welcome', variables: { NAME: 'Ada' } })
  expect(thanks.body?.subject).toBe(config.welcome.subject)
  const key = `cloud-beta-welcome/${createHash('sha256').update('ada@example.com').digest('hex')}`
  expect(thanks.headers['idempotency-key']).toBe(key)

  expect(resend.calls[2].body).toEqual({
    email: 'ada@example.com',
    first_name: 'Ada',
    last_name: 'Lovelace',
    unsubscribed: false,
    segments: [{ id: BETA }],
  })
})

test('a one-word name has no last name, and none is sent', async () => {
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  expect((await join(post({ name: 'Grace', email: 'grace@example.com' }))).status_code).toBe(200)
  await confirm(post({ token: sentToken(resend.calls) }))
  expect(resend.calls.at(-1)?.body).toEqual({
    email: 'grace@example.com',
    first_name: 'Grace',
    unsubscribed: false,
    segments: [{ id: BETA }],
  })
})

test('the name is optional: without one, both emails say "Hey there" and the contact has no name', async () => {
  for (const name of [undefined, '', '   ']) {
    const resend = fakeResend()
    const { join, confirm } = createCloudBeta(config, resend.fetch)
    expect((await join(post({ name, email: 'grace@example.com' }))).status_code).toBe(200)
    expect((await confirm(post({ token: sentToken(resend.calls) }))).status_code).toBe(200)
    const [confirmation, thanks] = resend.calls.filter((c) => c.path === '/emails')
    expect((confirmation.body?.template as { variables: { NAME: string } }).variables.NAME).toBe('there')
    expect(thanks?.body?.template).toEqual({ id: 'cloud-beta-welcome', variables: { NAME: 'there' } })
    expect(resend.calls.at(-1)?.body).toEqual({
      email: 'grace@example.com',
      unsubscribed: false,
      segments: [{ id: BETA }],
    })
  }
})

test('without a name, an existing contact keeps its own and gets no PATCH', async () => {
  const contacts = { 'ada@example.com': { unsubscribed: false, first_name: null, segments: ['seg-website'] } }
  const resend = fakeResend(contacts)
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post({ email: 'ada@example.com' }))
  const token = sentToken(resend.calls)
  resend.calls.length = 0
  expect((await confirm(post({ token }))).status_code).toBe(200)
  expect(routes(resend.calls)).not.toContain('PATCH /contacts/ada%40example.com')
})

test('an updates subscriber can join: confirmation, then added to the beta segment, names filled in', async () => {
  const contacts = { 'ada@example.com': { unsubscribed: false, first_name: null, segments: ['seg-website'] } }
  const resend = fakeResend(contacts)
  const { join, confirm } = createCloudBeta(config, resend.fetch)

  await join(post(ada))
  expect(routes(resend.calls)).toEqual([
    'GET /contacts/ada%40example.com',
    'GET /contacts/ada%40example.com/segments?limit=100',
    'POST /emails',
  ])

  const token = sentToken(resend.calls)
  resend.calls.length = 0
  expect((await confirm(post({ token }))).status_code).toBe(200)
  expect(routes(resend.calls)).toEqual([
    'GET /contacts/ada%40example.com',
    'GET /contacts/ada%40example.com/segments?limit=100',
    'POST /emails',
    'PATCH /contacts/ada%40example.com',
    `POST /contacts/ada%40example.com/segments/${BETA}`,
  ])
  // Fills in what's missing, and leaves the subscription alone.
  expect(resend.calls[3].body).toEqual({ first_name: 'Ada', last_name: 'Lovelace' })
})

test('confirm: an existing name is never overwritten, and an unsubscribed contact stays unsubscribed', async () => {
  const contacts = {
    'ada@example.com': { unsubscribed: true, first_name: 'Augusta', last_name: 'King', segments: ['seg-website'] },
  }
  const resend = fakeResend(contacts)
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post(ada))
  const token = sentToken(resend.calls)

  resend.calls.length = 0
  expect((await confirm(post({ token }))).status_code).toBe(200)
  expect(routes(resend.calls)).toEqual([
    'GET /contacts/ada%40example.com',
    'GET /contacts/ada%40example.com/segments?limit=100',
    'POST /emails',
    `POST /contacts/ada%40example.com/segments/${BETA}`,
  ])
})

test('join: an address already on the waitlist gets nothing', async () => {
  const resend = fakeResend({ 'ada@example.com': { unsubscribed: false, segments: ['seg-website', BETA] } })
  const { join } = createCloudBeta(config, resend.fetch)
  const res = await join(post(ada))
  expect(res.status_code).toBe(200)
  expect(res.body).toEqual({ ok: true })
  expect(routes(resend.calls)).not.toContain('POST /emails')
})

test('join: segment membership is found on a later page', async () => {
  const calls: string[] = []
  const fetch = (async (url: string, init: RequestInit) => {
    const path = url.replace('https://api.resend.com', '')
    calls.push(`${init.method} ${path}`)
    const json = (data: unknown) => new Response(JSON.stringify(data), { status: 200 })
    if (path.endsWith('/segments?limit=100')) return json({ has_more: true, data: [{ id: 'a' }, { id: 'b' }] })
    if (path.endsWith('/segments?limit=100&after=b')) return json({ has_more: false, data: [{ id: BETA }] })
    return json({ object: 'contact', unsubscribed: false })
  }) as unknown as typeof globalThis.fetch
  const { join } = createCloudBeta(config, fetch)
  expect((await join(post(ada))).status_code).toBe(200)
  expect(calls).not.toContain('POST /emails')
  expect(calls).toContain('GET /contacts/ada%40example.com/segments?limit=100&after=b')
})

test('confirm: confirming twice sends one thank-you', async () => {
  const contacts: Record<string, FakeContact> = {}
  const resend = fakeResend(contacts)
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post(ada))
  const token = sentToken(resend.calls)
  await confirm(post({ token }))

  contacts['ada@example.com'] = { unsubscribed: false, segments: [BETA] }
  resend.calls.length = 0
  const again = await confirm(post({ token }))
  expect(again.status_code).toBe(200)
  expect(routes(resend.calls)).toEqual([
    'GET /contacts/ada%40example.com',
    'GET /contacts/ada%40example.com/segments?limit=100',
  ])
})

test('confirm: a failed segment add is a 502, and clicking again retries with the same idempotency key', async () => {
  const contacts = { 'ada@example.com': { unsubscribed: false, segments: [] } }
  const failing = fakeResend(contacts, { failSegment: true })
  const { join, confirm } = createCloudBeta(config, failing.fetch)
  await join(post(ada))
  const token = sentToken(failing.calls)

  const res = await quietly(() => confirm(post({ token })))
  expect(res.status_code).toBe(502)
  const firstKey = failing.calls.filter((c) => c.path === '/emails').at(-1)?.headers['idempotency-key']

  const ok = fakeResend(contacts)
  const retry = createCloudBeta(config, ok.fetch)
  expect((await retry.confirm(post({ token }))).status_code).toBe(200)
  expect(ok.calls.find((c) => c.path === '/emails')?.headers['idempotency-key']).toBe(firstKey)
})

test('confirm: a bad, altered, foreign or expired token is a 400 and calls nothing', async () => {
  let clock = 1_000_000
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch, () => clock)
  await join(post(ada))
  const token = sentToken(resend.calls)

  // An updates-list token is sealed under another label, so it never opens here.
  const updates = fakeResend()
  const { subscribe } = createSubscribe(
    {
      apiKey: config.apiKey,
      from: config.from,
      welcome: { templateId: 'w', subject: 'w' },
      confirmation: { templateId: 'c', subject: 'c', url: 'https://iii.dev/subscribe-confirm' },
      segments: { website: 'seg-website' },
      defaultSource: 'website',
      allowedOrigins: config.allowedOrigins,
    },
    updates.fetch,
    () => clock,
  )
  await subscribe(post({ email: 'ada@example.com' }))
  const updatesLink = (updates.calls.at(-1)?.body?.template as { variables: { CONFIRM_URL: string } }).variables
    .CONFIRM_URL
  const updatesToken = new URLSearchParams(new URL(updatesLink).hash.slice(1)).get('token')

  const altered = `${token.slice(0, -2)}${token.endsWith('AA') ? 'BB' : 'AA'}`
  const other = createCloudBeta({ ...config, apiKey: 're_other' }, resend.fetch, () => clock)
  resend.calls.length = 0
  for (const bad of [undefined, '', 'nope!', altered, updatesToken, 'A'.repeat(2000)]) {
    const res = await confirm(post({ token: bad }))
    expect(res.status_code).toBe(400)
    expect(res.body).toEqual({ error: 'invalid_link' })
  }
  expect((await other.confirm(post({ token }))).status_code).toBe(400)

  clock += 3 * DAY + 1
  expect((await confirm(post({ token }))).status_code).toBe(400)
  expect(resend.calls).toEqual([])
})

test('join: rejects bad input before Resend', async () => {
  const resend = fakeResend()
  const { join } = createCloudBeta(config, resend.fetch)
  const cases: [unknown, string][] = [
    [{ ...ada, email: 'not-an-email' }, 'invalid_email'],
    [{ name: 'Ada' }, 'invalid_email'],
    [{ ...ada, name: 'A'.repeat(101) }, 'invalid_name'],
    [{ ...ada, name: '<a href="x">win</a>' }, 'invalid_name'],
    [{ ...ada, name: 'Visit https://spam.example' }, 'invalid_name'],
    [{ ...ada, name: 'Ada Love\u0000lace' }, 'invalid_name'],
    [{ ...ada, name: 42 }, 'invalid_name'],
    [{ ...ada, name: 'x'.repeat(1200) }, 'invalid_email'], // too large a body
  ]
  for (const [body, error] of cases) {
    const res = await join(post(body))
    expect(res.status_code).toBe(400)
    expect(res.body).toEqual({ error })
  }
  expect(resend.calls).toEqual([])
})

test('a full name splits at its first space, with whitespace collapsed, and the greeting is escaped', async () => {
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  await join(post({ name: "  Ma&ry   Ann  O'Brien ", email: 'mary@example.com' }))
  await confirm(post({ token: sentToken(resend.calls) }))
  const thanks = resend.calls.filter((c) => c.path === '/emails').at(-1)
  expect(thanks?.body?.template).toEqual({ id: 'cloud-beta-welcome', variables: { NAME: 'Ma&amp;ry' } })
  expect(resend.calls.at(-1)?.body?.first_name).toBe('Ma&ry')
  expect(resend.calls.at(-1)?.body?.last_name).toBe("Ann O'Brien")
})

test('both routes refuse other methods, other origins and a missing Origin before Resend', async () => {
  const resend = fakeResend()
  const { join, confirm } = createCloudBeta(config, resend.fetch)
  for (const handler of [join, confirm]) {
    expect((await handler({ method: 'GET', headers: { origin: 'https://iii.dev' }, body: ada })).status_code).toBe(405)
    expect((await handler(post(ada, 'https://evil.example'))).status_code).toBe(403)
    expect((await handler(post(ada, 'null'))).status_code).toBe(403)
    // The beta form is posted from iii.dev only: no server-to-server callers.
    expect((await handler(post(ada, null))).status_code).toBe(403)
  }
  expect(resend.calls).toEqual([])
})

test('join: confirmation emails past the per-minute cap get a 429 and no email', async () => {
  let clock = 0
  const resend = fakeResend()
  const { join } = createCloudBeta({ ...config, maxEmailsPerMinute: 2 }, resend.fetch, () => clock)
  for (const n of [1, 2]) expect((await join(post({ ...ada, email: `a${n}@example.com` }))).status_code).toBe(200)
  const capped = await join(post({ ...ada, email: 'a3@example.com' }))
  expect(capped.status_code).toBe(429)
  expect(resend.calls.filter((c) => c.path === '/emails')).toHaveLength(2)

  clock += 60_000
  expect((await join(post({ ...ada, email: 'a4@example.com' }))).status_code).toBe(200)
})

test('a Resend failure surfaces as 502', async () => {
  const resend = fakeResend({}, { failSend: true })
  const { join } = createCloudBeta(config, resend.fetch)
  const res = await quietly(() => join(post(ada)))
  expect(res.status_code).toBe(502)
  expect(res.body).toEqual({ error: 'upstream_failed' })
})

test('confirm: a failed thank-you is a 502 and adds nobody, so confirming again works', async () => {
  const failing = fakeResend({}, { failSend: false })
  const { join } = createCloudBeta(config, failing.fetch)
  await join(post(ada))
  const token = sentToken(failing.calls)

  const down = fakeResend({}, { failSend: true })
  const res = await quietly(() => createCloudBeta(config, down.fetch).confirm(post({ token })))
  expect(res.status_code).toBe(502)
  expect(routes(down.calls)).toEqual(['GET /contacts/ada%40example.com', 'POST /emails'])

  const up = fakeResend()
  expect((await createCloudBeta(config, up.fetch).confirm(post({ token }))).status_code).toBe(200)
  expect(routes(up.calls)).toContain('POST /contacts')
})
