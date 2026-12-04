// A second provider: any OpenAI-compatible chat completions API (OpenAI, OpenRouter, Groq, Together, Mistral,
// Gemini's OpenAI endpoint, a local Ollama or vLLM). Same AnswerModel contract as Claude, same system prompt and
// excerpts, so the guards in guard.ts apply unchanged. No tools are ever sent: the model can only write text.

import { type Alerter, providerAlert } from './alert'
import type { Config } from './config'
import { AnswerError, type AnswerInput, type AnswerModel } from './model'
import { SYSTEM_PROMPT } from './prompt'

/** The longest SSE line accepted from the provider (a delta event is well under 1 KiB). */
export const MAX_SSE_LINE_CHARS = 1024 * 1024

type ChatMessage = { role: 'system' | 'user' | 'assistant'; content: string }

export class OpenAICompatibleAnswerModel implements AnswerModel {
  constructor(
    private readonly config: Pick<Config, 'model' | 'maxTokens' | 'openai'>,
    private readonly fetchImpl: typeof fetch = fetch,
    /** Told when the provider rejects the key or refuses for credit (see alert.ts); unset: nothing is reported. */
    private readonly alerter?: Alerter,
  ) {
    if (!config.openai.apiKey && !/^https?:\/\/(localhost|127\.0\.0\.1)/.test(config.openai.baseUrl)) {
      console.warn('[docs-ai] DOCS_AI_OPENAI_API_KEY is not set: the provider will reject requests')
    }
  }

  async *answer({ messages, signal }: AnswerInput): AsyncIterable<string> {
    const chat: ChatMessage[] = [
      { role: 'system', content: SYSTEM_PROMPT },
      ...messages.map((m) => ({
        role: m.role,
        content:
          typeof m.content === 'string'
            ? m.content
            : m.content.map((block) => (block.type === 'text' ? block.text : '')).join(''),
      })),
    ]

    let res: Response
    try {
      res = await this.fetchImpl(`${this.config.openai.baseUrl}/chat/completions`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          ...(this.config.openai.apiKey ? { authorization: `Bearer ${this.config.openai.apiKey}` } : {}),
        },
        body: JSON.stringify({
          model: this.config.model,
          stream: true,
          max_tokens: this.config.maxTokens,
          messages: chat,
        }),
        signal,
      })
    } catch (err) {
      if ((err as Error).name === 'AbortError') return
      console.error('[docs-ai] provider unreachable:', (err as Error).message)
      throw new AnswerError('The assistant is not available right now. Try again in a minute.')
    }

    if (!res.ok || !res.body) {
      const detail = await res.text().catch(() => '')
      console.error(`[docs-ai] provider error ${res.status}:`, detail.slice(0, 500))
      const alert = providerAlert(new URL(this.config.openai.baseUrl).hostname, res.status, detail)
      if (alert && this.alerter) void this.alerter.notify(alert.kind, alert.text)
      if (res.status === 402) throw new AnswerError('The assistant is not available right now.')
      if (res.status === 429) throw new AnswerError('The assistant is busy right now. Try again in a minute.')
      if (res.status === 401 || res.status === 403) throw new AnswerError('The assistant is not available right now.')
      throw new AnswerError('The assistant could not answer this question.')
    }

    // Server-Sent Events: `data: {json}` lines, ended by `data: [DONE]`.
    const reader = res.body.getReader()
    const decoder = new TextDecoder()
    // The text after the last newline, still waiting for its end. Bounded: a provider that sends bytes without a
    // newline would otherwise grow it until the worker runs out of memory.
    let pending = ''
    try {
      for (;;) {
        const { done, value } = await reader.read()
        if (done) return
        const chunk = decoder.decode(value, { stream: true })
        const lastNewline = chunk.lastIndexOf('\n')
        if (lastNewline === -1) {
          pending += chunk
        } else {
          const lines = (pending + chunk.slice(0, lastNewline)).split('\n')
          pending = chunk.slice(lastNewline + 1)
          for (const line of lines) {
            const data = line.startsWith('data:') ? line.slice(5).trim() : ''
            if (!data) continue
            if (data === '[DONE]') return
            const text = (JSON.parse(data) as { choices?: { delta?: { content?: string } }[] }).choices?.[0]?.delta
              ?.content
            if (text) yield text
          }
        }
        if (pending.length > MAX_SSE_LINE_CHARS) {
          console.error(`[docs-ai] provider sent a line over ${MAX_SSE_LINE_CHARS} characters`)
          throw new AnswerError('The assistant could not answer this question.')
        }
      }
    } finally {
      // The consumer stopped early (the reader left, or a refusal marker cut the reply): stop the generation.
      await reader.cancel().catch(() => undefined)
    }
  }
}
