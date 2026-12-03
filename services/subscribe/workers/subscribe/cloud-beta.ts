// The iii Cloud beta waitlist (iii.dev/cloud-beta), with the same double opt-in
// as the updates signup in subscribe.ts. index.ts binds the handlers:
//
// - POST /api/subscribe/cloud-beta (`join`) with `{ name, email }` (`name` is the full name):
//   emails the address a confirmation link. Nothing is stored yet, so a typo or
//   someone else's address never reaches the waitlist.
// - POST /api/subscribe/cloud-beta/confirm (`confirm`) with `{ token }`: the link
//   opens iii.dev/cloud-beta-confirm with the token after `#`, and its Confirm
//   button posts the token here. This sends the thank-you and adds the contact
//   to the beta segment.
//
// Unlike the updates list, a contact Resend already knows can still join: being
// on the updates list (or in any other segment) says nothing about the beta, so
// only membership of the beta segment itself means "already joined". An address
// that unsubscribed from iii's emails stays unsubscribed when it joins: the
// signup asks for the beta, not for the updates it turned off.
//
// The name rides in the sealed token and reaches the contact only on
// confirmation. A name may hold no `<`, `>`, control characters or `://`, and
// both emails HTML-escape it. The confirmation goes to an address nobody has
// proved yet, so it greets by name only when the first name looks like one
// (`plainFirstName`): a word such as `urgent-visit-attacker.example` can't ride
// in an official iii email to someone else. Anything else is "Hey there,". The
// thank-you, sent once the address owner confirmed, greets with the name given.

