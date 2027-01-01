/**
 * iii fx: the `interface.json` of the worker.
 *
 * The check writes the file: for each function, its effects, its grade, the
 * laws that its author states, and its request and response schemas. The SDK
 * reads it once, when the worker starts, and sends each function's entry with
 * its registration: the effects always, and a schema when the registration
 * gives none. The worker writes no code for this.
 *
 * The file is the one that `III_INTERFACE` names (empty: no file). Without
 * the variable, the SDK goes up from the folder of the program and stops at
 * the first folder with `interface.json` or `iii.worker.yaml`.
 */
import { readFileSync, realpathSync, statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import type { RegisterFunctionEffects, RegisterFunctionFormat } from './iii-types'
import { WORKER_FILE } from './manifest'

/** The path of the file. Compose sets it for each worker that it starts. */
export const INTERFACE_ENV = 'III_INTERFACE'
const INTERFACE_FILE = 'interface.json'

/** Where the file of the worker is. */
export type Located =
  /** No file: the functions register without effects, with no warning. */
  | { kind: 'nothing' }
  /** The file that `III_INTERFACE` names. It must exist. */
  | { kind: 'named'; path: string }
  /** The file found above the folder of the program. */
  | { kind: 'found'; path: string }

function isFile(path: string): boolean {
  try {
    return statSync(path).isFile()
  } catch {
    return false
  }
}

/** Finds the file. `env` is the value of `III_INTERFACE` (`undefined`: not set). */
export function locate(env: string | undefined, programDir: string | undefined): Located {
  if (env === '') return { kind: 'nothing' }
  if (env !== undefined) return { kind: 'named', path: env }
  let dir = programDir
  while (dir !== undefined) {
    const file = join(dir, INTERFACE_FILE)
    if (isFile(file)) return { kind: 'found', path: file }
    // The folder of a worker: the file of another project is never taken.
    if (isFile(join(dir, WORKER_FILE))) return { kind: 'nothing' }
    const parent = dirname(dir)
    dir = parent === dir ? undefined : parent
  }
  return { kind: 'nothing' }
}

/** The folder of the running program (the main script), with links resolved. */
export function programDir(): string | undefined {
  const main = process.argv[1]
  if (!main) return undefined
  try {
    return dirname(realpathSync(main))
  } catch {
    return dirname(resolve(main))
  }
}

/** The engine cannot read a number that a double does not hold. */
function finite(_key: string, value: unknown): unknown {
  if (typeof value === 'number' && !Number.isFinite(value)) {
    throw new Error('a number of the file is out of range')
  }
  return value
}

/** What the SDK takes from a function's entry. */
type Entry = {
  effects: RegisterFunctionEffects
  request?: RegisterFunctionFormat
  response?: RegisterFunctionFormat
}

/** A schema of an entry: an object. `null` or any other value gives none. */
function schema(value: unknown): RegisterFunctionFormat | undefined {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as RegisterFunctionFormat)
    : undefined
}

/** The entry of each function as the engine reads it. The SDK checks only the file; the engine checks each entry. */
function parse(text: string): Map<string, Entry> {
  const file = JSON.parse(text, finite) as { functions?: unknown } | null
  if (typeof file !== 'object' || file === null || !Array.isArray(file.functions)) {
    throw new Error('the file has no `functions` list')
  }
  const functions = new Map<string, Entry>()
  file.functions.forEach((entry: unknown, index: number) => {
    const fields = (typeof entry === 'object' && entry !== null ? entry : {}) as Record<string, unknown>
    if (typeof fields.id !== 'string' || fields.id === '') {
      throw new Error(`functions[${index}] has no \`id\``)
    }
    // A bad git merge can leave two entries of one function.
    if (functions.has(fields.id)) {
      throw new Error(`functions[${index}] repeats the id \`${fields.id}\``)
    }
    functions.set(fields.id, {
      effects: {
        list: fields.effects ?? null,
        grade: fields.grade ?? null,
        laws: fields.laws ?? null,
        // What a tool did to know the effects. The engine gives the grade for it.
        ...(fields.earned_by == null ? {} : { earned_by: fields.earned_by }),
        // The codes of the errors that the function ends with.
        ...(fields.throws == null ? {} : { throws: fields.throws }),
      } as unknown as RegisterFunctionEffects,
      request: schema(fields.request),
      response: schema(fields.response),
    })
  })
  return functions
}

/** The entries of the file, by function id, read once. */
export class Interface {
  /** The ids that already warned that they are not in the file. */
  private readonly warned = new Set<string>()

  /** `undefined`: no file, or an invalid one. */
  private constructor(private readonly functions: Map<string, Entry> | undefined) {}

  /** Reads the file of this process. `warning` is a text to log. */
  static fromEnv(): { iface: Interface; warning?: string } {
    return Interface.load(locate(process.env[INTERFACE_ENV], programDir()))
  }

  /** Reads the file. An invalid file gives a warning, and no entries. */
  static load(located: Located): { iface: Interface; warning?: string } {
    if (located.kind === 'nothing') return { iface: new Interface(undefined) }
    try {
      let text: string
      try {
        text = readFileSync(located.path, 'utf8')
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
          throw new Error(`${INTERFACE_ENV} names a file that does not exist`)
        }
        throw error
      }
      return { iface: new Interface(parse(text)) }
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error)
      return {
        iface: new Interface(undefined),
        warning: `fx: ${located.path} is not a valid interface (${reason}); the functions register without effects`,
      }
    }
  }

  /**
   * The `effects` of a registration of `functionId`. `warning` is a text to
   * log: the function is not in the file. It comes once by id.
   */
  effects(functionId: string): { effects?: RegisterFunctionEffects; warning?: string } {
    if (this.functions === undefined) return {}
    const entry = this.functions.get(functionId)
    if (entry !== undefined) return { effects: entry.effects }
    if (this.warned.has(functionId)) return {}
    this.warned.add(functionId)
    return { warning: `fx: ${functionId} is not in interface.json; it registers without effects (unknown)` }
  }

  /**
   * The `request` and `response` schemas of the entry of `functionId`. A
   * registration takes each one only when it gives no schema of its own.
   */
  schemas(functionId: string): { request?: RegisterFunctionFormat; response?: RegisterFunctionFormat } {
    const entry = this.functions?.get(functionId)
    return entry === undefined ? {} : { request: entry.request, response: entry.response }
  }
}
