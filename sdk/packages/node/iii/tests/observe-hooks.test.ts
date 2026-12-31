import { afterEach, describe, expect, it, vi } from 'vitest'
import type { Observer } from '../src/observe-types'
import type { FunctionRef, IIIClient } from '../src/types'

/** Observer hooks against a fake engine (v2 §4.2, §4.3, §7, §11; decisions 18, 21, 41, 44). */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker } = await import('../src/index')
const { ObserveRejection } = await import('../src/errors')
const { functionRegistered, observerInfo, observerAdded, observerRemoved, settle } = fake

let sdk: IIIClient | undefined
afterEach(async () => {
  vi.restoreAllMocks()
  vi.useRealTimers()
  await sdk?.shutdown()
  sdk = undefined
})

function worker(hookTimeoutMs?: number) {
  sdk = registerWorker('ws://hooks.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
    observe: { hookTimeoutMs },
  } as never)
  const socket = fake.lastSocket()
  return { sdk, socket }
}

function deferred<T = void>() {
  let resolve!: (v: T) => void
  let reject!: (e: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

const acks = (socket: ReturnType<typeof fake.lastSocket>) => socket.framesOf('observerack')

const warnings = () => vi.spyOn(console, 'warn').mockImplementation(() => undefined)

describe('onObserverAdded / onObserverRemoved', () => {
  it('runs onObserverAdded once per add, and the observer is in the compiled set before the ack', async () => {
    const { sdk, socket } = worker()
    let observedAtAck: boolean | undefined
    const added: Observer[] = []
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded((obs) => {
        added.push(obs)
        expect(acks(socket)).toHaveLength(0) // before the ack
      })
    socket.open()
    const send = socket.send.bind(socket)
    vi.spyOn(socket, 'send').mockImplementation((data, cb) => {
      if (String(data).includes('"type":"observerack"')) observedAtAck = ref.isObserved()
      send(data, cb)
    })
    expect(ref.isObserved()).toBe(false)
    socket.deliver(functionRegistered('cron::on-tick', [], { revision: 1 }))
    socket.deliver(
      observerAdded(
        'cron::on-tick',
        2,
        observerInfo('o-1', 'local::cron-handler', {
          args: { expression: '* * * * * *' },
          filters: { $and: [{ 'input.n': { $gt: 1 } }] },
          capture: ['input'],
        }),
      ),
    )
    await settle()
    expect(added).toHaveLength(1)
    expect(added[0]).toMatchObject({
      id: 'o-1',
      function_id: 'cron::on-tick',
      args: { expression: '* * * * * *' },
      filters: { $and: [{ 'input.n': { $gt: 1 } }] },
      target: 'local::cron-handler',
      capture: ['input'],
    })
    expect(added[0]).not.toHaveProperty('on')
    expect(added[0]).not.toHaveProperty('deliver')
    expect(acks(socket)).toEqual([
      { type: 'observerack', function_id: 'cron::on-tick', namespace: 'default', id: 'o-1', revision: 2 },
    ])
    expect(observedAtAck).toBe(true)
    expect(ref.isObserved()).toBe(true)
    expect(ref.observers()).toEqual([added[0]])
    expect(added[0].matches({ input: { n: 2 } })).toBe(true)
    expect(added[0].matches({ input: { n: 1 } })).toBe(false)
    // `on` is matched against the call's status (an absent one reads as success)
    expect(added[0].matches({ status: 'error', input: { n: 2 } })).toBe(false)
    await expect(added[0].accepted()).resolves.toBeUndefined()
  })

  it('rejects with the ObserveRejection code, or OBSERVE_REJECTED for a plain error', async () => {
    const { sdk, socket } = worker()
    const seen: Observer[] = []
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded((obs) => {
        seen.push(obs)
        if (obs.id === 'bad-expr') throw new ObserveRejection('INVALID_CRON_EXPRESSION', 'bad field')
        throw new Error('nope')
      })
    socket.open()
    socket.deliver(
      functionRegistered('cron::on-tick', [observerInfo('bad-expr', 't::a'), observerInfo('plain', 't::b')], {
        revision: 3,
      }),
    )
    await settle()
    expect(acks(socket).map((a) => [a.id, a.error])).toEqual([
      ['bad-expr', { code: 'INVALID_CRON_EXPRESSION', message: 'bad field' }],
      ['plain', { code: 'OBSERVE_REJECTED', message: 'nope' }],
    ])
    expect(ref.isObserved()).toBe(false)
    await expect(seen[0].accepted()).rejects.toMatchObject({ code: 'INVALID_CRON_EXPRESSION' })
    await expect(seen[1].accepted()).rejects.toMatchObject({ code: 'OBSERVE_REJECTED' })
  })

  it('rejects with OWNER_TIMEOUT when onObserverAdded runs too long, and undoes a late success', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker(40)
    const slow = deferred()
    const removed = vi.fn()
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded(() => slow.promise)
      .onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('o-1', 't::a')], { revision: 1 }))
    await settle()
    expect(acks(socket)).toEqual([])
    await fake.elapse(40)
    expect(acks(socket)).toEqual([
      expect.objectContaining({ id: 'o-1', error: expect.objectContaining({ code: 'OWNER_TIMEOUT' }) }),
    ])
    expect(ref.isObserved()).toBe(false)
    slow.resolve()
    await settle()
    expect(removed).toHaveBeenCalledTimes(1)
  })

  it('rejects with OWNER_TIMEOUT at 30 s by default, and not before', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const slow = deferred()
    sdk.registerFunction('cron::on-tick', async () => null).onObserverAdded(() => slow.promise)
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('o-1', 't::a')], { revision: 1 }))
    await settle()
    await fake.elapse(29_999)
    expect(acks(socket)).toEqual([])
    await fake.elapse(1)
    expect(acks(socket)).toEqual([
      expect.objectContaining({
        id: 'o-1',
        error: { code: 'OWNER_TIMEOUT', message: 'observer hook of cron::on-tick still running after 30000ms' },
      }),
    ])
    slow.resolve()
  })

  it('runs the hooks of one function one at a time, in revision order', async () => {
    const { sdk, socket } = worker()
    const first = deferred()
    const order: string[] = []
    sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded(async (obs) => {
        order.push(`start ${obs.id}`)
        if (obs.id === 'o-1') await first.promise
        order.push(`end ${obs.id}`)
      })
      .onObserverRemoved((obs) => {
        order.push(`removed ${obs.id}`)
      })
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [], { revision: 0 }))
    socket.deliver(observerAdded('cron::on-tick', 1, observerInfo('o-1', 't::a')))
    socket.deliver(observerAdded('cron::on-tick', 2, observerInfo('o-2', 't::b')))
    socket.deliver(observerRemoved('cron::on-tick', 3, 'o-1'))
    await settle()
    expect(order).toEqual(['start o-1'])
    first.resolve()
    await settle()
    expect(order).toEqual(['start o-1', 'end o-1', 'start o-2', 'end o-2', 'removed o-1'])
    expect(acks(socket).map((a) => [a.id, a.revision])).toEqual([
      ['o-1', 1],
      ['o-2', 2],
    ])
  })

  it('runs the hooks of different functions concurrently', async () => {
    const { sdk, socket } = worker()
    const blocked = deferred()
    const started: string[] = []
    for (const id of ['a::on-x', 'b::on-y']) {
      sdk
        .registerFunction(id, async () => null)
        .onObserverAdded(async () => {
          started.push(id)
          await blocked.promise
        })
    }
    socket.open()
    socket.deliver(functionRegistered('a::on-x', [observerInfo('o-a', 't::a')]))
    socket.deliver(functionRegistered('b::on-y', [observerInfo('o-b', 't::b')]))
    await settle()
    expect(started.sort()).toEqual(['a::on-x', 'b::on-y'])
    blocked.resolve()
  })

  it('ignores added / removed messages whose revision is not greater than the one it holds', async () => {
    const { sdk, socket } = worker()
    const added = vi.fn()
    const removed = vi.fn()
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded(added)
      .onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('o-1', 't::a')], { revision: 5 }))
    socket.deliver(observerAdded('cron::on-tick', 5, observerInfo('o-2', 't::b')))
    socket.deliver(observerAdded('cron::on-tick', 4, observerInfo('o-3', 't::c')))
    socket.deliver(observerRemoved('cron::on-tick', 5, 'o-1'))
    await settle()
    expect(added).toHaveBeenCalledTimes(1)
    expect(removed).not.toHaveBeenCalled()
    expect(ref.observers().map((o) => o.id)).toEqual(['o-1'])

    socket.deliver(observerRemoved('cron::on-tick', 6, 'o-1'))
    await settle()
    expect(removed).toHaveBeenCalledTimes(1)
    expect(ref.isObserved()).toBe(false)
  })

  it('diffs a fresh functionregistered after a reconnect: removed, added, kept', async () => {
    vi.useFakeTimers()
    const { sdk, socket } = worker()
    const added: string[] = []
    const removed: string[] = []
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded((obs) => {
        added.push(obs.id)
      })
      .onObserverRemoved((obs) => {
        removed.push(obs.id)
      })
    socket.open()
    socket.deliver(
      functionRegistered('cron::on-tick', [observerInfo('a', 't::a'), observerInfo('b', 't::b')], { revision: 9 }),
    )
    await vi.advanceTimersByTimeAsync(1)
    const keptBefore = ref.observers().find((o) => o.id === 'b')

    socket.drop()
    await vi.advanceTimersByTimeAsync(50)
    const next = fake.lastSocket()
    next.open()
    // revisions restart after an engine restart: functionregistered is always accepted
    next.deliver(
      functionRegistered(
        'cron::on-tick',
        [observerInfo('b', 't::b', { filters: { $and: [{ 'input.x': { $eq: 1 } }] } }), observerInfo('c', 't::c')],
        { revision: 2 },
      ),
    )
    await vi.advanceTimersByTimeAsync(1)
    expect(added).toEqual(['a', 'b', 'c'])
    expect(removed).toEqual(['a'])
    expect(ref.observers().map((o) => o.id)).toEqual(['b', 'c'])
    const kept = ref.observers().find((o) => o.id === 'b')
    expect(kept).toBe(keptBefore) // the same object, updated in place
    expect(kept?.filters).toEqual({ $and: [{ 'input.x': { $eq: 1 } }] })
    expect(next.framesOf('observerack').map((a) => [a.id, a.revision, a.error])).toEqual([
      ['b', 2, undefined],
      ['c', 2, undefined],
    ])
  })

  it('treats changed args as a different observer (removed, then added)', async () => {
    const { sdk, socket } = worker()
    const calls: string[] = []
    sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded((obs) => {
        calls.push(`added ${JSON.stringify(obs.args)}`)
      })
      .onObserverRemoved((obs) => {
        calls.push(`removed ${JSON.stringify(obs.args)}`)
      })
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('a', 't::a', { args: { e: 1 } })]))
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('a', 't::a', { args: { e: 2 } })]))
    await settle()
    expect(calls).toEqual(['added {"e":1}', 'removed {"e":1}', 'added {"e":2}'])
  })

  it('FUNCTION_NAMESPACE_CONFLICT clears local dispatch and the observer set', async () => {
    const { sdk, socket } = worker()
    const removed = vi.fn()
    const handler = vi.fn(async () => 'ok')
    const ref = sdk.registerFunction('orders::archive', handler).onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('orders::archive', [observerInfo('a', 't::a')]))
    await settle()
    expect(ref.isObserved()).toBe(true)
    await sdk.call({ function_id: 'orders::archive', payload: {} })
    expect(handler).toHaveBeenCalledTimes(1) // local

    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'orders::archive',
      owner_worker_id: 'other',
    })
    await settle()
    expect(ref.isObserved()).toBe(false)
    expect(removed).toHaveBeenCalledTimes(1)
    socket.clear()
    void sdk.call({ function_id: 'orders::archive', payload: {}, timeoutMs: 50 }).catch(() => undefined)
    expect(socket.framesOf('invokefunction')).toHaveLength(1) // remote now
    expect(handler).toHaveBeenCalledTimes(1)
  })

  it('unregister removes the observers through onObserverRemoved', async () => {
    const { sdk, socket } = worker()
    const removed = vi.fn()
    const ref = sdk.registerFunction('orders::archive', async () => null).onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('orders::archive', [observerInfo('a', 't::a'), observerInfo('b', 't::b')]))
    await settle()
    ref.unregister()
    await settle()
    expect(removed).toHaveBeenCalledTimes(2)
    expect(ref.isObserved()).toBe(false)
  })

  it('logs an onObserverRemoved error and goes on', async () => {
    const { sdk, socket } = worker()
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const ref = sdk
      .registerFunction('orders::archive', async () => null)
      .onObserverRemoved(() => {
        throw new Error('cleanup failed')
      })
    socket.open()
    socket.deliver(functionRegistered('orders::archive', [observerInfo('a', 't::a')], { revision: 1 }))
    socket.deliver(observerRemoved('orders::archive', 2, 'a'))
    socket.deliver(observerAdded('orders::archive', 3, observerInfo('b', 't::b')))
    await settle()
    expect(errors.mock.calls.some((c) => String(c[0]).includes('onObserverRemoved failed'))).toBe(true)
    expect(ref.observers().map((o) => o.id)).toEqual(['b'])
  })

  it('acks INVALID_FILTER for filters that are not an object (never match-all)', async () => {
    const { sdk, socket } = worker()
    const added = vi.fn()
    const ref = sdk.registerFunction('orders::archive', async () => null).onObserverAdded(added)
    socket.open()
    socket.deliver(
      functionRegistered('orders::archive', [
        { ...observerInfo('null-filters', 't::a'), filters: null },
        { ...observerInfo('string-filters', 't::b'), filters: 'input.a' },
        { ...observerInfo('no-filters', 't::c'), filters: undefined },
      ]),
    )
    await settle()
    expect(acks(socket).map((a) => [a.id, (a.error as { code?: string } | undefined)?.code])).toEqual([
      ['null-filters', 'INVALID_FILTER'],
      ['string-filters', 'INVALID_FILTER'],
      ['no-filters', undefined],
    ])
    expect(added).toHaveBeenCalledTimes(1)
    expect(ref.observers().map((o) => o.id)).toEqual(['no-filters'])
  })

  it('a held observer announced again with filters that do not compile is removed, then refused INVALID_FILTER', async () => {
    const { sdk, socket } = worker()
    let obs: Observer | undefined
    const removed = vi.fn()
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded((o) => {
        obs = o
      })
      .onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('a', 't::a')], { revision: 3 }))
    socket.deliver(
      functionRegistered('cron::on-tick', [{ ...observerInfo('a', 't::a'), filters: { 'input.x': 1 } }], {
        revision: 5,
      }),
    )
    await settle()
    expect(removed).toHaveBeenCalledTimes(1)
    expect(ref.observers()).toEqual([])
    // the observer it held is gone: its late rejection sends nothing
    obs?.reject('GONE', 'no longer wanted')
    expect(acks(socket).map((a) => [a.revision, (a.error as { code?: string } | undefined)?.code])).toEqual([
      [3, undefined],
      [5, 'INVALID_FILTER'],
    ])
  })

  it('an observer announced again with the same args runs no hook and is served with the view announced (decision 44)', async () => {
    const { sdk, socket } = worker()
    const events: string[] = []
    const ref = sdk
      .registerFunction('ra::f', (input: unknown) => input)
      .onObserverAdded((obs) => {
        events.push(`add ${obs.id} ${JSON.stringify(obs.args)}`)
      })
      .onObserverRemoved((obs) => {
        events.push(`remove ${obs.id} ${JSON.stringify(obs.args)}`)
      })
    socket.open()
    socket.deliver(functionRegistered('ra::f', [observerInfo('a', 't::a', { args: { kind: 'a' } })], { revision: 1 }))
    await settle()
    const held = ref.observers()[0]
    const view = (tenant: string, n: number) =>
      observerInfo('a', 't::target', {
        args: { kind: 'a' },
        filters: { $and: [{ 'input.tenant': { $eq: tenant } }, { 'input.n': { $gt: n } }] },
        capture: ['input', 'caller'],
      })
    let reported = 0
    // a local call: the observers its delivery matched (with the filters' index), as reported
    const observed = async (tenant: string, n: number) => {
      await sdk.call({ function_id: 'ra::f', payload: { tenant, n } })
      await new Promise((resolve) => setTimeout(resolve, 20))
      const items = fake.reportedItems(socket).slice(reported)
      reported += items.length
      return items[0]?.matched
    }

    // listed by functionregistered
    socket.deliver(functionRegistered('ra::f', [view('one', 1)], { revision: 2 }))
    await settle()
    expect(await observed('one', 1)).toBeUndefined()
    expect(await observed('one', 2)).toEqual(['a'])
    // announced by observeradded
    socket.deliver(observerAdded('ra::f', 3, view('two', 5)))
    await settle()
    expect(await observed('two', 2)).toBeUndefined()
    expect(await observed('one', 6)).toBeUndefined()
    expect(await observed('two', 6)).toEqual(['a'])
    expect(held.matches({ input: { tenant: 'two', n: 6 } })).toBe(true)
    expect(events).toEqual(['add a {"kind":"a"}'])
    expect(acks(socket).map((a) => [a.id, a.revision, a.error])).toEqual([
      ['a', 1, undefined],
      ['a', 2, undefined],
      ['a', 3, undefined],
    ])
    expect(ref.observers()).toEqual([held])
    expect(held).toMatchObject({ target: 't::target', capture: ['input', 'caller'], filters: view('two', 5).filters })

    // its late rejection carries the revision announced last; listed again, it is re-acked with it
    held.reject('GONE', 'config reloaded')
    socket.deliver(
      functionRegistered('ra::f', [observerInfo('a', 't::a', { args: { kind: 'other' } })], { revision: 4 }),
    )
    await settle()
    expect(
      acks(socket)
        .slice(3)
        .map((a) => [a.revision, (a.error as { code?: string } | undefined)?.code]),
    ).toEqual([
      [3, 'GONE'],
      [4, 'GONE'],
    ])
    expect(ref.isObserved()).toBe(false)
    expect(events).toEqual(['add a {"kind":"a"}', 'remove a {"kind":"a"}'])

    // a fresh observeradded brings it back as a new observer; other args: removed, then added
    socket.deliver(observerAdded('ra::f', 5, observerInfo('a', 't::a', { args: { kind: 'a' } })))
    await settle()
    expect(ref.isObserved()).toBe(true)
    socket.deliver(observerAdded('ra::f', 6, observerInfo('a', 't::a', { args: { kind: 'b' } })))
    await settle()
    expect(events).toEqual([
      'add a {"kind":"a"}',
      'remove a {"kind":"a"}',
      'add a {"kind":"a"}',
      'remove a {"kind":"a"}',
      'add a {"kind":"b"}',
    ])
    expect(ref.observers().map((o) => o.args)).toEqual([{ kind: 'b' }])
    expect(
      acks(socket)
        .slice(5)
        .map((a) => [a.revision, a.error]),
    ).toEqual([
      [5, undefined],
      [6, undefined],
    ])
  })

  it('an observer says who observes and for which agent; an older engine says neither, and unknown fields are ignored', async () => {
    const { sdk, socket } = worker()
    const seen: Observer[] = []
    sdk
      .registerFunction('who::f', (input: unknown) => input)
      .onObserverAdded((obs) => {
        seen.push(obs)
      })
    socket.open()
    const who = { worker_id: 'w-1', worker_name: 'harness', namespace: 'batch' }
    socket.deliver(
      functionRegistered('who::f', [
        { ...observerInfo('new', 't::a'), worker: { ...who, later: 1 }, agent: { id: 's-1', later: 1 }, later: 1 },
        observerInfo('older', 't::a'),
      ]),
    )
    await settle()
    expect(seen.map((obs) => [obs.id, obs.worker, obs.agent])).toEqual([
      ['new', who, { id: 's-1' }],
      ['older', undefined, undefined],
    ])
    expect(JSON.parse(JSON.stringify(seen[0]))).toMatchObject({ worker: who, agent: { id: 's-1' } })
  })

  it('a held observer announced with another agent is removed, then added; with another worker_id alone, no hook runs (decision 64)', async () => {
    const { sdk, socket } = worker()
    const events: string[] = []
    const ref = sdk
      .registerFunction('ag::f', (input: unknown) => input)
      .onObserverAdded((obs) => {
        events.push(`add ${JSON.stringify(obs.agent)}`)
      })
      .onObserverRemoved((obs) => {
        events.push(`remove ${JSON.stringify(obs.agent)}`)
      })
    socket.open()
    const view = (worker_id: string, agent?: { id?: string }) => ({
      ...observerInfo('a', 't::a'),
      worker: { worker_id, worker_name: 'harness', namespace: 'default' },
      ...(agent ? { agent } : {}),
    })
    socket.deliver(functionRegistered('ag::f', [view('w-1', { id: 's-1' })], { revision: 1 }))
    await settle()
    expect(events.splice(0)).toEqual(['add {"id":"s-1"}'])

    for (const [revision, worker_id, agent, ran] of [
      [2, 'w-2', { id: 's-1' }, []],
      [3, 'w-2', { id: 's-2' }, ['remove {"id":"s-1"}', 'add {"id":"s-2"}']],
      [4, 'w-2', {}, ['remove {"id":"s-2"}', 'add {}']],
      [5, 'w-3', {}, []],
      [6, 'w-3', undefined, ['remove {}', 'add undefined']],
      [7, 'w-3', {}, ['remove undefined', 'add {}']],
    ] as const) {
      // `functionregistered` and `observeradded` alike.
      if (revision % 2 === 0) socket.deliver(functionRegistered('ag::f', [view(worker_id, agent)], { revision }))
      else socket.deliver(observerAdded('ag::f', revision, view(worker_id, agent)))
      await settle()
      expect(events.splice(0)).toEqual(ran)
      expect(ref.observers()).toMatchObject([{ worker: { worker_id } }])
      expect(ref.observers()[0].agent).toEqual(agent)
      expect(acks(socket)).toHaveLength(revision)
      expect(acks(socket)[revision - 1]).toMatchObject({ id: 'a', revision })
    }
  })

  it('a held observer announced from a worker of another name or namespace is removed, then added; with no worker on either side, no hook runs (decision 64)', async () => {
    const { sdk, socket } = worker()
    const events: string[] = []
    const nameOf = (obs: Observer) => `${obs.worker?.namespace}/${obs.worker?.worker_name}`
    const ref = sdk
      .registerFunction('wk::f', (input: unknown) => input)
      .onObserverAdded((obs) => {
        events.push(`add ${nameOf(obs)}`)
      })
      .onObserverRemoved((obs) => {
        events.push(`remove ${nameOf(obs)}`)
      })
    socket.open()
    const view = (who?: object) => ({ ...observerInfo('a', 't::a'), ...(who ? { worker: who } : {}) })
    const harness = { worker_id: 'w-1', worker_name: 'harness', namespace: 'default' }
    const other = { worker_id: 'w-2', worker_name: 'other', namespace: 'default' }
    socket.deliver(functionRegistered('wk::f', [view(harness)], { revision: 1 }))
    await settle()
    expect(events.splice(0)).toEqual(['add default/harness'])

    for (const [revision, who, ran] of [
      [2, other, ['remove default/harness', 'add default/other']],
      [3, { ...other, namespace: 'batch' }, ['remove default/other', 'add batch/other']],
      [4, { worker_id: 'w-2', namespace: 'batch' }, ['remove batch/other', 'add batch/undefined']],
      [5, undefined, []],
      [6, harness, []],
      [7, other, ['remove default/harness', 'add default/other']],
    ] as const) {
      // `functionregistered` and `observeradded` alike.
      if (revision % 2 === 0) socket.deliver(functionRegistered('wk::f', [view(who)], { revision }))
      else socket.deliver(observerAdded('wk::f', revision, view(who)))
      await settle()
      expect(events.splice(0)).toEqual(ran)
      expect(ref.observers()[0].worker).toEqual(who)
      expect(acks(socket)[revision - 1]).toMatchObject({ id: 'a', revision })
    }
  })

  it('on a function matched by keys, a held observer served a changed view is filed under its new keys', async () => {
    const { sdk, socket } = worker()
    const added = vi.fn()
    const ref = sdk
      .registerFunction('rk::f', (input: unknown) => input)
      .onObserverAdded(added)
      .onObservationMatch({ observer: (obs) => obs.target, call: (call) => (call.input as { to: string }).to })
    socket.open()
    socket.deliver(functionRegistered('rk::f', [observerInfo('a', 't::one')], { revision: 1 }))
    await settle()
    expect(ref.isObserved({ input: { to: 't::one' } })).toBe(true)
    socket.deliver(observerAdded('rk::f', 2, observerInfo('a', 't::two')))
    await settle()
    expect(added).toHaveBeenCalledTimes(1)
    expect(ref.isObserved({ input: { to: 't::one' } })).toBe(false)
    expect(ref.isObserved({ input: { to: 't::two' } })).toBe(true)
  })

  it('a rejection made while onObserverAdded is still running wins over the add', async () => {
    const { sdk, socket } = worker()
    const gate = deferred()
    const pending: Observer[] = []
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded(async (obs) => {
        if (obs.id === 'sync') obs.reject('BAD_CONFIG', 'rejected inside the hook')
        if (obs.id === 'async') {
          pending.push(obs)
          await gate.promise
        }
      })
    socket.open()
    socket.deliver(
      functionRegistered('cron::on-tick', [observerInfo('sync', 't::a'), observerInfo('async', 't::b')], {
        revision: 2,
      }),
    )
    await settle()
    pending[0].reject('RELOADED', 'rejected while the hook ran') // from elsewhere, before the hook returns
    gate.resolve()
    await settle()
    expect(acks(socket).map((a) => [a.id, a.revision, a.error])).toEqual([
      ['sync', 2, { code: 'BAD_CONFIG', message: 'rejected inside the hook' }],
      ['async', 2, { code: 'RELOADED', message: 'rejected while the hook ran' }],
    ])
    expect(ref.isObserved()).toBe(false)
    // and it stays rejected when the set is replayed
    socket.clear()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('async', 't::b')], { revision: 4 }))
    await settle()
    expect(acks(socket).map((a) => [a.id, a.revision, (a.error as { code?: string }).code])).toEqual([
      ['async', 4, 'RELOADED'],
    ])
    expect(ref.isObserved()).toBe(false)
  })

  it('a conflict arriving while onObserverAdded runs: the add is undone (onObserverRemoved, no success ack, not active)', async () => {
    const { sdk, socket } = worker()
    const gate = deferred()
    const calls: string[] = []
    const ref = sdk
      .registerFunction('cron::on-tick', async () => null)
      .onObserverAdded(async (obs) => {
        calls.push(`added ${obs.id}`)
        if (obs.id === 'slow') await gate.promise
      })
      .onObserverRemoved((obs) => {
        calls.push(`removed ${obs.id}`)
      })
    socket.open()
    socket.deliver(
      functionRegistered('cron::on-tick', [observerInfo('done', 't::a'), observerInfo('slow', 't::b')], {
        revision: 1,
      }),
    )
    socket.deliver(observerAdded('cron::on-tick', 2, observerInfo('queued', 't::c'))) // queued behind the slow hook
    await settle()
    expect(calls).toEqual(['added done', 'added slow'])
    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'cron::on-tick',
      owner_worker_id: 'other',
    })
    expect(ref.isObserved()).toBe(false) // delivery stops at once
    gate.resolve()
    await settle()
    expect(calls).toEqual(['added done', 'added slow', 'removed slow', 'removed done'])
    expect(acks(socket).map((a) => [a.id, a.error])).toEqual([['done', undefined]])
    expect(ref.isObserved()).toBe(false)
    expect(ref.observers()).toEqual([])
  })
})

