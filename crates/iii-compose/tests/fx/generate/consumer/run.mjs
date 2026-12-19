// The library finds the client that iii-sdk keeps at
// globalThis[Symbol.for('iii-sdk.current-client')]: a real SDK client on a
// fake engine, and no resolver of the test.
import { createRequire } from 'node:module'

const lib = await import('worker-clients')
const error = async (call) => {
  try {
    await call()
  } catch (error) {
    return error.message
  }
  return 'no error'
}

// No SDK in the process yet.
const before = await error(() => lib.state.get({ scope: 'orders', key: 'o-1' }))

// A fake engine: it answers each call of a function that is not of the engine
// with the function id, and can invoke a function of its worker.
const { WebSocketServer } = createRequire(import.meta.resolve('iii-sdk'))('ws')
const engine = async (name) => {
  const server = new WebSocketServer({ port: 0, host: '127.0.0.1' })
  await new Promise((resolve) => server.once('listening', resolve))
  const fake = { name, seen: [], results: new Map() }
  fake.url = `ws://127.0.0.1:${server.address().port}`
  fake.connected = new Promise((resolve) => {
    server.on('connection', (socket) => {
      fake.socket = socket
      socket.on('message', (data) => {
        const message = JSON.parse(String(data))
        if (message.type === 'invocationresult') {
          fake.results.get(message.invocation_id)?.(message.result)
          return
        }
        if (message.type !== 'invokefunction' || message.function_id.startsWith('engine::')) return
        fake.seen.push([message.function_id, message.data])
        const result = { engine: name, function_id: message.function_id }
        socket.send(JSON.stringify({ type: 'invocationresult', invocation_id: message.invocation_id, function_id: message.function_id, result }))
      })
      resolve()
    })
  })
  fake.invoke = (function_id, data) =>
    new Promise((resolve) => {
      const invocation_id = `i-${function_id}`
      fake.results.set(invocation_id, resolve)
      fake.socket.send(JSON.stringify({ type: 'invokefunction', invocation_id, function_id, data }))
    })
  fake.close = () => new Promise((resolve) => server.close(resolve))
  return fake
}

const sdk = await import('iii-sdk')
const options = { otel: { enabled: false }, enableMetricsReporting: false }
// The SDK is loaded, with no client.
const noClient = await error(() => lib.state.get({ scope: 'orders', key: 'o-1' }))

const one = await engine('one')
const worker = sdk.registerWorker(one.url, options)
await one.connected
const result = await lib.state.set({ scope: 'orders', key: 'o-1', value: 1 })
await lib.http.webhookListener.status({})
await lib.state.listKeys({ scope: 'orders' })

// The client of withClient, and no other.
const given = []
const other = { call: async (request) => given.push(request) }
await lib.withClient(other).notes.get({ id: 'n-1', tenant: 't' })

// Two clients: out of a handler, no client; in a handler, the client of the handler.
const two = await engine('two')
const second = sdk.registerWorker(two.url, options)
await two.connected
const twoClients = await error(() => lib.state.get({ scope: 'orders', key: 'o-1' }))
second.registerFunction('orders::run', async () => lib.state.get({ scope: 'orders', key: 'o-2' }))
const inHandler = await two.invoke('orders::run', {})

await worker.shutdown()
await second.shutdown()
await Promise.all([one.close(), two.close()])
console.log(JSON.stringify({ before, noClient, one: one.seen, result, given, twoClients, two: two.seen, inHandler }))
process.exit(0)
