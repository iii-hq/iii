import { state } from 'worker-clients'

// `valeu` is not a field of the payload of state::set.
await state.set({ scope: 'orders', key: 'o-1', valeu: { total: 3 } })
