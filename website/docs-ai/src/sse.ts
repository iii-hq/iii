// Server-Sent Events of the streamed answer: one `data: <json>` event each.

import type { Source } from './retrieval'

export type AskEvent =
  | { type: 'sources'; sources: Source[] }
  | { type: 'delta'; text: string }
  /** `verdict` says whether the model answered or the question was refused; `sig` signs the answer for history. */
  | { type: 'done'; verdict?: 'answer' | 'off_topic' | 'not_covered'; sig?: string }
  | { type: 'error'; message: string }

/**
 * One SSE event. JSON has no raw newlines (they are escaped inside strings),
 * so a single `data:` line always holds the whole event.
 */
export function encodeEvent(event: AskEvent): string {
  return `data: ${JSON.stringify(event)}\n\n`
}

/** Parses an SSE body back into events: for tests and for a client that is not a browser. */
export function decodeEvents(body: string): AskEvent[] {
  return body
    .split('\n\n')
    .map((block) =>
      block
        .split('\n')
        .filter((line) => line.startsWith('data:'))
        .map((line) => line.slice(5).trimStart())
        .join('\n'),
    )
    .filter((data) => data !== '')
    .map((data) => JSON.parse(data) as AskEvent)
}
