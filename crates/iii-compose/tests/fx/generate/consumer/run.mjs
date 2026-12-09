// The library finds the client of the SDK through globalThis, as iii-sdk puts it there.
const seen = { sdk: [], given: [] }
const client = (name, log) => ({
  async call(request) {
    log.push([name, request])
    return { new_value: 1 }
  },
})
const lib = await import('worker-clients')

// No SDK in the process yet.
let before
try {
  await lib.state.get({ scope: 'orders', key: 'o-1' })
} catch (error) {
  before = error.message
}

// What iii-sdk does: globalThis[Symbol.for('iii-sdk.current-client')] ??= currentClient
globalThis[Symbol.for('iii-sdk.current-client')] ??= () => client('sdk', seen.sdk)
const result = await lib.state.set({ scope: 'orders', key: 'o-1', value: 1 })
await lib.http.webhookListener.status({})
await lib.state.listKeys({ scope: 'orders' })
await lib.withClient(client('other', seen.given)).notes.get({ id: 'n-1', tenant: 't' })
console.log(JSON.stringify({ before, sdk: seen.sdk, given: seen.given, result }))