describe('both levels: the worker hooks and the function hooks', () => {
  function recorder() {
    const calls: string[] = []
    const hook =
      (name: string, fail?: (obs: Observer) => boolean) =>
      (obs: Observer): void => {
        calls.push(`${name} ${obs.id}`)
        if (fail?.(obs)) throw new ObserveRejection('NO', `${name} refused ${obs.id}`)
      }
    return { calls, hook }
  }

  it('adds with the worker hook then the function hook, removes in reverse, for every hosted function', async () => {
    const { sdk, socket } = worker()
    const { calls, hook } = recorder()
    sdk.onObserverAdded(hook('worker+')).onObserverRemoved(hook('worker-'))
    sdk
      .registerFunction('a::source', (e: unknown) => e)
      .onObserverAdded(hook('a+'))
      .onObserverRemoved(hook('a-'))
    sdk.registerFunction('b::plain', async () => null)
    socket.open()
    socket.deliver(functionRegistered('a::source', [observerInfo('o-a', 't::a')], { revision: 1 }))
    socket.deliver(functionRegistered('b::plain', [observerInfo('o-b', 't::b')], { revision: 1 }))
    await settle()
    socket.deliver(observerRemoved('a::source', 2, 'o-a'))
    socket.deliver(observerRemoved('b::plain', 2, 'o-b'))
    await settle()
    // the hooks of different functions run concurrently: the order holds per observer
    expect(calls.filter((c) => c.endsWith('o-a'))).toEqual(['worker+ o-a', 'a+ o-a', 'a- o-a', 'worker- o-a'])
    expect(calls.filter((c) => c.endsWith('o-b'))).toEqual(['worker+ o-b', 'worker- o-b'])
  })

  it('a function hook that rejects unwinds the worker level; a worker hook that rejects runs nothing else', async () => {
    const { sdk, socket } = worker()
    const { calls, hook } = recorder()
    sdk.onObserverAdded(hook('worker+', (obs) => obs.id === 'worker-refuses')).onObserverRemoved(hook('worker-'))
    sdk
      .registerFunction('a::source', (e: unknown) => e)
      .onObserverAdded(hook('fn+', (obs) => obs.id === 'fn-refuses'))
      .onObserverRemoved(hook('fn-'))
    socket.open()
    socket.deliver(
      functionRegistered('a::source', [observerInfo('fn-refuses', 't::a'), observerInfo('worker-refuses', 't::b')]),
    )
    await settle()
    expect(calls).toEqual(['worker+ fn-refuses', 'fn+ fn-refuses', 'worker- fn-refuses', 'worker+ worker-refuses'])
    expect(acks(socket).map((a) => [a.id, (a.error as { message?: string }).message])).toEqual([
      ['fn-refuses', 'fn+ refused fn-refuses'],
      ['worker-refuses', 'worker+ refused worker-refuses'],
    ])
    // neither was accepted: removing them runs nothing
    socket.deliver(observerRemoved('a::source', 1, 'fn-refuses'))
    await settle()
    expect(calls).toHaveLength(4)
  })

  it('an observer that is not accepted runs no onObserverRemoved at a level that had no onObserverAdded', async () => {
    const { sdk, socket } = worker()
    const workerRemoved = vi.fn()
    const gate = deferred()
    sdk.onObserverRemoved(workerRemoved)
    sdk
      .registerFunction('a::source', (e: unknown) => e)
      .onObserverAdded((obs) => {
        if (obs.id === 'refused') throw new ObserveRejection('NO_SOURCE', 'refused by the function')
      })
    sdk
      .registerFunction('b::by-keys', (e: unknown) => e)
      .onObservationMatch({
        observer: (obs) => {
          if (typeof obs.args.key !== 'string') throw new Error('no key')
          return obs.args.key
        },
        call: () => 'k',
      })
    sdk.registerFunction('c::slow', (e: unknown) => e).onObserverAdded(() => gate.promise)
    socket.open()
    socket.deliver(functionRegistered('a::source', [observerInfo('refused', 't::a'), observerInfo('kept', 't::b')]))
    socket.deliver(functionRegistered('b::by-keys', [observerInfo('keyless', 't::c', { args: {} })]))
    socket.deliver(functionRegistered('c::slow', [observerInfo('released', 't::d')]))
    await settle()
    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'c::slow',
      owner_worker_id: 'other',
    })
    gate.resolve()
    await settle()
    expect(
      Object.fromEntries(acks(socket).map((a) => [a.id, (a.error as { code?: string } | undefined)?.code])),
    ).toEqual({
      refused: 'NO_SOURCE',
      kept: undefined,
      keyless: 'OBSERVE_REJECTED',
    })
    expect(workerRemoved).not.toHaveBeenCalled()
    // an accepted observer is torn down at the worker level, which had no onObserverAdded
    socket.deliver(observerRemoved('a::source', 1, 'kept'))
    await settle()
    expect(workerRemoved.mock.calls.map(([obs]) => obs.id)).toEqual(['kept'])
  })

  it('runs onObserverRemoved once per accepted observer: late rejection, then its removal', async () => {
    const { sdk, socket } = worker()
    const removed = vi.fn()
    const workerRemoved = vi.fn()
    sdk.onObserverRemoved(workerRemoved)
    const ref = sdk.registerFunction('a::source', (e: unknown) => e).onObserverRemoved(removed)
    socket.open()
    socket.deliver(
      functionRegistered('a::source', [observerInfo('a', 't::a'), observerInfo('b', 't::b')], { revision: 1 }),
    )
    await settle()
    const [a] = ref.observers()
    a.reject('RELOADED', 'config changed')
    a.reject('RELOADED', 'config changed')
    await settle()
    expect(removed.mock.calls.map(([obs]) => obs.id)).toEqual(['a'])
    socket.deliver(observerRemoved('a::source', 2, 'a'))
    socket.deliver(observerRemoved('a::source', 3, 'b'))
    await settle()
    expect(removed.mock.calls.map(([obs]) => obs.id)).toEqual(['a', 'b'])
    expect(workerRemoved.mock.calls.map(([obs]) => obs.id)).toEqual(['a', 'b'])
    expect(acks(socket).filter((ack) => ack.error)).toHaveLength(1)
  })

  it('a late rejection while the socket is closed runs the removed hooks once, at once; replays send the rejection again and run none', async () => {
    vi.useFakeTimers()
    const { sdk, socket } = worker()
    const log: string[] = []
    sdk
      .onObserverAdded((obs) => {
        log.push(`worker added ${obs.id}`)
      })
      .onObserverRemoved((obs) => {
        log.push(`worker removed ${obs.id}`)
      })
    const ref = sdk
      .registerFunction('offline::fn', (e: unknown) => e)
      .onObserverAdded((obs) => {
        log.push(`added ${obs.id}`)
      })
      .onObserverRemoved((obs) => {
        log.push(`removed ${obs.id}`)
      })
    socket.open()
    socket.deliver(functionRegistered('offline::fn', [observerInfo('o', 't::o')], { revision: 1 }))
    await vi.advanceTimersByTimeAsync(1)
    expect(log).toEqual(['worker added o', 'added o'])
    const [obs] = ref.observers()

    socket.drop()
    obs.reject('UNKNOWN_DB', 'removed while offline')
    await vi.advanceTimersByTimeAsync(1)
    // still closed: the function's removed hook, then the worker's, ran at the rejection
    expect(fake.lastSocket()).toBe(socket)
    expect(log).toEqual(['worker added o', 'added o', 'removed o', 'worker removed o'])
    expect(ref.isObserved()).toBe(false)
    expect(acks(socket).filter((ack) => ack.error)).toEqual([])

    const rejected = {
      type: 'observerack',
      function_id: 'offline::fn',
      namespace: 'default',
      id: 'o',
      error: { code: 'UNKNOWN_DB', message: 'removed while offline' },
    }
    // each replay that lists it gets the rejection again, and no hook runs
    const replay = async (previous: ReturnType<typeof fake.lastSocket>, revision: number) => {
      await vi.advanceTimersByTimeAsync(50)
      const next = fake.lastSocket()
      expect(next).not.toBe(previous)
      next.open()
      next.deliver(functionRegistered('offline::fn', [observerInfo('o', 't::o')], { revision }))
      await vi.advanceTimersByTimeAsync(1)
      expect(acks(next)).toEqual([{ ...rejected, revision }])
      expect(ref.isObserved()).toBe(false)
      expect(log).toEqual(['worker added o', 'added o', 'removed o', 'worker removed o'])
      return next
    }
    const second = await replay(socket, 3)
    second.drop()
    const third = await replay(second, 2)

    // the engine's removal runs nothing again; a fresh add is a new observer
    third.deliver(observerRemoved('offline::fn', 4, 'o'))
    await vi.advanceTimersByTimeAsync(1)
    expect(log).toEqual(['worker added o', 'added o', 'removed o', 'worker removed o'])
    third.deliver(observerAdded('offline::fn', 5, observerInfo('o', 't::o')))
    await vi.advanceTimersByTimeAsync(1)
    expect(log).toEqual(['worker added o', 'added o', 'removed o', 'worker removed o', 'worker added o', 'added o'])
    expect(ref.isObserved()).toBe(true)
  })

  it('a timed-out function hook unwinds the worker level, and its late success is undone by its own level', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker(40)
    const slow = deferred()
    const { calls, hook } = recorder()
    sdk.onObserverAdded(hook('worker+')).onObserverRemoved(hook('worker-'))
    sdk
      .registerFunction('a::source', (e: unknown) => e)
      .onObserverAdded(async (obs) => {
        calls.push(`fn+ ${obs.id}`)
        await slow.promise
      })
      .onObserverRemoved(hook('fn-'))
    socket.open()
    socket.deliver(functionRegistered('a::source', [observerInfo('o', 't::a')]))
    await settle()
    await fake.elapse(40)
    expect(acks(socket)).toMatchObject([{ id: 'o', error: { code: 'OWNER_TIMEOUT' } }])
    expect(calls).toEqual(['worker+ o', 'fn+ o', 'worker- o'])
    slow.resolve()
    await settle()
    expect(calls).toEqual(['worker+ o', 'fn+ o', 'worker- o', 'fn- o'])
  })
})

