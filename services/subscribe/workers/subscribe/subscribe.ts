// The iii.dev email signup, with double opt-in. index.ts binds the handlers:
//
// - POST /api/subscribe (`subscribe`): emails the address a confirmation link.
//   Nothing is stored yet, so a typo or someone else's address never reaches
//   the list.
// - POST /api/subscribe/confirm (`confirm`): the link opens iii.dev/subscribe-confirm
//   with the token after `#`, and its Confirm button posts the token here. This
//   adds the contact to its source's segment and sends the welcome. A button,
//   not the link itself, confirms: mail scanners that open every link can't
//   subscribe anyone, and a fragment never reaches a server log.
//
// The token is the pending signup (address, source, expiry) encrypted and
// authenticated with AES-256-GCM, under a key derived from the Resend API key:
// it hides the address, can't be forged or altered, and expires, so no database
// holds pending signups. An address already on the list is sent nothing, so the
// public endpoint can't mail the same inbox repeatedly; confirmation emails are
// also capped per minute. The welcome goes out once per address
// (Idempotency-Key), before the contact is created: the contact is the record
// that the welcome was sent.

import {
  DAY_MS,
  normalizeEmail,
  onceKey,
  parseBody,
  type Request,
  type Response,
  refused,
  reply,
  resendClient,
  tokens,
  windowLimit,
} from './shared'

export type { Request, Response } from './shared'

export type Config = {
  apiKey: string
  from: string
  /** The welcome, sent once the address is confirmed. */
  welcome: { templateId: string; subject: string }
  /**
   * The confirmation email. Its template reads the link from the `CONFIRM_URL` variable; `url` is
   * the page that confirms (the token is added as `#token=`).
   */
  confirmation: { templateId: string; subject: string; url: string; ttlMs?: number }
  /**
   * Where a signup came from (the body's `source`) to the Resend segment its contact joins. A
   * caller names a source, never a segment ID; a source not listed here is refused.
   */
  segments: Record<string, string>
  /** The source of a body that names none. */
  defaultSource: string
  allowedOrigins: string[]
  /** Most confirmation emails sent per minute (per replica); new addresses past it get a 429. */
  maxEmailsPerMinute?: number
}

/**
 * A signup waiting for its click. `resubscribe` says the address was on the list
 * but unsubscribed when the link was sent: only such a link may re-subscribe it.
 * The link of a first signup can't re-subscribe someone who unsubscribes later.
 */
type Pending = { email: string; source: string; resubscribe: boolean }

/**
 * Tokens seal `{ e: email, s: source, r: resubscribe }` (see `tokens` in shared.ts). The label is
 * the one links have always been sealed under, so links already sent keep working.
 */
const TOKEN_LABEL = 'iii-subscribe/confirm-token/v2'

function openPending(fields: Record<string, unknown> | null): Pending | null {
  if (!fields) return null
  const email = normalizeEmail(fields.e)
  if (!email || typeof fields.s !== 'string') return null
  return { email, source: fields.s, resubscribe: fields.r === true }
}

/** The signup handlers, bound to a Resend account, a `fetch` and a clock. */
export function createSubscribe(
  config: Config,
  fetch: typeof globalThis.fetch = globalThis.fetch,
  now: () => number = Date.now,
) {
  const allowedOrigins = new Set(config.allowedOrigins)
  const takeEmail = windowLimit(config.maxEmailsPerMinute ?? 20, now)
  const links = tokens(config.apiKey, TOKEN_LABEL, now)
  const ttlMs = config.confirmation.ttlMs ?? 3 * DAY_MS
  const { call: resend, ensure, findContact } = resendClient(config.apiKey, fetch)

  /** POST /api/subscribe `{ email, source? }`: email a confirmation link unless the address is subscribed. */
  async function subscribe(req: Request): Promise<Response> {
    const no = refused(req, allowedOrigins, { allowNoOrigin: true })
    if (no) return no

    const body = parseBody(req.body)
    const email = normalizeEmail(body?.email)
    if (!email) return reply(400, { error: 'invalid_email' })
    const source = body?.source ?? config.defaultSource
    if (typeof source !== 'string' || !Object.hasOwn(config.segments, source)) {
      return reply(400, { error: 'invalid_source' })
    }

    try {
      const contact = await findContact(email)
      // Already subscribed: nothing changes and nothing is sent, whatever the
      // source (a segment is where someone first subscribed, and joining
      // another would need its own consent). The answer is the same either
      // way, so it doesn't tell a caller whether the address is on the list.
      if (contact && !contact.unsubscribed) return reply(200, { ok: true })

      if (!takeEmail()) return reply(429, { error: 'rate_limited' })

      const token = links.seal({ e: email, s: source, r: contact !== null }, ttlMs)
      await ensure(
        await resend('POST', '/emails', {
          from: config.from,
          to: email,
          subject: config.confirmation.subject,
          template: {
            id: config.confirmation.templateId,
            variables: { CONFIRM_URL: `${config.confirmation.url}#token=${token}` },
          },
        }),
        'send confirmation',
      )
      return reply(200, { ok: true })
    } catch (err) {
      console.error(err)
      return reply(502, { error: 'upstream_failed' })
    }
  }

  /**
   * POST /api/subscribe/confirm `{ token }`, from the Confirm button of iii.dev/subscribe-confirm.
   * `{ ok: true }` when the address is subscribed (also on a second click); a 400 `invalid_link`
   * for a bad, altered or expired token, or one that can't re-subscribe this address.
   */
  async function confirm(req: Request): Promise<Response> {
    const no = refused(req, allowedOrigins)
    if (no) return no

    const pending = openPending(links.open(parseBody(req.body)?.token))
    if (!pending) return reply(400, { error: 'invalid_link' })
    const { email, source } = pending
    const path = `/contacts/${encodeURIComponent(email)}`

    try {
      const contact = await findContact(email)
      if (contact && !contact.unsubscribed) return reply(200, { ok: true })

      if (contact) {
        // Unsubscribed since: only a link sent while unsubscribed (a fresh
        // signup) brings the address back, not an older one. The welcome went
        // out when the contact was created, so not again.
        if (!pending.resubscribe) return reply(400, { error: 'invalid_link' })
        await ensure(await resend('PATCH', path, { unsubscribed: false }), 'update contact')
        return reply(200, { ok: true })
      }

      await ensure(
        await resend(
          'POST',
          '/emails',
          {
            from: config.from,
            to: email,
            subject: config.welcome.subject,
            template: { id: config.welcome.templateId },
          },
          { 'idempotency-key': onceKey('welcome', email) },
        ),
        'send welcome',
      )

      const created: Record<string, unknown> = { email, unsubscribed: false }
      const segment = config.segments[source]
      if (segment) created.segments = [{ id: segment }]
      await ensure(await resend('POST', '/contacts', created), 'create contact')
      return reply(200, { ok: true })
    } catch (err) {
      console.error(err)
      return reply(502, { error: 'upstream_failed' })
    }
  }

  return { subscribe, confirm }
}
