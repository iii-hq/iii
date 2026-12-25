/**
 * Which calls' input and output a function records on its `execute` span:
 * the process's `III_DISABLE_TRACE_PAYLOADS` and the function's
 * `tracePayloads` option ({@link RegisterFunctionOptions}).
 */
import { types } from 'node:util'
import type { RegisterFunctionOptions } from './types'

/** Decides from a call's input whether its payloads are recorded: the predicate of `tracePayloads`. */
export type TracePayloadsRule = (input: unknown) => boolean

const never: TracePayloadsRule = () => false

/** Swallows the rejection of an async predicate's promise, whose result is not used. */
const ignoreRejection = (): undefined => undefined

/**
 * The rule of a function's `tracePayloads` option; `undefined`: every call.
 * A value that is neither a boolean nor a function is a `TypeError`: read as
 * `true`, it would record what its author wants to keep out.
 */
export function tracePayloadsRule(option: RegisterFunctionOptions['tracePayloads']): TracePayloadsRule | undefined {
  if (option === undefined || option === true) return undefined
  if (option === false) return never
  if (typeof option === 'function') return option
  throw new TypeError(`tracePayloads must be a boolean or a function, got ${option === null ? 'null' : typeof option}`)
}

/** Whether the process records payloads at all: `III_DISABLE_TRACE_PAYLOADS` is not `1` or `true`. */
export function tracePayloadsEnabled(): boolean {
  const disabled = process.env.III_DISABLE_TRACE_PAYLOADS
  return !(disabled === '1' || disabled?.toLowerCase() === 'true')
}

/**
 * Whether a call's payloads are recorded: only on a recording span, only while
 * the process records payloads at all, and then as the function's `rule` says
 * for its input (`true` without one). The rule runs only when the first two
 * hold; a rule that throws, or returns anything but `true` (such as the
 * promise of an async predicate), counts as `false`.
 */
export function recordsPayloads(
  spanRecording: boolean,
  processEnabled: boolean,
  rule: TracePayloadsRule | undefined,
  input: unknown,
): boolean {
  if (!spanRecording || !processEnabled) return false
  if (rule === undefined) return true
  try {
    const admitted: unknown = rule(input)
    // An async predicate's promise is not `true`: nothing is recorded, and its
    // rejection is not left unhandled. A native promise of any realm is
    // handled with this realm's Promise.prototype.then, never a then of its
    // own; any other thenable is just not `true`.
    if (types.isPromise(admitted)) Promise.prototype.then.call(admitted, undefined, ignoreRejection)
    return admitted === true
  } catch {
    return false
  }
}