describe('hooks by function id', () => {
  it('set before registerFunction, chained on it, or later in the same synchronous block: each runs for every observer', async () => {
    const { sdk, socket } = worker()
    const seen: string[] = []
    sdk.onObserverAdded('a::byid', (obs) => {
      seen.push(`a ${obs.id}`)
    })
    sdk.registerFunction('a::byid', (e: unknown) => e)
    sdk
      .registerFunction('b::chained', (e: unknown) => e)
      .onObserverAdded((obs) => {
        seen.push(`b ${obs.id}`)
      })
    const c = sdk.registerFunction('c::later', (e: unknown) => e)
    socket.open()
    socket.deliver(functionRegistered('a::byid', [observerInfo('1', 't::a')]))
    socket.deliver(functionRegistered('b::chained', [observerInfo('2', 't::b')]))
    socket.deliver(functionRegistered('c::later', [observerInfo('3', 't::c')]))
    c.onObserverAdded((obs) => {
      seen.push(`c ${obs.id}`)
    })
    await settle()
    expect(seen.sort()).toEqual(['a 1', 'b 2', 'c 3'])
  })

  it('stay in place across unregister() and a later registration of the id; null removes one', async () => {
    const { sdk, socket } = worker()
    const added = vi.fn()
    const removed = vi.fn()
    const first = sdk
      .registerFunction('a::again', (e: unknown) => e)
      .onObserverAdded(added)
      .onObserverRemoved(removed)
    socket.open()
    socket.deliver(functionRegistered('a::again', [observerInfo('1', 't::a')]))
    await settle()
    first.unregister()
    await settle()
    expect(removed).toHaveBeenCalledTimes(1)
    const second = sdk.registerFunction('a::again', (e: unknown) => e)
    socket.deliver(functionRegistered('a::again', [observerInfo('2', 't::a')]))
    await settle()
    expect(added.mock.calls.map(([obs]) => obs.id)).toEqual(['1', '2'])
    second.onObserverAdded(null).onObserverRemoved(null)
    socket.deliver(observerAdded('a::again', 1, observerInfo('3', 't::a')))
    socket.deliver(observerRemoved('a::again', 2, '2'))
    await settle()
    expect(added).toHaveBeenCalledTimes(2)
    expect(removed).toHaveBeenCalledTimes(1)
    expect(second.observers().map((o) => o.id)).toEqual(['3'])
  })

  it('null removes a worker-wide hook: it runs for no observer added or removed after', async () => {
    const { sdk, socket } = worker()
    const added = vi.fn()
    const removed = vi.fn()
    sdk.onObserverAdded(added).onObserverRemoved(removed)
    sdk.registerFunction('a::source', (e: unknown) => e)
    socket.open()
    socket.deliver(functionRegistered('a::source', [observerInfo('1', 't::a'), observerInfo('2', 't::a')]))
    await settle()
    expect(added.mock.calls.map(([obs]) => obs.id)).toEqual(['1', '2'])
    socket.deliver(observerRemoved('a::source', 1, '1'))
    await settle()
    expect(removed.mock.calls.map(([obs]) => obs.id)).toEqual(['1'])

    sdk.onObserverAdded(null).onObserverRemoved(null)
    socket.deliver(observerAdded('a::source', 2, observerInfo('3', 't::a')))
    socket.deliver(observerRemoved('a::source', 3, '2'))
    await settle()
    expect(added).toHaveBeenCalledTimes(2)
    expect(removed).toHaveBeenCalledTimes(1)
    expect(acks(socket).map((a) => [a.id, a.error])).toEqual([
      ['1', undefined],
      ['2', undefined],
      ['3', undefined],
    ])
  })

  it('refuses a hook that is neither a function nor null', () => {
    const { sdk } = worker()
    expect(() => sdk.onObserverAdded('a::b', 'nope' as never)).toThrow(TypeError)
    expect(() => (sdk.onObserverAdded as unknown as (id: string) => unknown)('a::b')).toThrow(TypeError)
    expect(() => sdk.onObserverRemoved({} as never)).toThrow(TypeError)
    expect(() => sdk.onObservationDeliver('', () => null)).toThrow(TypeError)
  })

  it('warns once, when the connection is registered, for each hook id the worker has not registered', () => {
    const { sdk, socket } = worker()
    const warn = warnings()
    sdk.onObserverAdded('db::on-row-chnaged', () => undefined)
    sdk.onObservationDeliver('cron::on-tick', (call) => call.output)
    sdk.registerFunction('cron::on-tick', (e: unknown) => e)
    sdk.onObserverRemoved('gone::fn', () => undefined).onObserverRemoved('gone::fn', null)
    socket.open()
    const about = warn.mock.calls.map((c) => String(c[0])).filter((m) => m.includes('has not registered'))
    expect(about).toHaveLength(1)
    expect(about[0]).toContain('db::on-row-chnaged')
    socket.drop()
  })
})

