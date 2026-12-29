// orders-b: reads the total of an order with the typed call `state.get`, with
// the explicit-client form of the library.
import { registerWorker } from 'iii-sdk'
import { withClient } from 'worker-clients'

const iii = registerWorker()

iii.registerFunction('orders-b::run', async (input) =>
  withClient(iii).state.get({ scope: 'orders', key: input.order }),
)
