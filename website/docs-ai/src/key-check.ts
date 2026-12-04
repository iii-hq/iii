// Warns before the OpenRouter key stops working, not only after: at start and then once a day it reads the key's
// spend limit, what is left of it and its expiry from GET /api/v1/key, and alerts when little is left or the
// expiry is close. Only for OpenRouter: other OpenAI-compatible providers have no such endpoint.

import { type Alerter, providerAlert } from './alert'

/** The fields of GET /api/v1/key this reads; any of them may be null (no limit, never expires). */
export type KeyStatus = {
  limit: number | null
  limitRemaining: number | null
  limitReset: string | null
  expiresAt: string | null
}

/** Alert when this share of the spend limit or less is left. */
export const LOW_LIMIT_SHARE = 0.2
/** Days before expiry at which to warn, once each: a month ahead, then closer. */
export const EXPIRY_WARNINGS_DAYS = [30, 14, 7, 3, 1]

const DAY_MS = 24 * 60 * 60 * 1000

export function isOpenRouter(baseUrl: string): boolean {
  try {
    const host = new URL(baseUrl).hostname
    return host === 'openrouter.ai' || host.endsWith('.openrouter.ai')
  } catch {
    return false
  }
}

const usd = (n: number) => `$${n.toFixed(2)}`

export class KeyMonitor {
  /** The smallest expiry warning (in days) already sent, so each threshold is announced once. */
  private warnedAtDays = Number.POSITIVE_INFINITY

  constructor(
    private readonly options: {
      baseUrl: string
      apiKey: string
      alerter: Alerter
      fetchImpl?: typeof fetch
      now?: () => number
    },
  ) {}

  /** One check. Returns what the key reported, or undefined when it could not be read. Never throws. */
  async check(): Promise<KeyStatus | undefined> {
    const { baseUrl, apiKey, alerter } = this.options
    let res: Response
    try {
      res = await (this.options.fetchImpl ?? fetch)(`${baseUrl}/key`, {
        headers: { authorization: `Bearer ${apiKey}` },
        signal: AbortSignal.timeout(15_000),
      })
    } catch (err) {
      console.error('[docs-ai] key check: OpenRouter unreachable:', (err as Error).message)
      return undefined
    }
    if (!res.ok) {
      const body = await res.text().catch(() => '')
      const alert = providerAlert('OpenRouter', res.status, body)
      if (alert) await alerter.notify(alert.kind, alert.text)
      else console.error(`[docs-ai] key check: HTTP ${res.status}`)
      return undefined
    }

    const data = ((await res.json().catch(() => ({}))) as { data?: Record<string, unknown> }).data ?? {}
    const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null)
    const str = (v: unknown) => (typeof v === 'string' && v ? v : null)
    const status: KeyStatus = {
      limit: num(data.limit),
      limitRemaining: num(data.limit_remaining),
      limitReset: str(data.limit_reset),
      expiresAt: str(data.expires_at),
    }
    await this.report(status)
    return status
  }

  private async report(status: KeyStatus) {
    const { alerter } = this.options
    const now = (this.options.now ?? Date.now)()
    const { limit, limitRemaining, limitReset, expiresAt } = status
    const resets = limitReset ? ` (resets ${limitReset})` : ''

    if (limit !== null && limit > 0 && limitRemaining !== null) {
      if (limitRemaining <= 0) {
        await alerter.notify(
          'out-of-credit',
          `the OpenRouter key has used its whole ${usd(limit)} limit${resets}. Ask iii cannot answer until it resets or the limit is raised.`,
        )
      } else if (limitRemaining <= limit * LOW_LIMIT_SHARE) {
        await alerter.notify(
          'limit-low',
          `only ${usd(limitRemaining)} of the OpenRouter key's ${usd(limit)} limit is left${resets}.`,
        )
      }
    }

    const expiry = expiresAt ? Date.parse(expiresAt) : Number.NaN
    if (Number.isFinite(expiry)) {
      const daysLeft = (expiry - now) / DAY_MS
      const day = new Date(expiry).toISOString().slice(0, 10)
      if (daysLeft <= 0) {
        await alerter.notify(
          'key-rejected',
          `the OpenRouter key expired on ${day}. Ask iii cannot answer until a new key is set.`,
        )
      } else {
        const threshold = EXPIRY_WARNINGS_DAYS.filter((d) => daysLeft <= d).at(-1)
        if (threshold !== undefined && threshold < this.warnedAtDays) {
          this.warnedAtDays = threshold
          const days = Math.ceil(daysLeft)
          await alerter.notify(
            'key-expiring',
            `the OpenRouter key expires on ${day} (in ${days} day${days === 1 ? '' : 's'}). Ask for a new one and update the iii Cloud secret OPENROUTER_API_KEY before then.`,
          )
        }
      }
    }

    const left =
      limit !== null && limitRemaining !== null ? `${usd(limitRemaining)} of ${usd(limit)} left${resets}` : 'no limit'
    console.log(`[docs-ai] OpenRouter key: ${left}, ${expiresAt ? `expires ${expiresAt}` : 'no expiry'}`)
  }

  /** Check now and then every `intervalMs`, without keeping the process alive. */
  start(intervalMs: number) {
    void this.check()
    if (intervalMs > 0) setInterval(() => void this.check(), intervalMs).unref()
  }
}
