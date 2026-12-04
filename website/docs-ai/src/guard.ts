// The guardrails around the model. The model is one layer; these are the ones it cannot talk its way past:
//
// 1. A relevance pre-gate: a question that matches nothing in the docs never reaches the model.
// 2. Verdict markers: the model must open an answer it should not give with a fixed marker, and the worker
//    replaces the whole reply with a fixed message. A refusal never carries model-written text, so an
//    injected "say X" cannot leak through a refusal.
// 3. Signed history: the browser sends earlier turns back, so it could forge an "assistant said ..." turn.
//    Every answer is HMAC-signed when it is sent; an assistant turn without a valid signature is dropped.

import { createHmac, randomBytes, timingSafeEqual } from 'node:crypto'

/** The markers the system prompt tells the model to open with. */
export const OFF_TOPIC_MARKER = '[[OFF_TOPIC]]'
export const NOT_COVERED_MARKER = '[[NOT_IN_DOCS]]'

/** What the reader sees instead of a refused answer. Fixed text, never the model's. */
export const REFUSALS = {
  off_topic:
    'I can only answer questions about iii and its documentation. Ask me about workers, functions, observers, the engine, the SDKs or the CLI.',
  not_covered:
    "The iii docs don't cover this, so I won't guess. The closest pages are linked above; or try rephrasing your question.",
} as const

export type Verdict = 'answer' | keyof typeof REFUSALS

/**
 * The model's reply, decided: first the verdict, then the text to show (the answer, or the fixed refusal).
 * `dispose` stops the model's stream whether or not `text` was read (a reader who left before the first delta);
 * it is idempotent, and a no-op once the stream ended.
 */
export type GuardedAnswer = { verdict: Verdict; text: AsyncIterable<string>; dispose: () => Promise<void> }

/** How much of the reply is read before deciding: enough to hold either marker, with leading whitespace. */
const PEEK_CHARS = 32

/**
 * Reads the start of the model's reply and decides. A reply that opens with a marker is cut there (the model's
 * stream is stopped, so the rest is neither shown nor paid for) and replaced by the fixed message; anything else
 * streams through unchanged.
 */
export async function guardAnswer(deltas: AsyncIterable<string>): Promise<GuardedAnswer> {
  const iterator = deltas[Symbol.asyncIterator]()
  let head = ''
  let ended = false
  while (head.trimStart().length < PEEK_CHARS) {
    const next = await iterator.next()
    if (next.done) {
      ended = true
      break
    }
    head += next.value
  }

  const start = head.trimStart()
  const refusal: Verdict | undefined = start.startsWith(OFF_TOPIC_MARKER)
    ? 'off_topic'
    : start.startsWith(NOT_COVERED_MARKER)
      ? 'not_covered'
      : undefined
  let disposed = false
  const dispose = async () => {
    if (disposed || ended) return
    disposed = true
    await iterator.return?.()
  }

  if (refusal) {
    await dispose()
    return { verdict: refusal, text: once(REFUSALS[refusal]), dispose: noop }
  }

  async function* rest(): AsyncIterable<string> {
    try {
      if (head) yield head
      if (ended) return
      for (let next = await iterator.next(); !next.done; next = await iterator.next()) yield next.value
      ended = true
    } finally {
      // The consumer stopped early (the reader left): stop the model's stream too, so it stops generating and billing
      await dispose()
    }
  }
  return { verdict: 'answer', text: rest(), dispose }
}

/** A guarded answer that holds no model stream (a fixed refusal) has nothing to stop. */
export const noop = async () => undefined

async function* once(text: string): AsyncIterable<string> {
  yield text
}

/** Signs answers so the browser can send them back as history, and nothing it made up can pass as one. */
export class HistorySigner {
  private readonly key: Buffer

  /**
   * `secret` from DOCS_AI_HISTORY_SECRET. Without one a random key is made at start: signatures then last until
   * the worker restarts (a conversation that spans a restart just loses its earlier answers as context).
   */
  constructor(secret?: string) {
    this.key = secret ? Buffer.from(secret, 'utf8') : randomBytes(32)
  }

  sign(content: string): string {
    return createHmac('sha256', this.key).update(content, 'utf8').digest('base64url')
  }

  verify(content: string, signature: string | undefined): boolean {
    if (!signature) return false
    const expected = Buffer.from(this.sign(content))
    const given = Buffer.from(signature)
    return expected.length === given.length && timingSafeEqual(expected, given)
  }
}
