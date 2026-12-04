import path from 'node:path'
import { fileURLToPath } from 'node:url'

import { describe, expect, it } from 'vitest'

import { loadConfig } from '../src/config'
import { IndexStore } from '../src/index-store'
import { briefChunks, parseRegistryIndex, type RegistryEntry, RegistryStore } from '../src/registry'
import type { Chunk } from '../src/retrieval'

const FIXTURES = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures')
const BASE = 'https://iii.dev/registry'

const LLMS = `# iii Registry

> Discover workers, agent kits, and tools for the iii engine.

## Workers

- [state](${BASE}/workers/state.md): Distributed key-value state management.
- [whatsapp](${BASE}/workers/whatsapp.md): Send and receive WhatsApp messages from functions.

## Executables

- [registry-cli](${BASE}/executables/registry-cli.md): Command-line tool to publish workers.

## Agent kits

- [iii/workflow](${BASE}/kits/iii/workflow): Sizes a goal first.

## Optional

- [iii documentation](https://iii.dev/docs): the engine, workers, functions and triggers
`

const API = {
  functions: [
    {
      name: 'whatsapp::send',
      description: 'Send a text message\n  to a WhatsApp number.',
      request_schema: {
        type: 'object',
        required: ['to', 'text'],
        properties: {
          to: { type: 'string' },
          text: { type: 'string' },
          mode: { enum: ['text', 'template'] },
          media: { type: 'array', items: { $ref: '#/definitions/Media' } },
          reply_to: { type: ['string', 'null'] },
        },
      },
    },
    { name: 'whatsapp::on-config-change', description: 'Internal reload.', metadata: { internal: true } },
  ],
}

const WHATSAPP = `# whatsapp

> Send and receive WhatsApp messages from functions.

| field | value |
|-------|-------|
| version | 0.4.1 |
| author | iii |

## installation

\`\`\`sh
iii call compose::add worker=whatsapp@0.4.1
\`\`\`

## configuration

\`\`\`yaml
- phone_number_id: null
  webhook_path: /whatsapp/webhook
\`\`\`

## readme

# whatsapp

Connects a WhatsApp Business number to iii.

## Quickstart

\`\`\`python
# not a heading: a comment in a code block
iii.call({"function_id": "whatsapp::send", "payload": {"to": "+15550100", "text": "hi"}})
\`\`\`

## api reference

\`\`\`json
${JSON.stringify(API, null, 2)}
\`\`\`
`

const entry: RegistryEntry = {
  kind: 'worker',
  name: 'whatsapp',
  href: `${BASE}/workers/whatsapp.md`,
  page: `${BASE}/workers/whatsapp`,
  description: 'Send and receive WhatsApp messages from functions.',
}

/** A fetch that serves `routes` by URL, counting requests; an unknown URL is a 404. */
function fakeFetch(routes: Record<string, string | (() => Response)>) {
  const calls: string[] = []
  const impl = (async (input: string | URL | Request) => {
    const url = String(input)
    calls.push(url)
    const route = routes[url]
    if (typeof route === 'function') return route()
    return route === undefined ? new Response('not found', { status: 404 }) : new Response(route)
  }) as typeof fetch
  return { impl, calls }
}

describe('parseRegistryIndex', () => {
  it('reads workers, executables and kits, and nothing under other headings', () => {
    const entries = parseRegistryIndex(LLMS)
    expect(entries.map((e) => [e.kind, e.name])).toEqual([
      ['worker', 'state'],
      ['worker', 'whatsapp'],
      ['executable', 'registry-cli'],
      ['kit', 'iii/workflow'],
    ])
    expect(entries[1]).toEqual(entry)
  })
})

describe('briefChunks', () => {
  const chunks = briefChunks(entry, WHATSAPP)

  it('cuts the brief at its headings, never inside a code block', () => {
    expect(chunks.map((c) => c.section)).toEqual([
      null,
      'installation',
      'configuration',
      'whatsapp',
      'Quickstart',
      'API reference',
    ])
    expect(chunks.find((c) => c.section === 'Quickstart')?.text).toContain('# not a heading')
    for (const c of chunks) {
      expect(c.url).toBe(`${BASE}/workers/whatsapp`)
      expect(c.title).toBe('whatsapp')
    }
    expect(new Set(chunks.map((c) => c.id)).size).toBe(chunks.length)
  })

  it('lists the public functions and their inputs instead of the raw JSON schemas', () => {
    const api = chunks.find((c) => c.section === 'API reference')?.text ?? ''
    expect(api).toContain('`whatsapp::send`: Send a text message to a WhatsApp number.')
    expect(api).toContain(
      'input: to (string, required), text (string, required), mode ("text" | "template"), media (Media[]), reply_to (string)',
    )
    expect(api).not.toContain('on-config-change')
    expect(api).not.toContain('request_schema')
  })
})

