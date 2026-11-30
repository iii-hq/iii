// docs::ask: the handler of POST /docs-ai/ask. Validates the question, finds
// the docs excerpts that answer it, and streams Claude's answer as SSE (or
// returns it as one JSON response when streaming is off or unavailable).

import type { Config } from './config'
import { type GuardedAnswer, guardAnswer, type HistorySigner, noop, REFUSALS, type Verdict } from './guard'
import {
  type Cors,
  clientKey,
  corsFor,
  dailyLimiter,
  type HttpRequest,
  type HttpResponse,
  header,
  json,
  type RequestBodyStream,
  type ResponseStream,
  rateLimiter,
} from './http'
import { UnknownVersionError } from './index-store'
import { AnswerError, type AnswerModel } from './model'
import { buildMessages } from './prompt'
import { type AskRequest, MAX_BODY_BYTES, parseBody, validateAsk } from './request'
import { type Chunk, type Retriever, type Source, toSource } from './retrieval'
import { type AskEvent, encodeEvent } from './sse'

export type AskDeps = {
  config: Pick<
    Config,
    | 'allowedOrigins'
    | 'contextTokens'
    | 'maxChunks'
    | 'stream'
    | 'rateLimitPerMinute'
    | 'dailyLimitPerClient'
    | 'dailyLimitTotal'
    | 'trustedProxyHops'
    | 'minScore'
  >
  /** The retriever of a docs version; throws {@link UnknownVersionError} for one with no index. */
  retriever: (version: string) => Promise<Retriever>
  model: AnswerModel
  /** Signs each answer, and checks the signatures of assistant turns the browser sends back. */
  signer: HistorySigner
  now?: () => number
}

const BODY_READ_TIMEOUT_MS = 5_000

export function createAskHandler(deps: AskDeps) {
  const take = rateLimiter(deps.config.rateLimitPerMinute, deps.now)
  const takeDaily = dailyLimiter(deps.config.dailyLimitPerClient, deps.config.dailyLimitTotal, deps.now)

  return async function ask(req: HttpRequest): Promise<HttpResponse | undefined> {
    const cors = corsFor(header(req, 'origin'), deps.config.allowedOrigins)
    if (!cors.allowed) return json(403, { error: 'origin not allowed' }, cors)

    const body = await readBody(req)
    if (!body.ok) return json(400, { error: body.error }, cors)
    const parsed = validateAsk(body.value)
    if (!parsed.ok) return json(400, { error: parsed.error }, cors)
    const ask = parsed.value

    const key = clientKey(req, deps.config.trustedProxyHops)
    if (!take(key)) return json(429, { error: 'too many questions, try again in a minute' }, cors)
    if (!takeDaily(key)) return json(429, { error: 'the daily question limit is reached, try again tomorrow' }, cors)

    let chunks: Chunk[]
    let best: number
    let label: string
    try {
      const retriever = await deps.retriever(ask.version)
      label = retriever.index.label
      ;({ chunks, best } = await retriever.search(retrievalQuery(ask), {
        page: ask.page,
        maxChunks: deps.config.maxChunks,
        tokenBudget: deps.config.contextTokens,
      }))
    } catch (err) {
      if (err instanceof UnknownVersionError) return json(404, { error: err.message }, cors)
      console.error('[docs-ai] loading the docs index failed:', err)
      return json(503, { error: 'the docs index is not available right now' }, cors)
    }

    // Pre-gate: nothing in the docs is about this question, so no model call at all. A question asked about the
    // reader's page ("summarize this page") is exempt: its context is the page, not a search match.
    const guarded: Promise<GuardedAnswer> =
      chunks.length === 0 || (best < deps.config.minScore && !ask.page)
        ? Promise.resolve(fixed('off_topic'))
        : guardAnswer(deps.model.answer({ messages: buildMessages(trusted(ask, deps.signer), label, chunks) }))

    const sourcesFor = (verdict: Verdict) => (verdict === 'off_topic' ? [] : chunks.map(toSource))

    if (deps.config.stream && req.response) {
      await streamAnswer(req.response, cors, sourcesFor, guarded, deps.signer)
      // Returning no value: the SDK closes the response stream, which ends the SSE body.
      return undefined
    }
    return bufferedAnswer(cors, sourcesFor, guarded, deps.signer)
  }
}

function fixed(verdict: keyof typeof REFUSALS): GuardedAnswer {
  return {
    verdict,
    text: (async function* () {
      yield REFUSALS[verdict]
    })(),
    dispose: noop,
  }
}

/** The request with forged history removed: an assistant turn counts only if this worker signed it. */
export function trusted(ask: AskRequest, signer: HistorySigner): AskRequest {
  return { ...ask, history: ask.history.filter((t) => t.role === 'user' || signer.verify(t.content, t.sig)) }
}

/**
 * What to search for: the question, plus the reader's previous question, so a
 * follow-up ("and in Python?") still finds the sections of the topic at hand.
 */
export function retrievalQuery(ask: AskRequest): string {
  const previous = ask.history.filter((t) => t.role === 'user').at(-1)?.content
  return previous ? `${ask.question}\n${previous.slice(0, 2000)}` : ask.question
}