describe('catch-up: a hook set while observers are active', () => {
  it('runs a late function hook for each active observer, warns once with the count, late-rejects on a throw', async () => {
    const { sdk, socket } = worker()
    const warn = warnings()
    const removed = vi.fn()
    const ref = sdk.registerFunction('a::source', (e: unknown) => e)
    socket.open()
    socket.deliver(
      functionRegistered('a::source', [observerInfo('ok', 't::a'), observerInfo('bad', 't::b')], { revision: 3 }),
    )
    await settle()
    expect(ref.observers()).toHaveLength(2)
    const added = vi.fn((obs: Observer) => {
      if (obs.id === 'bad') throw new ObserveRejection('BAD_ARGS', 'no table')
    })
    ref.onObserverAdded(added).onObserverRemoved(removed)
    await settle()
    expect(added.mock.calls.map(([obs]) => obs.id)).toEqual(['ok', 'bad'])
    const caughtUp = warn.mock.calls.map((c) => String(c[0])).filter((m) => m.includes('were active without it'))
    expect(caughtUp).toHaveLength(1)
    expect(caughtUp[0]).toContain('a::source while 2 observer(s)')
    expect(acks(socket).filter((a) => a.error)).toEqual([
      expect.objectContaining({ id: 'bad', revision: 3, error: { code: 'BAD_ARGS', message: 'no table' } }),
    ])
    expect(ref.observers().map((o) => o.id)).toEqual(['ok'])
    // the function level of `bad` never resolved: nothing to tear down there
    expect(removed).not.toHaveBeenCalled()
    // setting it again runs nothing new: every active observer has run one
    ref.onObserverAdded(added)
    await settle()
    expect(added).toHaveBeenCalledTimes(2)
  })

  it('runs a late worker hook for the active observers of every hosted function', async () => {
    const { sdk, socket } = worker()
    const warn = warnings()
    sdk.registerFunction('a::one', (e: unknown) => e)
    sdk.registerFunction('b::two', (e: unknown) => e)
    socket.open()
    socket.deliver(functionRegistered('a::one', [observerInfo('1', 't::a')]))
    socket.deliver(functionRegistered('b::two', [observerInfo('2', 't::b'), observerInfo('3', 't::b')]))
    await settle()
    const added = vi.fn()
    sdk.onObserverAdded(added)
    await settle()
    expect(added.mock.calls.map(([obs]) => obs.id).sort()).toEqual(['1', '2', '3'])
    expect(warn.mock.calls.map((c) => String(c[0])).filter((m) => m.includes('were active without it'))).toHaveLength(2)
  })
})

