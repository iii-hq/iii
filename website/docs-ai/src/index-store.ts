// Loads `<version>.json` chunk indexes from a directory or an https base URL
// and keeps one Retriever per version in memory, with any extra chunks (the
// worker registry) searched alongside the docs.

import { readFile } from 'node:fs/promises'
import path from 'node:path'

import { assertChunkIndex, type Chunk, type ChunkIndex, Retriever } from './retrieval'

/** The version names no index: a 404, not a 500. */
export class UnknownVersionError extends Error {
  constructor(readonly version: string) {
    super(`no docs index for version "${version}"`)
  }
}

/**
 * Chunks to search with a version's docs. Must not reject, and must return the same array until its chunks change:
 * a new array rebuilds the version's search index.
 */
export type ExtraChunks = (version: string) => Promise<Chunk[]>

const NONE: Chunk[] = []
const noExtra: ExtraChunks = () => Promise.resolve(NONE)

type Entry = { index: Promise<ChunkIndex>; loadedAt: number; extra?: Chunk[]; retriever?: Promise<Retriever> }

export class IndexStore {
  private readonly cache = new Map<string, Entry>()

  constructor(
    /** A directory path, or an http(s) base URL. */
    private readonly base: string,
    private readonly ttlMs: number,
    private readonly fetchImpl: typeof fetch = globalThis.fetch,
    private readonly now: () => number = Date.now,
    private readonly extra: ExtraChunks = noExtra,
  ) {}

  /** The retriever of `version`, loading (or reloading after the TTL) its index. */
  async get(version: string): Promise<Retriever> {
    const extra = await this.extra(version).catch(() => NONE)

    let entry = this.cache.get(version)
    if (!entry || (this.ttlMs !== 0 && this.now() - entry.loadedAt >= this.ttlMs)) {
      const index = this.load(version)
      const fresh: Entry = { index, loadedAt: this.now() }
      // A failed load is not cached: the next question tries again. A failed reload keeps nothing stale either.
      index.catch(() => {
        if (this.cache.get(version) === fresh) this.cache.delete(version)
      })
      this.cache.set(version, fresh)
      entry = fresh
    }

    if (entry.retriever && entry.extra === extra) return entry.retriever
    const built = entry.index.then((index) =>
      Retriever.create(extra.length ? { ...index, chunks: [...index.chunks, ...extra] } : index),
    )
    const owner = entry
    built.catch(() => {
      if (owner.retriever === built) owner.retriever = undefined
    })
    entry.extra = extra
    entry.retriever = built
    return built
  }

  private async load(version: string) {
    if (/^https?:\/\//.test(this.base)) {
      const url = `${this.base}/${encodeURIComponent(version)}.json`
      const res = await this.fetchImpl(url, { headers: { accept: 'application/json' } })
      if (res.status === 404) throw new UnknownVersionError(version)
      if (!res.ok) throw new Error(`GET ${url} failed: ${res.status}`)
      return assertChunkIndex(await res.json(), url)
    }

    const dir = path.resolve(this.base)
    const file = path.join(dir, `${version}.json`)
    // The request validator allows one path segment only; this keeps it so if that ever changes.
    if (path.dirname(file) !== dir) throw new UnknownVersionError(version)
    let raw: string
    try {
      raw = await readFile(file, 'utf8')
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code === 'ENOENT') throw new UnknownVersionError(version)
      throw err
    }
    return assertChunkIndex(JSON.parse(raw), file)
  }
}
