// Settings read from the environment once, at start. Every value has a default
// that works for local development next to the website.

import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { DEFAULT_REGISTRY_BASE } from './registry'

/** The package root (`website/docs-ai`), whatever the working directory. */
export const PACKAGE_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')

export const DEFAULT_ALLOWED_ORIGINS = ['http://localhost:3100', 'https://iii.dev']
/** The default model per provider. Anthropic: the current Opus. Other providers have no default: name one. */
export const DEFAULT_MODEL = 'claude-opus-5-5'

export type Provider = 'anthropic' | 'openai'

export type Effort = 'low' | 'medium' | 'high' | 'xhigh' | 'max'

export type Config = {
  /** Engine WebSocket URL. */
  engineUrl: string
  /** Who answers: Anthropic (Claude, the default) or any OpenAI-compatible chat completions API. */
  provider: Provider
  /** Model id for the provider. */
  model: string
  /** OpenAI-compatible provider: base URL (…/v1) and key. Unused for Anthropic, whose key is ANTHROPIC_API_KEY. */
  openai: { baseUrl: string; apiKey: string }
  /** Output-token cap per answer (thinking included). */
  maxTokens: number
  /** `output_config.effort`: chat answers from given excerpts do well at `low`. */
  effort: Effort
  /** Send `fallbacks: "default"` so a declined request is re-run on Anthropic's recommended model. */
  fallbacks: boolean
  /** Origins that get `Access-Control-Allow-Origin` echoed back; `*` allows any. */
  allowedOrigins: string[]
  /** A directory path or an http(s) base URL that holds `<version>.json`. */
  indexBase: string
  /** How long a loaded index stays cached before it is fetched again. */
  indexTtlMs: number
  /** The worker registry (holds `llms.txt` and a brief per worker) searched with the Latest and Next docs; null: off. */
  registryBase: string | null
  /** How long the registry's briefs are kept before they are fetched again (in the background). */
  registryTtlMs: number
  /** Approximate token budget for the excerpts sent with each question. */
  contextTokens: number
  /** Most excerpts sent with each question. */
  maxChunks: number
  /** Stream answers as Server-Sent Events (when the http worker gives a response stream). */
  stream: boolean
  /** Questions per client IP per minute (0 turns the limit off). */
  rateLimitPerMinute: number
  /** Questions per client IP per day, and for everyone together per day: a ceiling on spend (0 turns one off). */
  dailyLimitPerClient: number
  dailyLimitTotal: number
  /**
   * How many proxies in front of the http worker append to `X-Forwarded-For` (CloudFront: 1). The client address is
   * the entry that many places from the right, the one the outermost trusted proxy wrote; the entries left of it
   * are whatever the caller sent. 0 trusts the leftmost entry (only behind a proxy that replaces the header).
   */
  trustedProxyHops: number
  /**
   * Relevance pre-gate: a question whose best docs match scores below this never reaches the model. Calibrated on
   * the docs index: on-topic questions score 20+; "what is the capital of France" or "tell me a joke" score under 6.
   */
  minScore: number
  /** HMAC key that signs answers the browser sends back as history. Random per start when unset. */
  historySecret?: string
  /** Slack incoming webhook told when the provider key or its credit stops working (see alert.ts). */
  alertSlackWebhookUrl?: string
  /** Least time between two alerts of the same kind. */
  alertCooldownMs: number
  /** How often to read the OpenRouter key's remaining limit and expiry (0: never; see key-check.ts). */
  keyCheckIntervalMs: number
}

function int(value: string | undefined, fallback: number): number {
  if (value === undefined || value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) throw new Error(`expected a non-negative number, got "${value}"`)
  return Math.floor(n)
}

/** A non-negative number, fractions kept. */
function num(value: string | undefined, fallback: number): number {
  if (value === undefined || value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) throw new Error(`expected a non-negative number, got "${value}"`)
  return n
}

/** Runs a parser and names the variable in its error, so a bad value stops the worker with a clear message. */
function setting<T>(name: string, parse: () => T): T {
  try {
    return parse()
  } catch (err) {
    throw new Error(`${name}: ${(err as Error).message}`)
  }
}

function bool(value: string | undefined, fallback: boolean): boolean {
  if (value === undefined || value.trim() === '') return fallback
  return !['0', 'false', 'off', 'no'].includes(value.trim().toLowerCase())
}

function list(value: string | undefined, fallback: string[]): string[] {
  if (value === undefined || value.trim() === '') return fallback
  return value
    .split(',')
    .map((s) => s.trim().replace(/\/$/, ''))
    .filter(Boolean)
}

