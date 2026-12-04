// The worker registry (iii.dev/registry) as extra chunks for retrieval. The docs explain iii; how to use one
// particular worker (its functions, config, install command) lives on its registry page. The registry publishes an
// llms.txt index and a markdown brief per worker; this loads them, cuts each brief into sections like the docs
// chunks, and keeps them cached, refreshed in the background.

import type { Chunk } from './retrieval'

export const DEFAULT_REGISTRY_BASE = 'https://iii.dev/registry'

/** One entry of the registry's llms.txt. */
export type RegistryEntry = {
  kind: 'worker' | 'executable' | 'kit'
  name: string
  /** The markdown brief (`…/workers/http.md`), or the web page for a kit (kits have no brief). */
  href: string
  /** The web page a reader is linked to. */
  page: string
  description: string
}

const SECTION_KIND: Record<string, RegistryEntry['kind']> = {
  workers: 'worker',
  executables: 'executable',
  'agent kits': 'kit',
}

/** The workers, executables and kits the registry's llms.txt lists, under its `##` headings. */
export function parseRegistryIndex(text: string): RegistryEntry[] {
  const entries: RegistryEntry[] = []
  let kind: RegistryEntry['kind'] | undefined
  for (const line of text.split('\n')) {
    const heading = /^##\s+(.+?)\s*$/.exec(line)
    if (heading) {
      kind = SECTION_KIND[heading[1]?.toLowerCase() ?? '']
      continue
    }
    if (!kind) continue
    const item = /^-\s+\[([^\]]+)\]\((https:\/\/[^)\s]+)\)(?::\s*(.*))?$/.exec(line.trim())
    if (!item) continue
    const [, name = '', href = '', description = ''] = item
    entries.push({ kind, name, href, page: href.replace(/\.md$/, ''), description: description.trim() })
  }
  return entries
}

/** Longest text of one chunk, as for the docs chunks. */
const MAX_CHUNK_CHARS = 8000
/** Most input fields listed per function in the API reference summary. */
const MAX_FIELDS = 16

/**
 * A chunk's title is the bare name (`http`, `iii/workflow`): its URL already says it is a registry page, and a title
 * like "http worker (registry)" on ~2000 chunks would make "worker" and "registry" so common in titles that they stop
 * ranking the docs pages about workers and the registry.
 */
function titleOf(entry: RegistryEntry) {
  return entry.name
}

/** The chunk for an entry with no brief to read: its one-line description from llms.txt. */
export function entryChunk(entry: RegistryEntry): Chunk {
  return {
    id: `registry:${entry.page}`,
    url: entry.page,
    title: titleOf(entry),
    section: null,
    text: `# ${entry.name}\n\n${entry.description}`,
  }
}

/**
 * A worker's brief cut into sections at its `#`, `##` and `###` headings (never inside a code fence). The JSON API
 * reference, often hundreds of KB of schemas, becomes a list of the public functions with their input fields.
 */
