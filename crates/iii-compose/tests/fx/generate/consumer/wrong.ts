import { state } from 'worker-clients'

// A field that state::set does not have.
await state.set({ scope: 'orders', key: 'o-1', valeu: 1 })
// A field of the wrong type.
await state.get({ scope: 'orders', key: 1 })
// A function that state does not have.
await state.sett({ scope: 'orders', key: 'o-1', value: 1 })
