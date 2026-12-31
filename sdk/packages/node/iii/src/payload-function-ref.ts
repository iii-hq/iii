import type { CallRequest } from './iii-types'
import { currentClient } from './invocation-context'

const MARKER = 'x-iii-function-ref'
declare const signature: unique symbol

/** A function ID carried in a payload as a plain JSON string, not a registration handle. */
export type PayloadFunctionRef<I = unknown, O = unknown> = string & {
  readonly [signature]: { input: (payload: I) => void; output: O }
}

/** Type a known ID without adding any wire metadata or granting permission to call it. */
export function payloadFunctionRef<I = unknown, O = unknown>(id: string): PayloadFunctionRef<I, O> {
  return id as PayloadFunctionRef<I, O>
}

/** Explicit JSON Schema for a payload function ID, at the root or in a request property. */
export function functionRefSchema(): { type: 'string'; 'x-iii-function-ref': true } {
  return { type: 'string', [MARKER]: true }
}

export type FunctionRefCallOptions = Omit<
  Extract<CallRequest, { function_id: string }>,
  'function_id' | 'observer' | 'payload' | 'dispatch'
>

/** Route a reference through the current client, with the current invocation's context. */
export function callFunctionRef<I, O>(
  ref: PayloadFunctionRef<I, O>,
  payload: NoInfer<I>,
  options?: FunctionRefCallOptions,
): Promise<O> {
  let client: ReturnType<typeof currentClient>
  try {
    client = currentClient()
  } catch (error) {
    return Promise.reject(error)
  }
  // Resolve in this worker's namespace, even for an id (`engine::`,
  // `configuration::`) that ordinary implicit calls route to `default`.
  const namespace =
    options?.namespace ?? (client as { workerNamespace?: () => string }).workerNamespace?.() ?? 'default'
  // The client's own promise: it answers for a void call that nobody awaits.
  return client.call<I, O>({
    ...options,
    observer: undefined,
    function_id: ref,
    payload,
    dispatch: 'remote',
    namespace,
  })
}

// This is capability detection on the serialized request, not validation.
// Also look in schema positions the engine may reject, so an older engine
// never silently accepts an unsupported marked declaration. Instance literals
// (e.g. default, const, enum and examples) and property names are not schemas.
const schemaMaps = ['$defs', 'definitions', 'properties', 'patternProperties', 'dependentSchemas', 'dependencies']
const schemaLists = ['allOf', 'anyOf', 'oneOf', 'prefixItems']
const subschemas = [
  'additionalItems',
  'additionalProperties',
  'contains',
  'contentSchema',
  'else',
  'if',
  'not',
  'propertyNames',
  'then',
  'unevaluatedItems',
  'unevaluatedProperties',
]

export function hasPayloadFunctionRef(schema: unknown): boolean {
  const pending = [schema]
  while (pending.length > 0) {
    const node = pending.pop()
    if (node === null || typeof node !== 'object' || Array.isArray(node)) continue
    if (Object.prototype.hasOwnProperty.call(node, MARKER)) return true
    const fields = node as Record<string, unknown>
    for (const key of schemaMaps) {
      const map = fields[key]
      if (map !== null && typeof map === 'object' && !Array.isArray(map)) {
        for (const child of Object.values(map)) pending.push(child)
      }
    }
    for (const key of schemaLists) {
      const list = fields[key]
      if (Array.isArray(list)) for (const child of list) pending.push(child)
    }
    const { items } = fields
    if (Array.isArray(items)) {
      for (const child of items) pending.push(child)
    } else if (items !== undefined) {
      pending.push(items)
    }
    for (const key of subschemas) {
      if (fields[key] !== undefined) pending.push(fields[key])
    }
  }
  return false
}