describe('registrations that need observe.v2 (decisions 18, 41)', () => {
  const v2Functions = (sdk: IIIClient) => {
    sdk.registerFunction('a::plain', async () => null)
    sdk.registerFunction('b::args', (e: unknown) => e, { args_format: { type: 'object' } })
    sdk.registerFunction('c::private', (e: unknown) => e, { private: true })
    sdk.registerFunction('d::secret', async () => null, { observable: false })
    sdk.registerFunction('e::routed', async () => null).onObservationDeliver((call) => call.output)
    sdk.onObservationMatch('e::matched', () => true)
    sdk.registerFunction('e::matched', async () => null)
  }

  it('wait for WorkerRegistered, then go out when the engine advertises observe.v2', () => {
    const { sdk, socket } = worker()
    v2Functions(sdk)
    socket.open(null)
    expect(socket.framesOf('registerfunction').filter((f) => f.id !== 'a::plain')).toEqual([])
    socket.deliver({ type: 'workerregistered', worker_id: 'w-1', features: fake.ENGINE_FEATURES })
    expect(socket.framesOf('registerfunction').map((f) => f.id)).toEqual([
      'a::plain',
      'b::args',
      'c::private',
      'd::secret',
      'e::routed',
      'e::matched',
    ])
  })

  it('stay unregistered against an engine without it, logging UNSUPPORTED once per function; decided again on reconnect', async () => {
    vi.useFakeTimers()
    const { sdk, socket } = worker()
    const warn = warnings()
    v2Functions(sdk)
    socket.open(fake.ENGINE_FEATURES_V1)
    sdk.registerFunction('f::late', (e: unknown) => e, { private: true })
    expect(socket.framesOf('registerfunction').map((f) => f.id)).toEqual(['a::plain'])
    const unsupported = () => warn.mock.calls.map((c) => String(c[0])).filter((m) => m.startsWith('[iii] UNSUPPORTED'))
    expect(unsupported().map((m) => m.match(/"([^"]+)"/)?.[1])).toEqual([
      'b::args',
      'c::private',
      'd::secret',
      'e::routed',
      'e::matched',
      'f::late',
    ])
    // each line names every reason, the match and deliver hooks among them
    for (const line of unsupported()) {
      expect(line).toContain('(args_format, private, observable: false, onObservationMatch or onObservationDeliver)')
    }

    socket.drop()
    await vi.advanceTimersByTimeAsync(50)
    const again = fake.lastSocket()
    again.open(fake.ENGINE_FEATURES_V1)
    expect(again.framesOf('registerfunction').map((f) => f.id)).toEqual(['a::plain'])
    expect(unsupported()).toHaveLength(6) // once per function

    again.drop()
    await vi.advanceTimersByTimeAsync(50)
    const upgraded = fake.lastSocket()
    upgraded.open()
    expect(upgraded.framesOf('registerfunction').map((f) => f.id)).toEqual([
      'a::plain',
      'b::args',
      'c::private',
      'd::secret',
      'e::routed',
      'e::matched',
      'f::late',
    ])
  })

  const setHook = {
    deliver: (ref: FunctionRef, set: boolean) => ref.onObservationDeliver(set ? (call) => call.output : null),
    match: (ref: FunctionRef, set: boolean) => ref.onObservationMatch(set ? () => true : null),
  }

  it.each([
    'deliver',
    'match',
  ] as const)('a %s hook set later on a function registered with such an engine unregisters it; removing it registers it again', (kind) => {
    const { sdk, socket } = worker()
    const warn = warnings()
    const ref = sdk.registerFunction('a::plain', async () => null)
    socket.open(fake.ENGINE_FEATURES_V1)
    socket.clear()
    setHook[kind](ref, true)
    expect(socket.frames().map((f) => [f.type, f.id])).toEqual([['unregisterfunction', 'a::plain']])
    expect(warn.mock.calls.map((c) => String(c[0])).filter((m) => m.startsWith('[iii] UNSUPPORTED'))).toHaveLength(1)
    setHook[kind](ref, false)
    expect(socket.frames().map((f) => [f.type, f.id])).toEqual([
      ['unregisterfunction', 'a::plain'],
      ['registerfunction', 'a::plain'],
    ])
  })

  it('an observer announced for a withdrawn registration, or queued before the withdrawal, runs no hook and gets no ack', async () => {
    const { sdk, socket } = worker()
    warnings()
    const gate = deferred()
    const ran: string[] = []
    const ref = sdk
      .registerFunction('w::f', async () => null)
      .onObserverAdded(async (obs) => {
        ran.push(obs.id)
        if (obs.id === 'slow') await gate.promise
      })
    socket.open(fake.ENGINE_FEATURES_V1)
    socket.deliver(functionRegistered('w::f', [observerInfo('slow', 't::a')], { revision: 1 }))
    await settle()
    expect(ran).toEqual(['slow'])
    // queued behind the running hook, then the registration is withdrawn
    socket.deliver(observerAdded('w::f', 2, observerInfo('queued', 't::b')))
    ref.onObservationMatch(() => true)
    expect(socket.framesOf('unregisterfunction').map((f) => f.id)).toEqual(['w::f'])
    // announced by the engine before it handled the unregistration
    socket.deliver(observerAdded('w::f', 3, observerInfo('after', 't::c')))
    // registered again (the hook is removed) before the queued add runs: it stays not added
    ref.onObservationMatch(null)
    socket.deliver(functionRegistered('w::f', [], { revision: 4 }))
    gate.resolve()
    await settle()
    expect(ran).toEqual(['slow'])
    expect(acks(socket)).toEqual([])
    expect(ref.isObserved()).toBe(false)
    expect(socket.framesOf('registerfunction').map((f) => f.id)).toEqual(['w::f', 'w::f'])
  })

  it('a deliver hook chained on an engine without observe.v2 withdraws the registration', async () => {
    const { sdk, socket } = worker()
    const warn = warnings()
    socket.open(fake.ENGINE_FEATURES_V1)
    const ref = sdk.registerFunction('a::plain', async () => 'here').onObservationDeliver((call) => call.output)
    expect(
      socket
        .frames()
        .filter((f) => f.type === 'registerfunction' || f.type === 'unregisterfunction')
        .map((f) => [f.type, f.id]),
    ).toEqual([
      ['registerfunction', 'a::plain'],
      ['unregisterfunction', 'a::plain'],
    ])
    expect(warn.mock.calls.map((c) => String(c[0])).filter((m) => m.startsWith('[iii] UNSUPPORTED'))).toHaveLength(1)
    // the engine's answer to the registration it then dropped confirms nothing
    socket.deliver(functionRegistered('a::plain', [observerInfo('o', 't::a')]))
    await settle()
    expect(ref.isObserved()).toBe(false)
    expect(acks(socket)).toEqual([])
    socket.clear()
    void sdk.call({ function_id: 'a::plain', payload: {}, timeoutMs: 20 }).catch(() => undefined)
    expect(socket.framesOf('invokefunction').map((f) => f.function_id)).toEqual(['a::plain'])
  })

  it('held after a reconnect to an engine without it, a function releases what it held: local dispatch, observers, reports', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    warnings()
    const removed: string[] = []
    const ref = sdk
      .registerFunction('c::private', (e: unknown) => e, { private: true })
      .onObserverRemoved((obs) => {
        removed.push(obs.id)
      })
    socket.open()
    socket.deliver(functionRegistered('c::private', [observerInfo('a', 't::a'), observerInfo('b', 't::b')]))
    await settle()
    expect(ref.isObserved()).toBe(true)
    socket.drop()
    // run here while disconnected: its report waits for the next connection
    await expect(sdk.call({ function_id: 'c::private', payload: { n: 1 } })).resolves.toEqual({ n: 1 })
    await fake.elapse(50)
    const again = fake.lastSocket()
    expect(again).not.toBe(socket)
    again.open(fake.ENGINE_FEATURES_V1)
    await settle()
    expect(again.framesOf('registerfunction')).toEqual([])
    expect(removed).toEqual(['a', 'b'])
    expect(ref.isObserved()).toBe(false)
    void sdk.call({ function_id: 'c::private', payload: { n: 2 }, timeoutMs: 20 }).catch(() => undefined)
    expect(again.framesOf('invokefunction').filter((f) => f.function_id === 'c::private')).toHaveLength(1)
    await fake.elapse(10)
    expect(again.framesOf('invocationsobserved')).toEqual([])
  })

  it('INVALID_ARGS_FORMAT and UNSUPPORTED refuse one function and keep the connection', async () => {
    const { sdk, socket } = worker()
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    sdk.registerFunction('queue::on-message', (m: unknown) => m, { args_format: { type: 'nonsense' } as never })
    socket.open()
    socket.deliver(fake.functionRegistered('queue::on-message', [observerInfo('o', 't::a')]))
    await settle()
    for (const code of ['INVALID_ARGS_FORMAT', 'UNSUPPORTED']) {
      socket.deliver({
        type: 'registrationrejected',
        code,
        namespace: 'default',
        function_id: 'queue::on-message',
        owner_worker_id: '',
      })
    }
    await settle()
    expect(sdk.getConnectionState()).toBe('connected')
    expect(sdk.getFatalError()).toBeUndefined()
    expect(sdk.isObserved('queue::on-message')).toBe(false)
    expect(errors.mock.calls.map((c) => String(c[0])).filter((m) => m.includes('INVALID_ARGS_FORMAT'))).toHaveLength(1)
  })
})

