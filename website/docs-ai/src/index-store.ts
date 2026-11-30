// Loads `<version>.json` chunk indexes from a directory or an https base URL
// and keeps one Retriever per version in memory.

import { readFile } from 'node:fs/promises'
import path from 'node:path'

import { assertChunkIndex, Retriever } from './retrieval'

/** The version names no index: a 404, not a 500. */
export class UnknownVersionError extends Error {
  constructor(readonly version: string) {
    super(`no docs index for version "${version}"`)
  }
}

type Entry = { retriever: Promise<Retriever>; loadedAt: number }

export class IndexStore {
  private readonly cache = new Map<string, Entry>()

  constructor(
    /** A directory path, or an http(s) base URL. */
    private readonly base: string,
    private readonly ttlMs: number,
    private readonly fetchImpl: typeof fetch = globalThis.fetch,
    private readonly now: () => number = Date.now,
  ) {}

  /** The retriever of `version`, loading (or reloading after the TTL) its index. */
  get(version: string): Promise<Retriever> {
    const hit = this.cache.get(version)
    if (hit && (this.ttlMs === 0 || this.now() - hit.loadedAt < this.ttlMs)) return hit.retriever

    const retriever = this.load(version).then((index) => Retriever.create(index))
    // A failed load is not cached: the next question tries again. A failed reload keeps nothing stale either.
    retriever.catch(() => {
      if (this.cache.get(version)?.retriever === retriever) this.cache.delete(version)
    })
    this.cache.set(version, { retriever, loadedAt: this.now() })
    return retriever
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