export function briefChunks(entry: RegistryEntry, markdown: string): Chunk[] {
  const sections: { heading: string | null; lines: string[] }[] = [{ heading: null, lines: [] }]
  let fence: string | null = null
  for (const line of markdown.split('\n')) {
    const marker = /^\s*(`{3,}|~{3,})/.exec(line)?.[1]
    if (marker) {
      if (fence === null) fence = marker
      else if (marker.startsWith(fence)) fence = null
    }
    const heading = fence === null && !marker ? /^#{1,3}\s+(.+?)\s*#*\s*$/.exec(line) : null
    // The brief's title opens the intro section (its summary, version and author), as a docs page's intro has none
    const intro = sections.length === 1 && sections[0]?.lines.every((l) => !l.trim())
    if (heading && !intro) {
      sections.push({ heading: heading[1]?.replace(/`/g, '') ?? null, lines: [line] })
    } else {
      sections.at(-1)?.lines.push(line)
    }
  }

  const chunks: Chunk[] = []
  const add = (section: string | null, text: string) => {
    const trimmed = text.trim()
    // A heading alone ("## readme" right before the README's own "# http") is no section
    if (!trimmed || trimmed.split('\n').every((l) => /^#{1,6}\s/.test(l) || !l.trim())) return
    chunks.push({
      id: `registry:${entry.page}#${chunks.length}`,
      url: entry.page,
      title: titleOf(entry),
      section,
      text:
        trimmed.length > MAX_CHUNK_CHARS ? `${trimmed.slice(0, MAX_CHUNK_CHARS)}\n\n[section cut for length]` : trimmed,
    })
  }

  for (const { heading, lines } of sections) {
    if (heading?.toLowerCase() === 'api reference') {
      for (const [i, part] of apiReference(lines.join('\n')).entries()) {
        add(i === 0 ? 'API reference' : `API reference (${i + 1})`, part)
      }
      continue
    }
    add(heading, lines.join('\n'))
  }
  return chunks
}

type JsonSchema = {
  type?: string | string[]
  description?: string
  properties?: Record<string, JsonSchema>
  required?: string[]
  items?: JsonSchema
  $ref?: string
  enum?: unknown[]
  anyOf?: JsonSchema[]
  oneOf?: JsonSchema[]
}

type ApiFunction = {
  name?: string
  description?: string
  metadata?: { internal?: boolean }
  request_schema?: JsonSchema
}

/** The public functions of an API reference section, as markdown parts that each fit one chunk. */
function apiReference(section: string): string[] {
  const json = /```json\s*\n([\s\S]*?)\n```/.exec(section)?.[1]
  if (!json) return []
  let functions: ApiFunction[]
  try {
    const parsed = JSON.parse(json) as { functions?: ApiFunction[] }
    functions = Array.isArray(parsed.functions) ? parsed.functions : []
  } catch {
    return []
  }

  const entries = functions
    .filter((f) => typeof f.name === 'string' && !f.metadata?.internal)
    .map((f) => {
      const description = oneLine(f.description ?? '', 400)
      const fields = fieldsOf(f.request_schema)
      return [
        `- \`${f.name}\`${description ? `: ${description}` : ''}`,
        ...(fields ? [`  input: ${fields}`] : []),
      ].join('\n')
    })

  const parts: string[] = []
  let current = ''
  for (const e of entries) {
    if (current && current.length + e.length + 1 > MAX_CHUNK_CHARS) {
      parts.push(current)
      current = ''
    }
    current = current ? `${current}\n${e}` : `Functions this worker registers:\n\n${e}`
  }
  if (current) parts.push(current)
  return parts
}

/** `path (string, required), method (string, required), body (object)`: the top-level input fields of a schema. */
function fieldsOf(schema: JsonSchema | undefined): string {
  const props = schema?.properties
  if (!props) return ''
  const required = new Set(schema.required ?? [])
  const names = Object.keys(props)
  const listed = names.slice(0, MAX_FIELDS).map((name) => {
    const p = props[name] ?? {}
    const type = typeOf(p)
    const note = [type, required.has(name) ? 'required' : ''].filter(Boolean).join(', ')
    return note ? `${name} (${note})` : name
  })
  return names.length > MAX_FIELDS ? `${listed.join(', ')}, and ${names.length - MAX_FIELDS} more` : listed.join(', ')
}

function typeOf(p: JsonSchema): string {
  if (p.enum) return p.enum.map((v) => JSON.stringify(v)).join(' | ')
  if (p.$ref) return p.$ref.split('/').at(-1) ?? 'object'
  if (Array.isArray(p.type)) return p.type.filter((t) => t !== 'null').join(' | ')
  if (p.type === 'array') return `${p.items ? typeOf(p.items) || 'any' : 'any'}[]`
  if (p.type) return p.type
  const variants = p.anyOf ?? p.oneOf
  if (variants) return [...new Set(variants.map(typeOf).filter((t) => t && t !== 'null'))].join(' | ')
  return ''
}

function oneLine(text: string, max: number) {
  const flat = text.replace(/\s+/g, ' ').trim()
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat
}

/** Retry a failed load this soon, not after the full TTL. */
const RETRY_MS = 60_000
/** How long a question waits for the first load before it is answered from the docs alone. */
const FIRST_LOAD_WAIT_MS = 8_000
const FETCH_TIMEOUT_MS = 15_000
const CONCURRENCY = 8
const NONE: Chunk[] = []

/**
 * The registry's chunks, loaded on first use and refreshed after `ttlMs` (0: never) in the background: a question
 * never waits on a refresh, and never fails because the registry is down; it gets the last chunks that loaded, or
 * none. The same array is returned until a refresh replaces it, so callers can tell when to rebuild an index.
 */
export class RegistryStore {
  private chunks: Chunk[] = NONE
  private nextLoadAt = 0
  private loading: Promise<Chunk[]> | null = null
  private settled = false

  constructor(
    /** `https://iii.dev/registry`: holds `llms.txt` and the briefs it links. */
    private readonly base: string,
    private readonly ttlMs: number,
    private readonly fetchImpl: typeof fetch = globalThis.fetch,
    private readonly now: () => number = Date.now,
    private readonly firstLoadWaitMs: number = FIRST_LOAD_WAIT_MS,
  ) {}

  get(): Promise<Chunk[]> {
    if (!this.loading && this.now() >= this.nextLoadAt) {
      this.loading = this.load()
        .then(
          (chunks) => {
            this.chunks = chunks
            this.nextLoadAt = this.ttlMs === 0 ? Number.POSITIVE_INFINITY : this.now() + this.ttlMs
          },
          (err) => {
            console.error('[docs-ai] loading the worker registry failed:', err)
            this.nextLoadAt = this.now() + Math.min(RETRY_MS, this.ttlMs || RETRY_MS)
          },
        )
        .then(() => {
          this.settled = true
          this.loading = null
          return this.chunks
        })
    }
    if (this.settled || !this.loading) return Promise.resolve(this.chunks)
    // Only the very first load is waited for, and not for long: a slow registry must not hold up an answer
    let timer: NodeJS.Timeout | undefined
    const timeout = new Promise<Chunk[]>((resolve) => {
      timer = setTimeout(() => resolve(this.chunks), this.firstLoadWaitMs)
    })
    return Promise.race([this.loading, timeout]).finally(() => clearTimeout(timer))
  }

  private async load(): Promise<Chunk[]> {
    const entries = parseRegistryIndex(await this.fetchText(`${this.base}/llms.txt`))
    if (entries.length === 0) throw new Error(`${this.base}/llms.txt lists no workers`)

    let failed = 0
    const chunks: Chunk[][] = new Array(entries.length)
    let next = 0
    const work = async () => {
      while (next < entries.length) {
        const i = next++
        const entry = entries[i] as RegistryEntry
        if (!entry.href.endsWith('.md')) {
          chunks[i] = [entryChunk(entry)]
          continue
        }
        try {
          const brief = briefChunks(entry, await this.fetchText(entry.href))
          chunks[i] = brief.length ? brief : [entryChunk(entry)]
        } catch {
          failed++
          chunks[i] = [entryChunk(entry)]
        }
      }
    }
    await Promise.all(Array.from({ length: CONCURRENCY }, work))
    if (failed > 0) console.warn(`[docs-ai] ${failed} of ${entries.length} registry briefs failed to load`)
    return chunks.flat()
  }

  private async fetchText(url: string): Promise<string> {
    const res = await this.fetchImpl(url, {
      headers: { accept: 'text/markdown, text/plain' },
      signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
    })
    if (!res.ok) throw new Error(`GET ${url} failed: ${res.status}`)
    return res.text()
  }
}
