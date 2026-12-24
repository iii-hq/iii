// What only the store does: none of it is in the result of the check.
import type { IIIClient } from 'iii-sdk'

const ids = (...parts: string[]) => parts.join('::')

export async function serve(iii: IIIClient) {
  const add = (id: string, handler: (input: any) => Promise<unknown>) => iii.registerFunction(id, handler)
  const get = () => iii.call({ function_id: ids('mirror', 'get'), payload: {} })
  add(ids('store', 'hello'), async () => ({}))
  add(ids('store', 'get'), async () => {
    const config: any = await iii.call({
      function_id: ids('configuration', 'get'),
      payload: { id: 'mirror' },
    })
    return { ...config.value, ...await get() }
  })
  add(ids('store', 'later'), async (input) => {
    setTimeout(() => iii.call({ function_id: ids('front', 'event'), payload: input }).catch(() => {}), 200)
    return { ok: true }
  })
  await get()
  // The engine refuses the first one, and nobody has the second one.
  await iii.call({ function_id: ids('engine', 'calls', 'set'), payload: { mocks: [] } }).catch(() => {})
  await iii.call({ function_id: ids('nobody', 'here'), payload: {} }).catch(() => {})
}