import {
  type Contact,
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

export type Config = {
  apiKey: string
  from: string
  /** The Resend segment of confirmed beta signups. */
  segmentId: string
  /**
   * The thank-you, sent once the address is confirmed. Its template greets with the `NAME` variable: the first name,
   * or `there` ("Hey there,") for a signup that gave none.
   */
  welcome: { templateId: string; subject: string }
  /**
   * The confirmation email. Its template reads the link from the `CONFIRM_URL` variable and greets with
   * `NAME`, like the thank-you; `url` is the page that confirms (the token is added as `#token=`).
   */
  confirmation: { templateId: string; subject: string; url: string; ttlMs?: number }
  allowedOrigins: string[]
  /** Most confirmation emails sent per minute (per replica); new addresses past it get a 429. */
  maxEmailsPerMinute?: number
}

const MAX_NAME_CHARS = 100
const TOKEN_LABEL = 'iii-subscribe/cloud-beta-token/v1'

/**
 * A full name as Resend's first and last name: the first word, then the rest ('' for a one-word name). Good enough
 * to greet someone by and to sort a list; the full name is never shown split anywhere else.
 */
function splitName(name: string): { firstName: string; lastName: string } {
  if (!name) return { firstName: '', lastName: '' }
  const [firstName, ...rest] = name.split(' ')
  return { firstName, lastName: rest.join(' ') }
}

/** A beta signup waiting for its click. */
type Pending = { email: string; firstName: string; lastName: string }

/**
 * A name with its whitespace collapsed, '' when it is empty, or null when it is too long or looks
 * like markup or a link rather than a name.
 */
function normalizeName(raw: unknown): string | null {
  if (raw === undefined || raw === null) return ''
  if (typeof raw !== 'string') return null
  const name = raw.normalize('NFC').replace(/\s+/g, ' ').trim()
  if (name.length > MAX_NAME_CHARS) return null
  if (/[\p{Cc}<>]|:\/\//u.test(name)) return null
  return name
}

function escapeHtml(text: string): string {
  return text.replace(
    /[&<>"']/g,
    (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c] as string,
  )
}

/** The thank-you's `NAME`: the first name, HTML-escaped, or `there` ("Hey there,"). */
function greeting(firstName: string): string {
  return firstName ? escapeHtml(firstName) : 'there'
}

/**
 * A first name plain enough to greet an unconfirmed address with: letters (any script), an apostrophe, at most one
 * hyphen, up to 24 characters. No dots, digits or spaces, so no domain, number or phrase. `Ada`, `O'Brien`, `Jean-Luc`
 * and `Zoë` pass; `urgent-visit-attacker.example` doesn't.
 */
const PLAIN_FIRST_NAME = /^\p{L}[\p{L}\p{M}'’]*(?:-\p{L}[\p{L}\p{M}'’]*)?$/u

/** The confirmation's `NAME`: the first name when it's a plain one (`PLAIN_FIRST_NAME`), otherwise `there`. */
function confirmationGreeting(firstName: string): string {
  return firstName.length <= 24 && PLAIN_FIRST_NAME.test(firstName) ? greeting(firstName) : 'there'
}

function openPending(fields: Record<string, unknown> | null): Pending | null {
  if (!fields) return null
  const email = normalizeEmail(fields.e)
  const firstName = normalizeName(fields.f)
  const lastName = normalizeName(fields.l)
  if (!email || firstName === null || lastName === null) return null
  return { email, firstName, lastName }
}

/** The beta waitlist handlers, bound to a Resend account, a `fetch` and a clock. */
export function createCloudBeta(
  config: Config,
  fetch: typeof globalThis.fetch = globalThis.fetch,
  now: () => number = Date.now,
) {
  const allowedOrigins = new Set(config.allowedOrigins)
  const takeEmail = windowLimit(config.maxEmailsPerMinute ?? 20, now)
  const links = tokens(config.apiKey, TOKEN_LABEL, now)
  const ttlMs = config.confirmation.ttlMs ?? 3 * DAY_MS
  const { call: resend, ensure, findContact } = resendClient(config.apiKey, fetch)

  /** Whether the contact is in the beta segment, following Resend's pages. */
  async function inBeta(email: string): Promise<boolean> {
    let after = ''
    for (;;) {
      const query = `?limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`
      const res = await resend('GET', `/contacts/${encodeURIComponent(email)}/segments${query}`)
      await ensure(res, 'list contact segments')
      const page = (await res.json()) as { data?: { id: string }[]; has_more?: boolean }
      const data = page.data ?? []
      if (data.some((s) => s.id === config.segmentId)) return true
      if (!page.has_more || data.length === 0) return false
      after = data[data.length - 1].id
    }
  }

  /** Already on the waitlist: the contact exists and is in the beta segment. */
  async function joined(contact: Contact | null, email: string): Promise<boolean> {
    return contact !== null && (await inBeta(email))
  }

  /** POST /api/subscribe/cloud-beta `{ name, email }`: email a confirmation link unless already joined. */
  async function join(req: Request): Promise<Response> {
    const no = refused(req, allowedOrigins)
    if (no) return no

    const body = parseBody(req.body)
    const email = normalizeEmail(body?.email)
    if (!email) return reply(400, { error: 'invalid_email' })
    // The name is optional: missing or blank is fine, but one that is given must look like a name.
    const name = normalizeName(body?.name)
    if (name === null) return reply(400, { error: 'invalid_name' })
    const { firstName, lastName } = splitName(name)

    try {
      // Already on the waitlist: nothing is sent. The answer is the same
      // either way, so it doesn't tell a caller whether the address joined.
      if (await joined(await findContact(email), email)) return reply(200, { ok: true })

      if (!takeEmail()) return reply(429, { error: 'rate_limited' })

      const token = links.seal({ e: email, f: firstName, l: lastName }, ttlMs)
      await ensure(
        await resend('POST', '/emails', {
          from: config.from,
          to: email,
          subject: config.confirmation.subject,
          template: {
            id: config.confirmation.templateId,
            variables: {
              CONFIRM_URL: `${config.confirmation.url}#token=${token}`,
              NAME: confirmationGreeting(firstName),
            },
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
   * POST /api/subscribe/cloud-beta/confirm `{ token }`, from the Confirm button of
   * iii.dev/cloud-beta-confirm. `{ ok: true }` once the address is on the waitlist (also on a
   * second click); a 400 `invalid_link` for a bad, altered or expired token.
   */
  async function confirm(req: Request): Promise<Response> {
    const no = refused(req, allowedOrigins)
    if (no) return no

    const pending = openPending(links.open(parseBody(req.body)?.token))
    if (!pending) return reply(400, { error: 'invalid_link' })
    const { email, firstName, lastName } = pending
    const path = `/contacts/${encodeURIComponent(email)}`

    try {
      const contact = await findContact(email)
      if (await joined(contact, email)) return reply(200, { ok: true })

      // The thank-you goes out once per address (Idempotency-Key) and before
      // the contact joins the segment: membership is the record that it was
      // sent, so a failure past this point is retried by clicking again.
      await ensure(
        await resend(
          'POST',
          '/emails',
          {
            from: config.from,
            to: email,
            subject: config.welcome.subject,
            template: {
              id: config.welcome.templateId,
              variables: { NAME: greeting(firstName) },
            },
          },
          { 'idempotency-key': onceKey('cloud-beta-welcome', email) },
        ),
        'send thank-you',
      )

      if (!contact) {
        const created: Record<string, unknown> = {
          email,
          unsubscribed: false,
          segments: [{ id: config.segmentId }],
        }
        if (firstName) created.first_name = firstName
        if (lastName) created.last_name = lastName
        await ensure(await resend('POST', '/contacts', created), 'create contact')
        return reply(200, { ok: true })
      }

      // A contact from the updates list or elsewhere: fill in a name it lacks
      // (never overwrite one), leave its subscription as it is, and add it to
      // the beta segment.
      const names: Record<string, string> = {}
      if (!contact.first_name && firstName) names.first_name = firstName
      if (!contact.last_name && lastName) names.last_name = lastName
      if (Object.keys(names).length > 0) await ensure(await resend('PATCH', path, names), 'update contact')
      await ensure(
        await resend('POST', `${path}/segments/${encodeURIComponent(config.segmentId)}`),
        'add contact to segment',
      )
      return reply(200, { ok: true })
    } catch (err) {
      console.error(err)
      return reply(502, { error: 'upstream_failed' })
    }
  }

  return { join, confirm }
}
