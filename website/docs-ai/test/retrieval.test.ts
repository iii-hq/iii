import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { describe, expect, it } from 'vitest'

import { IndexStore, UnknownVersionError } from '../src/index-store'
import { type Chunk, fitBudget, Retriever } from '../src/retrieval'

const FIXTURES = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures')
const store = new IndexStore(FIXTURES, 0)
const opts = { maxChunks: 8, tokenBudget: 6000 }

describe('Retriever', () => {
  it('ranks the section that answers the question first', async () => {
    const r = await store.get('next')
    const [first] = await r.retrieve('How do I register a function?', opts)
    expect(first?.id).toBe('workers-register')
  })

  it('matches stemmed words (routes / route, schedules / schedule)', async () => {
    const r = await store.get('next')
    const [route] = await r.retrieve('http routes with path params', opts)
    expect(route?.url.startsWith('/docs/next/creating-workers/http')).toBe(true)
    const [cron] = await r.retrieve('schedules', opts)
    expect(cron?.id).toBe('cron')
  })

  it('boosts a title or heading match over a body match', async () => {
    const r = await store.get('next')
    // The cron intro says "expression" twice in its body; cron-expression has it in its heading once.
    const [first] = await r.retrieve('expression', opts)
    expect(first?.id).toBe('cron-expression')
  })

  it("boosts the reader's page", async () => {
    const r = await store.get('next')
    const q = 'http worker'
    const plain = await r.retrieve(q, opts)
    expect(plain[0]?.id).toBe('http')
    // Any anchor or trailing slash on the page is ignored.
    const onPage = await r.retrieve(q, { ...opts, page: '/docs/next/using-iii/workers/#shut-down' })
    expect(onPage[0]?.url.startsWith('/docs/next/using-iii/workers')).toBe(true)
  })

  it("falls back to the reader's page when nothing matches", async () => {
    const r = await store.get('next')
    expect(await r.retrieve('zzzz qqqq', opts)).toEqual([])
    const chunks = await r.retrieve('zzzz qqqq', { ...opts, page: '/docs/next/creating-workers/cron' })
    expect(chunks.map((c) => c.id)).toEqual(['cron', 'cron-expression'])
  })

  it("keeps the reader's page in the context when other pages match better", async () => {
    const r = await store.get('next')
    const chunks = await r.retrieve('http worker queue streaming', {
      ...opts,
      page: '/docs/next/creating-workers/cron',
    })
    expect(chunks.slice(0, 2).map((c) => c.id)).toEqual(['cron', 'cron-expression'])
    expect(chunks.some((c) => !c.url.startsWith('/docs/next/creating-workers/cron'))).toBe(true)
  })

  it('returns at most maxChunks', async () => {
    const r = await store.get('next')
    expect(await r.retrieve('function worker http cron queue', { ...opts, maxChunks: 3 })).toHaveLength(3)
  })

  it('creates a retriever from an index in memory', async () => {
    const r = await Retriever.create({
      version: 'x',
      label: 'X',
      chunks: [{ id: 'a', url: '/docs/x/a', title: 'Alpha', section: null, text: 'alpha bravo' }],
    })
    expect((await r.retrieve('bravo', opts)).map((c) => c.id)).toEqual(['a'])
  })
})

describe('fitBudget', () => {
  const chunk = (id: string, chars: number): Chunk => ({
    id,
    url: `/${id}`,
    title: id,
    section: null,
    text: 'x'.repeat(chars),
  })

  it('skips a chunk that does not fit and keeps a smaller one after it', () => {
    const picked = fitBudget([chunk('a', 400), chunk('b', 4000), chunk('c', 400)], 8, 300)
    expect(picked.map((c) => c.id)).toEqual(['a', 'c'])
  })

  it('cuts a first chunk larger than the whole budget', () => {
    const [only] = fitBudget([chunk('a', 10_000)], 8, 100)
    expect(only?.text.length).toBeLessThan(500)
    expect(only?.text).toContain('[section cut for length]')
  })
})

describe('IndexStore', () => {
  it('throws UnknownVersionError for a version with no index file', async () => {
    await expect(store.get('0-1-0')).rejects.toBeInstanceOf(UnknownVersionError)
  })

  it('fetches <base>/<version>.json from a URL and caches it', async () => {
    const urls: string[] = []
    const fake = (async (url: string) => {
      urls.push(url)
      return new Response(JSON.stringify({ version: 'latest', label: 'Latest', chunks: [] }))
    }) as unknown as typeof fetch
    const remote = new IndexStore('https://iii.dev/docs/_ai', 60_000, fake)
    await remote.get('latest')
    await remote.get('latest')
    expect(urls).toEqual(['https://iii.dev/docs/_ai/latest.json'])
  })

  it('maps a 404 to UnknownVersionError and does not cache the failure', async () => {
    let calls = 0
    const fake = (async () => {
      calls += 1
      return new Response('not found', { status: 404 })
    }) as unknown as typeof fetch
    const remote = new IndexStore('https://iii.dev/docs/_ai', 60_000, fake)
    await expect(remote.get('nope')).rejects.toBeInstanceOf(UnknownVersionError)
    await expect(remote.get('nope')).rejects.toBeInstanceOf(UnknownVersionError)
    expect(calls).toBe(2)
  })
})
