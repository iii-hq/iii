// lister: who observes a function. The mock of each case answers only the call that the engine lets in.
import { CallAction, registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL!)

const nobody = () => ({ observers: [] })
const list = (payload: object, more: object = {}): Promise<any> =>
  iii.call({ function_id: 'engine::observers::list', payload, timeoutMs: 3000, ...more }).catch(nobody)

iii.registerFunction('lister::own', async () => {
  const { observers } = await list({ function_id: 'lister::own' })
  if (!observers.length) {
    return { alone: true }
  }
  return { observers: observers.length }
})

iii.registerFunction('lister::other', async () => {
  const { observers } = await list({ function_id: 'stock::take' })
  return { observers: observers.length }
})

iii.registerFunction('lister::none', async () => {
  const { observers } = await list({})
  return { observers: observers.length }
})

iii.registerFunction('lister::tenant', async () => {
  const { observers } = await list({ function_id: 'lister::own', namespace: 'tenant' })
  return { observers: observers.length }
})

iii.registerFunction('lister::queued', async () => {
  const later = { action: CallAction.Enqueue({ queue: 'later' }) }
  const { observers } = await list({ function_id: 'lister::own' }, later)
  return { observers: observers?.length }
})
