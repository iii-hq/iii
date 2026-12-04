import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'

/**
 * The `interface.json` of the worker (Earned Effects, prototype).
 *
 * The boundary test writes the file. It has what each function of the worker
 * does, the grade of the function, and the laws that its author states. The
 * SDK reads the file one time, and sends that list with the registration of
 * each function. The worker writes no code for this.
 */

/** What the file says about one function, as the engine reads it. */
export type ListedEffects = {
  /** The effects of the code of the function. */
  list: unknown[]
  /** `confirmed` or `declared`. */
  grade: unknown
  /** The laws that the author of the function states. No test proves a law. */
  laws: unknown
}

/** The path of the file. Without this variable, the file is `interface.json` in the folder of the program. */
export const INTERFACE_ENV = 'III_INTERFACE'

let functions: Map<string, ListedEffects> | undefined

function path(): string | undefined {
  const named = process.env[INTERFACE_ENV]
  if (named !== undefined) {
    return named === '' ? undefined : named
  }
  const program = process.argv[1]
  return program ? join(dirname(program), 'interface.json') : undefined
}

/**
 * The list of each function in the text of an `interface.json`.
 *
 * The list has the effects of the code of the function. The file also has a
 * copy of what each called function does (`by`): the engine has that from the
 * called function, so the copy stays out. A function with no `effects` is not
 * known, and it gets no list.
 */
export function readInterface(text: string): Map<string, ListedEffects> {
  const file = JSON.parse(text) as { functions?: unknown } | null
  if (!Array.isArray(file?.functions)) {
    throw new Error('the file has no `functions` list')
  }
  const out = new Map<string, ListedEffects>()
  for (const entry of file.functions as Array<Record<string, unknown> | null>) {
    if (typeof entry?.id !== 'string' || !Array.isArray(entry.effects)) {
      continue
    }
    const list = entry.effects.filter((effect) => !(typeof effect === 'object' && effect !== null && 'by' in effect))
    out.set(entry.id, { list, grade: entry.grade ?? null, laws: entry.laws ?? null })
  }
  return out
}

function load(warn: (message: string) => void): Map<string, ListedEffects> {
  const file = path()
  if (!file) {
    return new Map()
  }
  let text: string
  try {
    text = readFileSync(file, 'utf8')
  } catch {
    // No file: the worker registers its functions with no list, as before.
    return new Map()
  }
  try {
    return readInterface(text)
  } catch (error) {
    const why = error instanceof Error ? error.message : String(error)
    warn(`effects: ${file} is not a valid interface; the functions register with no list: ${why}`)
    return new Map()
  }
}

/** What the file says about a function. `undefined`: there is no file, or the file does not know the function. */
export function listedEffects(functionId: string, warn: (message: string) => void): ListedEffects | undefined {
  functions ??= load(warn)
  return functions.get(functionId)
}

/** Forgets the file, so the next registration reads it again. For tests. */
export function forgetInterface(): void {
  functions = undefined
}
