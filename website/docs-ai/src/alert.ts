// Operator alerts: what to tell the team when the model provider's key stops working, its credit or spend limit
// runs out, or its limit or expiry is close. Sent to a Slack incoming webhook when DOCS_AI_ALERT_SLACK_WEBHOOK_URL
// is set, and always written to the log. Best effort: an alert never fails a reader's request, and each kind goes
// out at most once per cooldown, so an outage posts one message rather than one per question.

export type AlertKind = 'key-rejected' | 'out-of-credit' | 'limit-low' | 'key-expiring'

export interface Alerter {
  /** Report a problem. Never throws, and drops the alert if one of the same kind went out within the cooldown. */
  notify(kind: AlertKind, text: string): Promise<void>
}

/** The longest provider error message quoted in an alert. */
const MAX_DETAIL_CHARS = 300

export class SlackAlerter implements Alerter {
  private readonly lastSent = new Map<AlertKind, number>()

  constructor(
    private readonly options: {
      /** Slack incoming webhook URL; unset: alerts are only logged. */
      webhookUrl?: string
      cooldownMs: number
      /** Where the worker runs, named in each message (the iii Cloud URL, or `local`). */
      where: string
      fetchImpl?: typeof fetch
      now?: () => number
    },
  ) {}

  async notify(kind: AlertKind, text: string): Promise<void> {
    const now = (this.options.now ?? Date.now)()
    const last = this.lastSent.get(kind)
    if (last !== undefined && now - last < this.options.cooldownMs) return
    this.lastSent.set(kind, now)

    console.error(`[docs-ai] ALERT ${kind}: ${text}`)
    if (!this.options.webhookUrl) return
    try {
      const res = await (this.options.fetchImpl ?? fetch)(this.options.webhookUrl, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ text: `:warning: *Ask iii* (docs-ai, ${this.options.where}): ${text}` }),
        signal: AbortSignal.timeout(10_000),
      })
      if (!res.ok) throw new Error(`HTTP ${res.status}`)
    } catch (err) {
      // Not sent: let the next occurrence try again instead of waiting out the cooldown.
      this.lastSent.delete(kind)
      console.error(`[docs-ai] could not send the ${kind} alert to Slack:`, (err as Error).message)
    }
  }
}

/** The provider's own error message from an error body (`{"error":{"message":...}}`), short and on one line. */
export function errorDetail(body: string): string {
  let message = body
  try {
    const parsed = JSON.parse(body) as { error?: { message?: unknown } | string; message?: unknown }
    const candidate = typeof parsed.error === 'string' ? parsed.error : (parsed.error?.message ?? parsed.message)
    if (typeof candidate === 'string') message = candidate
  } catch {
    // not JSON: quote the text as is
  }
  const oneLine = message.replace(/\s+/g, ' ').trim()
  return oneLine.length > MAX_DETAIL_CHARS ? `${oneLine.slice(0, MAX_DETAIL_CHARS)}…` : oneLine
}

/**
 * Which alert, if any, a failed chat completions request calls for. 401: the key is invalid, disabled or expired.
 * 402: no credit left on the account or key. 403 is also what a key past its spend limit gets, but a moderation
 * flag or guardrail block on one reader's question is a 403 too, so only a 403 that names a limit, budget or credit
 * alerts. Rate limits (429) and provider outages are transient and do not.
 */
export function providerAlert(
  provider: string,
  status: number,
  body: string,
): { kind: AlertKind; text: string } | undefined {
  const detail = errorDetail(body)
  const quoted = detail ? `: "${detail}"` : ''
  if (status === 401) {
    return {
      kind: 'key-rejected',
      text: `${provider} rejected the API key (HTTP 401${quoted}). It has expired, been disabled, or is wrong. Ask iii cannot answer until the key is replaced.`,
    }
  }
  if (status === 402 || (status === 403 && /limit|budget|credit|spend/i.test(detail))) {
    return {
      kind: 'out-of-credit',
      text: `${provider} refused for credit or spend limit (HTTP ${status}${quoted}). Ask iii cannot answer until credit is added or the limit resets.`,
    }
  }
  return undefined
}
