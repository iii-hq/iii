import {
  callFunctionRef,
  fn,
  type FunctionRef,
  functionRefSchema,
  type PayloadFunctionRef,
  payloadFunctionRef,
} from '../src/index'

type Input = { sku: string }
type Output = { price: number }

export function assertPolicyTypes(ref: PayloadFunctionRef<Input, Output>): void {
  const typed = payloadFunctionRef<Input, Output>('prices::get')
  const _id: string = typed
  const _reply: Promise<Output> = callFunctionRef(ref, { sku: 'abc' }, { timeoutMs: 5000 })
  const handle: FunctionRef<PayloadFunctionRef<Input, Output>, boolean> = fn((_input) => true, {
    function_id: 'prices::wrapper',
    request_format: functionRefSchema(),
    bound: { grade: 'enforced', effects: {}, unknown: 'all' },
  })
  handle.unregister()
  // @ts-expect-error The reference fixes the input type.
  void callFunctionRef(typed, { sku: 123 })
  // @ts-expect-error A bare string is not a typed reference.
  void callFunctionRef('prices::get', { sku: 'abc' })
  // @ts-expect-error Registration handles are not payload references.
  void callFunctionRef(handle, { sku: 'abc' })
  // @ts-expect-error The helper never opts into local dispatch.
  void callFunctionRef(ref, { sku: 'abc' }, { dispatch: 'auto' })
  // @ts-expect-error Inline bounds require the grade and the effects block.
  fn(() => true, { function_id: 'prices::invalid', bound: { effects: {} } })
}
