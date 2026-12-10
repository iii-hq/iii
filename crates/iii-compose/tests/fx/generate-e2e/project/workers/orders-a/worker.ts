// orders-a: writes the total of an order with the typed call `state.set`. The
// library takes no client: it uses the client of this handler from iii-sdk.
import { registerWorker } from 'iii-sdk'
import { state } from 'worker-clients'

type Order = { order: string; total: number }

const iii = registerWorker()

iii.registerFunction('orders-a::run', async (input: Order) => {
  const written = await state.set({ scope: 'orders', key: input.order, value: { total: input.total } })
  return written.new_value
})
