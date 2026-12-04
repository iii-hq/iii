// Retrieval over one docs version's chunk index: BM25 full-text search with
// Orama, title and section boosted, chunks of the reader's page boosted, cut to
// a token budget.

import { create, insertMultiple, type Orama, search } from '@orama/orama'

/** One section of a docs page, as the website build writes it to `/docs/_ai/<version>.json`. */
export type Chunk = {
  id: string
  /** `/docs/next/using-iii/workers#register-a-function` */
  url: string
  /** The page title. */
  title: string
  /** The heading text, null for the page intro. */
  section: string | null
  /** Markdown of that section. */
  text: string
}

export type ChunkIndex = { version: string; label: string; chunks: Chunk[] }

export type Source = { url: string; title: string; section: string | null }

export type RetrieveOptions = {
  /** The page the reader is on: its chunks rank higher. */
  page?: string
  /** Most chunks returned. */
  maxChunks: number
  /** Approximate tokens for all returned chunk texts together. */
  tokenBudget: number
}

const SCHEMA = { id: 'string', url: 'string', title: 'string', section: 'string', text: 'string' } as const
type Db = Orama<typeof SCHEMA>

/** Words too common to tell sections apart. BM25 discounts them too, but they still add noise. */
// biome-ignore format: a word list
const STOP_WORDS = [
  'a', 'about', 'an', 'and', 'are', 'as', 'at', 'be', 'by', 'can', 'could', 'do', 'does', 'for', 'from', 'how',
  'i', 'if', 'in', 'into', 'is', 'it', 'its', 'me', 'my', 'of', 'on', 'or', 'should', 'so', 'that', 'the', 'their',
  'then', 'there', 'these', 'this', 'to', 'use', 'using', 'was', 'what', 'when', 'where', 'which', 'who', 'why',
  'will', 'with', 'would', 'you', 'your',
]

/** Score multipliers: a match in a title or heading says more than one in the body. */
const BOOST = { title: 3, section: 2, text: 1 }
/** Score multiplier for a chunk of the page the reader is on. */
export const PAGE_BOOST = 1.5
/** Sections of the reader's page always sent with a question scoped to it. */
export const PAGE_RESERVE = 3
/**
 * Score multipliers by kind of page. Generated API reference pages repeat every
 * type name dozens of times, and changelogs repeat old APIs: both outrank the
 * guide that answers a "how do I" question unless they are weighed down. They
 * still win a question that names an API.
 */
