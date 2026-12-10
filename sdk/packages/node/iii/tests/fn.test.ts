import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Observer } from '../src/observe-types'
import type { IIIClient } from '../src/types'
import { bridgeIII } from './bridge-utils'
import type { FakeSocket, Frame } from './observe-fake-engine'
import { iii as setupWorker } from './utils'

/** `fn`: a definition at module level, registered by every client of the process. */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())

// `tests/setup.ts` makes two clients in each test file: a definition would
// register on them too. Take them out first.
await setupWorker.shutdown()
await bridgeIII.shutdown()

vi.resetModules()
const fake = await import('./observe-fake-engine')
const sdk = await import('../src/index')
const { fn, registerWorker } = sdk

const DEFINITIONS = Symbol.for('iii-sdk.fn-definitions')
const definitions = () => (globalThis as Record<symbol, Map<string, unknown>>)[DEFINITIONS]
const options = { otel: { enabled: false }, enableMetricsReporting: false }

const root = realpathSync(mkdtempSync(join(tmpdir(), 'iii-fn-')))
const argv1 = process.argv[1]
const interfaceEnv = process.env.III_INTERFACE

let clients: IIIClient[] = []

// Handlers: each takes its name from its declaration.
async function create() {
  return null
}
async function other() {
  return null
}
async function tick() {
  return null
}
async function partial() {
  return null
}
const $create = async () => null

/** A client on a fake engine of its own, open unless told not to be. */
function client(name: string, open = true): { client: IIIClient; socket: FakeSocket } {
  const made = registerWorker(`ws://${name}.test`, options)
  clients.push(made)
  const socket = fake.lastSocket()
  if (open) socket.open()
  return { client: made, socket }
}

const registrations = (socket: FakeSocket): Frame[] => socket.framesOf('registerfunction')
const registered = (socket: FakeSocket): string[] => registrations(socket).map((f) => f.id as string)

/** A worker folder with `manifest` as its iii.worker.yaml (none when `undefined`); the program runs in it. */
function program(folder: string, manifest: string | undefined): void {
  const dir = join(root, folder)
  mkdirSync(join(dir, 'src'), { recursive: true })
  if (manifest !== undefined) writeFileSync(join(dir, 'iii.worker.yaml'), manifest)
  process.argv[1] = join(dir, 'src', 'main.js')
}

beforeEach(() => {
  // No interface.json above the program folders: each test names its own.
  process.env.III_INTERFACE = ''
  program('orders', 'iii: v1\nname: orders\n')
})

afterEach(async () => {
  for (const made of clients) await made.shutdown()
  clients = []
  definitions().clear()
  vi.restoreAllMocks()
})

afterAll(() => {
  process.argv[1] = argv1
  if (interfaceEnv === undefined) delete process.env.III_INTERFACE
  else process.env.III_INTERFACE = interfaceEnv
  rmSync(root, { recursive: true, force: true })
})

describe('the inferred id', () => {
  it('is <worker name>::<handler name>', () => {
    // Not `const price = fn(async function price …)`: esbuild (vitest) renames
    // the function to `price2` beside a binding of the same name.
    const ref = fn(async function price(order: { sku: string }) {
      return order
    })
    expect(ref.id).toBe('orders::price')
  })

  it('takes the name of a named arrow, and of a function declared before', () => {
    const list = async () => []
    async function get() {
      return null
    }
    expect(fn(list).id).toBe('orders::list')
    expect(fn(get).id).toBe('orders::get')
  })

  it('takes the manifest of a folder above the program', () => {
    program('nested', 'name: nested\n')
    process.argv[1] = join(root, 'nested', 'src', 'deep', 'main.js')
    expect(fn(create).id).toBe('nested::create')
  })

  it('does not change with III_WORKER_NAME', () => {
    vi.stubEnv('III_WORKER_NAME', 'other')
    try {
      expect(fn(create).id).toBe('orders::create')
    } finally {
      vi.unstubAllEnvs()
    }
  })

  it('is replaced by function_id', () => {
    expect(fn(create, { function_id: 'billing::charge' }).id).toBe('billing::charge')
  })
})

