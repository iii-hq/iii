/**
 * What the traces and the SDK's log keep of a failed call of a function with
 * `traceErrorDetails: false` ({@link RegisterFunctionOptions}): that it
 * failed, and the type of its error.
 */
import { types } from 'node:util'
import { withSpan } from '@iii-dev/helpers/observability'
import { InvocationError, ObserveRejection, RegistrationRejectedError } from './errors'

/**
 * A function's `traceErrorDetails` option; `undefined`: `true`. Any other
 * value is a `TypeError`: read as `true`, it would record what its author
 * wants to keep out.
 */
export function traceErrorDetailsOption(option: unknown): boolean {
  if (option === undefined) return true
  if (typeof option === 'boolean') return option
  throw new TypeError(`traceErrorDetails must be a boolean, got ${option === null ? 'null' : typeof option}`)
}

/**
 * The `exception.type` a span records for `error`: its code when it is an
 * SDK error that carries one, else its name. Only the SDK's own errors have a
 * code here, as in the other SDKs: the `code` of another can hold any text.
 */
export function errorType(error: unknown): string {
  try {
    // Anything else thrown is a value of the handler's, whose fields can say anything.
    // An error of another realm (`node:vm`) is no instance of this realm's `Error`.
    if (!(error instanceof Error || types.isNativeError(error))) return 'Error'
    const { code, name } = error as { code?: unknown; name?: unknown }
    const own =
      error instanceof InvocationError ||
      error instanceof ObserveRejection ||
      error instanceof RegistrationRejectedError
    if (own && typeof code === 'string' && code) return code
    return typeof name === 'string' && name ? name : 'Error'
  } catch {
    // A field of it throws when read: the caller still gets the error the handler threw.
    return 'Error'
  }
}

/**
 * {@link withSpan}, whose span records only the type of what `fn` throws: an
 * error status without a message, and an `exception` event without message
 * and stack. The error itself is thrown on.
 */
export async function withSpanOfErrorTypes<T>(
  name: string,
  options: Parameters<typeof withSpan>[1],
  fn: () => Promise<T>,
): Promise<T> {
  const thrown: unknown[] = []
  try {
    return await withSpan(name, options, async () => {
      try {
        return await fn()
      } catch (error) {
        thrown.push(error)
        const recorded = new Error('')
        recorded.name = errorType(error)
        recorded.stack = undefined
        throw recorded
      }
    })
  } catch (error) {
    throw thrown.length > 0 ? thrown[0] : error
  }
}
