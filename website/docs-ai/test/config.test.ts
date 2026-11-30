import { describe, expect, it } from 'vitest'

import { loadConfig } from '../src/config'

describe('loadConfig', () => {
  it('reads the relevance threshold, fractions and 0 included', () => {
    expect(loadConfig({}).minScore).toBe(8)
    expect(loadConfig({ DOCS_AI_MIN_SCORE: '5.5' }).minScore).toBe(5.5)
    expect(loadConfig({ DOCS_AI_MIN_SCORE: '0' }).minScore).toBe(0)
  })

  it('refuses to start with a threshold that would turn the pre-gate off by accident', () => {
    expect(() => loadConfig({ DOCS_AI_MIN_SCORE: 'invalid' })).toThrow('DOCS_AI_MIN_SCORE')
    expect(() => loadConfig({ DOCS_AI_MIN_SCORE: '-1' })).toThrow('DOCS_AI_MIN_SCORE')
  })

  it('trusts one proxy (the CDN) by default', () => {
    expect(loadConfig({}).trustedProxyHops).toBe(1)
    expect(loadConfig({ DOCS_AI_TRUSTED_PROXY_HOPS: '2' }).trustedProxyHops).toBe(2)
  })
})
