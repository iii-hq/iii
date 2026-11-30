// The Claude call: one streamed Messages request per question, yielding the
// answer's text as it is generated.

import Anthropic from '@anthropic-ai/sdk'

import type { Config } from './config'
import { SYSTEM_PROMPT } from './prompt'

export type AnswerInput = { messages: Anthropic.MessageParam[]; signal?: AbortSignal }

/** Something that writes an answer as text deltas. The handler only needs this, so tests pass a fake. */
export interface AnswerModel {
  answer(input: AnswerInput): AsyncIterable<string>
}

/** A failure the reader may see as is: no internals, no request ids. */
export class AnswerError extends Error {}

const FALLBACK_BETA = 'server-side-fallback-2026-07-01'

export class ClaudeAnswerModel implements AnswerModel {
  private readonly client: Anthropic

  constructor(
    private readonly config: Pick<Config, 'model' | 'maxTokens' | 'effort' | 'fallbacks'>,
    client?: Anthropic,
  ) {
    // Credentials: ANTHROPIC_API_KEY (or any credential the SDK resolves from the environment).
    this.client = client ?? new Anthropic()
  }

  async *answer({ messages, signal }: AnswerInput): AsyncIterable<string> {
    const stream = this.client.beta.messages.stream(
      {
        model: this.config.model,
        max_tokens: this.config.maxTokens,
        // The system prompt never changes, so it is cached across every question.
        system: [{ type: 'text', text: SYSTEM_PROMPT, cache_control: { type: 'ephemeral' } }],
        messages,
        output_config: { effort: this.config.effort },
        // A request the safety classifiers decline is re-run on Anthropic's recommended model, on the same stream.
        ...(this.config.fallbacks ? { betas: [FALLBACK_BETA], fallbacks: 'default' as const } : {}),
      },
      { signal },
    )
    // An error can fire before iteration starts listening (a missing credential fails at once). The stream then
    // emits 'error' with no listener, which Node treats as unhandled and exits on. The loop below still receives
    // the error and turns it into a reader-safe message; this listener only keeps it from crashing the worker.
    stream.on('error', () => undefined)

    try {
      for await (const event of stream) {
        if (event.type === 'content_block_delta' && event.delta.type === 'text_delta') yield event.delta.text
      }
      const message = await stream.finalMessage()
      if (message.stop_reason === 'refusal') {
        throw new AnswerError('The assistant could not answer this question. Try rephrasing it.')
      }
    } catch (err) {
      throw toAnswerError(err)
    } finally {
      // The consumer stopped early (the reader left): stop generating, and stop paying for it.
      if (!stream.ended) stream.abort()
    }
  }
}

function toAnswerError(err: unknown): Error {
  if (err instanceof AnswerError) return err
  if (err instanceof Anthropic.RateLimitError) {
    return new AnswerError('The assistant is busy right now. Try again in a minute.')
  }
  if (err instanceof Anthropic.AuthenticationError || err instanceof Anthropic.PermissionDeniedError) {
    console.error('[docs-ai] Anthropic credentials rejected:', err.message)
    return new AnswerError('The assistant is not available right now.')
  }
  if (err instanceof Anthropic.BadRequestError) {
    console.error('[docs-ai] Anthropic rejected the request:', err.message)
    return new AnswerError('The assistant could not answer this question.')
  }
  if (err instanceof Anthropic.AnthropicError && /authentication/i.test(err.message)) {
    console.error('[docs-ai] no Anthropic credential: set ANTHROPIC_API_KEY in website/docs-ai/.env')
    return new AnswerError('The assistant is not available right now.')
  }
  if (err instanceof Anthropic.APIError) {
    console.error(`[docs-ai] Anthropic API error ${err.status}:`, err.message)
    return new AnswerError('The assistant is not available right now. Try again in a minute.')
  }
  return err instanceof Error ? err : new Error(String(err))
}