describe('RegistryStore', () => {
  const routes = { [`${BASE}/llms.txt`]: LLMS, [`${BASE}/workers/whatsapp.md`]: WHATSAPP }

  it('loads every brief, and falls back to the llms.txt line for one that fails or has none', async () => {
    const { impl } = fakeFetch(routes)
    const chunks = await new RegistryStore(BASE, 0, impl).get()
    const byTitle = (t: string) => chunks.filter((c) => c.title === t)
    expect(byTitle('whatsapp').length).toBeGreaterThan(3)
    // state.md is a 404 here: its description still goes in
    expect(byTitle('state')).toEqual([
      expect.objectContaining({
        url: `${BASE}/workers/state`,
        text: '# state\n\nDistributed key-value state management.',
      }),
    ])
    expect(byTitle('iii/workflow')[0]?.url).toBe(`${BASE}/kits/iii/workflow`)
  })

  it('keeps the same chunks until the TTL, then refreshes in the background', async () => {
    let t = 0
    const { impl, calls } = fakeFetch(routes)
    const store = new RegistryStore(BASE, 1000, impl, () => t)
    const first = await store.get()
    expect(await store.get()).toBe(first)
    const loads = calls.length

    t = 1000
    // The refresh starts, and this question gets the chunks it already has
    expect(await store.get()).toBe(first)
    await new Promise((r) => setTimeout(r, 0))
    const second = await store.get()
    expect(calls.length).toBe(loads * 2)
    expect(second).not.toBe(first)
    expect(second).toEqual(first)
  })

  it('never fails a question: a registry that is down gives no chunks, or the last ones that loaded', async () => {
    const down = fakeFetch({ [`${BASE}/llms.txt`]: () => new Response('', { status: 503 }) })
    expect(await new RegistryStore(BASE, 0, down.impl).get()).toEqual([])

    let t = 0
    let up = true
    const flaky = fakeFetch({
      [`${BASE}/llms.txt`]: () => (up ? new Response(LLMS) : new Response('', { status: 500 })),
      [`${BASE}/workers/whatsapp.md`]: WHATSAPP,
    })
    const store = new RegistryStore(BASE, 1000, flaky.impl, () => t)
    const loaded = await store.get()
    up = false
    t = 1000
    await store.get()
    await new Promise((r) => setTimeout(r, 0))
    expect(await store.get()).toBe(loaded)
  })

  it('answers from the docs alone when the first load is slow', async () => {
    const never = (() => new Promise<Response>(() => undefined)) as unknown as typeof fetch
    expect(await new RegistryStore(BASE, 0, never, Date.now, 10).get()).toEqual([])
  })
})

describe('IndexStore with registry chunks', () => {
  const registry = briefChunks(entry, WHATSAPP)

  it('searches them with the docs', async () => {
    const store = new IndexStore(FIXTURES, 0, undefined, undefined, async () => registry)
    const r = await store.get('next')
    const hits = await r.retrieve('How do I send a WhatsApp message?', { maxChunks: 8, tokenBudget: 6000 })
    expect(hits[0]?.url).toBe(`${BASE}/workers/whatsapp`)
    // The docs are still there
    const [docs] = await r.retrieve('How do I register a function?', { maxChunks: 8, tokenBudget: 6000 })
    expect(docs?.id).toBe('workers-register')
  })

  it('rebuilds the search index only when the chunks change', async () => {
    let extra: Chunk[] = registry
    const store = new IndexStore(FIXTURES, 0, undefined, undefined, async () => extra)
    const a = await store.get('next')
    expect(await store.get('next')).toBe(a)
    extra = [...registry]
    const b = await store.get('next')
    expect(b).not.toBe(a)
    expect(b.index.chunks.length).toBe(a.index.chunks.length)
  })
})

describe('loadConfig, registry', () => {
  it('searches the public registry by default, and can be turned off', () => {
    expect(loadConfig({}).registryBase).toBe(BASE)
    expect(loadConfig({ DOCS_AI_REGISTRY_BASE: 'off' }).registryBase).toBeNull()
    expect(loadConfig({ DOCS_AI_REGISTRY_BASE: 'http://localhost:3000/registry/' }).registryBase).toBe(
      'http://localhost:3000/registry',
    )
    expect(() => loadConfig({ DOCS_AI_REGISTRY_BASE: 'iii.dev/registry' })).toThrow('DOCS_AI_REGISTRY_BASE')
  })
})

describe('Retriever, registry pages', () => {
  it('weighs the registry CLI page down, so "register" questions get the docs', async () => {
    const cli: RegistryEntry = {
      kind: 'executable',
      name: 'registry-cli',
      href: `${BASE}/executables/registry-cli.md`,
      page: `${BASE}/executables/registry-cli`,
      description: 'Publish workers to the registry.',
    }
    const chunks = briefChunks(cli, '# registry-cli\n\nPublish to the registry: the registry checks names.\n')
    const store = new IndexStore(FIXTURES, 0, undefined, undefined, async () => chunks)
    const [first] = await (await store.get('next')).retrieve('How do I register a function?', {
      maxChunks: 8,
      tokenBudget: 6000,
    })
    expect(first?.id).toBe('workers-register')
  })
})