/** An https URL, so a typo fails at start instead of silently dropping every alert. */
function webhook(value: string | undefined): string | undefined {
  const url = value?.trim()
  if (!url) return undefined
  if (!/^https:\/\/\S+$/.test(url)) throw new Error('expected an https:// URL')
  return url
}

const EFFORTS: Effort[] = ['low', 'medium', 'high', 'xhigh', 'max']

export function loadConfig(env: NodeJS.ProcessEnv = process.env): Config {
  const effort = (env.DOCS_AI_EFFORT ?? 'low') as Effort
  if (!EFFORTS.includes(effort)) throw new Error(`DOCS_AI_EFFORT must be one of ${EFFORTS.join(', ')}`)

  const rawBase = env.DOCS_AI_INDEX_BASE?.trim() || '../public/docs/_ai'
  const indexBase = /^https?:\/\//.test(rawBase) ? rawBase.replace(/\/$/, '') : path.resolve(PACKAGE_ROOT, rawBase)

  const rawRegistry = env.DOCS_AI_REGISTRY_BASE?.trim() || DEFAULT_REGISTRY_BASE
  const registryBase = ['off', 'false', '0', 'none'].includes(rawRegistry.toLowerCase())
    ? null
    : setting('DOCS_AI_REGISTRY_BASE', () => {
        if (!/^https?:\/\//.test(rawRegistry)) throw new Error(`expected an http(s) URL or "off", got "${rawRegistry}"`)
        return rawRegistry.replace(/\/$/, '')
      })

  const provider = (env.DOCS_AI_PROVIDER?.trim() || 'anthropic') as Provider
  if (provider !== 'anthropic' && provider !== 'openai')
    throw new Error('DOCS_AI_PROVIDER must be "anthropic" or "openai"')
  const model = env.DOCS_AI_MODEL?.trim() || (provider === 'anthropic' ? DEFAULT_MODEL : '')
  if (!model) throw new Error('DOCS_AI_MODEL is required for DOCS_AI_PROVIDER=openai')

  return {
    engineUrl: env.III_URL ?? 'ws://localhost:49134',
    provider,
    model,
    openai: {
      baseUrl: (env.DOCS_AI_OPENAI_BASE_URL?.trim() || 'https://api.openai.com/v1').replace(/\/$/, ''),
      apiKey: env.DOCS_AI_OPENAI_API_KEY?.trim() ?? '',
    },
    maxTokens: int(env.DOCS_AI_MAX_TOKENS, 6000),
    effort,
    fallbacks: bool(env.DOCS_AI_FALLBACKS, true),
    allowedOrigins: list(env.DOCS_AI_ALLOWED_ORIGINS, DEFAULT_ALLOWED_ORIGINS),
    indexBase,
    indexTtlMs: int(env.DOCS_AI_INDEX_TTL_MS, 10 * 60_000),
    registryBase,
    registryTtlMs: int(env.DOCS_AI_REGISTRY_TTL_MS, 60 * 60_000),
    contextTokens: int(env.DOCS_AI_CONTEXT_TOKENS, 6000),
    maxChunks: int(env.DOCS_AI_MAX_CHUNKS, 8),
    stream: bool(env.DOCS_AI_STREAM, true),
    rateLimitPerMinute: int(env.DOCS_AI_RATE_LIMIT_PER_MINUTE, 10),
    dailyLimitPerClient: int(env.DOCS_AI_DAILY_LIMIT_PER_CLIENT, 100),
    dailyLimitTotal: int(env.DOCS_AI_DAILY_LIMIT_TOTAL, 5000),
    trustedProxyHops: int(env.DOCS_AI_TRUSTED_PROXY_HOPS, 1),
    minScore: setting('DOCS_AI_MIN_SCORE', () => num(env.DOCS_AI_MIN_SCORE, 8)),
    historySecret: env.DOCS_AI_HISTORY_SECRET?.trim() || undefined,
    alertSlackWebhookUrl: setting('DOCS_AI_ALERT_SLACK_WEBHOOK_URL', () =>
      webhook(env.DOCS_AI_ALERT_SLACK_WEBHOOK_URL),
    ),
    alertCooldownMs: setting('DOCS_AI_ALERT_COOLDOWN_MS', () => int(env.DOCS_AI_ALERT_COOLDOWN_MS, 60 * 60_000)),
    keyCheckIntervalMs: setting('DOCS_AI_KEY_CHECK_INTERVAL_MS', () =>
      int(env.DOCS_AI_KEY_CHECK_INTERVAL_MS, 24 * 60 * 60_000),
    ),
  }
}
