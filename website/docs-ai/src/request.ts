// The POST /docs-ai/ask body: parsed as JSON whatever its content type (the
// frontend sends text/plain to skip the CORS preflight), then validated.

export const LANGUAGES = ['typescript', 'python', 'rust', 'go'] as const
export type Language = (typeof LANGUAGES)[number]

/** An earlier turn. An assistant turn carries the signature its answer was sent with (see HistorySigner). */
export type HistoryTurn = { role: 'user' | 'assistant'; content: string; sig?: string }

export type AskRequest = {
  question: string
  version: string
  page?: string
  language?: Language
  history: HistoryTurn[]
}

export const MAX_QUESTION_CHARS = 2000
export const MAX_HISTORY_TURNS = 10
/** One history turn: room for a long previous answer, not for a pasted book. Longer assistant turns are dropped. */
export const MAX_TURN_CHARS = 20_000
/** The whole body, before it is parsed. */
export const MAX_BODY_BYTES = 256 * 1024

/** `latest`, `next`, `0-26-0`: one path segment, so it can name a file or a URL. */
const VERSION_RE = /^[a-z0-9][a-z0-9._-]{0,31}$/i

export type Parsed<T> = { ok: true; value: T } | { ok: false; error: string }

const fail = (error: string): Parsed<never> => ({ ok: false, error })

/**
 * The body as a JSON value. The http worker hands over a JSON body it parsed,
 * or the raw text (a string or bytes) of a body whose content type is not JSON.
 */
export function parseBody(body: unknown): Parsed<unknown> {
  let text: string | undefined
  if (typeof body === 'string') text = body
  else if (body instanceof Uint8Array) text = Buffer.from(body).toString('utf8')
  else if (isBufferJson(body)) text = Buffer.from(body.data).toString('utf8')

  if (text === undefined) {
    if (body === null || body === undefined) return fail('request body is required')
    return { ok: true, value: body }
  }
  if (Buffer.byteLength(text) > MAX_BODY_BYTES) return fail('request body is too large')
  if (text.trim() === '') return fail('request body is required')
  try {
    return { ok: true, value: JSON.parse(text) }
  } catch {
    return fail('request body must be JSON')
  }
}

function isBufferJson(value: unknown): value is { type: 'Buffer'; data: number[] } {
  return (
    typeof value === 'object' &&
    value !== null &&
    (value as { type?: unknown }).type === 'Buffer' &&
    Array.isArray((value as { data?: unknown }).data)
  )
}

/** A valid ask request, or the reason it is not one (sent back as a 400). */
export function validateAsk(input: unknown): Parsed<AskRequest> {
  if (typeof input !== 'object' || input === null || Array.isArray(input)) return fail('body must be a JSON object')
  const raw = input as Record<string, unknown>

  if (typeof raw.question !== 'string') return fail('question must be a string')
  const question = raw.question.trim()
  if (question.length < 1) return fail('question must not be empty')
  if (question.length > MAX_QUESTION_CHARS) return fail(`question must be at most ${MAX_QUESTION_CHARS} characters`)

  if (typeof raw.version !== 'string' || !VERSION_RE.test(raw.version)) {
    return fail('version must be a docs version such as "latest", "next" or "0-26-0"')
  }

  let page: string | undefined
  if (raw.page !== undefined && raw.page !== null && raw.page !== '') {
    if (typeof raw.page !== 'string' || !raw.page.startsWith('/') || raw.page.length > 500) {
      return fail('page must be a path that starts with "/"')
    }
    page = raw.page
  }

  let language: Language | undefined
  if (raw.language !== undefined && raw.language !== null) {
    if (!LANGUAGES.includes(raw.language as Language)) return fail(`language must be one of ${LANGUAGES.join(', ')}`)
    language = raw.language as Language
  }

  const history: HistoryTurn[] = []
  if (raw.history !== undefined && raw.history !== null) {
    if (!Array.isArray(raw.history)) return fail('history must be an array')
    if (raw.history.length > MAX_HISTORY_TURNS) return fail(`history must have at most ${MAX_HISTORY_TURNS} turns`)
    for (const turn of raw.history) {
      const t = turn as Record<string, unknown> | null
      if (typeof t !== 'object' || t === null) return fail('each history turn must be an object')
      if (t.role !== 'user' && t.role !== 'assistant') return fail('history role must be "user" or "assistant"')
      if (typeof t.content !== 'string') return fail('history content must be a string')
      if (t.content.length > MAX_TURN_CHARS) {
        // A long answer the worker wrote itself: dropped from the context, not a reason to refuse the follow-up (it
        // cannot be shortened, its signature covers the whole text). A user turn that long was never sent by the panel.
        if (t.role === 'assistant') continue
        return fail(`history content must be at most ${MAX_TURN_CHARS} characters`)
      }
      if (t.content.trim() === '') continue
      if (t.sig !== undefined && (typeof t.sig !== 'string' || t.sig.length > 128))
        return fail('history sig must be a string')
      history.push({ role: t.role, content: t.content, ...(typeof t.sig === 'string' ? { sig: t.sig } : {}) })
    }
  }

  return { ok: true, value: { question, version: raw.version, page, language, history } }
}
