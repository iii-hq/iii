// orders: three functions whose effects are in interface.json. The SDK sends
// them, and the ceiling of III_FX, when it registers.
import { registerWorker } from 'iii-sdk'

const iii = registerWorker()

iii.registerFunction('orders::create', async (input) => ({ id: `${input?.sku}` }))
iii.registerFunction('orders::status', async (input) => ({ id: input?.id, open: true }))
// What compose gave the worker.
iii.registerFunction('orders::env', async () => ({
  fx: process.env.III_FX ?? null,
  interface: process.env.III_INTERFACE ?? null,
}))
