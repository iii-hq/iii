import { describe, expect, it } from 'vitest'

import { MAX_HISTORY_TURNS, parseBody, validateAsk } from '../src/request'

const valid = { question: 'How do I register a function?', version: 'next' }

describe('parseBody', () => {
  it('parses a text/plain body (a string) as JSON', () => {
    expect(parseBody(JSON.stringify(valid))).toEqual({ ok: true, value: valid })
  })

  it('parses a body of bytes as JSON', () => {
    expect(parseBody(Buffer.from(JSON.stringify(valid)))).toEqual({ ok: true, value: valid })
    expect(parseBody({ type: 'Buffer', data: [...Buffer.from('{"a":1}')] })).toEqual({ ok: true, value: { a: 1 } })
  })

  it('passes a body the http worker already parsed through', () => {
    expect(parseBody(valid)).toEqual({ ok: true, value: valid })
  })

  it('rejects a missing, empty or non-JSON body', () => {
    expect(parseBody(undefined).ok).toBe(false)
    expect(parseBody('').ok).toBe(false)
    expect(parseBody('not json')).toEqual({ ok: false, error: 'request body must be JSON' })
  })
})

describe('validateAsk', () => {
  it('accepts a minimal request and trims the question', () => {
    const r = validateAsk({ ...valid, question: '  hi  ' })
    expect(r).toEqual({
      ok: true,
      value: { question: 'hi', version: 'next', page: undefined, language: undefined, history: [] },
    })
  })

  it('accepts every optional field', () => {
    const r = validateAsk({
      ...valid,
      version: '0-26-0',
      page: '/docs/next/using-iii/workers',
      language: 'python',
      history: [
        { role: 'user', content: 'What is a worker?' },
        { role: 'assistant', content: 'A process that registers functions [1].' },
      ],
    })
    expect(r.ok).toBe(true)
    if (r.ok) {
      expect(r.value.language).toBe('python')
      expect(r.value.history).toHaveLength(2)
    }
  })

  it.each([
    [{ version: 'next' }, 'question must be a string'],
    [{ ...valid, question: '   ' }, 'question must not be empty'],
    [{ ...valid, question: 'x'.repeat(2001) }, 'question must be at most 2000 characters'],
    [{ question: 'q' }, 'version must be'],
    [{ ...valid, version: '../../etc/passwd' }, 'version must be'],
    [{ ...valid, page: 'docs/next' }, 'page must be a path'],
    [{ ...valid, language: 'java' }, 'language must be one of'],
    [{ ...valid, history: 'no' }, 'history must be an array'],
    [{ ...valid, history: [{ role: 'system', content: 'x' }] }, 'history role'],
    [{ ...valid, history: [{ role: 'user', content: 1 }] }, 'history content must be a string'],
    [[valid], 'body must be a JSON object'],
  ])('rejects %j', (input, error) => {
    const r = validateAsk(input)
    expect(r.ok).toBe(false)
    if (!r.ok) expect(r.error).toContain(error)
  })

  it('accepts a 2000-character question and at most 10 history turns', () => {
    expect(validateAsk({ ...valid, question: 'x'.repeat(2000) }).ok).toBe(true)
    const turn = { role: 'user', content: 'q' }
    expect(validateAsk({ ...valid, history: Array(MAX_HISTORY_TURNS).fill(turn) }).ok).toBe(true)
    const r = validateAsk({ ...valid, history: Array(MAX_HISTORY_TURNS + 1).fill(turn) })
    expect(r).toEqual({ ok: false, error: 'history must have at most 10 turns' })
  })
})