const PAGE_KIND_WEIGHTS: [RegExp, number][] = [
  // The registry's CLI page says "registry" throughout, which stems like "register": weighed down, it stops
  // answering "how do I register a function"
  [/\/registry\/executables\//, 0.4],
  [/\/reference\//, 0.6],
  [/\/(changelog|upgrading)\//, 0.5],
]
/** How many search hits are re-ranked before the budget cut. */
const CANDIDATES = 40

/** A rough token count (about four characters a token): enough for a budget. */
export function estimateTokens(text: string): number {
  return Math.ceil(text.length / 4)
}

/** The page part of a docs URL: no anchor, no query, no trailing slash. */
export function pagePath(url: string): string {
  return url.replace(/[#?].*$/, '').replace(/\/$/, '')
}

export class Retriever {
  private constructor(
    readonly index: ChunkIndex,
    private readonly db: Db,
    private readonly byId: Map<string, Chunk>,
  ) {}

  static async create(index: ChunkIndex): Promise<Retriever> {
    const db = create({
      schema: SCHEMA,
      components: { tokenizer: { language: 'english', stemming: true, stopWords: STOP_WORDS } },
    })
    const byId = new Map<string, Chunk>()
    const docs = index.chunks.map((chunk, i) => {
      // Ids must be unique for Orama; the index promises it, but a duplicate should not break a version.
      const id = byId.has(chunk.id) ? `${chunk.id}~${i}` : chunk.id
      byId.set(id, chunk)
      return { id, url: chunk.url, title: chunk.title, section: chunk.section ?? '', text: chunk.text }
    })
    await insertMultiple(db, docs)
    return new Retriever(index, db, byId)
  }

  /** The chunks that best answer `query`, best first, within the budget. */
  async retrieve(query: string, options: RetrieveOptions): Promise<Chunk[]> {
    return (await this.search(query, options)).chunks
  }

  /** Like {@link retrieve}, with the raw BM25 score of the best hit: how well the docs match the question at all. */
  async search(query: string, options: RetrieveOptions): Promise<{ chunks: Chunk[]; best: number }> {
    const page = options.page ? pagePath(options.page) : undefined
    const onPage = (chunk: Chunk) => page !== undefined && pagePath(chunk.url) === page

    const results = await search(this.db, {
      term: query,
      properties: ['title', 'section', 'text'],
      boost: BOOST,
      limit: CANDIDATES,
    })

    const best = results.hits.reduce((max, hit) => Math.max(max, hit.score), 0)
    const ranked = results.hits
      .map((hit) => {
        const chunk = this.byId.get(hit.id) as Chunk
        return { chunk, score: hit.score * kindWeight(chunk.url) * (onPage(chunk) ? PAGE_BOOST : 1) }
      })
      .sort((a, b) => b.score - a.score)
      .map((r) => r.chunk)

    // A question about the reader's page ("summarize this page") gets that page in its context whatever else
    // matches: its best-matching sections first, then its other sections in page order, PAGE_RESERVE of them, ahead
    // of the other hits (the panel sends `page` only when the reader scoped the question to it).
    if (page !== undefined) {
      const reserved = [...ranked.filter(onPage), ...this.index.chunks.filter(onPage)]
        .filter((chunk, i, all) => all.indexOf(chunk) === i)
        .slice(0, PAGE_RESERVE)
      const rest = ranked.filter((chunk) => !reserved.includes(chunk))
      return { chunks: fitBudget([...reserved, ...rest], options.maxChunks, options.tokenBudget), best }
    }

    return { chunks: fitBudget(ranked, options.maxChunks, options.tokenBudget), best }
  }
}

function kindWeight(url: string): number {
  return PAGE_KIND_WEIGHTS.find(([re]) => re.test(url))?.[1] ?? 1
}

/**
 * The leading chunks that fit `tokenBudget`, at most `maxChunks`. A chunk that
 * does not fit is skipped, so a smaller one further down can still go in; the
 * first chunk always goes in, cut to the budget if it alone is larger.
 */
export function fitBudget(chunks: Chunk[], maxChunks: number, tokenBudget: number): Chunk[] {
  const picked: Chunk[] = []
  let used = 0
  for (const chunk of chunks) {
    if (picked.length >= maxChunks) break
    const cost = estimateTokens(chunk.text)
    if (picked.length === 0 && cost > tokenBudget) {
      picked.push({ ...chunk, text: `${chunk.text.slice(0, tokenBudget * 4)}\n\n[section cut for length]` })
      used = tokenBudget
      continue
    }
    if (used + cost > tokenBudget) continue
    picked.push(chunk)
    used += cost
  }
  return picked
}

export function toSource(chunk: Chunk): Source {
  return { url: chunk.url, title: chunk.title, section: chunk.section }
}

/** A loaded index is valid enough to search: anything else is a build bug worth a clear error. */
export function assertChunkIndex(value: unknown, where: string): ChunkIndex {
  const v = value as Partial<ChunkIndex> | null
  if (typeof v !== 'object' || v === null || !Array.isArray(v.chunks)) {
    throw new Error(`${where} is not a docs chunk index (no chunks array)`)
  }
  for (const c of v.chunks) {
    if (typeof c?.url !== 'string' || typeof c.text !== 'string' || typeof c.title !== 'string') {
      throw new Error(`${where} has a chunk without url, title or text`)
    }
  }
  const chunks = v.chunks.map((c, i) => ({
    id: typeof c.id === 'string' && c.id ? c.id : `${c.url}#${i}`,
    url: c.url,
    title: c.title,
    section: typeof c.section === 'string' && c.section ? c.section : null,
    text: c.text,
  }))
  return { version: String(v.version ?? ''), label: String(v.label ?? v.version ?? ''), chunks }
}
