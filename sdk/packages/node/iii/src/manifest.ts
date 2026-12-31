/**
 * iii fx: the worker's name, the top-level `name` of its `iii.worker.yaml`.
 * `fn` infers a function id from it (`<worker name>::<handler name>`).
 *
 * The SDK has no YAML parser: it reads one key. It takes `name` at the top
 * level only, with a plain, single-quoted or double-quoted scalar, and a
 * comment after it. Any other form (a block scalar, a flow collection) gives
 * no name.
 */
import { readFileSync, statSync } from 'node:fs'
import { dirname, join } from 'node:path'

export const WORKER_FILE = 'iii.worker.yaml'

/** The manifest that a folder of the program finds. */
export type Manifest = {
  /** The path of `iii.worker.yaml`. */
  path: string
  /** Its top-level `name`; `undefined` when it has none that the reader takes. */
  name: string | undefined
}

const NAME_KEY = /^name[ \t]*:(?:[ \t]+(.*))?$/

/** The value of a top-level `name:` line: the scalar, without quotes and comment. */
function scalar(raw: string): string | undefined {
  const value = raw.trim()
  if (value === '' || value.startsWith('#')) return undefined
  const quote = value[0]
  if (quote === '"' || quote === "'") {
    const end = quote === "'" ? singleQuotedEnd(value) : doubleQuotedEnd(value)
    if (end === -1) return undefined
    const rest = value.slice(end + 1).trim()
    if (rest !== '' && !rest.startsWith('#')) return undefined
    const body = value.slice(0, end + 1)
    if (quote === "'") return body.slice(1, -1).replace(/''/g, "'")
    try {
      return JSON.parse(body) as string
    } catch {
      return undefined
    }
  }
  if ('|>[{&*!%@`'.includes(quote)) return undefined
  // A plain scalar ends at a comment: a `#` after a space.
  const comment = value.search(/[ \t]#/)
  return (comment === -1 ? value : value.slice(0, comment)).trim()
}

/** The index of the closing quote of a single-quoted scalar (`''` is a quote in it). */
function singleQuotedEnd(value: string): number {
  for (let i = 1; i < value.length; i++) {
    if (value[i] !== "'") continue
    if (value[i + 1] === "'") {
      i++
      continue
    }
    return i
  }
  return -1
}

/** The index of the closing quote of a double-quoted scalar. */
function doubleQuotedEnd(value: string): number {
  for (let i = 1; i < value.length; i++) {
    if (value[i] === '\\') i++
    else if (value[i] === '"') return i
  }
  return -1
}

/** The top-level `name` of the text of a manifest. */
export function manifestName(text: string): string | undefined {
  for (const line of text.replace(/^﻿/, '').split(/\r?\n/)) {
    // An indented line is a nested key: never the worker's name.
    const key = NAME_KEY.exec(line)
    if (key) return scalar(key[1] ?? '')
  }
  return undefined
}

function isFile(path: string): boolean {
  try {
    return statSync(path).isFile()
  } catch {
    return false
  }
}

/** The nearest `iii.worker.yaml` at or above `dir`. `undefined`: none, or no folder. */
export function findManifest(dir: string | undefined): Manifest | undefined {
  let current = dir
  while (current !== undefined) {
    const path = join(current, WORKER_FILE)
    if (isFile(path)) {
      let name: string | undefined
      try {
        name = manifestName(readFileSync(path, 'utf8'))
      } catch {
        name = undefined
      }
      return { path, name }
    }
    const parent = dirname(current)
    current = parent === current ? undefined : parent
  }
  return undefined
}