describe('an engine without observe (no observe.v1)', () => {
  it('registers a plain function and logs once that its observer hooks are inactive', () => {
    const { sdk, socket } = worker()
    const warn = warnings()
    sdk.registerFunction('cron::on-tick', async () => null).onObserverAdded(() => undefined)
    sdk.registerFunction('plain::fn', async () => null)
    socket.open('legacy')
    sdk.onObserverRemoved('db::on-row', () => undefined)
    sdk.registerFunction('db::on-row', async () => null)
    const inactive = warn.mock.calls.map((c) => String(c[0])).filter((m) => m.includes('hooks are inactive'))
    expect(inactive).toHaveLength(2)
    expect(inactive[0]).toContain('cron::on-tick')
    expect(inactive[1]).toContain('db::on-row')
    expect(socket.framesOf('registerfunction').map((f) => f.id)).toEqual(['cron::on-tick', 'plain::fn', 'db::on-row'])
  })
})

describe('FunctionObservers edge cases', () => {
  it('a functionregistered diff that throws still confirms the function and flushes its held reports', async () => {
    const { FunctionObservers } = await import('../src/observable')
    const { Reporter } = await import('../src/reporter')
    const reporter = new Reporter({
      online: () => true,
      status: () => 'ready',
      sendFrame: () => true,
      pendingBytes: () => 0,
      logError: () => undefined,
    })
    const flush = vi.spyOn(reporter, 'flush')
    const errors: string[] = []
    const state = new FunctionObservers('f::boom', true, true, {
      sendAck: () => {
        throw new Error('ack failed')
      },
      reporter,
      hooks: () => ({}),
      logError: (message) => errors.push(message),
      logWarn: () => undefined,
      hookTimeoutMs: () => 30_000,
      observeV2: () => true,
    })
    state.onFunctionRegistered(
      { namespace: 'default', revision: 1, local_dispatch: true, observers: [observerInfo('a', 't::a') as never] },
      7,
    )
    await settle()
    expect(state.confirmedEpoch).toBe(7)
    expect(flush).toHaveBeenCalled()
    expect(errors.some((m) => m.includes('f::boom'))).toBe(true)
    reporter.stop()
  })

  it('a stale FunctionRef.unregister() leaves the registration that replaced it alone', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const first = sdk.registerFunction('f::twice', async (n: number) => n)
    socket.open()
    first.unregister()
    const second = sdk.registerFunction('f::twice', async (n: number) => n)
    socket.deliver(functionRegistered('f::twice', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    socket.drop() // hold the new registration's reports
    await sdk.call({ function_id: 'f::twice', payload: 1 })
    const reporter = (sdk as unknown as { reporter: { size: number } }).reporter
    expect(reporter.size).toBe(1)

    first.unregister() // stale: the id belongs to `second` now
    expect(reporter.size).toBe(1)
    expect(second.isObserved()).toBe(true)
    // each ref reads its own registration
    expect(first.isObserved()).toBe(false)
    expect(first.observers()).toEqual([])
    expect(second.observers().map((o) => o.id)).toEqual(['o'])
    await fake.elapse(1500)
    const next = fake.lastSocket()
    next.open()
    expect(next.framesOf('unregisterfunction')).toEqual([])
    expect(next.framesOf('registerfunction').map((f) => f.id)).toEqual(['f::twice'])
    next.deliver(functionRegistered('f::twice', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    await fake.elapse(10)
    expect(fake.reportedItems(next).map((i) => i.input)).toEqual([1])
  })
})