/**
 * The body as JSON. The http worker hands over `body` (parsed JSON, or the raw
 * text of a text/plain body); a body it left empty is read from `request_body`.
 */
async function readBody(req: HttpRequest) {
  const { body, request_body } = req
  if ((body === undefined || body === null || body === '') && request_body) {
    const read = await withTimeout(readCapped(request_body, MAX_BODY_BYTES), BODY_READ_TIMEOUT_MS).catch(() => {
      // Too slow (or failed): stop reading. The capped read holds at most MAX_BODY_BYTES meanwhile.
      request_body.cancel?.().catch(() => undefined)
      return undefined
    })
    if (read === TOO_LARGE) return parseBody(Buffer.alloc(MAX_BODY_BYTES + 1))
    if (read !== undefined && Buffer.byteLength(read) <= MAX_BODY_BYTES) return parseBody(read)
  }
  return parseBody(body)
}

const TOO_LARGE = Symbol('too large')

/**
 * The body as text, read chunk by chunk and given up (the stream cancelled) as soon as it passes `limit` bytes, so
 * an oversized body is never held in memory. A stream that cannot be iterated is read with `text()` (and checked
 * after).
 */
export async function readCapped(stream: RequestBodyStream, limit: number): Promise<string | typeof TOO_LARGE> {
  const iterate = stream[Symbol.asyncIterator]
  if (!iterate) return stream.text()
  const iterator = iterate.call(stream)
  const chunks: Buffer[] = []
  let size = 0
  try {
    for (let next = await iterator.next(); !next.done; next = await iterator.next()) {
      size += next.value.byteLength
      if (size > limit) {
        await iterator.return?.()
        await stream.cancel?.().catch(() => undefined)
        return TOO_LARGE
      }
      chunks.push(Buffer.from(next.value))
    }
  } catch (err) {
    await stream.cancel?.().catch(() => undefined)
    throw err
  }
  return Buffer.concat(chunks).toString('utf8')
}

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  let timer: NodeJS.Timeout | undefined
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error('timed out')), ms)
  })
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer))
}

export const SSE_HEADERS = {
  'content-type': 'text/event-stream; charset=utf-8',
  'cache-control': 'no-cache, no-transform',
  // Proxies (nginx, some CDNs) buffer a response unless told not to: an SSE answer must arrive as it is written.
  'x-accel-buffering': 'no',
}

/**
 * Writes the answer to the response stream as SSE: sources, deltas, then done (or error). The sources go out once
 * the verdict is known: a refused question shows no sources.
 */
export async function streamAnswer(
  response: ResponseStream,
  cors: Cors,
  sourcesFor: (verdict: Verdict) => Source[],
  guarded: Promise<GuardedAnswer>,
  signer: HistorySigner,
): Promise<void> {
  const send = (event: AskEvent) => response.write(encodeEvent(event))
  try {
    await response.send({ type: 'set_status', status_code: 200 })
    await response.send({ type: 'set_headers', headers: { ...cors.headers, ...SSE_HEADERS } })
    const { verdict, text: deltas } = await guarded
    await send({ type: 'sources', sources: sourcesFor(verdict) })
    let answer = ''
    for await (const text of deltas) {
      answer += text
      await send({ type: 'delta', text })
    }
    await send({ type: 'done', verdict, sig: signer.sign(answer) })
  } catch (err) {
    // The reader left: the failed write stopped the answer (and the model's stream with it). Nothing to tell.
    if ((err as { code?: unknown } | null)?.code === 'STREAM_CLOSED') return
    if (!(err instanceof AnswerError)) console.error('[docs-ai] answering failed:', err)
    await send({ type: 'error', message: publicMessage(err) }).catch(() => undefined)
  } finally {
    // However it ended (a write failed before the first delta, the reader left mid-answer), stop the model's stream
    await release(guarded)
  }
}

/** Stops the model's stream behind a guarded answer, if it is still open. Never throws. */
async function release(guarded: Promise<GuardedAnswer>) {
  await guarded
    .then(
      (g) => g.dispose(),
      () => undefined,
    )
    .catch(() => undefined)
}

/** The whole answer as one JSON response. */
export async function bufferedAnswer(
  cors: Cors,
  sourcesFor: (verdict: Verdict) => Source[],
  guarded: Promise<GuardedAnswer>,
  signer: HistorySigner,
): Promise<HttpResponse> {
  try {
    const { verdict, text: deltas } = await guarded
    let answer = ''
    for await (const text of deltas) answer += text
    return json(200, { answer, sources: sourcesFor(verdict), verdict, sig: signer.sign(answer) }, cors)
  } catch (err) {
    if (!(err instanceof AnswerError)) console.error('[docs-ai] answering failed:', err)
    return json(err instanceof AnswerError ? 502 : 500, { error: publicMessage(err) }, cors)
  } finally {
    await release(guarded)
  }
}

function publicMessage(err: unknown): string {
  return err instanceof AnswerError ? err.message : 'Something went wrong while answering. Try again.'
}