describe('function_id is required', () => {
  const needsId = /^fn: .*; pass the id: fn\(handler, \{ function_id: '<worker>::/

  it('for an anonymous handler', () => {
    expect(() => fn(async () => null)).toThrow(/the handler has no name/)
    expect(() => fn(async () => null)).toThrow(needsId)
  })

  it('for a handler name that is not a part of an id', () => {
    expect(() => fn(create.bind(null))).toThrow(/the handler name `bound create` is not a part of a function id/)
    expect(() => fn($create)).toThrow(/the handler name `\$create`/)
  })

  it('with no manifest', () => {
    program('bare', undefined)
    expect(() => fn(create)).toThrow(/no iii\.worker\.yaml at or above .*bare/)
    expect(() => fn(create)).toThrow("function_id: '<worker>::create'")
  })

  it('with no program file', () => {
    process.argv[1] = ''
    expect(() => fn(create)).toThrow(/no iii\.worker\.yaml at or above the program/)
  })

  it('with a manifest that has no top-level name', () => {
    program('nameless', 'iii: v1\nruntime:\n  name: node\n')
    expect(() => fn(create)).toThrow(/iii\.worker\.yaml has no top-level `name`/)
  })

  it('with a worker name that has a `.`', () => {
    program('dotted', 'name: acme.orders # a dot\n')
    expect(() => fn(create)).toThrow(/the worker name `acme\.orders` of .* has a `\.`/)
  })

  it('with a worker name that is not a part of an id', () => {
    program('spaced', 'name: "my orders"\n')
    expect(() => fn(create)).toThrow(/the worker name `my orders` .* is not a part of a function id/)
  })

  it('and needs none of these when given', () => {
    program('bare-given', undefined)
    expect(fn(async () => null, { function_id: 'orders::anonymous' }).id).toBe('orders::anonymous')
  })

  it('is refused when empty', () => {
    expect(() => fn(create, { function_id: ' ' })).toThrow('fn: function_id must be a non-empty string')
  })

  it('and the handler must be a function', () => {
    expect(() => fn(undefined as never)).toThrow('fn: the handler must be a function')
  })
})

describe('when a definition registers', () => {
  it('registers on a client made after it, when the client connects', () => {
    fn(create, { description: 'Price an order', metadata: { tier: 1 } })
    const { socket } = client('after', false)
    expect(registrations(socket)).toEqual([])
    socket.open()
    expect(registrations(socket)).toEqual([
      expect.objectContaining({ id: 'orders::create', description: 'Price an order', metadata: { tier: 1 } }),
    ])
  })

  it('registers on the clients that exist when it is made', () => {
    const first = client('first')
    const second = client('second')
    fn(create)
    expect(registered(first.socket)).toEqual(['orders::create'])
    expect(registered(second.socket)).toEqual(['orders::create'])
  })

  it('sends the same message as the registration call', () => {
    const registration = {
      description: 'd',
      request_format: { type: 'object' as const },
      response_format: { type: 'string' as const },
      args_format: { type: 'object' as const },
      private: true,
      observable: false,
    }
    fn(create, registration)
    const { client: made, socket } = client('same')
    made.registerFunction('orders::by-call', async () => null, registration)
    const [byFn, byCall] = registrations(socket)
    expect({ ...byFn, id: 'x' }).toEqual({ ...byCall, id: 'x' })
    expect(byFn).not.toHaveProperty('function_id')
  })

  it('runs its handler on a call', async () => {
    fn(async function double(n: number) {
      return n * 2
    })
    const { socket } = client('call')
    socket.deliver(fake.invokeFunction('orders::double', 21, { invocation_id: 'i-1' }))
    await fake.settle()
    expect(fake.resultOf(socket, 'i-1')).toMatchObject({ result: 42 })
  })

  it('is shared by every copy of the SDK in the process', async () => {
    vi.resetModules()
    const other = await import('../src/index')
    expect(other.fn).not.toBe(fn)
    fn(create)
    const made = other.registerWorker('ws://copy.test', options)
    clients.push(made)
    const socket = fake.lastSocket()
    socket.open()
    expect(registered(socket)).toEqual(['orders::create'])
    expect(() => other.fn(create)).toThrow('function id already registered: orders::create')
  })

  it('leaves a client that shut down', async () => {
    const { client: gone } = client('gone')
    await gone.shutdown()
    const { socket } = client('live')
    fn(create)
    expect(registered(socket)).toEqual(['orders::create'])
  })
})

describe('a duplicate id', () => {
  it('of two definitions throws as the registration call does', () => {
    fn(create)
    expect(() => fn(other, { function_id: 'orders::create' })).toThrow('function id already registered: orders::create')
  })

  it('of a definition and a later registration call throws', () => {
    fn(create)
    const { client: made } = client('later')
    expect(() => made.registerFunction('orders::create', async () => null)).toThrow(
      'function id already registered: orders::create',
    )
  })

  it('of a registration call and a later definition throws, and the definition is not made', () => {
    const first = client('first')
    const second = client('second')
    second.client.registerFunction('orders::create', async () => null)
    expect(() => fn(create)).toThrow('function id already registered: orders::create')
    // The client that took it gives it back; a client made later does not get it.
    expect(first.socket.framesOf('unregisterfunction')).toEqual([expect.objectContaining({ id: 'orders::create' })])
    expect(definitions().has('orders::create')).toBe(false)
    const third = client('third')
    expect(registered(third.socket)).toEqual([])
  })
})

describe('a definition that fails', () => {
  it('with options that are not JSON throws when it is defined, and is not made', () => {
    const metadata: Record<string, unknown> = {}
    metadata.self = metadata
    expect(() => fn(create, { metadata })).toThrow(/^fn: the options of orders::create are not JSON: /)
    expect(definitions().has('orders::create')).toBe(false)
    const { socket } = client('after')
    expect(registered(socket)).toEqual([])
  })

  it('takes a copy of the options when it is defined', () => {
    const metadata = { tier: 1 }
    fn(create, { metadata })
    metadata.tier = 2
    const { socket } = client('copy')
    expect(registrations(socket)[0]).toMatchObject({ metadata: { tier: 1 } })
  })

  it('that a client being made refuses is logged, and the client is made with the others', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const refused = new Error('refused')
    // A definition of another copy of the SDK that a client refuses.
    definitions().set('other::broken', {
      id: 'other::broken',
      register: () => {
        throw refused
      },
      forget: () => undefined,
    })
    fn(create)
    const { client: made, socket } = client('made')
    expect(registered(socket)).toEqual(['orders::create'])
    expect(error).toHaveBeenCalledWith('[iii] fn: other::broken did not register on this client', refused)
    expect(sdk.currentClient()).toBe(made)
  })
})

describe('a client that shuts down', () => {
  it('leaves every definition of the process', async () => {
    const forgot: IIIClient[] = []
    // A definition of another copy of the SDK: the contract of the shared list.
    definitions().set('other::kept', {
      id: 'other::kept',
      register: () => undefined,
      forget: (c: IIIClient) => forgot.push(c),
    })
    fn(create)
    const own = definitions().get('orders::create') as { forget: (client: IIIClient) => void }
    const forget = vi.spyOn(own, 'forget')
    const { client: made } = client('stops')
    await made.shutdown()
    expect(forget).toHaveBeenCalledWith(made)
    expect(forgot).toEqual([made])
  })
})

describe('the returned ref', () => {
  it('applies its hooks to the clients made later', async () => {
    const added: Observer[] = []
    const ref = fn(tick).onObserverAdded((obs) => {
      added.push(obs)
    })
    const { socket } = client('hooks')
    socket.deliver(fake.functionRegistered('orders::tick', [], { revision: 1 }))
    socket.deliver(fake.observerAdded('orders::tick', 2, fake.observerInfo('o-1', 'audit::log')))
    await fake.settle()
    expect(added.map((obs) => obs.id)).toEqual(['o-1'])
    expect(ref.isObserved()).toBe(true)
    expect(ref.observers().map((obs) => obs.id)).toEqual(['o-1'])
  })

  it('unregisters on every client, and a client made later does not register it', () => {
    const first = client('first')
    const ref = fn(create)
    ref.unregister()
    expect(first.socket.framesOf('unregisterfunction')).toEqual([expect.objectContaining({ id: 'orders::create' })])
    const second = client('second')
    expect(registered(second.socket)).toEqual([])
    // The id is free again.
    expect(fn(create).id).toBe('orders::create')
  })
})

describe('schemas, in order', () => {
  function interfaceFile(functions: Record<string, unknown>[]): void {
    const file = join(root, `interface-${Math.random().toString(36).slice(2)}.json`)
    writeFileSync(file, JSON.stringify({ functions }))
    process.env.III_INTERFACE = file
  }

  const request = { type: 'object', properties: { sku: { type: 'string' } } }
  const response = { type: 'object', properties: { total: { type: 'number' } } }

  beforeEach(() => {
    interfaceFile([
      { id: 'orders::create', request, response, effects: [], grade: 'confirmed', laws: [] },
      { id: 'orders::partial', request: null, response, effects: [], grade: 'confirmed', laws: [] },
    ])
  })

  it('takes request and response of interface.json when the options give none', () => {
    fn(create)
    const { socket } = client('file')
    expect(registrations(socket)[0]).toMatchObject({ request_format: request, response_format: response })
  })

  it('takes a schema of the options first, each one on its own', () => {
    const own = { type: 'string' as const }
    fn(create, { request_format: own })
    const { socket } = client('own')
    expect(registrations(socket)[0]).toMatchObject({ request_format: own, response_format: response })
  })

  it('takes nothing from a null', () => {
    fn(partial)
    const { socket } = client('null')
    expect(registrations(socket)[0]).not.toHaveProperty('request_format')
    expect(registrations(socket)[0]).toMatchObject({ response_format: response })
  })

  it('applies to the registration call too', () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { client: made, socket } = client('call')
    made.registerFunction('orders::create', async () => null)
    made.registerFunction('orders::other', async () => null, { response_format: { type: 'null' } })
    expect(registrations(socket)[0]).toMatchObject({ request_format: request, response_format: response })
    expect(registrations(socket)[1]).not.toHaveProperty('request_format')
    expect(registrations(socket)[1]).toMatchObject({ response_format: { type: 'null' } })
  })
})
